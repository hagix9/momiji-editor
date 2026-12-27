// SPDX-License-Identifier: Apache-2.0

//! Pure-Rust diff engine (Histogram + linear-space Myers + grapheme-cluster intraline diff),
//! strict pre-allocation resource-budget enforcement (B-A2-02 / N-A1-02),
//! byte/step/grapheme cooperative cancellation, and atomic merge `Transaction` builder
//! preserving ignored blank lines and UTF-8 / EOF boundaries (B-A2-03 / N-A1-01).

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use unicode_segmentation::UnicodeSegmentation;

use crate::{BytePos, DocumentId, Edit, EditError, LineIndex, Revision, Snapshot, Transaction};

// ---------------------------------------------------------------------------
// Public configuration & metadata types
// ---------------------------------------------------------------------------

/// Comparison options controlling how lines are normalized for matching.
/// Normalization is used only for comparison keys; original document text is never mutated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DiffOptions {
    pub ignore_case: bool,
    pub ignore_trailing_whitespace: bool,
    /// Collapses runs of horizontal whitespace to a single ASCII space while
    /// keeping presence vs absence of whitespace distinct.
    pub ignore_whitespace_change: bool,
    /// Removes all horizontal whitespace before comparison (stricter than
    /// `ignore_whitespace_change`).
    pub ignore_all_whitespace: bool,
    pub ignore_blank_lines: bool,
    pub ignore_line_endings: bool,
    pub ignore_bom: bool,
    /// Compares decoded logical UTF-8 text regardless of source encoding.
    pub ignore_encoding_logical: bool,
    /// Requires byte-for-byte identity (encoding, BOM, line endings, raw bytes).
    pub require_exact_bytes: bool,
}

impl DiffOptions {
    /// Returns true if any logical normalization option is active.
    pub fn has_normalization(&self) -> bool {
        self.ignore_case
            || self.ignore_trailing_whitespace
            || self.ignore_whitespace_change
            || self.ignore_all_whitespace
            || self.ignore_blank_lines
            || self.ignore_line_endings
            || self.ignore_bom
    }
}

/// Multi-layered resource and compute budgets (N-A1-02 / B-A2-02).
/// Enforced before major allocations and even on small inputs to prevent
/// algorithmic DoS and unbounded memory growth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffBudget {
    /// Maximum Myers edit distance `D_max` per subproblem.
    pub max_edit_distance: usize,
    /// Maximum cumulative elementary search/scan steps across the entire diff.
    pub max_steps: u64,
    /// Estimated working + result memory budget in bytes (NOT process RSS).
    pub max_memory_bytes: usize,
    /// Maximum number of lines per side.
    pub max_lines: usize,
    /// Maximum grapheme clusters per line for intraline diff.
    pub max_graphemes_per_line: usize,
    /// Maximum explicit divide-and-conquer stack depth.
    pub max_stack_depth: usize,
    /// Maximum number of emitted hunks.
    pub max_hunks: usize,
    /// Maximum number of line pairs eligible for intraline diff.
    pub max_intraline_pairs: usize,
    /// Interval (in steps) between cooperative cancellation & time-budget checks.
    pub cancel_check_interval: u32,
    /// Optional wall-clock duration budget in milliseconds.
    pub max_duration_ms: Option<u64>,
}

impl Default for DiffBudget {
    fn default() -> Self {
        Self {
            max_edit_distance: 32_768,
            max_steps: 25_000_000,
            max_memory_bytes: 64 * 1024 * 1024,
            max_lines: 2_000_000,
            max_graphemes_per_line: 4_096,
            max_stack_depth: 128,
            max_hunks: 100_000,
            max_intraline_pairs: 4_096,
            cancel_check_interval: 1_024,
            max_duration_ms: None,
        }
    }
}

/// Reason why a diff stopped early or degraded to a partial result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffLimitReason {
    EditDistanceExceeded,
    StepBudgetExceeded,
    MemoryBudgetExceeded,
    LineCountExceeded,
    GraphemeCountExceeded,
    StackDepthExceeded,
    HunkCountExceeded,
    IntralineLimitReached,
    TimeBudgetExceeded,
}

/// Strict completeness classification (N-A1-02 / B-A2-02).
/// Budget-exceeded, partial, cancelled, and error states are never reported as `Complete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffCompleteness {
    Complete,
    PartialLimitReached(DiffLimitReason),
    Cancelled,
    BudgetExceeded(DiffLimitReason),
    Error(String),
}

impl DiffCompleteness {
    pub fn is_complete(&self) -> bool {
        matches!(self, Self::Complete)
    }

    /// Only complete diff results are eligible for safe automatic merge generation.
    pub fn is_merge_safe(&self) -> bool {
        matches!(self, Self::Complete)
    }

    pub fn limit_reason(&self) -> Option<DiffLimitReason> {
        match self {
            Self::PartialLimitReached(r) | Self::BudgetExceeded(r) => Some(*r),
            _ => None,
        }
    }
}

/// Distinguishes byte-exact identity, logical text identity, options-normalized
/// identity, unverified byte identity (e.g., unsaved buffers), and difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffEquivalence {
    ExactBytesEqual,
    LogicalEqual,
    OptionsNormalizedEqual,
    ExactBytesUnverified,
    Different,
}

/// Stable identifier of a comparison session (N-A1-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DiffSessionId(pub u64);

/// Stable target identifier for one side of a comparison (N-A1-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffTargetId {
    Document(DocumentId),
    External(u64),
}

/// Identity and revision snapshot for one side of a comparison (N-A1-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiffSideIdentity {
    pub target_id: DiffTargetId,
    pub revision: Option<Revision>,
    pub read_only: bool,
}

/// Summary statistics of a diff result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiffStats {
    pub hunk_count: usize,
    pub equal_lines: usize,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub modified_lines: usize,
    pub intraline_pairs_computed: usize,
    pub intraline_pairs_skipped: usize,
    pub steps_used: u64,
    /// Estimated peak/retained working memory accounted against `DiffBudget::max_memory_bytes`
    /// (distinct from OS process RSS).
    pub estimated_memory_bytes: usize,
}

/// Metadata attached to every `DiffResult` for stale-merge prevention (N-A1-01)
/// and explicit completeness / equivalence reporting (N-A1-02).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffResultMeta {
    pub session_id: Option<DiffSessionId>,
    pub compare_generation: u64,
    pub left: Option<DiffSideIdentity>,
    pub right: Option<DiffSideIdentity>,
    pub options: DiffOptions,
    pub completeness: DiffCompleteness,
    pub equivalence: DiffEquivalence,
    pub limit_reason: Option<DiffLimitReason>,
    pub stats: DiffStats,
}

/// Kind of a line in a diff alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffLineKind {
    Equal,
    Added,
    Removed,
    Modified,
}

/// Kind of an intraline span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntralineKind {
    Equal,
    Changed,
}

/// Grapheme-aligned UTF-8 byte range within an original line (excluding line ending).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntralineSpan {
    pub range: Range<usize>,
    pub kind: IntralineKind,
}

/// One aligned row inside a hunk (virtual padding is represented by `None` on one side).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlignedRow {
    pub kind: DiffLineKind,
    pub left_line: Option<LineIndex>,
    pub right_line: Option<LineIndex>,
    pub left_intraline: Vec<IntralineSpan>,
    pub right_intraline: Vec<IntralineSpan>,
}

/// One contiguous difference hunk with exact original document byte ranges and
/// explicit non-ignored line mappings (B-A2-03).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub id: usize,
    pub left_lines: Range<usize>,
    pub right_lines: Range<usize>,
    pub left_bytes: Range<BytePos>,
    pub right_bytes: Range<BytePos>,
    /// Exact original 0-based line indices that actually participated in this hunk
    /// on the left side (excluding ignored blank lines when `ignore_blank_lines` is set).
    pub left_mapped_lines: Vec<usize>,
    /// Exact original 0-based line indices that actually participated in this hunk
    /// on the right side (excluding ignored blank lines when `ignore_blank_lines` is set).
    pub right_mapped_lines: Vec<usize>,
    /// Reserved for future 3-way merge support.
    pub base_lines: Option<Range<usize>>,
    pub rows: Vec<AlignedRow>,
    pub mergeable: bool,
    pub intraline_truncated: bool,
}

/// Full output of a diff computation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffResult {
    pub meta: DiffResultMeta,
    pub hunks: Vec<DiffHunk>,
    pub left_line_count: usize,
    pub right_line_count: usize,
}

// ---------------------------------------------------------------------------
// Internal line representation & normalization
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEol {
    None,
    Lf,
    CrLf,
    Cr,
}

impl LineEol {
    fn tag(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }

    fn byte_len(self) -> usize {
        match self {
            Self::None => 0,
            Self::Lf | Self::Cr => 1,
            Self::CrLf => 2,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LineSlice {
    full_start: usize,
    full_end: usize,
    eol: LineEol,
}

impl LineSlice {
    fn full_range(self) -> Range<usize> {
        self.full_start..self.full_end
    }

    fn content_range(self) -> Range<usize> {
        self.full_start..(self.full_end - self.eol.byte_len())
    }
}

/// Byte scan interval for cooperative cancellation on huge single lines (B-A2-02).
const CANCEL_BYTE_INTERVAL: usize = 64 * 1024;

fn extract_line_slices(
    text: &str,
    tracker: &mut BudgetTracker<'_>,
) -> Result<Vec<LineSlice>, AbortKind> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = text.as_bytes();
    let elem_size = std::mem::size_of::<LineSlice>();
    let mut lines: Vec<LineSlice> = Vec::new();
    let mut accounted_cap = 0usize;

    let mut start = 0usize;
    let mut i = 0usize;
    let mut bytes_since_check = 0usize;

    let push_line = |lines: &mut Vec<LineSlice>,
                     accounted_cap: &mut usize,
                     slice: LineSlice,
                     tracker: &mut BudgetTracker<'_>|
     -> Result<(), AbortKind> {
        if lines.len() >= tracker.budget.max_lines {
            return Err(AbortKind::Budget(DiffLimitReason::LineCountExceeded));
        }
        // Check memory BEFORE Vec reallocates.
        if lines.len() == *accounted_cap {
            let next_cap = if *accounted_cap == 0 {
                256usize.min(tracker.budget.max_lines.max(1))
            } else {
                accounted_cap
                    .checked_mul(2)
                    .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?
            };
            let delta = next_cap - *accounted_cap;
            tracker.reserve_slice(delta, elem_size)?;
            lines.reserve_exact(delta);
            *accounted_cap = next_cap;
        }
        lines.push(slice);
        Ok(())
    };

    while i < bytes.len() {
        bytes_since_check += 1;
        if bytes_since_check >= CANCEL_BYTE_INTERVAL {
            bytes_since_check = 0;
            tracker.check_cancel_now()?;
        }

        match bytes[i] {
            b'\n' => {
                push_line(
                    &mut lines,
                    &mut accounted_cap,
                    LineSlice {
                        full_start: start,
                        full_end: i + 1,
                        eol: LineEol::Lf,
                    },
                    tracker,
                )?;
                i += 1;
                start = i;
            }
            b'\r' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    push_line(
                        &mut lines,
                        &mut accounted_cap,
                        LineSlice {
                            full_start: start,
                            full_end: i + 2,
                            eol: LineEol::CrLf,
                        },
                        tracker,
                    )?;
                    i += 2;
                    bytes_since_check += 1;
                } else {
                    push_line(
                        &mut lines,
                        &mut accounted_cap,
                        LineSlice {
                            full_start: start,
                            full_end: i + 1,
                            eol: LineEol::Cr,
                        },
                        tracker,
                    )?;
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }

    if start < bytes.len() {
        push_line(
            &mut lines,
            &mut accounted_cap,
            LineSlice {
                full_start: start,
                full_end: bytes.len(),
                eol: LineEol::None,
            },
            tracker,
        )?;
    }

    Ok(lines)
}

fn is_horizontal_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\u{00A0}' | '\u{3000}')
        || (ch.is_whitespace() && !matches!(ch, '\n' | '\r'))
}

fn normalize_line_key(
    content: &str,
    eol: LineEol,
    is_first_line: bool,
    options: DiffOptions,
    tracker: &mut BudgetTracker<'_>,
) -> Result<String, AbortKind> {
    let mut slice = content;
    if options.ignore_bom
        && is_first_line
        && let Some(stripped) = slice.strip_prefix('\u{FEFF}')
    {
        slice = stripped;
    }
    if options.ignore_trailing_whitespace {
        slice = slice.trim_end_matches(is_horizontal_whitespace);
    }

    let init_cap = slice
        .len()
        .checked_add(2)
        .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?;
    // Pre-check estimated output buffer before allocating (B-A2-02).
    tracker.check_tentative_memory(init_cap)?;

    let mut out = String::with_capacity(init_cap);
    let mut extra_accounted = init_cap;
    let mut chars_since_check = 0u32;

    let push_checked = |out: &mut String,
                        ch: char,
                        extra_accounted: &mut usize,
                        chars_since_check: &mut u32,
                        tracker: &mut BudgetTracker<'_>|
     -> Result<(), AbortKind> {
        let needed = out.len() + ch.len_utf8();
        if needed > *extra_accounted {
            let next_cap = needed
                .checked_mul(2)
                .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?;
            tracker.check_tentative_memory(next_cap)?;
            *extra_accounted = next_cap;
        }
        out.push(ch);
        *chars_since_check += 1;
        if *chars_since_check >= 16_384 {
            *chars_since_check = 0;
            tracker.check_cancel_now()?;
        }
        Ok(())
    };

    if options.ignore_all_whitespace {
        for ch in slice.chars() {
            if !is_horizontal_whitespace(ch) {
                if options.ignore_case {
                    for lc in ch.to_lowercase() {
                        push_checked(
                            &mut out,
                            lc,
                            &mut extra_accounted,
                            &mut chars_since_check,
                            tracker,
                        )?;
                    }
                } else {
                    push_checked(
                        &mut out,
                        ch,
                        &mut extra_accounted,
                        &mut chars_since_check,
                        tracker,
                    )?;
                }
            } else {
                chars_since_check += 1;
                if chars_since_check >= 16_384 {
                    chars_since_check = 0;
                    tracker.check_cancel_now()?;
                }
            }
        }
    } else if options.ignore_whitespace_change {
        let mut in_ws = false;
        for ch in slice.chars() {
            if is_horizontal_whitespace(ch) {
                if !in_ws {
                    push_checked(
                        &mut out,
                        ' ',
                        &mut extra_accounted,
                        &mut chars_since_check,
                        tracker,
                    )?;
                    in_ws = true;
                } else {
                    chars_since_check += 1;
                    if chars_since_check >= 16_384 {
                        chars_since_check = 0;
                        tracker.check_cancel_now()?;
                    }
                }
            } else {
                in_ws = false;
                if options.ignore_case {
                    for lc in ch.to_lowercase() {
                        push_checked(
                            &mut out,
                            lc,
                            &mut extra_accounted,
                            &mut chars_since_check,
                            tracker,
                        )?;
                    }
                } else {
                    push_checked(
                        &mut out,
                        ch,
                        &mut extra_accounted,
                        &mut chars_since_check,
                        tracker,
                    )?;
                }
            }
        }
    } else if options.ignore_case {
        for ch in slice.chars() {
            for lc in ch.to_lowercase() {
                push_checked(
                    &mut out,
                    lc,
                    &mut extra_accounted,
                    &mut chars_since_check,
                    tracker,
                )?;
            }
        }
    } else {
        out.push_str(slice);
    }

    if !options.ignore_line_endings {
        let tag = eol.tag();
        if out.len() + tag.len() > extra_accounted {
            tracker.check_tentative_memory(out.len() + tag.len())?;
        }
        out.push_str(tag);
    }
    Ok(out)
}

fn is_blank_for_option(content: &str, is_first_line: bool, options: DiffOptions) -> bool {
    let mut slice = content;
    if options.ignore_bom
        && is_first_line
        && let Some(stripped) = slice.strip_prefix('\u{FEFF}')
    {
        slice = stripped;
    }
    slice.chars().all(is_horizontal_whitespace)
}

/// Deterministic 64-bit FNV-1a hash (never depends on random `RandomState` seed).
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

// ---------------------------------------------------------------------------
// Budget & cooperative cancellation tracker (checked arithmetic, B-A2-02)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum AbortKind {
    Cancelled,
    Budget(DiffLimitReason),
    Error(String),
}

struct BudgetTracker<'a> {
    budget: DiffBudget,
    cancel: Option<&'a AtomicBool>,
    start: Instant,
    steps: u64,
    since_check: u32,
    current_memory: usize,
    peak_memory: usize,
}

impl<'a> BudgetTracker<'a> {
    fn new(budget: DiffBudget, cancel: Option<&'a AtomicBool>) -> Self {
        Self {
            budget,
            cancel,
            start: Instant::now(),
            steps: 0,
            since_check: 0,
            current_memory: 0,
            peak_memory: 0,
        }
    }

    fn check_cancel_now(&self) -> Result<(), AbortKind> {
        if let Some(flag) = self.cancel
            && flag.load(Ordering::Relaxed)
        {
            return Err(AbortKind::Cancelled);
        }
        if let Some(max_ms) = self.budget.max_duration_ms
            && self.start.elapsed().as_millis() as u64 >= max_ms
        {
            return Err(AbortKind::Budget(DiffLimitReason::TimeBudgetExceeded));
        }
        Ok(())
    }

    fn charge_steps(&mut self, n: u64) -> Result<(), AbortKind> {
        self.steps = self
            .steps
            .checked_add(n)
            .ok_or(AbortKind::Budget(DiffLimitReason::StepBudgetExceeded))?;
        if self.steps > self.budget.max_steps {
            return Err(AbortKind::Budget(DiffLimitReason::StepBudgetExceeded));
        }
        let interval = self.budget.cancel_check_interval.max(1);
        self.since_check = self
            .since_check
            .saturating_add(n.min(u64::from(u32::MAX)) as u32);
        if self.since_check >= interval {
            self.since_check = 0;
            self.check_cancel_now()?;
        }
        Ok(())
    }

    /// Checks whether a temporary allocation of `bytes` would exceed the memory budget
    /// without permanently adding it to `current_memory`.
    fn check_tentative_memory(&self, bytes: usize) -> Result<(), AbortKind> {
        let total = self
            .current_memory
            .checked_add(bytes)
            .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?;
        if total > self.budget.max_memory_bytes {
            return Err(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded));
        }
        Ok(())
    }

    /// Reserves `bytes` against the memory budget using checked arithmetic BEFORE allocation.
    fn reserve_memory(&mut self, bytes: usize) -> Result<(), AbortKind> {
        let next = self
            .current_memory
            .checked_add(bytes)
            .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?;
        if next > self.budget.max_memory_bytes {
            return Err(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded));
        }
        self.current_memory = next;
        if next > self.peak_memory {
            self.peak_memory = next;
        }
        Ok(())
    }

    /// Checked `count * elem_size` reservation BEFORE allocating a slice/Vec.
    fn reserve_slice(&mut self, count: usize, elem_size: usize) -> Result<usize, AbortKind> {
        let bytes = count
            .checked_mul(elem_size)
            .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?;
        self.reserve_memory(bytes)?;
        Ok(bytes)
    }

    /// Releases previously reserved temporary working memory accurately.
    fn release_memory(&mut self, bytes: usize) {
        self.current_memory = self.current_memory.saturating_sub(bytes);
    }
}

/// Public checked-arithmetic helper for testing overflow boundaries (B-A2-02).
pub fn checked_budget_add(current: usize, delta: usize, max_bytes: usize) -> Option<usize> {
    current.checked_add(delta).filter(|&next| next <= max_bytes)
}

/// Public checked-arithmetic helper for slice byte size calculation (B-A2-02).
pub fn checked_slice_bytes(count: usize, elem_size: usize, max_bytes: usize) -> Option<usize> {
    count
        .checked_mul(elem_size)
        .filter(|&bytes| bytes <= max_bytes)
}

/// Conservatively estimates retained heap + struct bytes held by a `DiffResult`
/// using checked arithmetic (returns `None` on overflow) for session-wide memory budgeting (B-A2-R1-01).
pub fn estimate_diff_result_bytes(result: &DiffResult) -> Option<usize> {
    let mut total = std::mem::size_of::<DiffResult>();
    if let DiffCompleteness::Error(msg) = &result.meta.completeness {
        total = total.checked_add(msg.capacity())?;
    }
    let hunks_vec = result
        .hunks
        .capacity()
        .checked_mul(std::mem::size_of::<DiffHunk>())?;
    total = total.checked_add(hunks_vec)?;

    for hunk in &result.hunks {
        let mapped = hunk
            .left_mapped_lines
            .capacity()
            .checked_add(hunk.right_mapped_lines.capacity())?
            .checked_mul(std::mem::size_of::<usize>())?;
        total = total.checked_add(mapped)?;

        let rows_vec = hunk
            .rows
            .capacity()
            .checked_mul(std::mem::size_of::<AlignedRow>())?;
        total = total.checked_add(rows_vec)?;

        for row in &hunk.rows {
            let spans = row
                .left_intraline
                .capacity()
                .checked_add(row.right_intraline.capacity())?
                .checked_mul(std::mem::size_of::<IntralineSpan>())?;
            total = total.checked_add(spans)?;
        }
    }
    Some(total)
}

// ---------------------------------------------------------------------------
// Budgeted & cancellable Snapshot materialization (B-A2-01 / B-A2-02)
// ---------------------------------------------------------------------------

/// Materializes a `Snapshot` into a `String` chunk-by-chunk with cooperative
/// cancellation and pre-allocation memory-budget enforcement.
/// Never substitutes an empty string on error.
fn materialize_snapshot_with_budget(
    snapshot: &Snapshot,
    tracker: &mut BudgetTracker<'_>,
) -> Result<(String, usize), AbortKind> {
    let byte_len = snapshot.byte_len();
    tracker.reserve_memory(byte_len)?;
    tracker.check_cancel_now()?;

    let mut out = String::with_capacity(byte_len);
    let mut bytes_since_check = 0usize;
    for chunk in snapshot.chunks() {
        out.push_str(chunk);
        bytes_since_check += chunk.len();
        if bytes_since_check >= CANCEL_BYTE_INTERVAL {
            bytes_since_check = 0;
            tracker.check_cancel_now()?;
        }
    }
    if out.len() != byte_len {
        return Err(AbortKind::Error(format!(
            "snapshot materialization byte length mismatch: expected {byte_len}, got {}",
            out.len()
        )));
    }
    Ok((out, byte_len))
}

// ---------------------------------------------------------------------------
// Deterministic string interner (collision-safe, pre-allocation budgeted)
// ---------------------------------------------------------------------------

struct TokenInterner<'a, H> {
    keys: Vec<Cow<'a, str>>,
    buckets: Vec<Vec<u32>>,
    mask: usize,
    hasher: H,
    accounted_bytes: usize,
}

impl<'a, H: Fn(&[u8]) -> u64> TokenInterner<'a, H> {
    fn try_new(
        expected_unique: usize,
        hasher: H,
        tracker: &mut BudgetTracker<'_>,
    ) -> Result<Self, AbortKind> {
        let bucket_count = expected_unique.next_power_of_two().clamp(16, 1 << 20);
        let bucket_bytes = tracker.reserve_slice(bucket_count, std::mem::size_of::<Vec<u32>>())?;
        let init_keys_cap = expected_unique.min(65_536);
        let keys_bytes =
            tracker.reserve_slice(init_keys_cap, std::mem::size_of::<Cow<'a, str>>())?;
        Ok(Self {
            keys: Vec::with_capacity(init_keys_cap),
            buckets: vec![Vec::new(); bucket_count],
            mask: bucket_count - 1,
            hasher,
            accounted_bytes: bucket_bytes + keys_bytes,
        })
    }

    fn intern(
        &mut self,
        key: Cow<'a, str>,
        tracker: &mut BudgetTracker<'_>,
    ) -> Result<u32, AbortKind> {
        // Cancel check before hashing very long lines.
        if key.len() >= CANCEL_BYTE_INTERVAL {
            tracker.check_cancel_now()?;
        }
        let h = (self.hasher)(key.as_bytes());
        let bucket_idx = (h as usize) & self.mask;
        for &id in &self.buckets[bucket_idx] {
            tracker.charge_steps(1)?;
            // Always verify exact normalized string equality on hash match (collision-safe).
            if self.keys[id as usize].as_ref() == key.as_ref() {
                return Ok(id);
            }
        }
        let id = u32::try_from(self.keys.len())
            .map_err(|_| AbortKind::Budget(DiffLimitReason::LineCountExceeded))?;

        // Account for owned string bytes + Vec growth before pushing.
        let mut delta = match &key {
            Cow::Borrowed(_) => 0usize,
            Cow::Owned(s) => s.capacity(),
        };
        if self.keys.len() == self.keys.capacity() {
            let grow = self.keys.capacity().max(16);
            delta = delta
                .checked_add(
                    grow.checked_mul(std::mem::size_of::<Cow<'a, str>>())
                        .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?,
                )
                .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?;
        }
        let bucket = &mut self.buckets[bucket_idx];
        if bucket.len() == bucket.capacity() {
            let grow = bucket.capacity().max(4);
            delta = delta
                .checked_add(
                    grow.checked_mul(std::mem::size_of::<u32>())
                        .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?,
                )
                .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?;
        }
        if delta > 0 {
            tracker.reserve_memory(delta)?;
            self.accounted_bytes = self.accounted_bytes.saturating_add(delta);
        }
        self.keys.push(key);
        bucket.push(id);
        Ok(id)
    }

    fn release(self, tracker: &mut BudgetTracker<'_>) {
        tracker.release_memory(self.accounted_bytes);
    }
}

// ---------------------------------------------------------------------------
// Core diff ops (Histogram + Linear-Space Myers Hirschberg)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp {
    Equal {
        a_start: usize,
        b_start: usize,
        len: usize,
    },
    Change {
        a_range: (usize, usize),
        b_range: (usize, usize),
        partial: bool,
    },
}

const HISTOGRAM_MAX_OCCURRENCES: u32 = 64;

fn histogram_and_myers(
    a: &[u32],
    b: &[u32],
    tracker: &mut BudgetTracker<'_>,
) -> Result<(Vec<DiffOp>, Option<DiffLimitReason>), AbortKind> {
    let mut ops = Vec::new();
    let mut partial_reason: Option<DiffLimitReason> = None;

    // Explicit stack to avoid call-stack overflow (N-A1-02).
    let mut stack: Vec<(usize, usize, usize, usize, usize)> = vec![(0, a.len(), 0, b.len(), 0)];

    while let Some((mut a0, mut a1, mut b0, mut b1, depth)) = stack.pop() {
        tracker.check_cancel_now()?;

        // 1. Common prefix trimming.
        let mut prefix = 0usize;
        while a0 + prefix < a1 && b0 + prefix < b1 && a[a0 + prefix] == b[b0 + prefix] {
            prefix += 1;
            if prefix & 255 == 0 {
                tracker.charge_steps(256)?;
            }
        }
        if prefix > 0 {
            tracker.charge_steps((prefix & 255) as u64)?;
            ops.push(DiffOp::Equal {
                a_start: a0,
                b_start: b0,
                len: prefix,
            });
            a0 += prefix;
            b0 += prefix;
        }

        // 2. Common suffix trimming.
        let mut suffix = 0usize;
        while a0 < a1 - suffix && b0 < b1 - suffix && a[a1 - 1 - suffix] == b[b1 - 1 - suffix] {
            suffix += 1;
            if suffix & 255 == 0 {
                tracker.charge_steps(256)?;
            }
        }
        let suffix_a_start = a1 - suffix;
        let suffix_b_start = b1 - suffix;
        if suffix > 0 {
            tracker.charge_steps((suffix & 255) as u64)?;
            a1 -= suffix;
            b1 -= suffix;
        }

        let na = a1 - a0;
        let nb = b1 - b0;

        if na == 0 || nb == 0 {
            if na > 0 || nb > 0 {
                ops.push(DiffOp::Change {
                    a_range: (a0, a1),
                    b_range: (b0, b1),
                    partial: false,
                });
            }
            if suffix > 0 {
                ops.push(DiffOp::Equal {
                    a_start: suffix_a_start,
                    b_start: suffix_b_start,
                    len: suffix,
                });
            }
            continue;
        }

        if depth >= tracker.budget.max_stack_depth {
            let (sub_ops, sub_partial) =
                myers_diff_slice(&a[a0..a1], &b[b0..b1], a0, b0, 0, tracker)?;
            ops.extend(sub_ops);
            if partial_reason.is_none() {
                partial_reason = sub_partial;
            }
            if suffix > 0 {
                ops.push(DiffOp::Equal {
                    a_start: suffix_a_start,
                    b_start: suffix_b_start,
                    len: suffix,
                });
            }
            continue;
        }

        // 3. Histogram anchor selection (lowest-frequency common token).
        if let Some((anchor_a, anchor_b, anchor_len)) =
            find_histogram_anchor(a, b, a0, a1, b0, b1, tracker)?
        {
            if suffix > 0 {
                stack.push((
                    suffix_a_start,
                    suffix_a_start + suffix,
                    suffix_b_start,
                    suffix_b_start + suffix,
                    depth,
                ));
            }
            let right_a0 = anchor_a + anchor_len;
            let right_b0 = anchor_b + anchor_len;
            if right_a0 < a1 || right_b0 < b1 {
                stack.push((right_a0, a1, right_b0, b1, depth + 1));
            }
            stack.push((
                anchor_a,
                anchor_a + anchor_len,
                anchor_b,
                anchor_b + anchor_len,
                depth,
            ));
            if a0 < anchor_a || b0 < anchor_b {
                stack.push((a0, anchor_a, b0, anchor_b, depth + 1));
            }
        } else {
            // 4. Fallback to linear-space Myers (Hirschberg).
            let (sub_ops, sub_partial) =
                myers_diff_slice(&a[a0..a1], &b[b0..b1], a0, b0, depth, tracker)?;
            ops.extend(sub_ops);
            if partial_reason.is_none() {
                partial_reason = sub_partial;
            }
            if suffix > 0 {
                ops.push(DiffOp::Equal {
                    a_start: suffix_a_start,
                    b_start: suffix_b_start,
                    len: suffix,
                });
            }
        }
    }

    // Coalesce adjacent ops of the same kind.
    let mut merged: Vec<DiffOp> = Vec::with_capacity(ops.len());
    for op in ops {
        match (merged.last_mut(), op) {
            (
                Some(DiffOp::Equal {
                    a_start: pa,
                    b_start: pb,
                    len: plen,
                }),
                DiffOp::Equal {
                    a_start,
                    b_start,
                    len,
                },
            ) if *pa + *plen == a_start && *pb + *plen == b_start => {
                *plen += len;
            }
            (
                Some(DiffOp::Change {
                    a_range: pa,
                    b_range: pb,
                    partial: ppart,
                }),
                DiffOp::Change {
                    a_range,
                    b_range,
                    partial,
                },
            ) if pa.1 == a_range.0 && pb.1 == b_range.0 => {
                pa.1 = a_range.1;
                pb.1 = b_range.1;
                *ppart |= partial;
            }
            _ => merged.push(op),
        }
    }

    Ok((merged, partial_reason))
}

fn find_histogram_anchor(
    a: &[u32],
    b: &[u32],
    a0: usize,
    a1: usize,
    b0: usize,
    b1: usize,
    tracker: &mut BudgetTracker<'_>,
) -> Result<Option<(usize, usize, usize)>, AbortKind> {
    let na = a1 - a0;
    let nb = b1 - b0;
    if na < 4 || nb < 4 {
        return Ok(None);
    }

    let mut max_tok = 0u32;
    for &t in &a[a0..a1] {
        if t > max_tok {
            max_tok = t;
        }
    }
    let dense_len = (max_tok as usize) + 1;
    tracker.charge_steps(na as u64)?;

    if dense_len <= na.saturating_mul(4).max(64) && dense_len <= 1_048_576 {
        // Reserve working arrays BEFORE allocation (B-A2-02).
        let dense_bytes = tracker.reserve_slice(dense_len, 8)?;
        let next_bytes = match tracker.reserve_slice(na, 4) {
            Ok(b) => b,
            Err(e) => {
                tracker.release_memory(dense_bytes);
                return Err(e);
            }
        };
        let total_tmp = dense_bytes + next_bytes;

        let mut freq = vec![0u32; dense_len];
        let mut head = vec![u32::MAX; dense_len];
        let mut next = vec![u32::MAX; na];

        for idx in (0..na).rev() {
            let tok = a[a0 + idx] as usize;
            freq[tok] = freq[tok].saturating_add(1);
            next[idx] = head[tok];
            head[tok] = idx as u32;
        }

        let mut best_freq = HISTOGRAM_MAX_OCCURRENCES + 1;
        let mut best: Option<(usize, usize, usize)> = None;

        let mut bi = b0;
        let scan_res: Result<(), AbortKind> = (|| {
            while bi < b1 {
                tracker.charge_steps(1)?;
                let tok = b[bi] as usize;
                let mut next_bi = bi + 1;
                if tok < dense_len && freq[tok] > 0 && freq[tok] <= HISTOGRAM_MAX_OCCURRENCES {
                    let f = freq[tok];
                    if f <= best_freq {
                        let mut pos = head[tok];
                        while pos != u32::MAX {
                            let ai = a0 + pos as usize;
                            let mut la = ai;
                            let mut lb = bi;
                            while la > a0 && lb > b0 && a[la - 1] == b[lb - 1] {
                                la -= 1;
                                lb -= 1;
                            }
                            let mut ra = ai + 1;
                            let mut rb = bi + 1;
                            while ra < a1 && rb < b1 && a[ra] == b[rb] {
                                ra += 1;
                                rb += 1;
                            }
                            if rb > next_bi {
                                next_bi = rb;
                            }
                            let len = ra - la;
                            let better = match best {
                                None => true,
                                Some((_, _, best_len)) => {
                                    f < best_freq || (f == best_freq && len > best_len)
                                }
                            };
                            if better {
                                best_freq = f;
                                best = Some((la, lb, len));
                            }
                            pos = next[pos as usize];
                            tracker.charge_steps(1)?;
                        }
                    }
                }
                bi = next_bi;
            }
            Ok(())
        })();

        tracker.release_memory(total_tmp);
        scan_res?;
        return Ok(best);
    }

    // Sparse fallback: reserve before allocating `counts`.
    let counts_bytes = tracker.reserve_slice(na, std::mem::size_of::<(u32, u32, usize)>())?;
    let mut counts: Vec<(u32, u32, usize)> = Vec::with_capacity(na);
    for idx in 0..na {
        counts.push((a[a0 + idx], 1, a0 + idx));
    }
    counts.sort_unstable_by_key(|&(t, _, pos)| (t, pos));

    let mut runs: Vec<(u32, u32, usize)> = Vec::new();
    let mut i = 0usize;
    while i < counts.len() {
        let tok = counts[i].0;
        let start = i;
        while i < counts.len() && counts[i].0 == tok {
            i += 1;
        }
        let f = (i - start) as u32;
        if f <= HISTOGRAM_MAX_OCCURRENCES {
            runs.push((tok, f, start));
        }
    }

    let mut best_freq = HISTOGRAM_MAX_OCCURRENCES + 1;
    let mut best: Option<(usize, usize, usize)> = None;

    let mut bi = b0;
    let scan_res: Result<(), AbortKind> = (|| {
        while bi < b1 {
            tracker.charge_steps(1)?;
            let tok = b[bi];
            let mut next_bi = bi + 1;
            if let Ok(ridx) = runs.binary_search_by_key(&tok, |&(t, _, _)| t) {
                let (_, f, start) = runs[ridx];
                if f <= best_freq {
                    for &(t, _, ai) in &counts[start..start + f as usize] {
                        debug_assert_eq!(t, tok);
                        let mut la = ai;
                        let mut lb = bi;
                        while la > a0 && lb > b0 && a[la - 1] == b[lb - 1] {
                            la -= 1;
                            lb -= 1;
                        }
                        let mut ra = ai + 1;
                        let mut rb = bi + 1;
                        while ra < a1 && rb < b1 && a[ra] == b[rb] {
                            ra += 1;
                            rb += 1;
                        }
                        if rb > next_bi {
                            next_bi = rb;
                        }
                        let len = ra - la;
                        let better = match best {
                            None => true,
                            Some((_, _, best_len)) => {
                                f < best_freq || (f == best_freq && len > best_len)
                            }
                        };
                        if better {
                            best_freq = f;
                            best = Some((la, lb, len));
                        }
                        tracker.charge_steps(1)?;
                    }
                }
            }
            bi = next_bi;
        }
        Ok(())
    })();

    tracker.release_memory(counts_bytes);
    scan_res?;
    Ok(best)
}

/// Linear-space Myers diff (Hirschberg divide-and-conquer) with explicit stack
/// and `D_max` / step-budget / cancellation enforcement.
fn myers_diff_slice(
    a_full: &[u32],
    b_full: &[u32],
    base_a: usize,
    base_b: usize,
    initial_depth: usize,
    tracker: &mut BudgetTracker<'_>,
) -> Result<(Vec<DiffOp>, Option<DiffLimitReason>), AbortKind> {
    let mut ops = Vec::new();
    let mut partial_reason: Option<DiffLimitReason> = None;

    let mut stack: Vec<(usize, usize, usize, usize, usize)> =
        vec![(0, a_full.len(), 0, b_full.len(), initial_depth)];

    while let Some((mut a0, mut a1, mut b0, mut b1, depth)) = stack.pop() {
        tracker.check_cancel_now()?;

        let mut pre = 0usize;
        while a0 + pre < a1 && b0 + pre < b1 && a_full[a0 + pre] == b_full[b0 + pre] {
            pre += 1;
        }
        if pre > 0 {
            tracker.charge_steps(pre as u64)?;
            ops.push(DiffOp::Equal {
                a_start: base_a + a0,
                b_start: base_b + b0,
                len: pre,
            });
            a0 += pre;
            b0 += pre;
        }

        let mut suf = 0usize;
        while a0 < a1 - suf && b0 < b1 - suf && a_full[a1 - 1 - suf] == b_full[b1 - 1 - suf] {
            suf += 1;
        }
        let suf_a = a1 - suf;
        let suf_b = b1 - suf;
        if suf > 0 {
            tracker.charge_steps(suf as u64)?;
            a1 -= suf;
            b1 -= suf;
        }

        let na = a1 - a0;
        let nb = b1 - b0;

        if na == 0 || nb == 0 {
            if na > 0 || nb > 0 {
                ops.push(DiffOp::Change {
                    a_range: (base_a + a0, base_a + a1),
                    b_range: (base_b + b0, base_b + b1),
                    partial: false,
                });
            }
            if suf > 0 {
                ops.push(DiffOp::Equal {
                    a_start: base_a + suf_a,
                    b_start: base_b + suf_b,
                    len: suf,
                });
            }
            continue;
        }

        if depth >= tracker.budget.max_stack_depth {
            if partial_reason.is_none() {
                partial_reason = Some(DiffLimitReason::StackDepthExceeded);
            }
            ops.push(DiffOp::Change {
                a_range: (base_a + a0, base_a + a1),
                b_range: (base_b + b0, base_b + b1),
                partial: true,
            });
            if suf > 0 {
                ops.push(DiffOp::Equal {
                    a_start: base_a + suf_a,
                    b_start: base_b + suf_b,
                    len: suf,
                });
            }
            continue;
        }

        match find_middle_snake(&a_full[a0..a1], &b_full[b0..b1], tracker)? {
            MiddleSnakeOutcome::Found { x, y, u, v } => {
                if suf > 0 {
                    stack.push((suf_a, suf_a + suf, suf_b, suf_b + suf, depth));
                }
                if a0 + u < a1 || b0 + v < b1 {
                    stack.push((a0 + u, a1, b0 + v, b1, depth + 1));
                }
                if u > x {
                    stack.push((a0 + x, a0 + u, b0 + y, b0 + v, depth));
                }
                if x > 0 || y > 0 {
                    stack.push((a0, a0 + x, b0, b0 + y, depth + 1));
                }
            }
            MiddleSnakeOutcome::LimitReached(reason) => {
                if partial_reason.is_none() {
                    partial_reason = Some(reason);
                }
                ops.push(DiffOp::Change {
                    a_range: (base_a + a0, base_a + a1),
                    b_range: (base_b + b0, base_b + b1),
                    partial: true,
                });
                if suf > 0 {
                    ops.push(DiffOp::Equal {
                        a_start: base_a + suf_a,
                        b_start: base_b + suf_b,
                        len: suf,
                    });
                }
            }
        }
    }

    Ok((ops, partial_reason))
}

enum MiddleSnakeOutcome {
    Found {
        x: usize,
        y: usize,
        u: usize,
        v: usize,
    },
    LimitReached(DiffLimitReason),
}

/// Myers 1986 Section 4b linear-space middle snake finder (pre-allocation budgeted).
fn find_middle_snake(
    a: &[u32],
    b: &[u32],
    tracker: &mut BudgetTracker<'_>,
) -> Result<MiddleSnakeOutcome, AbortKind> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let delta = n - m;
    let max_d_needed = ((n + m + 1) / 2) as usize;
    let d_limit = max_d_needed.min(tracker.budget.max_edit_distance);

    let v_len = d_limit
        .checked_mul(2)
        .and_then(|v| v.checked_add(3))
        .ok_or(AbortKind::Budget(DiffLimitReason::MemoryBudgetExceeded))?;
    let offset = (d_limit + 1) as isize;
    let mem_bytes = tracker.reserve_slice(v_len, std::mem::size_of::<isize>() * 2)?;

    let mut vf = vec![0isize; v_len];
    let mut vb = vec![0isize; v_len];
    let odd = (delta & 1) != 0;

    let mut result = MiddleSnakeOutcome::LimitReached(DiffLimitReason::EditDistanceExceeded);

    let search_res: Result<(), AbortKind> = (|| {
        'outer: for d in 0..=d_limit {
            let di = d as isize;
            let mut k = -di;
            while k <= di {
                tracker.charge_steps(1)?;
                let idx = (k + offset) as usize;
                let mut x = if k == -di || (k != di && vf[idx - 1] < vf[idx + 1]) {
                    vf[idx + 1]
                } else {
                    vf[idx - 1] + 1
                };
                let mut y = x - k;
                let x0 = x;
                let y0 = y;
                while x < n && y < m && a[x as usize] == b[y as usize] {
                    x += 1;
                    y += 1;
                    tracker.charge_steps(1)?;
                }
                vf[idx] = x;
                if odd && k >= delta - (di - 1) && k <= delta + (di - 1) {
                    let b_idx = (delta - k + offset) as usize;
                    if vf[idx] + vb[b_idx] >= n {
                        result = MiddleSnakeOutcome::Found {
                            x: x0 as usize,
                            y: y0 as usize,
                            u: x as usize,
                            v: y as usize,
                        };
                        break 'outer;
                    }
                }
                k += 2;
            }

            let mut k = -di;
            while k <= di {
                tracker.charge_steps(1)?;
                let idx = (k + offset) as usize;
                let mut x = if k == -di || (k != di && vb[idx - 1] < vb[idx + 1]) {
                    vb[idx + 1]
                } else {
                    vb[idx - 1] + 1
                };
                let mut y = x - k;
                let x0 = x;
                let y0 = y;
                while x < n && y < m && a[(n - 1 - x) as usize] == b[(m - 1 - y) as usize] {
                    x += 1;
                    y += 1;
                    tracker.charge_steps(1)?;
                }
                vb[idx] = x;
                if !odd && k >= delta - di && k <= delta + di {
                    let f_idx = (delta - k + offset) as usize;
                    if vf[f_idx] + vb[idx] >= n {
                        result = MiddleSnakeOutcome::Found {
                            x: (n - x) as usize,
                            y: (m - y) as usize,
                            u: (n - x0) as usize,
                            v: (m - y0) as usize,
                        };
                        break 'outer;
                    }
                }
                k += 2;
            }
        }
        Ok(())
    })();

    tracker.release_memory(mem_bytes);
    search_res?;
    Ok(result)
}

// ---------------------------------------------------------------------------
// Bounded & cancellable grapheme-cluster intraline diff (B-A2-02)
// ---------------------------------------------------------------------------

type IntralinePairSpans = (Vec<IntralineSpan>, Vec<IntralineSpan>);
type BoundedGraphemes<'a> = (Vec<(usize, &'a str)>, usize);

/// Collects at most `max_graphemes` grapheme slices from `line` without ever
/// unboundedly collecting a huge single line or huge combining-mark cluster.
fn collect_graphemes_bounded<'a>(
    line: &'a str,
    max_graphemes: usize,
    tracker: &mut BudgetTracker<'_>,
) -> Result<Option<BoundedGraphemes<'a>>, AbortKind> {
    // Reject absurdly huge lines early before iterating (e.g., giant combining clusters).
    let max_bytes_hint = max_graphemes.saturating_mul(64).max(CANCEL_BYTE_INTERVAL);
    if line.len() > max_bytes_hint {
        tracker.check_cancel_now()?;
        return Ok(None);
    }

    let elem_size = std::mem::size_of::<(usize, &'a str)>();
    let mut out: Vec<(usize, &'a str)> = Vec::new();
    let mut accounted = 0usize;
    let mut bytes_seen = 0usize;

    for (idx, g) in line.grapheme_indices(true) {
        if out.len() >= max_graphemes {
            tracker.release_memory(accounted);
            return Ok(None);
        }
        bytes_seen += g.len();
        if (out.len() & 255) == 0 || bytes_seen >= 16_384 {
            bytes_seen = 0;
            if let Err(e) = tracker.check_cancel_now() {
                tracker.release_memory(accounted);
                return Err(e);
            }
        }
        if out.len() == out.capacity() {
            let grow = out.capacity().max(32).min(max_graphemes - out.len() + 1);
            match tracker.reserve_slice(grow, elem_size) {
                Ok(delta) => {
                    accounted += delta;
                    out.reserve_exact(grow);
                }
                Err(e) => {
                    tracker.release_memory(accounted);
                    return Err(e);
                }
            }
        }
        out.push((idx, g));
    }

    Ok(Some((out, accounted)))
}

fn compute_intraline_spans(
    left_line: &str,
    right_line: &str,
    options: DiffOptions,
    tracker: &mut BudgetTracker<'_>,
) -> Result<Option<IntralinePairSpans>, AbortKind> {
    let max_g = tracker.budget.max_graphemes_per_line;
    let Some((left_g, left_g_mem)) = collect_graphemes_bounded(left_line, max_g, tracker)? else {
        return Ok(None);
    };
    let right_collected = match collect_graphemes_bounded(right_line, max_g, tracker) {
        Ok(Some(v)) => v,
        Ok(None) => {
            tracker.release_memory(left_g_mem);
            return Ok(None);
        }
        Err(e) => {
            tracker.release_memory(left_g_mem);
            return Err(e);
        }
    };
    let (right_g, right_g_mem) = right_collected;
    let g_mem = left_g_mem + right_g_mem;

    if left_g.is_empty() && right_g.is_empty() {
        tracker.release_memory(g_mem);
        return Ok(Some((Vec::new(), Vec::new())));
    }

    let result: Result<Option<IntralinePairSpans>, AbortKind> = (|| {
        let mut interner = TokenInterner::try_new(left_g.len() + right_g.len(), fnv1a_64, tracker)?;
        let mut a_toks = Vec::with_capacity(left_g.len());
        let mut b_toks = Vec::with_capacity(right_g.len());

        for &(_, g) in &left_g {
            let key = if options.ignore_case {
                Cow::Owned(g.to_lowercase())
            } else {
                Cow::Borrowed(g)
            };
            match interner.intern(key, tracker) {
                Ok(t) => a_toks.push(t),
                Err(e) => {
                    interner.release(tracker);
                    return Err(e);
                }
            }
        }
        for &(_, g) in &right_g {
            let key = if options.ignore_case {
                Cow::Owned(g.to_lowercase())
            } else {
                Cow::Borrowed(g)
            };
            match interner.intern(key, tracker) {
                Ok(t) => b_toks.push(t),
                Err(e) => {
                    interner.release(tracker);
                    return Err(e);
                }
            }
        }
        interner.release(tracker);

        let (ops, partial) = myers_diff_slice(&a_toks, &b_toks, 0, 0, 0, tracker)?;
        if partial.is_some() {
            return Ok(None);
        }

        let left_byte_of = |idx: usize| -> usize {
            if idx < left_g.len() {
                left_g[idx].0
            } else {
                left_line.len()
            }
        };
        let right_byte_of = |idx: usize| -> usize {
            if idx < right_g.len() {
                right_g[idx].0
            } else {
                right_line.len()
            }
        };

        let mut left_spans: Vec<IntralineSpan> = Vec::new();
        let mut right_spans: Vec<IntralineSpan> = Vec::new();

        for op in ops {
            match op {
                DiffOp::Equal {
                    a_start,
                    b_start,
                    len,
                } => {
                    if len > 0 {
                        push_span(
                            &mut left_spans,
                            left_byte_of(a_start)..left_byte_of(a_start + len),
                            IntralineKind::Equal,
                        );
                        push_span(
                            &mut right_spans,
                            right_byte_of(b_start)..right_byte_of(b_start + len),
                            IntralineKind::Equal,
                        );
                    }
                }
                DiffOp::Change {
                    a_range, b_range, ..
                } => {
                    if a_range.0 < a_range.1 {
                        push_span(
                            &mut left_spans,
                            left_byte_of(a_range.0)..left_byte_of(a_range.1),
                            IntralineKind::Changed,
                        );
                    }
                    if b_range.0 < b_range.1 {
                        push_span(
                            &mut right_spans,
                            right_byte_of(b_range.0)..right_byte_of(b_range.1),
                            IntralineKind::Changed,
                        );
                    }
                }
            }
        }

        // Account for retained IntralineSpan result memory.
        let span_mem =
            (left_spans.len() + right_spans.len()) * std::mem::size_of::<IntralineSpan>();
        tracker.reserve_memory(span_mem)?;
        Ok(Some((left_spans, right_spans)))
    })();

    tracker.release_memory(g_mem);
    result
}

fn push_span(spans: &mut Vec<IntralineSpan>, range: Range<usize>, kind: IntralineKind) {
    if range.start == range.end {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.kind == kind
        && last.range.end == range.start
    {
        last.range.end = range.end;
        return;
    }
    spans.push(IntralineSpan { range, kind });
}

// ---------------------------------------------------------------------------
// Public entry points for diff computation
// ---------------------------------------------------------------------------

/// Context attached to a diff run for stale-result detection (N-A1-01).
#[derive(Debug, Clone, Default)]
pub struct DiffContext {
    pub session_id: Option<DiffSessionId>,
    pub compare_generation: u64,
    pub left: Option<DiffSideIdentity>,
    pub right: Option<DiffSideIdentity>,
    /// Optional pre-verified exact raw-byte equality (None if unsaved/unverified).
    pub exact_bytes_equal: Option<bool>,
}

/// Computes a full diff between two strings with full options, budgets, and cancellation.
pub fn compute_diff(
    left_text: &str,
    right_text: &str,
    options: DiffOptions,
    budget: DiffBudget,
    cancel: Option<&AtomicBool>,
    context: DiffContext,
) -> DiffResult {
    compute_diff_with_hasher(
        left_text, right_text, options, budget, cancel, context, fnv1a_64,
    )
}

/// Computes a full diff between two `Snapshot`s, materializing snapshot text
/// chunk-by-chunk under cooperative cancellation and memory-budget control (B-A2-01 / B-A2-02).
pub fn compute_snapshot_diff(
    left: &Snapshot,
    right: &Snapshot,
    options: DiffOptions,
    budget: DiffBudget,
    cancel: Option<&AtomicBool>,
    mut context: DiffContext,
) -> DiffResult {
    if context.left.is_none() {
        context.left = Some(DiffSideIdentity {
            target_id: DiffTargetId::Document(left.revision().document_id()),
            revision: Some(left.revision()),
            read_only: false,
        });
    }
    if context.right.is_none() {
        context.right = Some(DiffSideIdentity {
            target_id: DiffTargetId::Document(right.revision().document_id()),
            revision: Some(right.revision()),
            read_only: false,
        });
    }

    let mut tracker = BudgetTracker::new(budget, cancel);
    let (left_text, _l_mem) = match materialize_snapshot_with_budget(left, &mut tracker) {
        Ok(v) => v,
        Err(abort) => return make_aborted_result(abort, options, context, 0, 0, &tracker),
    };
    let (right_text, _r_mem) = match materialize_snapshot_with_budget(right, &mut tracker) {
        Ok(v) => v,
        Err(abort) => return make_aborted_result(abort, options, context, 0, 0, &tracker),
    };

    // Pass remaining budget into core diff so total memory stays strictly bounded.
    let remaining_budget = DiffBudget {
        max_memory_bytes: budget
            .max_memory_bytes
            .saturating_sub(tracker.current_memory),
        ..budget
    };
    let mut res = compute_diff_with_hasher(
        &left_text,
        &right_text,
        options,
        remaining_budget,
        cancel,
        context,
        fnv1a_64,
    );
    res.meta.stats.estimated_memory_bytes = res
        .meta
        .stats
        .estimated_memory_bytes
        .saturating_add(tracker.peak_memory);
    res
}

/// Materializes one `Snapshot` under budget/cancellation for mixed `Snapshot` vs `Arc<str>` comparisons (B-A2-01).
pub fn materialize_snapshot_checked(
    snapshot: &Snapshot,
    budget: DiffBudget,
    cancel: Option<&AtomicBool>,
) -> Result<String, DiffCompleteness> {
    let mut tracker = BudgetTracker::new(budget, cancel);
    match materialize_snapshot_with_budget(snapshot, &mut tracker) {
        Ok((s, _)) => Ok(s),
        Err(AbortKind::Cancelled) => Err(DiffCompleteness::Cancelled),
        Err(AbortKind::Budget(r)) => Err(DiffCompleteness::BudgetExceeded(r)),
        Err(AbortKind::Error(msg)) => Err(DiffCompleteness::Error(msg)),
    }
}

/// Internal/testable entry point allowing deterministic custom hash injection
/// to verify hash-collision safety.
pub fn compute_diff_with_hasher<H: Fn(&[u8]) -> u64>(
    left_text: &str,
    right_text: &str,
    options: DiffOptions,
    budget: DiffBudget,
    cancel: Option<&AtomicBool>,
    context: DiffContext,
    hasher: H,
) -> DiffResult {
    let mut tracker = BudgetTracker::new(budget, cancel);

    if let Err(abort) = tracker.check_cancel_now() {
        return make_aborted_result(abort, options, context, 0, 0, &tracker);
    }

    let left_slices = match extract_line_slices(left_text, &mut tracker) {
        Ok(s) => s,
        Err(abort) => return make_aborted_result(abort, options, context, 0, 0, &tracker),
    };
    let right_slices = match extract_line_slices(right_text, &mut tracker) {
        Ok(s) => s,
        Err(abort) => {
            return make_aborted_result(abort, options, context, left_slices.len(), 0, &tracker);
        }
    };
    let left_line_count = left_slices.len();
    let right_line_count = right_slices.len();

    // Reserve token & line-map arrays BEFORE allocating them (B-A2-02).
    let map_tok_bytes = match tracker.reserve_slice(
        left_line_count.saturating_add(right_line_count),
        std::mem::size_of::<usize>() + std::mem::size_of::<u32>(),
    ) {
        Ok(b) => b,
        Err(abort) => {
            return make_aborted_result(
                abort,
                options,
                context,
                left_line_count,
                right_line_count,
                &tracker,
            );
        }
    };

    let mut left_map: Vec<usize> = Vec::with_capacity(left_line_count);
    let mut right_map: Vec<usize> = Vec::with_capacity(right_line_count);
    let mut a_toks: Vec<u32> = Vec::with_capacity(left_line_count);
    let mut b_toks: Vec<u32> = Vec::with_capacity(right_line_count);

    let mut interner = match TokenInterner::try_new(
        (left_line_count + right_line_count).max(16),
        hasher,
        &mut tracker,
    ) {
        Ok(i) => i,
        Err(abort) => {
            return make_aborted_result(
                abort,
                options,
                context,
                left_line_count,
                right_line_count,
                &tracker,
            );
        }
    };

    let fast_no_norm = !options.has_normalization();

    for (i, ls) in left_slices.iter().enumerate() {
        if let Err(abort) = tracker.charge_steps(1) {
            interner.release(&mut tracker);
            return make_aborted_result(
                abort,
                options,
                context,
                left_line_count,
                right_line_count,
                &tracker,
            );
        }
        let key = if fast_no_norm {
            Cow::Borrowed(&left_text[ls.full_range()])
        } else {
            let content = &left_text[ls.content_range()];
            if options.ignore_blank_lines && is_blank_for_option(content, i == 0, options) {
                continue;
            }
            match normalize_line_key(content, ls.eol, i == 0, options, &mut tracker) {
                Ok(k) => Cow::Owned(k),
                Err(abort) => {
                    interner.release(&mut tracker);
                    return make_aborted_result(
                        abort,
                        options,
                        context,
                        left_line_count,
                        right_line_count,
                        &tracker,
                    );
                }
            }
        };
        match interner.intern(key, &mut tracker) {
            Ok(tok) => {
                left_map.push(i);
                a_toks.push(tok);
            }
            Err(abort) => {
                interner.release(&mut tracker);
                return make_aborted_result(
                    abort,
                    options,
                    context,
                    left_line_count,
                    right_line_count,
                    &tracker,
                );
            }
        }
    }

    for (i, rs) in right_slices.iter().enumerate() {
        if let Err(abort) = tracker.charge_steps(1) {
            interner.release(&mut tracker);
            return make_aborted_result(
                abort,
                options,
                context,
                left_line_count,
                right_line_count,
                &tracker,
            );
        }
        let key = if fast_no_norm {
            Cow::Borrowed(&right_text[rs.full_range()])
        } else {
            let content = &right_text[rs.content_range()];
            if options.ignore_blank_lines && is_blank_for_option(content, i == 0, options) {
                continue;
            }
            match normalize_line_key(content, rs.eol, i == 0, options, &mut tracker) {
                Ok(k) => Cow::Owned(k),
                Err(abort) => {
                    interner.release(&mut tracker);
                    return make_aborted_result(
                        abort,
                        options,
                        context,
                        left_line_count,
                        right_line_count,
                        &tracker,
                    );
                }
            }
        };
        match interner.intern(key, &mut tracker) {
            Ok(tok) => {
                right_map.push(i);
                b_toks.push(tok);
            }
            Err(abort) => {
                interner.release(&mut tracker);
                return make_aborted_result(
                    abort,
                    options,
                    context,
                    left_line_count,
                    right_line_count,
                    &tracker,
                );
            }
        }
    }

    // Interner is no longer needed once integer tokens are produced; release its memory accurately.
    interner.release(&mut tracker);

    // Run Histogram + Linear-Space Myers.
    let (ops, mut partial_reason) = match histogram_and_myers(&a_toks, &b_toks, &mut tracker) {
        Ok(res) => res,
        Err(abort) => {
            return make_aborted_result(
                abort,
                options,
                context,
                left_line_count,
                right_line_count,
                &tracker,
            );
        }
    };

    // Release token arrays before building hunks/rows.
    drop(a_toks);
    drop(b_toks);
    tracker.release_memory(map_tok_bytes / 2);

    // Convert ops into DiffHunks in original line/byte coordinates, with full memory & cancel checks.
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut stats = DiffStats::default();

    let map_line_range = |filtered: (usize, usize),
                          map: &[usize],
                          total_lines: usize,
                          prev_orig_end: usize|
     -> Range<usize> {
        if filtered.0 == filtered.1 {
            let pos = prev_orig_end.min(total_lines);
            pos..pos
        } else {
            let start = map[filtered.0];
            let end = map[filtered.1 - 1] + 1;
            start..end
        }
    };

    let bytes_for_lines =
        |range: &Range<usize>, slices: &[LineSlice], total_len: usize| -> Range<BytePos> {
            if range.start == range.end {
                let pos = if range.start < slices.len() {
                    slices[range.start].full_start
                } else {
                    total_len
                };
                BytePos(pos)..BytePos(pos)
            } else {
                let start = slices[range.start].full_start;
                let end = slices[range.end - 1].full_end;
                BytePos(start)..BytePos(end)
            }
        };

    let mut prev_left_orig_end = 0usize;
    let mut prev_right_orig_end = 0usize;

    for op in &ops {
        if let Err(abort) = tracker.check_cancel_now() {
            return make_aborted_result(
                abort,
                options,
                context,
                left_line_count,
                right_line_count,
                &tracker,
            );
        }

        match *op {
            DiffOp::Equal {
                a_start,
                b_start,
                len,
            } => {
                stats.equal_lines += len;
                if len > 0 {
                    prev_left_orig_end = left_map[a_start + len - 1] + 1;
                    prev_right_orig_end = right_map[b_start + len - 1] + 1;
                }
            }
            DiffOp::Change {
                a_range,
                b_range,
                partial,
            } => {
                if hunks.len() >= budget.max_hunks {
                    partial_reason = partial_reason.or(Some(DiffLimitReason::HunkCountExceeded));
                    break;
                }

                let left_lines =
                    map_line_range(a_range, &left_map, left_line_count, prev_left_orig_end);
                let right_lines =
                    map_line_range(b_range, &right_map, right_line_count, prev_right_orig_end);

                let left_mapped_lines: Vec<usize> = left_map[a_range.0..a_range.1].to_vec();
                let right_mapped_lines: Vec<usize> = right_map[b_range.0..b_range.1].to_vec();

                prev_left_orig_end = left_lines.end;
                prev_right_orig_end = right_lines.end;

                let left_bytes = bytes_for_lines(&left_lines, &left_slices, left_text.len());
                let right_bytes = bytes_for_lines(&right_lines, &right_slices, right_text.len());

                // Reserve hunk + mapped line vectors + AlignedRow storage BEFORE allocating (B-A2-02).
                let l_len = left_mapped_lines.len();
                let r_len = right_mapped_lines.len();
                let paired = l_len.min(r_len);
                let row_count = l_len.max(r_len);

                let mapped_bytes = match tracker
                    .reserve_slice(l_len.saturating_add(r_len), std::mem::size_of::<usize>())
                {
                    Ok(b) => b,
                    Err(abort) => {
                        return make_aborted_result(
                            abort,
                            options,
                            context,
                            left_line_count,
                            right_line_count,
                            &tracker,
                        );
                    }
                };
                let _ = mapped_bytes;
                if let Err(abort) = tracker.reserve_memory(std::mem::size_of::<DiffHunk>()) {
                    return make_aborted_result(
                        abort,
                        options,
                        context,
                        left_line_count,
                        right_line_count,
                        &tracker,
                    );
                }
                if let Err(abort) =
                    tracker.reserve_slice(row_count, std::mem::size_of::<AlignedRow>())
                {
                    return make_aborted_result(
                        abort,
                        options,
                        context,
                        left_line_count,
                        right_line_count,
                        &tracker,
                    );
                }

                let mut rows = Vec::with_capacity(row_count);
                let mut intraline_truncated = partial;

                for offset in 0..paired {
                    if let Err(abort) = tracker.charge_steps(1) {
                        return make_aborted_result(
                            abort,
                            options,
                            context,
                            left_line_count,
                            right_line_count,
                            &tracker,
                        );
                    }
                    let li = left_mapped_lines[offset];
                    let ri = right_mapped_lines[offset];
                    stats.modified_lines += 1;

                    let mut l_spans = Vec::new();
                    let mut r_spans = Vec::new();

                    if !partial && stats.intraline_pairs_computed < budget.max_intraline_pairs {
                        let l_str = &left_text[left_slices[li].content_range()];
                        let r_str = &right_text[right_slices[ri].content_range()];
                        match compute_intraline_spans(l_str, r_str, options, &mut tracker) {
                            Ok(Some((ls, rs))) => {
                                l_spans = ls;
                                r_spans = rs;
                                stats.intraline_pairs_computed += 1;
                            }
                            Ok(None) => {
                                intraline_truncated = true;
                                stats.intraline_pairs_skipped += 1;
                            }
                            Err(abort) => {
                                return make_aborted_result(
                                    abort,
                                    options,
                                    context,
                                    left_line_count,
                                    right_line_count,
                                    &tracker,
                                );
                            }
                        }
                    } else {
                        intraline_truncated = true;
                        stats.intraline_pairs_skipped += 1;
                    }

                    rows.push(AlignedRow {
                        kind: DiffLineKind::Modified,
                        left_line: Some(LineIndex(li)),
                        right_line: Some(LineIndex(ri)),
                        left_intraline: l_spans,
                        right_intraline: r_spans,
                    });
                }

                for &li in &left_mapped_lines[paired..] {
                    if let Err(abort) = tracker.charge_steps(1) {
                        return make_aborted_result(
                            abort,
                            options,
                            context,
                            left_line_count,
                            right_line_count,
                            &tracker,
                        );
                    }
                    stats.removed_lines += 1;
                    rows.push(AlignedRow {
                        kind: DiffLineKind::Removed,
                        left_line: Some(LineIndex(li)),
                        right_line: None,
                        left_intraline: Vec::new(),
                        right_intraline: Vec::new(),
                    });
                }

                for &ri in &right_mapped_lines[paired..] {
                    if let Err(abort) = tracker.charge_steps(1) {
                        return make_aborted_result(
                            abort,
                            options,
                            context,
                            left_line_count,
                            right_line_count,
                            &tracker,
                        );
                    }
                    stats.added_lines += 1;
                    rows.push(AlignedRow {
                        kind: DiffLineKind::Added,
                        left_line: None,
                        right_line: Some(LineIndex(ri)),
                        left_intraline: Vec::new(),
                        right_intraline: Vec::new(),
                    });
                }

                let hunk_id = hunks.len();
                hunks.push(DiffHunk {
                    id: hunk_id,
                    left_lines,
                    right_lines,
                    left_bytes,
                    right_bytes,
                    left_mapped_lines,
                    right_mapped_lines,
                    base_lines: None,
                    rows,
                    mergeable: !partial,
                    intraline_truncated,
                });
            }
        }
    }

    stats.hunk_count = hunks.len();
    stats.steps_used = tracker.steps;
    stats.estimated_memory_bytes = tracker.peak_memory;

    let completeness = match partial_reason {
        None => DiffCompleteness::Complete,
        Some(r) => DiffCompleteness::PartialLimitReached(r),
    };

    let equivalence = classify_equivalence(
        left_text,
        right_text,
        &hunks,
        &completeness,
        options,
        context.exact_bytes_equal,
    );

    DiffResult {
        meta: DiffResultMeta {
            session_id: context.session_id,
            compare_generation: context.compare_generation,
            left: context.left,
            right: context.right,
            options,
            limit_reason: completeness.limit_reason(),
            completeness,
            equivalence,
            stats,
        },
        hunks,
        left_line_count,
        right_line_count,
    }
}

fn classify_equivalence(
    left_text: &str,
    right_text: &str,
    hunks: &[DiffHunk],
    completeness: &DiffCompleteness,
    options: DiffOptions,
    exact_bytes_equal: Option<bool>,
) -> DiffEquivalence {
    if !completeness.is_complete() || !hunks.is_empty() {
        return DiffEquivalence::Different;
    }

    if options.require_exact_bytes {
        return match exact_bytes_equal {
            Some(true) => DiffEquivalence::ExactBytesEqual,
            Some(false) => DiffEquivalence::Different,
            None => DiffEquivalence::ExactBytesUnverified,
        };
    }

    if left_text == right_text {
        match exact_bytes_equal {
            Some(true) => DiffEquivalence::ExactBytesEqual,
            Some(false) => DiffEquivalence::LogicalEqual,
            None => DiffEquivalence::LogicalEqual,
        }
    } else if options.has_normalization() {
        DiffEquivalence::OptionsNormalizedEqual
    } else {
        DiffEquivalence::Different
    }
}

fn make_aborted_result(
    abort: AbortKind,
    options: DiffOptions,
    context: DiffContext,
    left_line_count: usize,
    right_line_count: usize,
    tracker: &BudgetTracker<'_>,
) -> DiffResult {
    let completeness = match abort {
        AbortKind::Cancelled => DiffCompleteness::Cancelled,
        AbortKind::Budget(r) => DiffCompleteness::BudgetExceeded(r),
        AbortKind::Error(msg) => DiffCompleteness::Error(msg),
    };
    let stats = DiffStats {
        steps_used: tracker.steps,
        estimated_memory_bytes: tracker.peak_memory,
        ..DiffStats::default()
    };
    DiffResult {
        meta: DiffResultMeta {
            session_id: context.session_id,
            compare_generation: context.compare_generation,
            left: context.left,
            right: context.right,
            options,
            limit_reason: completeness.limit_reason(),
            completeness,
            equivalence: DiffEquivalence::Different,
            stats,
        },
        hunks: Vec::new(),
        left_line_count,
        right_line_count,
    }
}

// ---------------------------------------------------------------------------
// Merge Transaction Builder (N-A1-01 & B-A2-03)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeDirection {
    LeftToRight,
    RightToLeft,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeSelection {
    SingleHunk(usize),
    MultipleHunks(Vec<usize>),
    AllHunks,
}

/// Zero-copy source abstraction for merge planning and transaction building (B-A2-R2-01).
/// Allows reading slices from either a live `Snapshot` or a borrowed `&str` (`Arc<str>`)
/// without ever duplicating read-only text via `Document::new(text)`.
#[derive(Clone, Copy)]
pub enum MergeSource<'a> {
    Snapshot(&'a Snapshot),
    Text(&'a str),
}

impl<'a> MergeSource<'a> {
    pub fn byte_len(self) -> usize {
        match self {
            Self::Snapshot(s) => s.byte_len(),
            Self::Text(t) => t.len(),
        }
    }

    pub fn revision(self) -> Option<Revision> {
        match self {
            Self::Snapshot(s) => Some(s.revision()),
            Self::Text(_) => None,
        }
    }

    /// Validates that `range` is in bounds and on valid UTF-8 scalar boundaries (zero allocation).
    fn validate_slice(self, range: Range<BytePos>) -> Result<(), MergeError> {
        let len = self.byte_len();
        if range.start > range.end || range.end.0 > len {
            return Err(MergeError::OverlappingOrInvalidRange);
        }
        match self {
            Self::Snapshot(s) => {
                s.validate_position(range.start)
                    .map_err(MergeError::InvalidBoundary)?;
                s.validate_position(range.end)
                    .map_err(MergeError::InvalidBoundary)?;
                Ok(())
            }
            Self::Text(t) => {
                if !t.is_char_boundary(range.start.0) || !t.is_char_boundary(range.end.0) {
                    return Err(MergeError::InvalidBoundary(EditError::NotScalarBoundary));
                }
                Ok(())
            }
        }
    }

    /// Zero-allocation check whether `range` ends with `\n` or `\r`.
    fn slice_ends_with_eol(self, range: Range<BytePos>) -> Result<bool, MergeError> {
        self.validate_slice(range.clone())?;
        if range.start == range.end {
            return Ok(false);
        }
        match self {
            Self::Snapshot(s) => Ok(s
                .rope
                .byte_slice(range.start.0..range.end.0)
                .chunks()
                .last()
                .is_some_and(|chunk| chunk.ends_with('\n') || chunk.ends_with('\r'))),
            Self::Text(t) => {
                let slice = &t[range.start.0..range.end.0];
                Ok(slice.ends_with('\n') || slice.ends_with('\r'))
            }
        }
    }

    /// Appends `range` directly into pre-reserved `out` with zero intermediate `String` allocation.
    fn push_slice_into(self, range: Range<BytePos>, out: &mut String) -> Result<(), MergeError> {
        self.validate_slice(range.clone())?;
        if range.start == range.end {
            return Ok(());
        }
        match self {
            Self::Snapshot(s) => {
                for chunk in s.rope.byte_slice(range.start.0..range.end.0).chunks() {
                    out.push_str(chunk);
                }
                Ok(())
            }
            Self::Text(t) => {
                out.push_str(&t[range.start.0..range.end.0]);
                Ok(())
            }
        }
    }

    /// Zero-allocation lookup of the full byte range of 0-based `line_idx` (including EOL).
    fn line_full_range(self, line_idx: usize) -> Result<Range<BytePos>, MergeError> {
        match self {
            Self::Snapshot(s) => s
                .line_range(LineIndex(line_idx), true)
                .map_err(MergeError::InvalidBoundary),
            Self::Text(t) => text_line_full_range(t, line_idx)
                .ok_or(MergeError::InvalidBoundary(EditError::OutOfBounds)),
        }
    }
}

/// Zero-allocation line range lookup on a borrowed `&str` (CRLF / LF / CR aware).
fn text_line_full_range(text: &str, target_line: usize) -> Option<Range<BytePos>> {
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut line = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let end = match bytes[i] {
            b'\n' => {
                i += 1;
                i
            }
            b'\r' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                i
            }
            _ => {
                i += 1;
                continue;
            }
        };
        if line == target_line {
            return Some(BytePos(start)..BytePos(end));
        }
        line += 1;
        start = end;
    }
    if start < bytes.len() && line == target_line {
        return Some(BytePos(start)..BytePos(bytes.len()));
    }
    None
}

/// Request using zero-copy `MergeSource` for the source side and `Snapshot` for the target side.
#[derive(Clone)]
pub struct MergeSourceRequest<'a> {
    pub session_id: Option<DiffSessionId>,
    pub expected_generation: u64,
    pub expected_options: DiffOptions,
    pub current_left: DiffSideIdentity,
    pub current_right: DiffSideIdentity,
    pub direction: MergeDirection,
    pub selection: MergeSelection,
    pub source: MergeSource<'a>,
    pub target_snapshot: &'a Snapshot,
}

/// Zero-allocation pre-build memory estimate for a merge operation (B-A2-R2-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeMemoryEstimate {
    pub edit_count: usize,
    pub replacement_bytes: usize,
    pub edits_vec_bytes: usize,
    pub encoding_scratch_bytes: usize,
    pub total_peak_bytes: usize,
    pub retained_transaction_bytes: usize,
}

/// Request to build a single atomic merge `Transaction` against the target side.
#[derive(Debug, Clone)]
pub struct MergeRequest<'a> {
    pub session_id: Option<DiffSessionId>,
    pub expected_generation: u64,
    pub expected_options: DiffOptions,
    pub current_left: DiffSideIdentity,
    pub current_right: DiffSideIdentity,
    pub direction: MergeDirection,
    pub selection: MergeSelection,
    pub left_snapshot: &'a Snapshot,
    pub right_snapshot: &'a Snapshot,
}

/// Errors returned when a merge transaction cannot be safely constructed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeError {
    SessionMismatch,
    StaleGeneration,
    OptionsChanged,
    TargetChanged,
    StaleRevision,
    SelfMergeNotAllowed,
    TargetReadOnly,
    ResultNotMergeable(DiffCompleteness),
    HunkNotFound(usize),
    HunkNotMergeable(usize),
    OverlappingOrInvalidRange,
    AmbiguousIgnoredLineMapping(usize),
    InvalidBoundary(EditError),
    EmptySelection,
    MemoryBudgetExceeded,
    Cancelled,
}

impl fmt::Display for MergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionMismatch => f.write_str("diff session ID does not match"),
            Self::StaleGeneration => f.write_str("diff result is from an older generation"),
            Self::OptionsChanged => f.write_str("diff options changed since comparison"),
            Self::TargetChanged => f.write_str("comparison target changed or was swapped"),
            Self::StaleRevision => f.write_str("document revision changed since comparison"),
            Self::SelfMergeNotAllowed => {
                f.write_str("cannot merge between the same document on both sides")
            }
            Self::TargetReadOnly => f.write_str("merge target side is read-only"),
            Self::ResultNotMergeable(c) => write!(f, "diff result is not mergeable: {c:?}"),
            Self::HunkNotFound(id) => write!(f, "hunk {id} does not exist"),
            Self::HunkNotMergeable(id) => write!(f, "hunk {id} is not mergeable"),
            Self::OverlappingOrInvalidRange => {
                f.write_str("selected hunks contain overlapping or invalid byte ranges")
            }
            Self::AmbiguousIgnoredLineMapping(id) => {
                write!(f, "hunk {id} has invalid or ambiguous ignored-line mapping")
            }
            Self::InvalidBoundary(e) => write!(f, "edit range violates boundary: {e}"),
            Self::Cancelled => f.write_str("merge preparation cancelled"),
            Self::EmptySelection => f.write_str("no hunks selected for merge"),
            Self::MemoryBudgetExceeded => {
                f.write_str("merge memory estimate or allocation exceeds budget")
            }
        }
    }
}

impl std::error::Error for MergeError {}

/// Returns true if `indices` is strictly ascending and contiguous (`start..start+len`).
fn is_contiguous_indices(indices: &[usize]) -> bool {
    indices.windows(2).all(|w| w[1] == w[0] + 1)
}

/// Safely checks whether `snapshot` ends with `\n` or `\r` without ever slicing
/// into the middle of a multi-byte UTF-8 scalar (B-A2-03 EOF boundary fix).
fn snapshot_ends_with_eol(snapshot: &Snapshot) -> bool {
    if snapshot.byte_len() == 0 {
        return false;
    }
    snapshot
        .chunks()
        .last()
        .is_some_and(|chunk| chunk.ends_with('\n') || chunk.ends_with('\r'))
}

impl DiffResult {
    /// Engine-produced hunk IDs are dense, in document order.
    pub fn hunk(&self, id: usize) -> Option<&DiffHunk> {
        self.hunks
            .get(id)
            .filter(|hunk| hunk.id == id)
            .or_else(|| self.hunks.iter().find(|hunk| hunk.id == id))
    }
}

/// Zero-allocation deduplicated ascending iterator over selected hunk IDs (B-A2-R3-01).
/// Allocates ZERO heap memory (`Vec` / `BTreeSet` are never created).
struct SelectedHunkIter<'a> {
    diff: &'a DiffResult,
    selection: &'a MergeSelection,
    next_index: usize,
    ordered: bool,
    single_done: bool,
    last_emitted_id: Option<usize>,
}

impl<'a> SelectedHunkIter<'a> {
    fn new(diff: &'a DiffResult, selection: &'a MergeSelection) -> Self {
        Self {
            diff,
            selection,
            next_index: 0,
            ordered: matches!(selection, MergeSelection::MultipleHunks(ids)
                if ids.windows(2).all(|pair| pair[0] <= pair[1])),
            single_done: false,
            last_emitted_id: None,
        }
    }
}

impl<'a> Iterator for SelectedHunkIter<'a> {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        match self.selection {
            MergeSelection::SingleHunk(id) => {
                if self.single_done {
                    None
                } else {
                    self.single_done = true;
                    Some(*id)
                }
            }
            MergeSelection::AllHunks => {
                let hunk = self.diff.hunks.get(self.next_index)?;
                self.next_index += 1;
                Some(hunk.id)
            }
            MergeSelection::MultipleHunks(ids) if self.ordered => {
                while let Some(&id) = ids.get(self.next_index) {
                    self.next_index += 1;
                    if self.last_emitted_id != Some(id) {
                        self.last_emitted_id = Some(id);
                        return Some(id);
                    }
                }
                None
            }
            MergeSelection::MultipleHunks(ids) => {
                // Preserve the zero-allocation API for callers submitting unordered IDs.
                // Find the smallest ID in `ids` strictly greater than `last_emitted_id`
                // (deduplicating and sorting in ascending order with zero heap allocation).
                let mut best: Option<usize> = None;
                for &id in ids {
                    if let Some(last) = self.last_emitted_id
                        && id <= last
                    {
                        continue;
                    }
                    best = Some(match best {
                        None => id,
                        Some(cur) => cur.min(id),
                    });
                }
                if let Some(id) = best {
                    self.last_emitted_id = Some(id);
                }
                best
            }
        }
    }
}

/// Validates all N-A1-01 preconditions and hunk selection WITHOUT allocating any
/// `Vec`, `BTreeSet`, or temporary strings (true zero-allocation validation, B-A2-R3-01).
fn validate_merge_preconditions<'a>(
    diff: &'a DiffResult,
    req: &'a MergeSourceRequest<'a>,
) -> Result<SelectedHunkIter<'a>, MergeError> {
    let meta = &diff.meta;

    // 1. Session & generation & options validation (N-A1-01).
    if meta.session_id != req.session_id {
        return Err(MergeError::SessionMismatch);
    }
    if meta.compare_generation != req.expected_generation {
        return Err(MergeError::StaleGeneration);
    }
    if meta.options != req.expected_options {
        return Err(MergeError::OptionsChanged);
    }

    // 2. Completeness validation.
    if !meta.completeness.is_merge_safe() {
        return Err(MergeError::ResultNotMergeable(meta.completeness.clone()));
    }

    // 3. Target identity & revision validation (N-A1-01).
    let (Some(expected_left), Some(expected_right)) = (meta.left, meta.right) else {
        return Err(MergeError::TargetChanged);
    };

    if expected_left.target_id != req.current_left.target_id
        || expected_right.target_id != req.current_right.target_id
    {
        return Err(MergeError::TargetChanged);
    }

    if req.current_left.target_id == req.current_right.target_id {
        return Err(MergeError::SelfMergeNotAllowed);
    }

    if expected_left.revision != req.current_left.revision
        || expected_right.revision != req.current_right.revision
    {
        return Err(MergeError::StaleRevision);
    }

    let (source_expected_rev, target_expected_rev) = match req.direction {
        MergeDirection::LeftToRight => (req.current_left.revision, req.current_right.revision),
        MergeDirection::RightToLeft => (req.current_right.revision, req.current_left.revision),
    };
    if let Some(rev) = source_expected_rev
        && req.source.revision() != Some(rev)
    {
        return Err(MergeError::StaleRevision);
    }
    if let Some(rev) = target_expected_rev
        && req.target_snapshot.revision() != rev
    {
        return Err(MergeError::StaleRevision);
    }

    // 4. Target read-only validation.
    let target_read_only = match req.direction {
        MergeDirection::LeftToRight => req.current_right.read_only,
        MergeDirection::RightToLeft => req.current_left.read_only,
    };
    if target_read_only {
        return Err(MergeError::TargetReadOnly);
    }

    // 5. Validate non-empty selection without heap allocation.
    let is_empty = match &req.selection {
        MergeSelection::SingleHunk(_) => false,
        MergeSelection::MultipleHunks(ids) => ids.is_empty(),
        MergeSelection::AllHunks => diff.hunks.is_empty(),
    };
    if is_empty {
        return Err(MergeError::EmptySelection);
    }

    Ok(SelectedHunkIter::new(diff, &req.selection))
}

/// Allocates a `String` with exact pre-computed capacity, failing closed on allocation error.
fn alloc_exact_string(exact_len: usize) -> Result<String, MergeError> {
    if exact_len == 0 {
        return Ok(String::new());
    }
    let mut s = String::new();
    s.try_reserve_exact(exact_len)
        .map_err(|_| MergeError::MemoryBudgetExceeded)?;
    Ok(s)
}

/// Allocates a `Vec<Edit>` with exact pre-computed capacity, failing closed on allocation error.
fn alloc_exact_edits(exact_count: usize) -> Result<Vec<Edit>, MergeError> {
    let mut v = Vec::new();
    v.try_reserve_exact(exact_count)
        .map_err(|_| MergeError::MemoryBudgetExceeded)?;
    Ok(v)
}

/// Computes the exact replacement byte length for one contiguous hunk edit (zero allocation).
fn exact_contiguous_replacement_len(
    source: MergeSource<'_>,
    src_range: Range<BytePos>,
    dst_range: &Range<BytePos>,
    target_len: BytePos,
    target_has_trailing_eol: bool,
    eol_len: usize,
) -> Result<(usize, bool, bool), MergeError> {
    let span_len = src_range.end.0 - src_range.start.0;
    if span_len == 0 {
        return Ok((0, false, false));
    }
    let need_leading_eol = dst_range.start == target_len
        && dst_range.end == target_len
        && target_len.0 > 0
        && !target_has_trailing_eol;
    let ends_with_eol = source.slice_ends_with_eol(src_range)?;
    let need_trailing_eol = dst_range.end < target_len && !ends_with_eol;
    let mut total = span_len;
    if need_leading_eol {
        total = total
            .checked_add(eol_len)
            .ok_or(MergeError::MemoryBudgetExceeded)?;
    }
    if need_trailing_eol {
        total = total
            .checked_add(eol_len)
            .ok_or(MergeError::MemoryBudgetExceeded)?;
    }
    Ok((total, need_leading_eol, need_trailing_eol))
}

/// True zero-allocation pre-build memory estimation using checked arithmetic (B-A2-R2-01 / B-A2-R3-01).
/// Computes exact `Edit` count, exact per-`Edit` replacement byte lengths (including EOF/CRLF
/// padding), exact `Vec<Edit>` capacity bytes, and conservative non-UTF-8 encoding scratch bytes
/// WITHOUT allocating any `Vec`, `BTreeSet`, or temporary `String`.
pub fn estimate_merge_memory_bytes(
    diff: &DiffResult,
    req: &MergeSourceRequest<'_>,
    target_is_utf8: bool,
) -> Result<MergeMemoryEstimate, MergeError> {
    estimate_merge_memory_bytes_cancellable(diff, req, target_is_utf8, None)
}

pub fn estimate_merge_memory_bytes_cancellable(
    diff: &DiffResult,
    req: &MergeSourceRequest<'_>,
    target_is_utf8: bool,
    cancel: Option<&AtomicBool>,
) -> Result<MergeMemoryEstimate, MergeError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(MergeError::Cancelled);
    }
    let hunk_iter = validate_merge_preconditions(diff, req)?;
    let meta = &diff.meta;
    let source = req.source;
    let target_snap = req.target_snapshot;
    let source_len = BytePos(source.byte_len());
    let target_len = BytePos(target_snap.byte_len());
    let eol_len = detect_dominant_eol(target_snap).len();
    let target_has_trailing_eol = snapshot_ends_with_eol(target_snap);

    let mut edit_count = 0usize;
    let mut replacement_bytes = 0usize;
    let mut max_single_replacement = 0usize;

    for id in hunk_iter {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(MergeError::Cancelled);
        }
        let hunk = diff.hunk(id).ok_or(MergeError::HunkNotFound(id))?;
        if !hunk.mergeable {
            return Err(MergeError::HunkNotMergeable(id));
        }

        let (src_range, dst_range, src_mapped, dst_mapped) = match req.direction {
            MergeDirection::LeftToRight => (
                hunk.left_bytes.clone(),
                hunk.right_bytes.clone(),
                &hunk.left_mapped_lines,
                &hunk.right_mapped_lines,
            ),
            MergeDirection::RightToLeft => (
                hunk.right_bytes.clone(),
                hunk.left_bytes.clone(),
                &hunk.right_mapped_lines,
                &hunk.left_mapped_lines,
            ),
        };

        if !src_mapped.windows(2).all(|w| w[0] < w[1])
            || !dst_mapped.windows(2).all(|w| w[0] < w[1])
        {
            return Err(MergeError::AmbiguousIgnoredLineMapping(id));
        }
        if dst_range.start > dst_range.end || dst_range.end > target_len {
            return Err(MergeError::OverlappingOrInvalidRange);
        }

        let needs_gap_preserving_split = meta.options.ignore_blank_lines
            && (!is_contiguous_indices(dst_mapped) || !is_contiguous_indices(src_mapped));

        if !needs_gap_preserving_split {
            if src_range.start > src_range.end || src_range.end > source_len {
                return Err(MergeError::OverlappingOrInvalidRange);
            }
            let (edit_repl, _, _) = exact_contiguous_replacement_len(
                source,
                src_range,
                &dst_range,
                target_len,
                target_has_trailing_eol,
                eol_len,
            )?;
            edit_count = edit_count
                .checked_add(1)
                .ok_or(MergeError::MemoryBudgetExceeded)?;
            replacement_bytes = replacement_bytes
                .checked_add(edit_repl)
                .ok_or(MergeError::MemoryBudgetExceeded)?;
            max_single_replacement = max_single_replacement.max(edit_repl);
        } else if dst_mapped.is_empty() {
            let mut inserted_len = 0usize;
            for (idx, &s_line) in src_mapped.iter().enumerate() {
                let r = source.line_full_range(s_line)?;
                let mut line_len = r.end.0 - r.start.0;
                let is_last_src = idx + 1 == src_mapped.len();
                if (!is_last_src || dst_range.end < target_len) && !source.slice_ends_with_eol(r)? {
                    line_len = line_len
                        .checked_add(eol_len)
                        .ok_or(MergeError::MemoryBudgetExceeded)?;
                }
                inserted_len = inserted_len
                    .checked_add(line_len)
                    .ok_or(MergeError::MemoryBudgetExceeded)?;
            }
            if inserted_len > 0
                && dst_range.start == target_len
                && dst_range.end == target_len
                && target_len.0 > 0
                && !target_has_trailing_eol
            {
                inserted_len = inserted_len
                    .checked_add(eol_len)
                    .ok_or(MergeError::MemoryBudgetExceeded)?;
            }
            edit_count = edit_count
                .checked_add(1)
                .ok_or(MergeError::MemoryBudgetExceeded)?;
            replacement_bytes = replacement_bytes
                .checked_add(inserted_len)
                .ok_or(MergeError::MemoryBudgetExceeded)?;
            max_single_replacement = max_single_replacement.max(inserted_len);
        } else {
            let paired = src_mapped.len().min(dst_mapped.len());
            for i in 0..paired {
                let d_range = target_snap
                    .line_range(LineIndex(dst_mapped[i]), true)
                    .map_err(MergeError::InvalidBoundary)?;
                let s_range = source.line_full_range(src_mapped[i])?;
                let mut repl_len = s_range.end.0 - s_range.start.0;
                let s_ends_eol = source.slice_ends_with_eol(s_range)?;
                let need_mid_eol = (d_range.end < target_len && !s_ends_eol)
                    || (i + 1 == paired && src_mapped.len() > dst_mapped.len() && !s_ends_eol);
                if need_mid_eol {
                    repl_len = repl_len
                        .checked_add(eol_len)
                        .ok_or(MergeError::MemoryBudgetExceeded)?;
                }
                if i + 1 == paired && src_mapped.len() > dst_mapped.len() {
                    for (extra_pos, &extra_s) in src_mapped[paired..].iter().enumerate() {
                        let er = source.line_full_range(extra_s)?;
                        let mut elen = er.end.0 - er.start.0;
                        let is_last_extra = extra_pos + 1 == src_mapped.len() - paired;
                        if (!is_last_extra || d_range.end < target_len)
                            && !source.slice_ends_with_eol(er)?
                        {
                            elen = elen
                                .checked_add(eol_len)
                                .ok_or(MergeError::MemoryBudgetExceeded)?;
                        }
                        repl_len = repl_len
                            .checked_add(elen)
                            .ok_or(MergeError::MemoryBudgetExceeded)?;
                    }
                }
                edit_count = edit_count
                    .checked_add(1)
                    .ok_or(MergeError::MemoryBudgetExceeded)?;
                replacement_bytes = replacement_bytes
                    .checked_add(repl_len)
                    .ok_or(MergeError::MemoryBudgetExceeded)?;
                max_single_replacement = max_single_replacement.max(repl_len);
            }
            let extra_deletes = dst_mapped.len() - paired;
            edit_count = edit_count
                .checked_add(extra_deletes)
                .ok_or(MergeError::MemoryBudgetExceeded)?;
        }
    }

    let edits_vec_bytes = edit_count
        .checked_mul(std::mem::size_of::<Edit>())
        .ok_or(MergeError::MemoryBudgetExceeded)?;
    let retained_transaction_bytes = std::mem::size_of::<Transaction>()
        .checked_add(edits_vec_bytes)
        .and_then(|v| v.checked_add(replacement_bytes))
        .ok_or(MergeError::MemoryBudgetExceeded)?;

    // Non-UTF-8 encoding representability check uses streaming `validate_representable()`
    // (0 encoded output buffer bytes; at most one <= 16 B per-scalar transient buffer in
    // `encoding_rs` dropped immediately per character; A-4 §3). Reserve 1,024 B scratch headroom.
    let encoding_scratch_bytes = if target_is_utf8 || max_single_replacement == 0 {
        0
    } else {
        1024
    };

    let total_peak_bytes = retained_transaction_bytes
        .checked_add(encoding_scratch_bytes)
        .ok_or(MergeError::MemoryBudgetExceeded)?;

    Ok(MergeMemoryEstimate {
        edit_count,
        replacement_bytes,
        edits_vec_bytes,
        encoding_scratch_bytes,
        total_peak_bytes,
        retained_transaction_bytes,
    })
}

/// Computes the actual retained heap + struct bytes of a constructed `Transaction`
/// using checked arithmetic (B-A2-R2-01).
pub fn estimate_transaction_bytes(tx: &Transaction) -> Option<usize> {
    let mut total = std::mem::size_of::<Transaction>();
    let edits_vec = tx
        .edits
        .capacity()
        .checked_mul(std::mem::size_of::<Edit>())?;
    total = total.checked_add(edits_vec)?;
    for edit in &tx.edits {
        total = total.checked_add(edit.replacement.capacity())?;
    }
    if let Some(sels) = &tx.selections {
        let sel_bytes = sels
            .capacity()
            .checked_mul(std::mem::size_of::<crate::Selection>())?;
        total = total.checked_add(sel_bytes)?;
    }
    Some(total)
}

/// Compiles selected diff hunks into a single atomic `momiji_core::Transaction`
/// using pre-computed exact capacity (`estimate`), zero-copy `MergeSource`,
/// zero intermediate `String` / `format!` reallocations, and zero `Vec<Edit>` growth (B-A2-R3-01).
pub fn build_merge_transaction_with_estimate(
    diff: &DiffResult,
    req: &MergeSourceRequest<'_>,
    estimate: &MergeMemoryEstimate,
) -> Result<Transaction, MergeError> {
    build_merge_transaction_with_estimate_cancellable(diff, req, estimate, None)
}

pub fn build_merge_transaction_with_estimate_cancellable(
    diff: &DiffResult,
    req: &MergeSourceRequest<'_>,
    estimate: &MergeMemoryEstimate,
    cancel: Option<&AtomicBool>,
) -> Result<Transaction, MergeError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(MergeError::Cancelled);
    }
    let hunk_iter = validate_merge_preconditions(diff, req)?;
    let meta = &diff.meta;
    let source = req.source;
    let target_snap = req.target_snapshot;

    let target_len = BytePos(target_snap.byte_len());
    let source_len = BytePos(source.byte_len());
    let target_dominant_eol = detect_dominant_eol(target_snap);
    let eol_len = target_dominant_eol.len();
    let target_has_trailing_eol = snapshot_ends_with_eol(target_snap);

    // Pre-allocate exact `Vec<Edit>` capacity once (no growth / temporary doubling).
    let mut edits = alloc_exact_edits(estimate.edit_count)?;
    let mut prev_target_end: Option<BytePos> = None;

    let push_checked_edit = |dst_range: Range<BytePos>,
                             replacement: String,
                             prev_target_end: &mut Option<BytePos>,
                             edits: &mut Vec<Edit>|
     -> Result<(), MergeError> {
        if dst_range.start > dst_range.end || dst_range.end > target_len {
            return Err(MergeError::OverlappingOrInvalidRange);
        }
        if let Some(prev_end) = *prev_target_end
            && (dst_range.start < prev_end
                || (dst_range.start == prev_end && dst_range.start == dst_range.end))
        {
            return Err(MergeError::OverlappingOrInvalidRange);
        }
        target_snap
            .validate_position(dst_range.start)
            .map_err(MergeError::InvalidBoundary)?;
        target_snap
            .validate_position(dst_range.end)
            .map_err(MergeError::InvalidBoundary)?;
        *prev_target_end = Some(dst_range.end);
        edits.push(Edit {
            range: dst_range,
            replacement,
        });
        Ok(())
    };

    for id in hunk_iter {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(MergeError::Cancelled);
        }
        let hunk = diff.hunk(id).ok_or(MergeError::HunkNotFound(id))?;

        if !hunk.mergeable {
            return Err(MergeError::HunkNotMergeable(id));
        }

        let (src_range, dst_range, src_mapped, dst_mapped) = match req.direction {
            MergeDirection::LeftToRight => (
                hunk.left_bytes.clone(),
                hunk.right_bytes.clone(),
                &hunk.left_mapped_lines,
                &hunk.right_mapped_lines,
            ),
            MergeDirection::RightToLeft => (
                hunk.right_bytes.clone(),
                hunk.left_bytes.clone(),
                &hunk.right_mapped_lines,
                &hunk.left_mapped_lines,
            ),
        };

        if !src_mapped.windows(2).all(|w| w[0] < w[1])
            || !dst_mapped.windows(2).all(|w| w[0] < w[1])
        {
            return Err(MergeError::AmbiguousIgnoredLineMapping(id));
        }

        let needs_gap_preserving_split = meta.options.ignore_blank_lines
            && (!is_contiguous_indices(dst_mapped) || !is_contiguous_indices(src_mapped));

        if !needs_gap_preserving_split {
            if src_range.start > src_range.end || src_range.end > source_len {
                return Err(MergeError::OverlappingOrInvalidRange);
            }
            let (exact_len, need_leading_eol, need_trailing_eol) =
                exact_contiguous_replacement_len(
                    source,
                    src_range.clone(),
                    &dst_range,
                    target_len,
                    target_has_trailing_eol,
                    eol_len,
                )?;
            // Single exact-capacity allocation: no `format!`, no intermediate String, no reallocation.
            let mut replacement = alloc_exact_string(exact_len)?;
            if need_leading_eol {
                replacement.push_str(target_dominant_eol);
            }
            source.push_slice_into(src_range, &mut replacement)?;
            if need_trailing_eol {
                replacement.push_str(target_dominant_eol);
            }
            debug_assert_eq!(replacement.len(), exact_len);
            push_checked_edit(dst_range, replacement, &mut prev_target_end, &mut edits)?;
            continue;
        }

        if dst_mapped.is_empty() {
            // Compute exact concatenated length first (zero allocation), then fill one exact String.
            let mut body_len = 0usize;
            for (idx, &s_line) in src_mapped.iter().enumerate() {
                let r = source.line_full_range(s_line)?;
                let mut line_len = r.end.0 - r.start.0;
                let is_last_src = idx + 1 == src_mapped.len();
                if (!is_last_src || dst_range.end < target_len) && !source.slice_ends_with_eol(r)? {
                    line_len = line_len
                        .checked_add(eol_len)
                        .ok_or(MergeError::MemoryBudgetExceeded)?;
                }
                body_len = body_len
                    .checked_add(line_len)
                    .ok_or(MergeError::MemoryBudgetExceeded)?;
            }
            let need_leading_eol = body_len > 0
                && dst_range.start == target_len
                && dst_range.end == target_len
                && target_len.0 > 0
                && !target_has_trailing_eol;
            let exact_len = if need_leading_eol {
                body_len
                    .checked_add(eol_len)
                    .ok_or(MergeError::MemoryBudgetExceeded)?
            } else {
                body_len
            };

            let mut inserted = alloc_exact_string(exact_len)?;
            if need_leading_eol {
                inserted.push_str(target_dominant_eol);
            }
            for (idx, &s_line) in src_mapped.iter().enumerate() {
                let r = source.line_full_range(s_line)?;
                let ends_eol = source.slice_ends_with_eol(r.clone())?;
                source.push_slice_into(r, &mut inserted)?;
                let is_last_src = idx + 1 == src_mapped.len();
                if (!is_last_src || dst_range.end < target_len) && !ends_eol {
                    inserted.push_str(target_dominant_eol);
                }
            }
            debug_assert_eq!(inserted.len(), exact_len);
            push_checked_edit(
                dst_range.start..dst_range.start,
                inserted,
                &mut prev_target_end,
                &mut edits,
            )?;
            continue;
        }

        let paired = src_mapped.len().min(dst_mapped.len());
        for i in 0..paired {
            let s_line = src_mapped[i];
            let d_line = dst_mapped[i];
            // Range-only lookup on target (NEVER allocates target line text, B-A2-R3-01).
            let d_range = target_snap
                .line_range(LineIndex(d_line), true)
                .map_err(MergeError::InvalidBoundary)?;
            let s_range = source.line_full_range(s_line)?;
            let s_ends_eol = source.slice_ends_with_eol(s_range.clone())?;
            let need_mid_eol = (d_range.end < target_len && !s_ends_eol)
                || (i + 1 == paired && src_mapped.len() > dst_mapped.len() && !s_ends_eol);

            let mut exact_len = s_range.end.0 - s_range.start.0;
            if need_mid_eol {
                exact_len = exact_len
                    .checked_add(eol_len)
                    .ok_or(MergeError::MemoryBudgetExceeded)?;
            }
            if i + 1 == paired && src_mapped.len() > dst_mapped.len() {
                for (extra_pos, &extra_s_line) in src_mapped[paired..].iter().enumerate() {
                    let er = source.line_full_range(extra_s_line)?;
                    let mut elen = er.end.0 - er.start.0;
                    let is_last_extra = extra_pos + 1 == src_mapped.len() - paired;
                    if (!is_last_extra || d_range.end < target_len)
                        && !source.slice_ends_with_eol(er)?
                    {
                        elen = elen
                            .checked_add(eol_len)
                            .ok_or(MergeError::MemoryBudgetExceeded)?;
                    }
                    exact_len = exact_len
                        .checked_add(elen)
                        .ok_or(MergeError::MemoryBudgetExceeded)?;
                }
            }

            let mut repl = alloc_exact_string(exact_len)?;
            source.push_slice_into(s_range, &mut repl)?;
            if need_mid_eol {
                repl.push_str(target_dominant_eol);
            }
            if i + 1 == paired && src_mapped.len() > dst_mapped.len() {
                for (extra_pos, &extra_s_line) in src_mapped[paired..].iter().enumerate() {
                    let er = source.line_full_range(extra_s_line)?;
                    let e_ends = source.slice_ends_with_eol(er.clone())?;
                    source.push_slice_into(er, &mut repl)?;
                    let is_last_extra = extra_pos + 1 == src_mapped.len() - paired;
                    if (!is_last_extra || d_range.end < target_len) && !e_ends {
                        repl.push_str(target_dominant_eol);
                    }
                }
            }
            debug_assert_eq!(repl.len(), exact_len);
            push_checked_edit(d_range, repl, &mut prev_target_end, &mut edits)?;
        }

        for &d_line in &dst_mapped[paired..] {
            // Range-only lookup on target (zero allocation).
            let d_range = target_snap
                .line_range(LineIndex(d_line), true)
                .map_err(MergeError::InvalidBoundary)?;
            push_checked_edit(d_range, String::new(), &mut prev_target_end, &mut edits)?;
        }
    }

    debug_assert_eq!(edits.len(), estimate.edit_count);
    Ok(Transaction {
        edits,
        selections: None,
    })
}

/// Compiles selected diff hunks into a single atomic `momiji_core::Transaction`
/// using zero-copy `MergeSource` (computes exact estimate first, then allocates exact capacity).
pub fn build_merge_transaction_with_source(
    diff: &DiffResult,
    req: &MergeSourceRequest<'_>,
) -> Result<Transaction, MergeError> {
    let estimate = estimate_merge_memory_bytes(diff, req, true)?;
    build_merge_transaction_with_estimate(diff, req, &estimate)
}

/// Compiles selected diff hunks into a single atomic `momiji_core::Transaction`
/// for the target document (backward-compatible wrapper over `build_merge_transaction_with_source`).
pub fn build_merge_transaction(
    diff: &DiffResult,
    req: &MergeRequest<'_>,
) -> Result<Transaction, MergeError> {
    let (source, target_snapshot) = match req.direction {
        MergeDirection::LeftToRight => {
            (MergeSource::Snapshot(req.left_snapshot), req.right_snapshot)
        }
        MergeDirection::RightToLeft => {
            (MergeSource::Snapshot(req.right_snapshot), req.left_snapshot)
        }
    };
    build_merge_transaction_with_source(
        diff,
        &MergeSourceRequest {
            session_id: req.session_id,
            expected_generation: req.expected_generation,
            expected_options: req.expected_options,
            current_left: req.current_left,
            current_right: req.current_right,
            direction: req.direction,
            selection: req.selection.clone(),
            source,
            target_snapshot,
        },
    )
}

/// Zero-allocation scan over up to 4096 bytes of `snapshot` to detect dominant EOL (B-A2-R3-01).
fn detect_dominant_eol(snapshot: &Snapshot) -> &'static str {
    let mut scanned = 0usize;
    let mut prev_cr = false;
    for chunk in snapshot.chunks() {
        for &b in chunk.as_bytes() {
            if prev_cr {
                return if b == b'\n' { "\r\n" } else { "\r" };
            }
            match b {
                b'\r' => prev_cr = true,
                b'\n' => return "\n",
                _ => {}
            }
            scanned += 1;
            if scanned >= 4096 {
                return if prev_cr { "\r" } else { "\n" };
            }
        }
    }
    if prev_cr { "\r" } else { "\n" }
}

// ---------------------------------------------------------------------------
// Core unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Document;

    #[test]
    fn a6_ordered_hunk_selection_is_single_pass_and_deduplicated() {
        let diff = compute_diff(
            "left",
            "right",
            DiffOptions::default(),
            DiffBudget::default(),
            None,
            DiffContext::default(),
        );
        let selection =
            MergeSelection::MultipleHunks((0..25_000).flat_map(|id| [id, id]).collect());
        let mut selected = SelectedHunkIter::new(&diff, &selection);
        assert!(selected.ordered);
        for id in 0..25_000 {
            assert_eq!(selected.next(), Some(id));
            assert!(selected.next_index <= id * 2 + 1);
        }
        assert_eq!(selected.next(), None);
        let unsorted = MergeSelection::MultipleHunks(vec![7, 2, 2, 4, 1]);
        assert!(SelectedHunkIter::new(&diff, &unsorted).eq([1, 2, 4, 7]));
        assert!(diff.hunk(usize::MAX).is_none());
    }

    #[test]
    fn hash_collision_does_not_cause_false_equality() {
        let left = "alpha\nbeta\ngamma\n";
        let right = "alpha\nBETA_DIFFERENT\ngamma\n";
        let res = compute_diff_with_hasher(
            left,
            right,
            DiffOptions::default(),
            DiffBudget::default(),
            None,
            DiffContext::default(),
            |_| 0u64,
        );
        assert!(res.meta.completeness.is_complete());
        assert_eq!(res.hunks.len(), 1);
        assert_eq!(res.hunks[0].left_lines, 1..2);
        assert_eq!(res.hunks[0].right_lines, 1..2);
    }

    #[test]
    fn roundtrip_merge_reconstructs_right_from_left() {
        let mut left_doc = Document::new("a\nb\nc\nd\n");
        let right_doc = Document::new("a\nX\nc\nY\nZ\n");
        let l_snap = left_doc.snapshot();
        let r_snap = right_doc.snapshot();

        let sid = Some(DiffSessionId(1));
        let left_id = DiffSideIdentity {
            target_id: DiffTargetId::Document(l_snap.revision().document_id()),
            revision: Some(l_snap.revision()),
            read_only: false,
        };
        let right_id = DiffSideIdentity {
            target_id: DiffTargetId::Document(r_snap.revision().document_id()),
            revision: Some(r_snap.revision()),
            read_only: false,
        };
        let opts = DiffOptions::default();
        let diff = compute_snapshot_diff(
            &l_snap,
            &r_snap,
            opts,
            DiffBudget::default(),
            None,
            DiffContext {
                session_id: sid,
                compare_generation: 1,
                left: Some(left_id),
                right: Some(right_id),
                exact_bytes_equal: None,
            },
        );
        assert!(diff.meta.completeness.is_complete());

        let tx = build_merge_transaction(
            &diff,
            &MergeRequest {
                session_id: sid,
                expected_generation: 1,
                expected_options: opts,
                current_left: left_id,
                current_right: right_id,
                direction: MergeDirection::RightToLeft,
                selection: MergeSelection::AllHunks,
                left_snapshot: &l_snap,
                right_snapshot: &r_snap,
            },
        )
        .expect("merge tx");

        left_doc.apply(tx, l_snap.revision()).expect("apply merge");
        let after = left_doc.snapshot();
        assert_eq!(
            after.text(BytePos(0)..BytePos(after.byte_len())).unwrap(),
            "a\nX\nc\nY\nZ\n"
        );
    }
}
