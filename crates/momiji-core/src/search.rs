// SPDX-License-Identifier: Apache-2.0

//! Search, replace, and line-extraction engine built on `regex` 1.13.2 (linear-time, ReDoS-safe).
//!
//! Differences from Sakura Editor v2.4.3 (Onigmo/BREGEXP):
//! Backreferences (`\1`) and lookaround (`(?=...)`, `(?<=...)`) are not supported by
//! Rust `regex` and are rejected cleanly with `SearchError::InvalidRegex`.

use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use regex::{Regex, RegexBuilder};

use crate::{BytePos, Edit, EditError, LineIndex, Selection, Snapshot, Transaction};

/// Legacy constant retained for API compatibility; not used to truncate `find_next`,
/// `find_previous`, or `replace_all_transaction`.
pub const DEFAULT_MAX_MATCHES: usize = 50_000;
/// Default cap for UI match-highlight collection (display only).
pub const DEFAULT_DISPLAY_MAX_MATCHES: usize = 2_000;
/// Explicit safety cap for single-transaction `replace_all` to avoid unbounded memory growth.
/// Exceeding this limit returns `Err(SearchError::ResourceLimitExceeded)` without modifying the document.
pub const DEFAULT_REPLACE_MAX_EDITS: usize = 1_000_000;
/// Default resource safety cap for full line extraction output bytes (64 MiB).
pub const DEFAULT_EXTRACT_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Default resource safety cap for full line extraction line count.
pub const DEFAULT_EXTRACT_MAX_LINES: usize = 500_000;
/// Maximum highlighted match spans recorded per extracted line for UI display.
const MAX_MATCH_SPANS_PER_LINE: usize = 64;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SearchOptions {
    pub regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub wrap_around: bool,
    pub in_selection: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtractMode {
    MatchingLines,
    NonMatchingLines,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SearchError {
    EmptyPattern,
    InvalidRegex(String),
    Edit(EditError),
    ResourceLimitExceeded { limit: usize },
    Cancelled,
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPattern => f.write_str("search pattern is empty"),
            Self::InvalidRegex(msg) => write!(f, "invalid regular expression: {msg}"),
            Self::Edit(err) => err.fmt(f),
            Self::ResourceLimitExceeded { limit } => {
                write!(f, "search/replace exceeded resource limit ({limit})")
            }
            Self::Cancelled => f.write_str("search/replace cancelled"),
        }
    }
}

impl std::error::Error for SearchError {}

impl From<EditError> for SearchError {
    fn from(value: EditError) -> Self {
        Self::Edit(value)
    }
}

#[derive(Clone, Debug)]
pub struct SearchQuery {
    pattern: String,
    options: SearchOptions,
    compiled: Regex,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchMatch {
    pub range: Range<BytePos>,
}

/// Result of a bounded match scan that distinguishes display-capped matches
/// from whether additional matches exist in the document.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SearchScanResult {
    /// Matches collected up to `display_limit` for UI highlighting.
    pub matches: Vec<SearchMatch>,
    /// Exact total match count if `truncated` is false; lower bound if `truncated` is true.
    pub total_count: usize,
    /// True if more matches exist beyond `display_limit` (or `count_limit`).
    pub truncated: bool,
    /// True if scan stopped early because of cancellation.
    pub cancelled: bool,
}

/// One line produced by line-oriented Grep / simple document Grep.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedLine {
    /// 0-based line index in the source snapshot.
    pub line: LineIndex,
    /// Byte range of the line content (excluding line ending) in the source snapshot.
    pub range: Range<BytePos>,
    /// Line text without trailing line ending.
    pub text: String,
    /// Original line ending (`"\r\n"`, `"\n"`, `"\r"`, or `""`) preserved verbatim.
    pub line_ending: String,
    /// Byte ranges of matches within `text` (for UI highlighting).
    pub match_ranges: Vec<Range<usize>>,
}

/// Result of line-oriented extraction on a document snapshot.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LineExtractResult {
    pub lines: Vec<ExtractedLine>,
    /// Number of extracted lines recorded in `lines`.
    pub total_matched_lines: usize,
    /// True if extraction hit `max_lines` or `max_output_bytes`.
    pub truncated: bool,
    /// True if extraction was cooperatively cancelled.
    pub cancelled: bool,
}

impl LineExtractResult {
    /// Joins extracted lines in original order while preserving each line's original line ending.
    /// Line numbers and file names are never mixed into the output text.
    pub fn to_output_text(&self) -> String {
        let cap: usize = self
            .lines
            .iter()
            .map(|l| l.text.len() + l.line_ending.len())
            .sum();
        let mut out = String::with_capacity(cap);
        for line in &self.lines {
            out.push_str(&line.text);
            out.push_str(&line.line_ending);
        }
        out
    }
}

fn is_cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|f| f.load(Ordering::Relaxed))
}

fn advance_offset(text: &str, m_start: usize, m_end: usize) -> Option<usize> {
    if m_start == m_end {
        if m_end >= text.len() {
            return None;
        }
        let next_char_len = text[m_end..].chars().next().map_or(1, char::len_utf8);
        Some(m_end + next_char_len)
    } else {
        Some(m_end)
    }
}

/// Phase 8-8-6-R1: Replace All of a literal scans pieces of about this many bytes.
const REPLACE_PIECE_BYTES: usize = 1024 * 1024;

/// The end of the piece that starts at `start`: `piece` bytes on, moved forward to the start
/// of the next line (after its line break, so a CRLF is never split), or `end`.
fn piece_end(
    snapshot: &Snapshot,
    start: usize,
    end: usize,
    piece: usize,
) -> Result<usize, SearchError> {
    let target = start.saturating_add(piece);
    if target >= end {
        return Ok(end);
    }
    // The line that contains byte `target` (any byte, a character boundary or not); the
    // piece ends where the next line starts, always a character boundary.
    let next = snapshot.rope.byte_to_line(target) + 1;
    if next >= snapshot.line_count() {
        return Ok(end);
    }
    let boundary = snapshot.rope.line_to_byte(next);
    Ok(boundary.clamp(start + 1, end))
}

fn resolve_scope(
    snapshot: &Snapshot,
    scope: Option<Range<BytePos>>,
) -> Result<Range<BytePos>, SearchError> {
    match scope {
        Some(r) => {
            if r.start > r.end || r.end.0 > snapshot.byte_len() {
                return Err(EditError::InvalidRange.into());
            }
            snapshot.validate_position(r.start)?;
            snapshot.validate_position(r.end)?;
            Ok(r)
        }
        None => Ok(BytePos(0)..BytePos(snapshot.byte_len())),
    }
}

impl SearchQuery {
    pub fn compile(pattern: &str, options: SearchOptions) -> Result<Self, SearchError> {
        if pattern.is_empty() {
            return Err(SearchError::EmptyPattern);
        }
        let body = if options.regex {
            pattern.to_owned()
        } else {
            regex::escape(pattern)
        };
        let full = if options.whole_word {
            format!(r"\b(?:{body})\b")
        } else {
            body
        };
        let compiled = RegexBuilder::new(&full)
            .case_insensitive(!options.case_sensitive)
            .multi_line(true)
            .build()
            .map_err(|e| SearchError::InvalidRegex(e.to_string()))?;
        Ok(Self {
            pattern: pattern.to_owned(),
            options,
            compiled,
        })
    }

    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    pub fn options(&self) -> SearchOptions {
        self.options
    }

    /// Finds matches within `scope` (or the whole document if `None`), capped at `max_matches`.
    /// Prevents infinite loops on zero-width matches by advancing at least one Unicode scalar.
    pub fn find_all(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        max_matches: usize,
    ) -> Result<Vec<SearchMatch>, SearchError> {
        let scan = self.find_all_with_control(snapshot, scope, max_matches, None)?;
        Ok(scan.matches)
    }

    /// Scans for matches up to `display_limit` for UI highlighting, accurately tracking
    /// whether more matches exist (`truncated`) and supporting cooperative cancellation.
    pub fn find_all_with_control(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        display_limit: usize,
        cancelled: Option<&AtomicBool>,
    ) -> Result<SearchScanResult, SearchError> {
        self.find_all_with_progress(snapshot, scope, display_limit, cancelled, None)
    }

    /// Same as [`Self::find_all_with_control`] while optionally publishing the number of
    /// scanned steps to `progress` at cooperative check boundaries.
    pub fn find_all_with_progress(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        display_limit: usize,
        cancelled: Option<&AtomicBool>,
        progress: Option<&AtomicUsize>,
    ) -> Result<SearchScanResult, SearchError> {
        let range = resolve_scope(snapshot, scope)?;
        let text = snapshot.text(range.clone())?;
        let mut results = Vec::new();
        let mut offset = 0usize;
        let mut truncated = false;
        let mut steps = 0usize;

        while offset <= text.len() {
            if steps & 0xFF == 0 {
                if let Some(counter) = progress {
                    counter.store(steps, Ordering::Release);
                }
                if is_cancelled(cancelled) {
                    return Ok(SearchScanResult {
                        matches: results,
                        total_count: 0,
                        truncated: false,
                        cancelled: true,
                    });
                }
            }
            steps += 1;

            let Some(m) = self.compiled.find_at(&text, offset) else {
                break;
            };
            if results.len() >= display_limit {
                truncated = true;
                break;
            }
            let start = BytePos(range.start.0 + m.start());
            let end = BytePos(range.start.0 + m.end());
            results.push(SearchMatch { range: start..end });
            match advance_offset(&text, m.start(), m.end()) {
                Some(next) => offset = next,
                None => break,
            }
        }
        let total_count = results.len();
        Ok(SearchScanResult {
            matches: results,
            total_count,
            truncated,
            cancelled: false,
        })
    }

    /// Finds the next match at or after `from`, wrapping if `options.wrap_around` is enabled.
    /// Does NOT cap the number of matches scanned (works past 50,000+ matches).
    pub fn find_next(
        &self,
        snapshot: &Snapshot,
        from: BytePos,
        scope: Option<Range<BytePos>>,
    ) -> Result<Option<SearchMatch>, SearchError> {
        let range = resolve_scope(snapshot, scope)?;
        let text = snapshot.text(range.clone())?;
        let rel_from = from.0.saturating_sub(range.start.0).min(text.len());
        // Walk from 0 using find_at so zero-width stepping matches find_all semantics,
        // or jump directly when rel_from > 0 using find_at (which preserves surrounding context).
        let search_start = if rel_from <= text.len() && text.is_char_boundary(rel_from) {
            rel_from
        } else {
            let mut b = rel_from;
            while b < text.len() && !text.is_char_boundary(b) {
                b += 1;
            }
            b
        };
        if let Some(m) = self.compiled.find_at(&text, search_start) {
            return Ok(Some(SearchMatch {
                range: BytePos(range.start.0 + m.start())..BytePos(range.start.0 + m.end()),
            }));
        }
        if self.options.wrap_around
            && let Some(m) = self.compiled.find_at(&text, 0)
        {
            return Ok(Some(SearchMatch {
                range: BytePos(range.start.0 + m.start())..BytePos(range.start.0 + m.end()),
            }));
        }
        Ok(None)
    }

    /// Finds the previous match strictly before `from`, wrapping if `options.wrap_around` is enabled.
    /// Streams with O(1) memory and does NOT cap the number of matches scanned.
    pub fn find_previous(
        &self,
        snapshot: &Snapshot,
        from: BytePos,
        scope: Option<Range<BytePos>>,
    ) -> Result<Option<SearchMatch>, SearchError> {
        let range = resolve_scope(snapshot, scope)?;
        let text = snapshot.text(range.clone())?;
        let rel_from = from.0.saturating_sub(range.start.0);

        let mut offset = 0usize;
        let mut last_before: Option<Range<BytePos>> = None;
        let mut last_any: Option<Range<BytePos>> = None;

        while offset <= text.len() {
            let Some(m) = self.compiled.find_at(&text, offset) else {
                break;
            };
            let hit = BytePos(range.start.0 + m.start())..BytePos(range.start.0 + m.end());
            if m.start() < rel_from {
                last_before = Some(hit.clone());
            } else if !self.options.wrap_around {
                break;
            }
            last_any = Some(hit);
            match advance_offset(&text, m.start(), m.end()) {
                Some(next) => offset = next,
                None => break,
            }
        }
        if let Some(r) = last_before {
            return Ok(Some(SearchMatch { range: r }));
        }
        if self.options.wrap_around
            && let Some(r) = last_any
        {
            return Ok(Some(SearchMatch { range: r }));
        }
        Ok(None)
    }

    fn expand_captures(&self, caps: &regex::Captures<'_>, replacement: &str) -> String {
        if !self.options.regex {
            return replacement.to_owned();
        }
        let mut out = String::new();
        caps.expand(replacement, &mut out);
        out
    }

    /// Builds a single-replacement transaction if `target` matches the query in full context
    /// of `scope` (or the entire document if `None`).
    ///
    /// Context (word boundaries, line anchors `^`/`$`, surrounding characters) is evaluated
    /// against the full search scope text rather than slicing `target` in isolation.
    pub fn replace_one_transaction(
        &self,
        snapshot: &Snapshot,
        target: Range<BytePos>,
        replacement: &str,
    ) -> Result<Option<Transaction>, SearchError> {
        self.replace_one_in_scope(snapshot, target, None, replacement)
    }

    /// Same as [`Self::replace_one_transaction`] with an explicit search `scope`
    /// (for selection-scoped replace).
    pub fn replace_one_in_scope(
        &self,
        snapshot: &Snapshot,
        target: Range<BytePos>,
        scope: Option<Range<BytePos>>,
        replacement: &str,
    ) -> Result<Option<Transaction>, SearchError> {
        let range = resolve_scope(snapshot, scope)?;
        if target.start < range.start || target.end > range.end || target.start > target.end {
            return Ok(None);
        }
        snapshot.validate_position(target.start)?;
        snapshot.validate_position(target.end)?;

        let text = snapshot.text(range.clone())?;
        let rel_start = target.start.0 - range.start.0;
        let rel_end = target.end.0 - range.start.0;

        let Some(caps) = self.compiled.captures_at(&text, rel_start) else {
            return Ok(None);
        };
        let Some(m) = caps.get(0) else {
            return Ok(None);
        };
        if m.start() != rel_start || m.end() != rel_end {
            return Ok(None);
        }
        let expanded = self.expand_captures(&caps, replacement);
        let new_end = BytePos(target.start.0 + expanded.len());
        Ok(Some(Transaction {
            edits: vec![Edit {
                range: target.clone(),
                replacement: expanded,
            }],
            selections: Some(vec![Selection {
                anchor: target.start,
                head: new_end,
            }]),
        }))
    }

    /// Builds one atomic transaction replacing ALL matches within `scope`.
    ///
    /// Evaluates captures directly against the full search scope text (preserving boundaries
    /// and anchors). Never silently truncates: if the number of edits exceeds `max_edits`,
    /// returns `Err(SearchError::ResourceLimitExceeded { limit })` without modifying anything.
    pub fn replace_all_transaction(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        replacement: &str,
        max_edits: usize,
    ) -> Result<(Transaction, usize), SearchError> {
        self.replace_all_with_control(snapshot, scope, replacement, max_edits, None)
    }

    /// Same as [`Self::replace_all_transaction`] with cooperative cancellation support.
    pub fn replace_all_with_control(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        replacement: &str,
        max_edits: usize,
        cancelled: Option<&AtomicBool>,
    ) -> Result<(Transaction, usize), SearchError> {
        self.replace_all_with_progress(snapshot, scope, replacement, max_edits, cancelled, None)
    }

    /// Same as [`Self::replace_all_with_control`] while optionally publishing the number of
    /// scanned steps to `progress` at cooperative check boundaries.
    pub fn replace_all_with_progress(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        replacement: &str,
        max_edits: usize,
        cancelled: Option<&AtomicBool>,
        progress: Option<&AtomicUsize>,
    ) -> Result<(Transaction, usize), SearchError> {
        self.replace_all_inner(
            snapshot,
            scope,
            replacement,
            max_edits,
            cancelled,
            progress,
            usize::MAX,
        )
    }

    /// Phase 8-8-6: [`Self::replace_all_with_control`] with an undo budget. The plan is refused
    /// (`SearchError::Edit(EditError::SizeLimit)`) as soon as the running
    /// [`crate::UndoBudget`] of its changing replacements exceeds `undo_max_bytes`:
    /// such an edit could not be undone and `PreparedEdit::prepare` would refuse it, so the
    /// edits of a huge Replace All are not all built only to be refused (memory).
    pub fn replace_all_within_undo(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        replacement: &str,
        max_edits: usize,
        cancelled: Option<&AtomicBool>,
        undo_max_bytes: usize,
    ) -> Result<(Transaction, usize), SearchError> {
        self.replace_all_inner(
            snapshot,
            scope,
            replacement,
            max_edits,
            cancelled,
            None,
            undo_max_bytes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn replace_all_inner(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        replacement: &str,
        max_edits: usize,
        cancelled: Option<&AtomicBool>,
        progress: Option<&AtomicUsize>,
        undo_max_bytes: usize,
    ) -> Result<(Transaction, usize), SearchError> {
        let piece = if self.scans_in_pieces() {
            REPLACE_PIECE_BYTES
        } else {
            usize::MAX
        };
        self.replace_all_pieces(
            snapshot,
            scope,
            replacement,
            max_edits,
            cancelled,
            progress,
            undo_max_bytes,
            piece,
        )
    }

    /// Phase 8-8-6-R1: whether Replace All may scan the text a piece at a time instead of as
    /// one contiguous copy of the whole scope (memory: a 32 MiB document was copied whole).
    /// Only a literal pattern without a line break: the pieces end at line boundaries, so no
    /// match can span two pieces, and a literal has no anchor (`^`, `$`) whose meaning depends
    /// on the end of the haystack. A word boundary (`\b`, whole word) at a piece start sees
    /// the haystack start, a non-word position, exactly as the line break before it is one; a
    /// match never ends at a piece end other than the scope's end (it cannot contain the line
    /// break that ends the piece). A regular expression is always scanned whole.
    fn scans_in_pieces(&self) -> bool {
        !self.options.regex && !self.pattern.contains(['\n', '\r'])
    }

    /// The scan itself, `piece` bytes (rounded up to a line boundary) at a time; `usize::MAX`
    /// scans the whole scope as one piece (the behaviour before Phase 8-8-6-R1).
    #[allow(clippy::too_many_arguments)]
    fn replace_all_pieces(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        replacement: &str,
        max_edits: usize,
        cancelled: Option<&AtomicBool>,
        progress: Option<&AtomicUsize>,
        undo_max_bytes: usize,
        piece: usize,
    ) -> Result<(Transaction, usize), SearchError> {
        let range = resolve_scope(snapshot, scope)?;
        let mut budget = crate::UndoBudget::new(undo_max_bytes);
        let mut edits = Vec::new();
        let mut delta: isize = 0;
        let mut last_caret = range.start;
        let mut steps = 0usize;
        let mut piece_start = range.start.0;

        loop {
            let piece_end = piece_end(snapshot, piece_start, range.end.0, piece)?;
            let base = piece_start;
            let text = snapshot.text(BytePos(piece_start)..BytePos(piece_end))?;
            let mut offset = 0usize;
            while offset <= text.len() {
                if steps & 0xFF == 0 {
                    if let Some(counter) = progress {
                        counter.store(steps, Ordering::Release);
                    }
                    if is_cancelled(cancelled) {
                        return Err(SearchError::Cancelled);
                    }
                }
                steps += 1;

                let Some(caps) = self.compiled.captures_at(&text, offset) else {
                    break;
                };
                let Some(m) = caps.get(0) else {
                    break;
                };
                if edits.len() >= max_edits {
                    return Err(SearchError::ResourceLimitExceeded { limit: max_edits });
                }
                let abs_start = BytePos(base + m.start());
                let abs_end = BytePos(base + m.end());
                let expanded = self.expand_captures(&caps, replacement);
                let new_end = (abs_start.0 as isize + delta + expanded.len() as isize) as usize;
                delta += expanded.len() as isize - (m.end() - m.start()) as isize;
                last_caret = BytePos(new_end);
                if expanded.as_str() != &text[m.start()..m.end()] {
                    budget.add(m.end() - m.start(), expanded.len())?;
                }
                edits.push(Edit {
                    range: abs_start..abs_end,
                    replacement: expanded,
                });
                match advance_offset(&text, m.start(), m.end()) {
                    Some(next) => offset = next,
                    None => break,
                }
            }
            if piece_end >= range.end.0 {
                break;
            }
            if is_cancelled(cancelled) {
                return Err(SearchError::Cancelled);
            }
            piece_start = piece_end;
        }
        let count = edits.len();
        let selections = (count > 0).then(|| vec![Selection::caret(last_caret)]);
        Ok((Transaction { edits, selections }, count))
    }

    /// Line-oriented extraction (used by both in-document simple Grep and folder Grep).
    ///
    /// Semantics:
    /// - Evaluates each line independently on its content (excluding trailing line ending).
    /// - Multi-line regex patterns that require crossing `\n` will not match across lines.
    /// - Each matching (or non-matching) line is emitted at most once in original line order,
    ///   preserving its original line ending (`\r\n`, `\n`, `\r`, or `""`).
    /// - When `scope` is `Some(r)` with non-empty range, scans lines overlapping `r`
    ///   (excluding a trailing line if `r.end` falls strictly at that line's start) and
    ///   evaluates the pattern against the slice of each line intersecting `r`.
    /// - Caps by `max_lines` and `max_output_bytes`, marking `truncated = true` if reached.
    pub fn extract_lines(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        mode: ExtractMode,
        max_lines: usize,
        max_output_bytes: usize,
        cancelled: Option<&AtomicBool>,
    ) -> Result<LineExtractResult, SearchError> {
        self.extract_lines_with_progress(
            snapshot,
            scope,
            mode,
            max_lines,
            max_output_bytes,
            cancelled,
            None,
        )
    }

    /// Same as [`Self::extract_lines`] while optionally publishing scanned line count
    /// to `progress` at cooperative check boundaries.
    #[allow(clippy::too_many_arguments)]
    pub fn extract_lines_with_progress(
        &self,
        snapshot: &Snapshot,
        scope: Option<Range<BytePos>>,
        mode: ExtractMode,
        max_lines: usize,
        max_output_bytes: usize,
        cancelled: Option<&AtomicBool>,
        progress: Option<&AtomicUsize>,
    ) -> Result<LineExtractResult, SearchError> {
        let scope_range = match scope {
            Some(r) if r.start < r.end => Some(resolve_scope(snapshot, Some(r))?),
            Some(r) => {
                let _ = resolve_scope(snapshot, Some(r))?;
                None
            }
            None => None,
        };

        let total_lines = snapshot.line_count();
        let (first_line, last_line_excl) = if let Some(ref r) = scope_range {
            let start_line = snapshot.byte_to_line(r.start)?.0;
            let end_line = snapshot.byte_to_line(r.end)?.0;
            let end_line_start = snapshot.line_range(LineIndex(end_line), false)?.start;
            let excl = if r.end == end_line_start && end_line > start_line {
                end_line
            } else {
                (end_line + 1).min(total_lines)
            };
            (start_line, excl)
        } else {
            (0, total_lines)
        };

        let mut lines = Vec::new();
        let mut output_bytes = 0usize;
        let mut truncated = false;

        if first_line >= last_line_excl {
            return Ok(LineExtractResult::default());
        }

        // Materialize the scanned span once so 64 MiB / 1M-line extraction performs
        // zero per-line Rope lookups or String allocations for non-matching lines.
        let span_start = snapshot.line_range(LineIndex(first_line), false)?.start;
        let span_end = snapshot
            .line_range(LineIndex(last_line_excl - 1), true)?
            .end;
        let full_text = snapshot.text(span_start..span_end)?;
        let bytes = full_text.as_bytes();
        let mut pos = 0usize;

        for idx in first_line..last_line_excl {
            if idx & 0xFF == 0 {
                if let Some(counter) = progress {
                    counter.store(idx - first_line, Ordering::Release);
                }
                if is_cancelled(cancelled) {
                    return Ok(LineExtractResult {
                        total_matched_lines: lines.len(),
                        lines,
                        truncated: false,
                        cancelled: true,
                    });
                }
            }
            let line = LineIndex(idx);
            let line_start_rel = pos;
            while pos < bytes.len() && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
                pos += 1;
            }
            let content_end_rel = pos;
            let eol_end_rel = if pos < bytes.len() {
                if bytes[pos] == b'\r' {
                    if pos + 1 < bytes.len() && bytes[pos + 1] == b'\n' {
                        pos += 2;
                    } else {
                        pos += 1;
                    }
                } else {
                    pos += 1;
                }
                pos
            } else {
                pos
            };

            let content_abs_start = span_start.0 + line_start_rel;
            let content_abs_end = span_start.0 + content_end_rel;
            let content_range = BytePos(content_abs_start)..BytePos(content_abs_end);
            let line_text = &full_text[line_start_rel..content_end_rel];
            let line_ending = &full_text[content_end_rel..eol_end_rel];

            let (eval_slice, slice_offset) = if let Some(ref r) = scope_range {
                let s = r.start.0.max(content_abs_start) - content_abs_start;
                let e = r.end.0.min(content_abs_end) - content_abs_start;
                let s = s.min(line_text.len());
                let e = e.max(s).min(line_text.len());
                (&line_text[s..e], s)
            } else {
                (line_text, 0)
            };

            let has_match = self.compiled.find(eval_slice).is_some();
            let include = match mode {
                ExtractMode::MatchingLines => has_match,
                ExtractMode::NonMatchingLines => !has_match,
            };
            if !include {
                continue;
            }

            let next_bytes = output_bytes
                .saturating_add(line_text.len())
                .saturating_add(line_ending.len());
            if lines.len() >= max_lines || next_bytes > max_output_bytes {
                truncated = true;
                break;
            }

            let mut match_ranges = Vec::new();
            if mode == ExtractMode::MatchingLines {
                let mut offset = 0usize;
                while offset <= eval_slice.len() && match_ranges.len() < MAX_MATCH_SPANS_PER_LINE {
                    let Some(m) = self.compiled.find_at(eval_slice, offset) else {
                        break;
                    };
                    match_ranges.push((slice_offset + m.start())..(slice_offset + m.end()));
                    match advance_offset(eval_slice, m.start(), m.end()) {
                        Some(next) => offset = next,
                        None => break,
                    }
                }
            }

            output_bytes = next_bytes;
            lines.push(ExtractedLine {
                line,
                range: content_range,
                text: line_text.to_owned(),
                line_ending: line_ending.to_owned(),
                match_ranges,
            });
        }

        let total_matched_lines = lines.len();
        Ok(LineExtractResult {
            lines,
            total_matched_lines,
            truncated,
            cancelled: false,
        })
    }
}

#[cfg(test)]
mod piece_tests {
    //! Phase 8-8-6-R1: Replace All of a literal scanned in pieces gives exactly the edits of
    //! the whole-scope scan (pieces are cut small here so every boundary case is crossed).
    use super::*;

    fn text() -> String {
        let mut t = String::new();
        let lines = [
            "foo bar foo\r\n",
            "日本語foo語\n",
            "foofoo\r",
            "FOO Foo fOo\n",
            "e\u{301}foo👨\u{200d}👩foo\r\n",
            "\n",
            "\r\n",
            "barfoo",
        ];
        for i in 0..40 {
            t.push_str(lines[i % lines.len()]);
        }
        t.push_str("foo");
        t
    }

    fn options(case_sensitive: bool, whole_word: bool) -> SearchOptions {
        SearchOptions {
            regex: false,
            case_sensitive,
            whole_word,
            wrap_around: false,
            in_selection: false,
        }
    }

    #[test]
    fn literal_pieces_match_the_whole_scan() {
        let text = text();
        let snapshot = crate::Document::new(&text).snapshot();
        for (pattern, replacement) in [
            ("foo", "X"),
            ("o", "ō"),
            ("語", "go"),
            ("foo", "foo"),
            (" ", ""),
        ] {
            for case_sensitive in [true, false] {
                for whole_word in [false, true] {
                    let query =
                        SearchQuery::compile(pattern, options(case_sensitive, whole_word)).unwrap();
                    assert!(query.scans_in_pieces());
                    let scopes = [None, Some(BytePos(3)..BytePos(text.len() - 2))];
                    for scope in scopes {
                        let whole = query
                            .replace_all_pieces(
                                &snapshot,
                                scope.clone(),
                                replacement,
                                usize::MAX,
                                None,
                                None,
                                usize::MAX,
                                usize::MAX,
                            )
                            .unwrap();
                        for piece in [1, 2, 7, 13, 64] {
                            let pieces = query
                                .replace_all_pieces(
                                    &snapshot,
                                    scope.clone(),
                                    replacement,
                                    usize::MAX,
                                    None,
                                    None,
                                    usize::MAX,
                                    piece,
                                )
                                .unwrap();
                            assert_eq!(
                                pieces.1, whole.1,
                                "{pattern:?} cs={case_sensitive} ww={whole_word} piece={piece}"
                            );
                            assert_eq!(
                                pieces.0, whole.0,
                                "{pattern:?} cs={case_sensitive} ww={whole_word} piece={piece}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn regex_and_line_break_patterns_are_scanned_whole() {
        let regex = SearchQuery::compile(
            "^foo",
            SearchOptions {
                regex: true,
                ..options(true, false)
            },
        )
        .unwrap();
        assert!(!regex.scans_in_pieces());
        let crlf = SearchQuery::compile("o\r\nb", options(true, false)).unwrap();
        assert!(!crlf.scans_in_pieces());
    }

    #[test]
    fn pieces_keep_the_undo_budget_and_the_edit_limit() {
        let text = "aaaa\n".repeat(100);
        let snapshot = crate::Document::new(&text).snapshot();
        let query = SearchQuery::compile("a", options(true, false)).unwrap();
        let limit = query.replace_all_pieces(&snapshot, None, "b", 10, None, None, usize::MAX, 7);
        assert!(matches!(
            limit,
            Err(SearchError::ResourceLimitExceeded { limit: 10 })
        ));
        let budget = query.replace_all_pieces(&snapshot, None, "b", usize::MAX, None, None, 64, 7);
        assert!(matches!(
            budget,
            Err(SearchError::Edit(EditError::SizeLimit))
        ));
        let cancelled = AtomicBool::new(true);
        let stop = query.replace_all_pieces(
            &snapshot,
            None,
            "b",
            usize::MAX,
            Some(&cancelled),
            None,
            usize::MAX,
            7,
        );
        assert!(matches!(stop, Err(SearchError::Cancelled)));
    }
}
