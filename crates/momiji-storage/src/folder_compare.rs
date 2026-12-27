// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-5: Folder comparison engine and two-phase safe copy execution (`N-A1-03`).
//!
//! Safety invariants:
//! - Directory-FD relative traversal (`SafeDir`, `O_NOFOLLOW`, `O_DIRECTORY`) prevents symlink
//!   following, `..` traversal, and root escapes.
//! - Cycle protection combines visited `(dev, ino)` tracking with a hard recursion depth limit.
//! - All streaming hash, byte comparison, backup, and copy operations use fixed 64 KiB buffers.
//! - Quick metadata comparison (`QuickSizeMtime`) is structurally distinguished from verified
//!   content equality (`IdenticalBasis::QuickMetadataOnly` vs `ExactBytes` / `Sha256` / `TextLogical`).
//! - Safe copy never deletes files or directories, requires explicit overwrite approval,
//!   re-verifies both source and destination immediately before commit (including SHA-256 for
//!   same-size/same-mtime edits), checks open-document conflicts, backs up pre-overwrite originals
//!   directly from the verified destination FD, and distinguishes pre-commit failure (destination
//!   untouched) from post-commit sync/cleanup warnings (destination already updated).

use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    DecodedText, DirEntryKind, DirEntryMeta, RecoveryStore, SafeDir, SafeReadError, SafeWriteError,
    Sha256, encode_hex, max_boundary_table_bytes, worst_case_decoded_utf8_bytes,
};

// ============================================================================
// Resource bounds & defaults (A-5 §8)
// ============================================================================

pub const DEFAULT_MAX_FOLDER_DEPTH: usize = 128;
pub const DEFAULT_MAX_FOLDER_ENTRIES: usize = 100_000;
pub const DEFAULT_MAX_PATH_METADATA_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_MAX_COPY_PLAN_ITEMS: usize = 10_000;
pub const DEFAULT_MAX_COPY_ERRORS: usize = 1_000;
pub const STREAM_BUFFER_BYTES: usize = 64 * 1024;
pub const TEXT_COMPARE_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const BINARY_PROBE_BYTES: usize = 8 * 1024;
const MAX_ANCESTOR_STEPS: usize = 256;

/// Resizable RAII memory lease backing handle (B-A5-R1-02).
pub trait FolderMemoryLeaseHandle: Send + Sync {
    /// Adjusts the reserved byte count in place without a release/re-acquire gap.
    /// Shrinking (`new_bytes <= current`) MUST always succeed.
    fn try_resize(&mut self, new_bytes: usize) -> bool;

    /// Release the boxed allocation before the handle returns its charge.
    fn release(self: Box<Self>);
}

/// Moves the handle to the stack and disposes of its former heap allocation.
#[allow(clippy::boxed_local)] // The Box must be freed before the returned lease releases its charge.
pub fn move_from_lease_box<H>(boxed: Box<H>) -> H {
    *boxed
}

struct FixedLeaseGuard<G>(#[allow(dead_code)] G);

impl<G: Send + Sync> FolderMemoryLeaseHandle for FixedLeaseGuard<G> {
    fn release(self: Box<Self>) {
        drop(move_from_lease_box(self));
    }

    fn try_resize(&mut self, _new_bytes: usize) -> bool {
        false
    }
}

struct UnlimitedLeaseHandle;

impl FolderMemoryLeaseHandle for UnlimitedLeaseHandle {
    fn release(self: Box<Self>) {
        drop(self);
    }

    fn try_resize(&mut self, _new_bytes: usize) -> bool {
        true
    }
}

/// RAII memory reservation lease returned by [`FolderMemoryBudget::try_reserve`].
/// Dropping the lease releases the exact reserved bytes back to the shared budget (B-A5-02).
pub struct FolderMemoryLease {
    bytes: usize,
    handle: Option<Box<dyn FolderMemoryLeaseHandle>>,
}

impl FolderMemoryLease {
    /// The budget must reserve payload plus `size_of::<G>()` before constructing this lease.
    pub fn new<G: Send + Sync + 'static>(bytes: usize, guard: G) -> Self {
        Self::new_resizable(bytes, FixedLeaseGuard(guard))
    }

    /// The budget must reserve payload plus `size_of::<H>()` before constructing this lease.
    /// The handle receives the total charge on resize. Its shared budget is not lease-owned.
    pub fn new_resizable<H: FolderMemoryLeaseHandle + 'static>(bytes: usize, handle: H) -> Self {
        Self {
            bytes,
            handle: Some(Box::new(handle)),
        }
    }

    pub fn management_bytes(&self) -> usize {
        std::mem::size_of_val(self.handle.as_deref().expect("live handle"))
    }

    fn charged_bytes(&self) -> usize {
        self.bytes
            .checked_add(self.management_bytes())
            .expect("validated lease charge")
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Shrinks this lease down to `new_bytes` (no-op if `new_bytes >= self.bytes`).
    /// Releases the surplus immediately without ever creating an unreserved gap.
    pub fn shrink_to(&mut self, new_bytes: usize) {
        if new_bytes < self.bytes {
            self.try_resize(new_bytes);
        }
    }

    /// Attempts to resize this lease in place. Returns `false` if growing exceeds budget.
    pub fn try_resize(&mut self, new_bytes: usize) -> bool {
        if new_bytes == self.bytes {
            return true;
        }
        let Some(charge) = new_bytes.checked_add(self.management_bytes()) else {
            return false;
        };
        if self
            .handle
            .as_deref_mut()
            .expect("live handle")
            .try_resize(charge)
        {
            self.bytes = new_bytes;
            true
        } else {
            false
        }
    }
}

impl Drop for FolderMemoryLease {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.release();
        }
    }
}

impl fmt::Debug for FolderMemoryLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FolderMemoryLease")
            .field("bytes", &self.bytes)
            .finish()
    }
}

/// Shared memory budget trait enforced BEFORE allocating folder scan results, text decode
/// buffers, copy plans, copy execution reports, or single-entry refreshes (B-A5-02 / B-A5-R1-02).
pub trait FolderMemoryBudget: Send + Sync {
    fn try_reserve(&self, bytes: usize) -> Option<FolderMemoryLease>;
}

/// Default no-op budget used only by direct standalone storage calls without a session budget.
pub struct UnlimitedFolderBudget;

impl FolderMemoryBudget for UnlimitedFolderBudget {
    fn try_reserve(&self, bytes: usize) -> Option<FolderMemoryLease> {
        Some(FolderMemoryLease::new_resizable(
            bytes,
            UnlimitedLeaseHandle,
        ))
    }
}

/// The backing-array charge is inline, outside the array it accounts for.
#[derive(Debug, Default)]
struct RetainedLeases {
    leases: Vec<FolderMemoryLease>,
    backing: Option<FolderMemoryLease>,
}

impl RetainedLeases {
    fn payload_bytes(&self) -> usize {
        self.leases.iter().map(FolderMemoryLease::bytes).sum()
    }

    fn management_bytes(&self) -> usize {
        self.leases.capacity() * std::mem::size_of::<FolderMemoryLease>()
            + self
                .leases
                .iter()
                .map(FolderMemoryLease::management_bytes)
                .sum::<usize>()
            + self
                .backing
                .as_ref()
                .map_or(0, FolderMemoryLease::management_bytes)
    }

    fn charged_bytes(&self) -> usize {
        self.leases
            .iter()
            .map(FolderMemoryLease::charged_bytes)
            .sum::<usize>()
            + self
                .backing
                .as_ref()
                .map_or(0, FolderMemoryLease::charged_bytes)
    }

    fn reserve_slots(&mut self, additional: usize, budget: &dyn FolderMemoryBudget) -> Option<()> {
        let target = self.leases.len().checked_add(additional)?;
        if target <= self.leases.capacity() {
            return Some(());
        }
        let capacity = self.leases.capacity().checked_mul(2)?.max(4).max(target);
        let bytes = capacity.checked_mul(std::mem::size_of::<FolderMemoryLease>())?;
        // Reserve the entire new array before allocating, while the old charge is live.
        let backing = budget.try_reserve(bytes)?;
        let mut new = Vec::new();
        new.try_reserve_exact(capacity).ok()?;
        debug_assert_eq!(new.capacity(), capacity);
        new.append(&mut self.leases);
        self.leases = new;
        self.backing = Some(backing);
        Some(())
    }

    fn push_reserved(&mut self, lease: FolderMemoryLease) {
        debug_assert!(self.leases.len() < self.leases.capacity());
        self.leases.push(lease);
    }

    fn reconcile(&mut self, target: usize) {
        let mut excess = self.payload_bytes().saturating_sub(target);
        while excess > 0 {
            let Some(last) = self.leases.last_mut() else {
                break;
            };
            let bytes = last.bytes();
            if bytes <= excess {
                self.leases.pop();
                excess -= bytes;
            } else {
                last.shrink_to(bytes - excess);
                break;
            }
        }
        if self.leases.is_empty() {
            self.leases = Vec::new();
            self.backing = None;
        }
    }
}

// Arc uses a strong and weak count alongside the owned value.
fn shared_value_bytes<T>() -> usize {
    std::mem::size_of::<(usize, usize, T)>()
}

fn reserve_owner(
    bytes: Option<usize>,
    budget: &dyn FolderMemoryBudget,
) -> Result<FolderMemoryLease, FolderCompareError> {
    bytes
        .and_then(|bytes| budget.try_reserve(bytes))
        .ok_or_else(|| {
            FolderCompareError::MemoryBudgetExceeded("unable to reserve retained owner".to_owned())
        })
}

fn vector_growth<T>(entries: &Vec<T>) -> Option<usize> {
    if entries.len() < entries.capacity() {
        Some(0)
    } else {
        Some(entries.capacity().checked_mul(2)?.max(4))
    }
}

fn peak_for_push<T>(entries: &Vec<T>, heap: usize, growth: usize) -> Option<usize> {
    heap.checked_add(
        entries
            .capacity()
            .checked_add(growth)?
            .checked_mul(std::mem::size_of::<T>())?,
    )
}

fn reserve_retained_slots(
    leases: &mut RetainedLeases,
    additional: usize,
    budget: &dyn FolderMemoryBudget,
) -> Result<(), FolderCompareError> {
    leases.reserve_slots(additional, budget).ok_or_else(|| {
        FolderCompareError::MemoryBudgetExceeded(
            "unable to reserve lease management array".to_owned(),
        )
    })
}

/// Maximum byte length for per-entry detail strings (bounded for pre-reservation, B-A5-R1-02).
pub const MAX_ENTRY_DETAIL_BYTES: usize = 512;

/// Maximum byte length for warning/error strings stored inside `CopyExecutionReport` (B-A5-R1-02).
pub const MAX_REPORT_MESSAGE_BYTES: usize = 1024;

fn truncate_utf8_to_max_bytes(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.shrink_to_fit();
    s
}

/// Checked worst-case heap estimate for a single [`FolderCompareEntry`] BEFORE allocating it
/// (B-A5-R1-02). Returns `None` on arithmetic overflow.
pub fn estimate_single_entry_worst_case_bytes(relative_path_len: usize) -> Option<usize> {
    std::mem::size_of::<FolderCompareEntry>()
        .checked_add(relative_path_len)?
        .checked_add(MAX_ENTRY_DETAIL_BYTES)?
        .checked_add(64)
}

/// Checked pre-allocation estimate of peak managed heap required to decode and compare two text
/// files concurrently in [`compare_files_text`] (B-A5-02).
///
/// Accounts for:
/// - Both raw input byte buffers (`left_size` + `right_size`)
/// - Worst-case UTF-8 decoded text for each side (`worst_case_decoded_utf8_bytes`)
/// - Boundary tables for each side (`max_boundary_table_bytes`)
/// - Streaming line-normalization working margin (`2 * STREAM_BUFFER_BYTES`)
///
/// Returns `None` on arithmetic overflow (fail-closed).
pub fn estimate_text_compare_peak_bytes(left_size: u64, right_size: u64) -> Option<usize> {
    let l = usize::try_from(left_size).ok()?;
    let r = usize::try_from(right_size).ok()?;
    let l_utf8 = worst_case_decoded_utf8_bytes(l, None)?;
    let r_utf8 = worst_case_decoded_utf8_bytes(r, None)?;
    let l_total = l
        .checked_add(l_utf8)?
        .checked_add(max_boundary_table_bytes(l)?)?;
    let r_total = r
        .checked_add(r_utf8)?
        .checked_add(max_boundary_table_bytes(r)?)?;
    // Account for worst-case single-line normalization scratch buffers (handles giant single-line
    // files without exceeding reservation) plus streaming margin.
    let norm_scratch = l_utf8
        .checked_add(r_utf8)?
        .checked_add(STREAM_BUFFER_BYTES.checked_mul(2)?)?;
    l_total.checked_add(r_total)?.checked_add(norm_scratch)
}

pub const DEFAULT_EXCLUDE_PATTERNS: &[&str] =
    &[".git", "target", "node_modules", ".DS_Store", "Thumbs.db"];

// ============================================================================
// Comparison configuration, 9 states, and basis
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FolderCompareMethod {
    /// Metadata-only comparison (size + mtime). Fast, NEVER reported as exact byte match.
    QuickSizeMtime,
    /// Streaming 64 KiB SHA-256 content comparison.
    Sha256,
    /// Streaming 64 KiB byte-by-byte comparison.
    ExactBytes,
    /// Text comparison reusing encoding detection and text options up to 64 MiB;
    /// automatically falls back to streaming byte comparison for binary or > 64 MiB files.
    TextContent,
}

impl FolderCompareMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QuickSizeMtime => "quick",
            Self::Sha256 => "sha256",
            Self::ExactBytes => "bytes",
            Self::TextContent => "text",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "sha256" => Self::Sha256,
            "bytes" => Self::ExactBytes,
            "text" => Self::TextContent,
            _ => Self::QuickSizeMtime,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct FolderTextOptions {
    pub ignore_case: bool,
    pub ignore_trailing_whitespace: bool,
    pub ignore_whitespace_changes: bool,
    pub ignore_blank_lines: bool,
    pub ignore_line_endings: bool,
    pub ignore_bom: bool,
    pub ignore_encoding: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderExcludeConfig {
    pub patterns: Vec<String>,
    pub include_hidden: bool,
}

impl Default for FolderExcludeConfig {
    fn default() -> Self {
        Self {
            patterns: DEFAULT_EXCLUDE_PATTERNS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            include_hidden: false,
        }
    }
}

impl FolderExcludeConfig {
    pub fn is_excluded(&self, name: &str, rel_path: &str) -> bool {
        if !self.include_hidden && name.starts_with('.') {
            return true;
        }
        for pat in &self.patterns {
            let p = pat.trim();
            if p.is_empty() {
                continue;
            }
            if simple_glob_match(p, name) || simple_glob_match(p, rel_path) {
                return true;
            }
        }
        false
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FolderCompareLimits {
    pub max_depth: usize,
    pub max_entries: usize,
    pub max_metadata_bytes: usize,
    pub text_compare_max_bytes: u64,
}

impl Default for FolderCompareLimits {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_FOLDER_DEPTH,
            max_entries: DEFAULT_MAX_FOLDER_ENTRIES,
            max_metadata_bytes: DEFAULT_MAX_PATH_METADATA_BYTES,
            text_compare_max_bytes: TEXT_COMPARE_MAX_BYTES,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderCompareConfig {
    pub method: FolderCompareMethod,
    pub recursive: bool,
    pub exclude: FolderExcludeConfig,
    pub text_options: FolderTextOptions,
    pub limits: FolderCompareLimits,
}

impl Default for FolderCompareConfig {
    fn default() -> Self {
        Self {
            method: FolderCompareMethod::QuickSizeMtime,
            recursive: true,
            exclude: FolderExcludeConfig::default(),
            text_options: FolderTextOptions::default(),
            limits: FolderCompareLimits::default(),
        }
    }
}

impl FolderCompareConfig {
    /// Deterministic 256-bit fingerprint of comparison settings used to invalidate stale
    /// results and copy plans when options or exclude rules change.
    pub fn config_hash(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(self.method.as_str().as_bytes());
        h.update(&[
            u8::from(self.recursive),
            u8::from(self.exclude.include_hidden),
        ]);
        for pat in &self.exclude.patterns {
            h.update(&(pat.len() as u64).to_le_bytes());
            h.update(pat.as_bytes());
        }
        let t = self.text_options;
        h.update(&[
            u8::from(t.ignore_case),
            u8::from(t.ignore_trailing_whitespace),
            u8::from(t.ignore_whitespace_changes),
            u8::from(t.ignore_blank_lines),
            u8::from(t.ignore_line_endings),
            u8::from(t.ignore_bom),
            u8::from(t.ignore_encoding),
        ]);
        h.finalize()
    }
}

/// The 9 mandatory folder entry states from A-1 (`folder-compare.md`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FolderEntryStatus {
    Identical,
    Different,
    LeftOnly,
    RightOnly,
    TypeMismatch,
    Unreadable,
    Pending,
    Comparing,
    Excluded,
}

/// Explicit basis explaining *how* an entry was compared, separating quick metadata match,
/// logical text match, and verified byte match.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ComparisonBasis {
    QuickMetadataOnly,
    ExactBytes,
    Sha256,
    TextExactBytes,
    TextLogicalOnly,
    BinaryByteFallback,
    LargeFileByteFallback,
    BudgetByteFallback,
    DirectoryEntry,
    NotCompared,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FolderEntryKind {
    File,
    Directory,
    Symlink,
    Special,
    Missing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SideEntryInfo {
    pub kind: FolderEntryKind,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub mode: u32,
}

impl SideEntryInfo {
    fn from_meta(m: DirEntryMeta) -> Self {
        let kind = match m.kind {
            DirEntryKind::File => FolderEntryKind::File,
            DirEntryKind::Dir => FolderEntryKind::Directory,
            DirEntryKind::Symlink => FolderEntryKind::Symlink,
            DirEntryKind::Special => FolderEntryKind::Special,
        };
        Self {
            kind,
            size: m.size,
            mtime_sec: m.mtime_sec,
            mtime_nsec: m.mtime_nsec,
            dev: m.dev,
            ino: m.ino,
            nlink: m.nlink,
            mode: m.mode,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderCompareEntry {
    pub relative_path: String,
    pub status: FolderEntryStatus,
    pub basis: ComparisonBasis,
    pub left: Option<SideEntryInfo>,
    pub right: Option<SideEntryInfo>,
    pub is_binary: bool,
    pub detail: Option<String>,
}

impl FolderCompareEntry {
    pub fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.relative_path.capacity()
            + self.detail.as_ref().map_or(0, String::capacity)
    }

    /// True if and only if both sides are regular single-link files and this entry is eligible
    /// for opening in the existing file diff tab.
    pub fn can_open_in_file_diff(&self) -> bool {
        let is_file =
            |s: &Option<SideEntryInfo>| s.as_ref().is_some_and(|i| i.kind == FolderEntryKind::File);
        matches!(
            self.status,
            FolderEntryStatus::Identical
                | FolderEntryStatus::Different
                | FolderEntryStatus::LeftOnly
                | FolderEntryStatus::RightOnly
        ) && (is_file(&self.left) || is_file(&self.right))
            && !self
                .left
                .as_ref()
                .is_some_and(|i| i.kind != FolderEntryKind::File)
            && !self
                .right
                .as_ref()
                .is_some_and(|i| i.kind != FolderEntryKind::File)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FolderLimitReason {
    MaxEntries,
    MaxMetadataBytes,
    MaxDepth,
    MemoryBudgetExceeded,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FolderCompareSummary {
    pub total: usize,
    pub identical: usize,
    pub identical_quick: usize,
    pub different: usize,
    pub left_only: usize,
    pub right_only: usize,
    pub type_mismatch: usize,
    pub unreadable: usize,
    pub pending: usize,
    pub excluded: usize,
}

#[derive(Debug)]
pub struct FolderCompareResult {
    pub left_root: PathBuf,
    pub right_root: PathBuf,
    pub left_root_id: (u64, u64),
    pub right_root_id: (u64, u64),
    pub left_mount: std::sync::Arc<crate::MountIdentity>,
    pub right_mount: std::sync::Arc<crate::MountIdentity>,
    pub config: FolderCompareConfig,
    pub entries: Vec<FolderCompareEntry>,
    pub summary: FolderCompareSummary,
    pub cancelled: bool,
    pub partial: bool,
    pub limit_reason: Option<FolderLimitReason>,
    pub metadata_bytes_used: usize,
    /// RAII memory leases retained for the exact lifetime of `entries` (B-A5-02).
    retained_leases: RetainedLeases,
    owner_lease: FolderMemoryLease,
}

/// Single-entry comparison output paired atomically with its pre-reserved [`FolderMemoryLease`]
/// so the entry never outlives its memory reservation (B-A5-R1-02).
#[derive(Debug)]
pub struct LeasedFolderEntry {
    entry: FolderCompareEntry,
    lease: FolderMemoryLease,
}

impl LeasedFolderEntry {
    pub fn entry(&self) -> &FolderCompareEntry {
        &self.entry
    }

    pub fn reserved_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

impl FolderCompareResult {
    pub fn reserved_bytes(&self) -> usize {
        self.retained_leases.charged_bytes() + self.owner_lease.charged_bytes()
    }

    /// Exact retained heap footprint of `self.entries` (including `Vec` capacity and per-entry
    /// owned `String` capacities) used to reconcile leases after single-entry updates (B-A5-R1-02).
    pub fn exact_entries_retained_bytes(&self) -> usize {
        self.entries_payload_bytes()
            + self.retained_leases.management_bytes()
            + self.owner_lease.charged_bytes()
    }

    pub fn lease_storage_capacity(&self) -> usize {
        self.retained_leases.leases.capacity()
    }

    pub fn lease_handle_heap_bytes(&self) -> usize {
        self.retained_leases.management_bytes()
            - self.lease_storage_capacity() * std::mem::size_of::<FolderMemoryLease>()
            + self.owner_lease.management_bytes()
    }

    fn entries_payload_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<FolderCompareEntry>()
            + self
                .entries
                .iter()
                .map(|entry| {
                    entry.relative_path.capacity()
                        + entry.detail.as_ref().map_or(0, String::capacity)
                })
                .sum::<usize>()
    }

    fn reconcile_retained_leases(&mut self) {
        self.retained_leases.reconcile(self.entries_payload_bytes());
        self.metadata_bytes_used = self
            .entries
            .iter()
            .map(FolderCompareEntry::estimated_memory_bytes)
            .sum();
    }

    /// Applies a pre-reserved single-entry re-comparison update to `self` without ever dropping
    /// the entry's lease before insertion, while accounting for old+new overlap peak, `Vec` growth
    /// capacity, and deletion release (B-A5-R1-02).
    ///
    /// On budget failure (e.g. `Vec` growth reservation denied), leaves `self.entries` and
    /// `self.summary` completely intact.
    pub fn apply_single_entry_update(
        &mut self,
        relative_path: &str,
        update: Option<LeasedFolderEntry>,
        budget: &dyn FolderMemoryBudget,
    ) -> Result<(), FolderCompareError> {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.relative_path == relative_path)
        {
            if let Some(new_leased) = update {
                // Both old entry's lease (in `self.retained_leases`) and `new_leased.lease`
                // remain live simultaneously across replacement, covering the overlap peak.
                reserve_retained_slots(&mut self.retained_leases, 1, budget)?;
                let old_entry = std::mem::replace(&mut self.entries[pos], new_leased.entry);
                self.retained_leases.push_reserved(new_leased.lease);
                drop(old_entry);
            } else {
                self.entries.remove(pos);
            }
            self.reconcile_retained_leases();
            self.summary = summarize_entries(&self.entries);
            return Ok(());
        }

        if let Some(new_leased) = update {
            // Pre-reserve Vec growth capacity BEFORE pushing if reallocation will occur.
            let growth_lease = if self.entries.len() == self.entries.capacity() {
                let current_cap = self.entries.capacity();
                let next_cap = if current_cap == 0 {
                    4
                } else {
                    current_cap.checked_mul(2).ok_or_else(|| {
                        FolderCompareError::MemoryBudgetExceeded(
                            "entry vector capacity overflow on single-entry insert".to_owned(),
                        )
                    })?
                };
                // Reserve the full new backing array size BEFORE reallocating so the
                // old+new simultaneous peak during Vec::push reallocation is covered.
                let realloc_peak_bytes = next_cap
                    .checked_mul(std::mem::size_of::<FolderCompareEntry>())
                    .ok_or_else(|| {
                        FolderCompareError::MemoryBudgetExceeded(
                            "entry vector byte size overflow on single-entry insert".to_owned(),
                        )
                    })?;
                let lease = budget.try_reserve(realloc_peak_bytes).ok_or_else(|| {
                    FolderCompareError::MemoryBudgetExceeded(
                        "insufficient memory budget to grow entry list for single-entry refresh"
                            .to_owned(),
                    )
                })?;
                Some(lease)
            } else {
                None
            };
            reserve_retained_slots(
                &mut self.retained_leases,
                1 + usize::from(growth_lease.is_some()),
                budget,
            )?;
            if let Some(lease) = &growth_lease {
                let capacity = lease.bytes() / std::mem::size_of::<FolderCompareEntry>();
                self.entries
                    .try_reserve_exact(capacity - self.entries.len())
                    .map_err(|_| {
                        FolderCompareError::MemoryBudgetExceeded(
                            "unable to grow entry array".to_owned(),
                        )
                    })?;
            }
            self.entries.push(new_leased.entry);
            self.retained_leases.push_reserved(new_leased.lease);
            if let Some(gl) = growth_lease {
                self.retained_leases.push_reserved(gl);
            }
            self.reconcile_retained_leases();
            self.summary = summarize_entries(&self.entries);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum FolderCompareError {
    SameRoot,
    NestedRoots,
    LeftRootInvalid(String),
    RightRootInvalid(String),
    InvalidRelativePath(String),
    MemoryBudgetExceeded(String),
    PlanLimitExceeded(usize),
    Io(io::Error),
}

impl fmt::Display for FolderCompareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SameRoot => f.write_str("left and right folders refer to the same directory"),
            Self::NestedRoots => {
                f.write_str("left and right folders overlap in a parent/child relationship")
            }
            Self::LeftRootInvalid(msg) => write!(f, "invalid left root directory: {msg}"),
            Self::RightRootInvalid(msg) => write!(f, "invalid right root directory: {msg}"),
            Self::InvalidRelativePath(msg) => write!(f, "invalid relative path: {msg}"),
            Self::MemoryBudgetExceeded(msg) => write!(f, "memory budget exceeded: {msg}"),
            Self::PlanLimitExceeded(limit) => {
                write!(f, "copy plan item limit exceeded (max {limit})")
            }
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for FolderCompareError {}

// ============================================================================
// Root validation & path / filename safety helpers (A-5 §7.1)
// ============================================================================

pub type VerifiedRoots = (SafeDir, (u64, u64), SafeDir, (u64, u64));

/// Opens both root directories using `SafeDir::open_root` (`O_DIRECTORY | O_NOFOLLOW`) and
/// rejects identical or parent/child overlapping roots strictly via OS `(dev, ino)` identity
/// traversal (never relying solely on string path comparison or `canonicalize`).
pub fn verify_distinct_non_overlapping_roots(
    left_root: &Path,
    right_root: &Path,
) -> Result<VerifiedRoots, FolderCompareError> {
    let left_dir = SafeDir::open_root(left_root)
        .map_err(|e| FolderCompareError::LeftRootInvalid(e.to_string()))?;
    let right_dir = SafeDir::open_root(right_root)
        .map_err(|e| FolderCompareError::RightRootInvalid(e.to_string()))?;
    let left_id = left_dir
        .identity()
        .map_err(|e| FolderCompareError::LeftRootInvalid(e.to_string()))?;
    let right_id = right_dir
        .identity()
        .map_err(|e| FolderCompareError::RightRootInvalid(e.to_string()))?;

    if left_id == right_id {
        return Err(FolderCompareError::SameRoot);
    }
    if is_ancestor_by_fd(&left_dir, left_id, right_id)?
        || is_ancestor_by_fd(&right_dir, right_id, left_id)?
    {
        return Err(FolderCompareError::NestedRoots);
    }
    Ok((left_dir, left_id, right_dir, right_id))
}

fn is_ancestor_by_fd(
    start: &SafeDir,
    start_id: (u64, u64),
    target_id: (u64, u64),
) -> Result<bool, FolderCompareError> {
    let mut cur_id = start_id;
    let mut cur = match start.open_parent_dir() {
        Ok(p) => p,
        Err(_) => return Ok(false),
    };
    for _ in 0..MAX_ANCESTOR_STEPS {
        let next_id = cur.identity().map_err(FolderCompareError::Io)?;
        if next_id == target_id {
            return Ok(true);
        }
        if next_id == cur_id {
            // Reached filesystem root (`/`)
            break;
        }
        cur_id = next_id;
        match cur.open_parent_dir() {
            Ok(parent) => cur = parent,
            Err(_) => break,
        }
    }
    Ok(false)
}

/// Validates that a relative path consists strictly of normal segments (no `..`, `.`, leading `/`,
/// drive prefixes, backslashes, or NUL bytes).
pub fn validate_relative_path(rel: &str) -> Result<Vec<String>, FolderCompareError> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') {
        return Err(FolderCompareError::InvalidRelativePath(
            "empty, NUL, or backslash in relative path".to_owned(),
        ));
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(FolderCompareError::InvalidRelativePath(
            "absolute path not allowed".to_owned(),
        ));
    }
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    FolderCompareError::InvalidRelativePath("non-UTF-8 path segment".to_owned())
                })?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(FolderCompareError::InvalidRelativePath(
                        "invalid segment".to_owned(),
                    ));
                }
                parts.push(s.to_owned());
            }
            _ => {
                return Err(FolderCompareError::InvalidRelativePath(
                    "non-normal path component".to_owned(),
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(FolderCompareError::InvalidRelativePath(
            "no path segments".to_owned(),
        ));
    }
    Ok(parts)
}

/// Detects Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`,
/// including with extensions) and trailing dots/spaces (A-1 security.md #11 / A-5 §7.1).
pub fn is_reserved_or_unsafe_filename(name: &str) -> bool {
    if name.is_empty() || name.ends_with('.') || name.ends_with(' ') {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Computes a conservative collision key folding ASCII case and common Unicode NFC/NFD
/// equivalents (Japanese kana voiced/semi-voiced combining marks U+3099/U+309A and Latin
/// combining acute/grave/diaeresis/circumflex/tilde) without modifying the actual filename.
pub fn filename_collision_key(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars().peekable();
    while let Some(ch) = chars.next() {
        let lower = ch.to_ascii_lowercase();
        if let Some(&next) = chars.peek()
            && let Some(composed) = compose_common_pair(lower, next)
        {
            chars.next();
            out.push(composed);
            continue;
        }
        out.push(lower);
    }
    out
}

fn compose_common_pair(base: char, comb: char) -> Option<char> {
    match comb {
        '\u{3099}' => {
            // Combining katakana-hiragana voiced sound mark (dakuten)
            let b = base as u32;
            match base {
                'か' | 'き' | 'く' | 'け' | 'こ' | 'さ' | 'し' | 'す' | 'せ' | 'そ' | 'た'
                | 'ち' | 'つ' | 'て' | 'と' | 'は' | 'ひ' | 'ふ' | 'へ' | 'ほ' | 'カ' | 'キ'
                | 'ク' | 'ケ' | 'コ' | 'サ' | 'シ' | 'ス' | 'セ' | 'ソ' | 'タ' | 'チ' | 'ツ'
                | 'テ' | 'ト' | 'ハ' | 'ヒ' | 'フ' | 'ヘ' | 'ホ' => char::from_u32(b + 1),
                'う' => Some('ゔ'),
                'ウ' => Some('ヴ'),
                _ => None,
            }
        }
        '\u{309A}' => {
            // Combining katakana-hiragana semi-voiced sound mark (handakuten)
            let b = base as u32;
            match base {
                'は' | 'ひ' | 'ふ' | 'へ' | 'ほ' | 'ハ' | 'ヒ' | 'フ' | 'ヘ' | 'ホ' => {
                    char::from_u32(b + 2)
                }
                _ => None,
            }
        }
        '\u{0301}' => match base {
            'a' => Some('á'),
            'e' => Some('é'),
            'i' => Some('í'),
            'o' => Some('ó'),
            'u' => Some('ú'),
            _ => None,
        },
        '\u{0300}' => match base {
            'a' => Some('à'),
            'e' => Some('è'),
            'i' => Some('ì'),
            'o' => Some('ò'),
            'u' => Some('ù'),
            _ => None,
        },
        '\u{0308}' => match base {
            'a' => Some('ä'),
            'e' => Some('ë'),
            'i' => Some('ï'),
            'o' => Some('ö'),
            'u' => Some('ü'),
            _ => None,
        },
        _ => None,
    }
}

fn simple_glob_match(pattern: &str, text: &str) -> bool {
    if cfg!(windows) {
        // File names ignore case there.
        return glob_match(&pattern.to_lowercase(), &text.to_lowercase());
    }
    glob_match(pattern, text)
}

fn glob_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 2 && parts[0].is_empty() {
        return text.ends_with(parts[1]);
    }
    if parts.len() == 2 && parts[1].is_empty() {
        return text.starts_with(parts[0]);
    }
    let mut rest = text;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            if let Some(after) = rest.strip_prefix(part) {
                rest = after;
            } else {
                return false;
            }
        } else if idx == parts.len() - 1 {
            return rest.ends_with(part);
        } else if let Some(pos) = rest.find(part) {
            rest = &rest[pos + part.len()..];
        } else {
            return false;
        }
    }
    true
}

// ============================================================================
// Folder comparison engine (A-5 §4)
// ============================================================================

#[derive(Clone, Debug)]
pub struct FolderProgress {
    pub scanned: usize,
    pub compared: usize,
    pub current_path: String,
}

/// Runs a full folder comparison between `left_root` and `right_root` under `config`,
/// obeying `cancel` (`AtomicBool`) and hard depth/entry/metadata limits.
pub fn compare_folders(
    left_root: &Path,
    right_root: &Path,
    config: &FolderCompareConfig,
    cancel: &AtomicBool,
    on_progress: impl FnMut(&FolderProgress),
) -> Result<FolderCompareResult, FolderCompareError> {
    compare_folders_with_budget(
        left_root,
        right_root,
        config,
        &UnlimitedFolderBudget,
        cancel,
        on_progress,
    )
}

/// Runs a full folder comparison enforcing pre-allocation reservations against `budget` (B-A5-02).
/// All entry vectors, metadata strings, visited sets, and text decode buffers are reserved BEFORE
/// allocation; retained leases live inside the returned [`FolderCompareResult`].
pub fn compare_folders_with_budget(
    left_root: &Path,
    right_root: &Path,
    config: &FolderCompareConfig,
    budget: &dyn FolderMemoryBudget,
    cancel: &AtomicBool,
    on_progress: impl FnMut(&FolderProgress),
) -> Result<FolderCompareResult, FolderCompareError> {
    compare_folders_with_budget_and_mount_probe(
        left_root,
        right_root,
        config,
        budget,
        &crate::OsMountProbe,
        cancel,
        on_progress,
    )
}

pub fn compare_folders_with_budget_and_mount_probe(
    left_root: &Path,
    right_root: &Path,
    config: &FolderCompareConfig,
    budget: &dyn FolderMemoryBudget,
    mount_probe: &dyn crate::MountProbe,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(&FolderProgress),
) -> Result<FolderCompareResult, FolderCompareError> {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    for root in [left_root, right_root] {
        crate::mount::refuse_known_network(root).map_err(FolderCompareError::Io)?;
    }
    let (left_dir, left_root_id, right_dir, right_root_id) =
        verify_distinct_non_overlapping_roots(left_root, right_root)?;

    // Reserve baseline streaming buffers & initial walk structures BEFORE traversal.
    let _work_lease = budget
        .try_reserve(STREAM_BUFFER_BYTES * 2 + 4096)
        .ok_or_else(|| {
            FolderCompareError::MemoryBudgetExceeded(
                "insufficient memory budget to start folder comparison".to_owned(),
            )
        })?;

    let owner_bytes = shared_value_bytes::<FolderCompareResult>()
        .checked_add(left_root.as_os_str().len())
        .and_then(|n| n.checked_add(right_root.as_os_str().len()))
        .and_then(|n| {
            n.checked_add(
                config
                    .exclude
                    .patterns
                    .len()
                    .checked_mul(std::mem::size_of::<String>())?,
            )
        })
        .and_then(|n| {
            config
                .exclude
                .patterns
                .iter()
                .try_fold(n, |n, pattern| n.checked_add(pattern.len()))
        });
    let owner_lease = reserve_owner(owner_bytes, budget)?;
    let mut ctx = WalkContext {
        config,
        budget,
        cancel,
        entries: Vec::new(),
        metadata_bytes: 0,
        reserved_entry_bytes: 0,
        entry_heap_bytes: 0,
        retained_leases: RetainedLeases::default(),
        visited_left: HashSet::new(),
        visited_right: HashSet::new(),
        cancelled: false,
        partial: false,
        limit_reason: None,
        scanned: 0,
        compared: 0,
        left_root: left_root.to_path_buf(),
        right_root: right_root.to_path_buf(),
        net_left: crate::mount::network_mount_points_under(left_root),
        net_right: crate::mount::network_mount_points_under(right_root),
    };
    ctx.visited_left.insert(left_root_id);
    ctx.visited_right.insert(right_root_id);

    walk_dir_pair(
        Some(&left_dir),
        Some(&right_dir),
        "",
        0,
        &mut ctx,
        &mut on_progress,
    );

    let left_mount = std::sync::Arc::new(
        mount_probe
            .probe_path(left_root)
            .unwrap_or_else(|_| crate::MountIdentity::unknown()),
    );
    let right_mount = std::sync::Arc::new(
        mount_probe
            .probe_path(right_root)
            .unwrap_or_else(|_| crate::MountIdentity::unknown()),
    );
    let summary = summarize_entries(&ctx.entries);
    let mut result = FolderCompareResult {
        left_root: left_root.to_path_buf(),
        right_root: right_root.to_path_buf(),
        left_root_id,
        right_root_id,
        left_mount,
        right_mount,
        config: config.clone(),
        entries: ctx.entries,
        summary,
        cancelled: ctx.cancelled,
        partial: ctx.partial,
        limit_reason: ctx.limit_reason,
        metadata_bytes_used: ctx.metadata_bytes,
        retained_leases: ctx.retained_leases,
        owner_lease,
    };
    result
        .retained_leases
        .reconcile(result.entries_payload_bytes());
    Ok(result)
}

/// Re-compares a single relative path entry between `left_root` and `right_root`
/// (used after saving a file from a file diff tab or completing a safe copy).
pub fn compare_single_relative_path(
    left_root: &Path,
    right_root: &Path,
    relative_path: &str,
    config: &FolderCompareConfig,
    cancel: &AtomicBool,
) -> Result<Option<FolderCompareEntry>, FolderCompareError> {
    compare_single_relative_path_with_budget(
        left_root,
        right_root,
        relative_path,
        config,
        &UnlimitedFolderBudget,
        cancel,
    )
}

/// Budget-governed single relative path re-comparison returning an owned entry paired with its
/// pre-reserved [`FolderMemoryLease`] (B-A5-R1-02).
///
/// Reserves BOTH working memory AND the worst-case entry footprint BEFORE allocating the entry,
/// fails closed without creating an unreserved entry on budget exhaustion, and shrinks the
/// retained lease in place to the entry's exact footprint on success.
pub fn compare_single_relative_path_leased_with_budget(
    left_root: &Path,
    right_root: &Path,
    relative_path: &str,
    config: &FolderCompareConfig,
    budget: &dyn FolderMemoryBudget,
    cancel: &AtomicBool,
) -> Result<Option<LeasedFolderEntry>, FolderCompareError> {
    let _work_lease = budget.try_reserve(STREAM_BUFFER_BYTES * 2).ok_or_else(|| {
        FolderCompareError::MemoryBudgetExceeded(
            "insufficient memory budget for single entry re-comparison".to_owned(),
        )
    })?;
    let entry_worst_bytes = estimate_single_entry_worst_case_bytes(relative_path.len())
        .ok_or_else(|| {
            FolderCompareError::MemoryBudgetExceeded(
                "single entry memory estimate overflow".to_owned(),
            )
        })?;
    let mut entry_lease = budget.try_reserve(entry_worst_bytes).ok_or_else(|| {
        FolderCompareError::MemoryBudgetExceeded(
            "insufficient memory budget to reserve refreshed entry".to_owned(),
        )
    })?;

    let segments = validate_relative_path(relative_path)?;
    let (left_dir, _, right_dir, _) = verify_distinct_non_overlapping_roots(left_root, right_root)?;
    let (file_name, parent_segs) = segments.split_last().expect("validated non-empty");
    let left_parent = open_relative_dir(&left_dir, parent_segs).ok();
    let right_parent = open_relative_dir(&right_dir, parent_segs).ok();

    let left_meta = left_parent
        .as_ref()
        .and_then(|d| d.stat_entry(OsStr::new(file_name)).ok());
    let right_meta = right_parent
        .as_ref()
        .and_then(|d| d.stat_entry(OsStr::new(file_name)).ok());

    if left_meta.is_none() && right_meta.is_none() {
        return Ok(None);
    }

    let mut entry = if config.exclude.is_excluded(file_name, relative_path) {
        FolderCompareEntry {
            relative_path: relative_path.to_owned(),
            status: FolderEntryStatus::Excluded,
            basis: ComparisonBasis::NotCompared,
            left: left_meta.map(SideEntryInfo::from_meta),
            right: right_meta.map(SideEntryInfo::from_meta),
            is_binary: false,
            detail: Some("excluded by pattern".to_owned()),
        }
    } else {
        compare_entry_pair(
            left_parent.as_ref(),
            right_parent.as_ref(),
            OsStr::new(file_name),
            relative_path,
            left_meta,
            right_meta,
            config,
            budget,
            cancel,
        )
    };
    if let Some(detail) = entry.detail.take() {
        entry.detail = Some(truncate_utf8_to_max_bytes(detail, MAX_ENTRY_DETAIL_BYTES));
    }
    entry_lease.shrink_to(entry.estimated_memory_bytes().max(64));
    Ok(Some(LeasedFolderEntry {
        entry,
        lease: entry_lease,
    }))
}

/// Budget-governed single relative path re-comparison (legacy convenience wrapper).
pub fn compare_single_relative_path_with_budget(
    left_root: &Path,
    right_root: &Path,
    relative_path: &str,
    config: &FolderCompareConfig,
    budget: &dyn FolderMemoryBudget,
    cancel: &AtomicBool,
) -> Result<Option<FolderCompareEntry>, FolderCompareError> {
    Ok(compare_single_relative_path_leased_with_budget(
        left_root,
        right_root,
        relative_path,
        config,
        budget,
        cancel,
    )?
    .map(|leased| leased.entry))
}

struct WalkContext<'a> {
    config: &'a FolderCompareConfig,
    budget: &'a dyn FolderMemoryBudget,
    cancel: &'a AtomicBool,
    entries: Vec<FolderCompareEntry>,
    metadata_bytes: usize,
    reserved_entry_bytes: usize,
    entry_heap_bytes: usize,
    retained_leases: RetainedLeases,
    visited_left: HashSet<(u64, u64)>,
    visited_right: HashSet<(u64, u64)>,
    cancelled: bool,
    partial: bool,
    limit_reason: Option<FolderLimitReason>,
    scanned: usize,
    compared: usize,
    /// Phase 8-6-NAS-FREEZE: roots and the network mount points below them;
    /// a subdirectory under one of them is never opened.
    left_root: std::path::PathBuf,
    right_root: std::path::PathBuf,
    net_left: Vec<std::path::PathBuf>,
    net_right: Vec<std::path::PathBuf>,
}

impl WalkContext<'_> {
    fn left_is_network(&self, rel_path: &str) -> bool {
        crate::mount::is_under_any(&self.left_root.join(rel_path), &self.net_left)
    }

    fn right_is_network(&self, rel_path: &str) -> bool {
        crate::mount::is_under_any(&self.right_root.join(rel_path), &self.net_right)
    }

    fn check_cancelled(&mut self) -> bool {
        if self.cancel.load(Ordering::Relaxed) {
            self.cancelled = true;
            true
        } else {
            false
        }
    }

    fn push_entry(&mut self, entry: FolderCompareEntry) -> bool {
        // Account for entry struct, String capacities, and Vec growth headroom (2x amortised).
        let est = entry.estimated_memory_bytes().saturating_mul(2);
        if self.entries.len() >= self.config.limits.max_entries {
            self.partial = true;
            self.limit_reason
                .get_or_insert(FolderLimitReason::MaxEntries);
            return false;
        }
        let Some(next_meta) = self.metadata_bytes.checked_add(est) else {
            self.partial = true;
            self.limit_reason
                .get_or_insert(FolderLimitReason::MemoryBudgetExceeded);
            return false;
        };
        if next_meta > self.config.limits.max_metadata_bytes {
            self.partial = true;
            self.limit_reason
                .get_or_insert(FolderLimitReason::MaxMetadataBytes);
            return false;
        }
        let prepared = (|| {
            let growth = vector_growth(&self.entries)?;
            let heap = self.entry_heap_bytes.checked_add(
                entry.estimated_memory_bytes() - std::mem::size_of::<FolderCompareEntry>(),
            )?;
            let peak = peak_for_push(&self.entries, heap, growth)?;
            if peak > self.reserved_entry_bytes {
                let needed = peak - self.reserved_entry_bytes;
                let lease = self
                    .budget
                    .try_reserve(needed.max(16 * 1024))
                    .or_else(|| self.budget.try_reserve(needed))?;
                let reserved = self.reserved_entry_bytes.checked_add(lease.bytes())?;
                self.retained_leases.reserve_slots(1, self.budget)?;
                self.reserved_entry_bytes = reserved;
                self.retained_leases.push_reserved(lease);
            }
            if growth != 0 {
                self.entries
                    .try_reserve_exact(growth - self.entries.len())
                    .ok()?;
            }
            Some(heap)
        })();
        let Some(heap) = prepared else {
            self.partial = true;
            self.limit_reason
                .get_or_insert(FolderLimitReason::MemoryBudgetExceeded);
            return false;
        };
        self.entry_heap_bytes = heap;
        self.metadata_bytes = next_meta;
        self.entries.push(entry);
        true
    }
}

/// The left folder's names by their lower-case form, for those the right folder does not list in
/// the same spelling. On Windows `Readme.md` and `README.md` are one file and are compared as one.
fn names_to_pair(
    left: &BTreeMap<std::ffi::OsString, (Option<DirEntryKind>, Option<DirEntryKind>)>,
    right: &BTreeMap<std::ffi::OsString, DirEntryKind>,
) -> HashMap<String, std::ffi::OsString> {
    if !cfg!(windows) {
        return HashMap::new();
    }
    left.keys()
        .filter(|name| !right.contains_key(*name))
        .map(|name| (name.to_string_lossy().to_lowercase(), name.clone()))
        .collect()
}

fn walk_dir_pair(
    left_dir: Option<&SafeDir>,
    right_dir: Option<&SafeDir>,
    rel_prefix: &str,
    depth: usize,
    ctx: &mut WalkContext<'_>,
    on_progress: &mut impl FnMut(&FolderProgress),
) {
    if ctx.check_cancelled() || ctx.partial {
        return;
    }

    let left_map = match left_dir {
        Some(d) => match d.read_entries() {
            Ok(list) => Some(
                list.into_iter()
                    .collect::<BTreeMap<std::ffi::OsString, DirEntryKind>>(),
            ),
            Err(err) => {
                if !rel_prefix.is_empty() {
                    ctx.push_entry(FolderCompareEntry {
                        relative_path: rel_prefix.to_owned(),
                        status: FolderEntryStatus::Unreadable,
                        basis: ComparisonBasis::NotCompared,
                        left: None,
                        right: None,
                        is_binary: false,
                        detail: Some(format!("left unreadable: {err}")),
                    });
                }
                return;
            }
        },
        None => None,
    };

    let right_map = match right_dir {
        Some(d) => match d.read_entries() {
            Ok(list) => Some(
                list.into_iter()
                    .collect::<BTreeMap<std::ffi::OsString, DirEntryKind>>(),
            ),
            Err(err) => {
                if !rel_prefix.is_empty() {
                    ctx.push_entry(FolderCompareEntry {
                        relative_path: rel_prefix.to_owned(),
                        status: FolderEntryStatus::Unreadable,
                        basis: ComparisonBasis::NotCompared,
                        left: None,
                        right: None,
                        is_binary: false,
                        detail: Some(format!("right unreadable: {err}")),
                    });
                }
                return;
            }
        },
        None => None,
    };

    let mut all_names: BTreeMap<std::ffi::OsString, (Option<DirEntryKind>, Option<DirEntryKind>)> =
        BTreeMap::new();
    if let Some(lm) = left_map {
        for (k, v) in lm {
            all_names.entry(k).or_insert((None, None)).0 = Some(v);
        }
    }
    if let Some(rm) = right_map {
        let mut pairs = names_to_pair(&all_names, &rm);
        for (k, v) in rm {
            let mut k = k;
            if !pairs.is_empty()
                && !all_names.contains_key(&k)
                && let Some(left) = pairs.remove(&k.to_string_lossy().to_lowercase())
                // The file system decides whether both names mean one file: its case rule is not
                // Rust's, and a folder can be set to tell upper and lower case apart.
                && right_dir.is_some_and(|d| {
                    let id = |name: &OsStr| d.stat_entry(name).ok().map(|m| (m.dev, m.ino));
                    id(&left).is_some_and(|left| Some(left) == id(&k))
                })
            {
                k = left;
            }
            all_names.entry(k).or_insert((None, None)).1 = Some(v);
        }
    }

    for (os_name, (lk, rk)) in all_names {
        if ctx.check_cancelled() || ctx.partial {
            return;
        }
        let Some(name_str) = os_name.to_str() else {
            let rel = if rel_prefix.is_empty() {
                os_name.to_string_lossy().into_owned()
            } else {
                format!("{rel_prefix}/{}", os_name.to_string_lossy())
            };
            ctx.push_entry(FolderCompareEntry {
                relative_path: rel,
                status: FolderEntryStatus::Unreadable,
                basis: ComparisonBasis::NotCompared,
                left: None,
                right: None,
                is_binary: false,
                detail: Some("non-UTF-8 filename".to_owned()),
            });
            continue;
        };

        let rel_path = if rel_prefix.is_empty() {
            name_str.to_owned()
        } else {
            format!("{rel_prefix}/{name_str}")
        };

        ctx.scanned += 1;
        if ctx.scanned.is_multiple_of(256) {
            on_progress(&FolderProgress {
                scanned: ctx.scanned,
                compared: ctx.compared,
                current_path: rel_path.clone(),
            });
        }

        // Phase 8-6-NAS-FREEZE: an entry that is (or is under) a share mounted
        // below a local root is listed without any stat on either side, and it
        // is never entered.
        if (lk.is_some() && ctx.left_is_network(&rel_path))
            || (rk.is_some() && ctx.right_is_network(&rel_path))
        {
            ctx.push_entry(FolderCompareEntry {
                relative_path: rel_path,
                status: FolderEntryStatus::Excluded,
                basis: ComparisonBasis::NotCompared,
                left: None,
                right: None,
                is_binary: false,
                detail: Some("network location (not supported)".to_owned()),
            });
            continue;
        }

        // Exclude patterns / hidden files
        if ctx.config.exclude.is_excluded(name_str, &rel_path) {
            ctx.push_entry(FolderCompareEntry {
                relative_path: rel_path,
                status: FolderEntryStatus::Excluded,
                basis: ComparisonBasis::NotCompared,
                left: lk.and_then(|_| {
                    left_dir
                        .and_then(|d| d.stat_entry(&os_name).ok())
                        .map(SideEntryInfo::from_meta)
                }),
                right: rk.and_then(|_| {
                    right_dir
                        .and_then(|d| d.stat_entry(&os_name).ok())
                        .map(SideEntryInfo::from_meta)
                }),
                is_binary: false,
                detail: Some("excluded".to_owned()),
            });
            continue;
        }

        // Symlinks and special files are NEVER followed and are classified as Excluded.
        if matches!(lk, Some(DirEntryKind::Symlink | DirEntryKind::Special))
            || matches!(rk, Some(DirEntryKind::Symlink | DirEntryKind::Special))
        {
            let detail = if matches!(lk, Some(DirEntryKind::Symlink))
                || matches!(rk, Some(DirEntryKind::Symlink))
            {
                "symbolic link (not followed)"
            } else {
                "special file (FIFO/socket/device)"
            };
            ctx.push_entry(FolderCompareEntry {
                relative_path: rel_path,
                status: FolderEntryStatus::Excluded,
                basis: ComparisonBasis::NotCompared,
                left: lk.and_then(|_| {
                    left_dir
                        .and_then(|d| d.stat_entry(&os_name).ok())
                        .map(SideEntryInfo::from_meta)
                }),
                right: rk.and_then(|_| {
                    right_dir
                        .and_then(|d| d.stat_entry(&os_name).ok())
                        .map(SideEntryInfo::from_meta)
                }),
                is_binary: false,
                detail: Some(detail.to_owned()),
            });
            continue;
        }

        let left_meta = match (left_dir, lk) {
            (Some(d), Some(_)) => match d.stat_entry(&os_name) {
                Ok(m) => Some(m),
                Err(err) => {
                    ctx.push_entry(FolderCompareEntry {
                        relative_path: rel_path,
                        status: FolderEntryStatus::Unreadable,
                        basis: ComparisonBasis::NotCompared,
                        left: None,
                        right: rk.and_then(|_| {
                            right_dir
                                .and_then(|rd| rd.stat_entry(&os_name).ok())
                                .map(SideEntryInfo::from_meta)
                        }),
                        is_binary: false,
                        detail: Some(format!("left stat error: {err}")),
                    });
                    continue;
                }
            },
            _ => None,
        };
        let right_meta = match (right_dir, rk) {
            (Some(d), Some(_)) => match d.stat_entry(&os_name) {
                Ok(m) => Some(m),
                Err(err) => {
                    ctx.push_entry(FolderCompareEntry {
                        relative_path: rel_path,
                        status: FolderEntryStatus::Unreadable,
                        basis: ComparisonBasis::NotCompared,
                        left: left_meta.map(SideEntryInfo::from_meta),
                        right: None,
                        is_binary: false,
                        detail: Some(format!("right stat error: {err}")),
                    });
                    continue;
                }
            },
            _ => None,
        };

        // Directory handling & recursion
        let left_is_dir = left_meta.is_some_and(|m| m.kind == DirEntryKind::Dir);
        let right_is_dir = right_meta.is_some_and(|m| m.kind == DirEntryKind::Dir);

        if left_is_dir && right_is_dir {
            if !ctx.push_entry(FolderCompareEntry {
                relative_path: rel_path.clone(),
                status: FolderEntryStatus::Identical,
                basis: ComparisonBasis::DirectoryEntry,
                left: left_meta.map(SideEntryInfo::from_meta),
                right: right_meta.map(SideEntryInfo::from_meta),
                is_binary: false,
                detail: None,
            }) {
                return;
            }
            if ctx.config.recursive {
                if depth + 1 > ctx.config.limits.max_depth {
                    ctx.partial = true;
                    ctx.limit_reason.get_or_insert(FolderLimitReason::MaxDepth);
                    return;
                }
                let l_net = ctx.left_is_network(&rel_path);
                let r_net = ctx.right_is_network(&rel_path);
                let l_sub = left_dir
                    .filter(|_| !l_net)
                    .and_then(|d| d.open_subdir(&os_name).ok());
                let r_sub = right_dir
                    .filter(|_| !r_net)
                    .and_then(|d| d.open_subdir(&os_name).ok());
                match (l_sub, r_sub) {
                    (Some(ls), Some(rs)) => {
                        let lid = ls.identity().ok();
                        let rid = rs.identity().ok();
                        let l_new = lid.is_some_and(|id| ctx.visited_left.insert(id));
                        let r_new = rid.is_some_and(|id| ctx.visited_right.insert(id));
                        if l_new && r_new {
                            walk_dir_pair(
                                Some(&ls),
                                Some(&rs),
                                &rel_path,
                                depth + 1,
                                ctx,
                                on_progress,
                            );
                        } else {
                            ctx.push_entry(FolderCompareEntry {
                                relative_path: rel_path,
                                status: FolderEntryStatus::Excluded,
                                basis: ComparisonBasis::NotCompared,
                                left: left_meta.map(SideEntryInfo::from_meta),
                                right: right_meta.map(SideEntryInfo::from_meta),
                                is_binary: false,
                                detail: Some("directory cycle detected".to_owned()),
                            });
                        }
                    }
                    _ => {
                        ctx.push_entry(FolderCompareEntry {
                            relative_path: rel_path,
                            status: FolderEntryStatus::Unreadable,
                            basis: ComparisonBasis::NotCompared,
                            left: left_meta.map(SideEntryInfo::from_meta),
                            right: right_meta.map(SideEntryInfo::from_meta),
                            is_binary: false,
                            detail: Some("unable to open subdirectory".to_owned()),
                        });
                    }
                }
            }
            continue;
        }

        if left_is_dir && right_meta.is_none() {
            if !ctx.push_entry(FolderCompareEntry {
                relative_path: rel_path.clone(),
                status: FolderEntryStatus::LeftOnly,
                basis: ComparisonBasis::DirectoryEntry,
                left: left_meta.map(SideEntryInfo::from_meta),
                right: None,
                is_binary: false,
                detail: None,
            }) {
                return;
            }
            if ctx.config.recursive {
                if depth + 1 > ctx.config.limits.max_depth {
                    ctx.partial = true;
                    ctx.limit_reason.get_or_insert(FolderLimitReason::MaxDepth);
                    return;
                }
                let l_net = ctx.left_is_network(&rel_path);
                if let Some(ls) = left_dir
                    .filter(|_| !l_net)
                    .and_then(|d| d.open_subdir(&os_name).ok())
                    && ls
                        .identity()
                        .ok()
                        .is_some_and(|id| ctx.visited_left.insert(id))
                {
                    walk_dir_pair(Some(&ls), None, &rel_path, depth + 1, ctx, on_progress);
                }
            }
            continue;
        }

        if right_is_dir && left_meta.is_none() {
            if !ctx.push_entry(FolderCompareEntry {
                relative_path: rel_path.clone(),
                status: FolderEntryStatus::RightOnly,
                basis: ComparisonBasis::DirectoryEntry,
                left: None,
                right: right_meta.map(SideEntryInfo::from_meta),
                is_binary: false,
                detail: None,
            }) {
                return;
            }
            if ctx.config.recursive {
                if depth + 1 > ctx.config.limits.max_depth {
                    ctx.partial = true;
                    ctx.limit_reason.get_or_insert(FolderLimitReason::MaxDepth);
                    return;
                }
                let r_net = ctx.right_is_network(&rel_path);
                if let Some(rs) = right_dir
                    .filter(|_| !r_net)
                    .and_then(|d| d.open_subdir(&os_name).ok())
                    && rs
                        .identity()
                        .ok()
                        .is_some_and(|id| ctx.visited_right.insert(id))
                {
                    walk_dir_pair(None, Some(&rs), &rel_path, depth + 1, ctx, on_progress);
                }
            }
            continue;
        }

        let entry = compare_entry_pair(
            left_dir, right_dir, &os_name, &rel_path, left_meta, right_meta, ctx.config,
            ctx.budget, ctx.cancel,
        );
        ctx.compared += 1;
        if entry.status == FolderEntryStatus::Pending && ctx.cancel.load(Ordering::Relaxed) {
            ctx.cancelled = true;
        }
        if !ctx.push_entry(entry) {
            return;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compare_entry_pair(
    left_dir: Option<&SafeDir>,
    right_dir: Option<&SafeDir>,
    name: &OsStr,
    rel_path: &str,
    left_meta: Option<DirEntryMeta>,
    right_meta: Option<DirEntryMeta>,
    config: &FolderCompareConfig,
    budget: &dyn FolderMemoryBudget,
    cancel: &AtomicBool,
) -> FolderCompareEntry {
    match (left_meta, right_meta) {
        (Some(lm), None) => FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: FolderEntryStatus::LeftOnly,
            basis: ComparisonBasis::NotCompared,
            left: Some(SideEntryInfo::from_meta(lm)),
            right: None,
            is_binary: false,
            detail: None,
        },
        (None, Some(rm)) => FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: FolderEntryStatus::RightOnly,
            basis: ComparisonBasis::NotCompared,
            left: None,
            right: Some(SideEntryInfo::from_meta(rm)),
            is_binary: false,
            detail: None,
        },
        (None, None) => FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: FolderEntryStatus::Unreadable,
            basis: ComparisonBasis::NotCompared,
            left: None,
            right: None,
            is_binary: false,
            detail: Some("entry disappeared".to_owned()),
        },
        (Some(lm), Some(rm)) => {
            if lm.kind != rm.kind {
                return FolderCompareEntry {
                    relative_path: rel_path.to_owned(),
                    status: FolderEntryStatus::TypeMismatch,
                    basis: ComparisonBasis::NotCompared,
                    left: Some(SideEntryInfo::from_meta(lm)),
                    right: Some(SideEntryInfo::from_meta(rm)),
                    is_binary: false,
                    detail: Some("file vs directory mismatch".to_owned()),
                };
            }
            if lm.kind != DirEntryKind::File {
                return FolderCompareEntry {
                    relative_path: rel_path.to_owned(),
                    status: FolderEntryStatus::Excluded,
                    basis: ComparisonBasis::NotCompared,
                    left: Some(SideEntryInfo::from_meta(lm)),
                    right: Some(SideEntryInfo::from_meta(rm)),
                    is_binary: false,
                    detail: Some("non-regular entry".to_owned()),
                };
            }

            let l_info = SideEntryInfo::from_meta(lm);
            let r_info = SideEntryInfo::from_meta(rm);

            if cancel.load(Ordering::Relaxed) {
                return FolderCompareEntry {
                    relative_path: rel_path.to_owned(),
                    status: FolderEntryStatus::Pending,
                    basis: ComparisonBasis::NotCompared,
                    left: Some(l_info),
                    right: Some(r_info),
                    is_binary: false,
                    detail: Some("cancelled".to_owned()),
                };
            }

            match config.method {
                FolderCompareMethod::QuickSizeMtime => {
                    let same = lm.size == rm.size
                        && lm.mtime_sec == rm.mtime_sec
                        && lm.mtime_nsec == rm.mtime_nsec;
                    FolderCompareEntry {
                        relative_path: rel_path.to_owned(),
                        status: if same {
                            FolderEntryStatus::Identical
                        } else {
                            FolderEntryStatus::Different
                        },
                        basis: ComparisonBasis::QuickMetadataOnly,
                        left: Some(l_info),
                        right: Some(r_info),
                        is_binary: false,
                        detail: None,
                    }
                }
                FolderCompareMethod::ExactBytes => {
                    if lm.size != rm.size {
                        return FolderCompareEntry {
                            relative_path: rel_path.to_owned(),
                            status: FolderEntryStatus::Different,
                            basis: ComparisonBasis::ExactBytes,
                            left: Some(l_info),
                            right: Some(r_info),
                            is_binary: false,
                            detail: None,
                        };
                    }
                    compare_files_exact_bytes(
                        left_dir,
                        right_dir,
                        name,
                        rel_path,
                        l_info,
                        r_info,
                        ComparisonBasis::ExactBytes,
                        cancel,
                    )
                }
                FolderCompareMethod::Sha256 => {
                    if lm.size != rm.size {
                        return FolderCompareEntry {
                            relative_path: rel_path.to_owned(),
                            status: FolderEntryStatus::Different,
                            basis: ComparisonBasis::Sha256,
                            left: Some(l_info),
                            right: Some(r_info),
                            is_binary: false,
                            detail: None,
                        };
                    }
                    compare_files_sha256(
                        left_dir, right_dir, name, rel_path, l_info, r_info, cancel,
                    )
                }
                FolderCompareMethod::TextContent => compare_files_text(
                    left_dir, right_dir, name, rel_path, l_info, r_info, config, budget, cancel,
                ),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compare_files_exact_bytes(
    left_dir: Option<&SafeDir>,
    right_dir: Option<&SafeDir>,
    name: &OsStr,
    rel_path: &str,
    l_info: SideEntryInfo,
    r_info: SideEntryInfo,
    basis: ComparisonBasis,
    cancel: &AtomicBool,
) -> FolderCompareEntry {
    let (Some(ld), Some(rd)) = (left_dir, right_dir) else {
        return unreadable_entry(
            rel_path,
            Some(l_info),
            Some(r_info),
            "missing directory handle",
        );
    };
    let (mut lf, _) = match ld.open_file_nofollow(name) {
        Ok(v) => v,
        Err(e) => return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string()),
    };
    let (mut rf, _) = match rd.open_file_nofollow(name) {
        Ok(v) => v,
        Err(e) => return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string()),
    };

    let mut lb = vec![0u8; STREAM_BUFFER_BYTES];
    let mut rb = vec![0u8; STREAM_BUFFER_BYTES];
    let mut first_chunk = true;
    let mut is_binary = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return FolderCompareEntry {
                relative_path: rel_path.to_owned(),
                status: FolderEntryStatus::Pending,
                basis: ComparisonBasis::NotCompared,
                left: Some(l_info),
                right: Some(r_info),
                is_binary,
                detail: Some("cancelled".to_owned()),
            };
        }
        let ln = match read_full_or_eof(&mut lf, &mut lb) {
            Ok(n) => n,
            Err(e) => {
                return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string());
            }
        };
        let rn = match read_full_or_eof(&mut rf, &mut rb) {
            Ok(n) => n,
            Err(e) => {
                return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string());
            }
        };
        if first_chunk {
            first_chunk = false;
            is_binary = looks_binary_respecting_utf16_bom(&lb[..ln.min(BINARY_PROBE_BYTES)])
                || looks_binary_respecting_utf16_bom(&rb[..rn.min(BINARY_PROBE_BYTES)]);
        }
        if ln != rn || lb[..ln] != rb[..rn] {
            return FolderCompareEntry {
                relative_path: rel_path.to_owned(),
                status: FolderEntryStatus::Different,
                basis,
                left: Some(l_info),
                right: Some(r_info),
                is_binary,
                detail: None,
            };
        }
        if ln == 0 {
            break;
        }
    }
    FolderCompareEntry {
        relative_path: rel_path.to_owned(),
        status: FolderEntryStatus::Identical,
        basis,
        left: Some(l_info),
        right: Some(r_info),
        is_binary,
        detail: None,
    }
}

fn compare_files_sha256(
    left_dir: Option<&SafeDir>,
    right_dir: Option<&SafeDir>,
    name: &OsStr,
    rel_path: &str,
    l_info: SideEntryInfo,
    r_info: SideEntryInfo,
    cancel: &AtomicBool,
) -> FolderCompareEntry {
    let (Some(ld), Some(rd)) = (left_dir, right_dir) else {
        return unreadable_entry(
            rel_path,
            Some(l_info),
            Some(r_info),
            "missing directory handle",
        );
    };
    let (mut lf, _) = match ld.open_file_nofollow(name) {
        Ok(v) => v,
        Err(e) => return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string()),
    };
    let (mut rf, _) = match rd.open_file_nofollow(name) {
        Ok(v) => v,
        Err(e) => return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string()),
    };

    let (lh, lbin) = match sha256_reader_cancellable(&mut lf, cancel) {
        Ok(Some(v)) => v,
        Ok(None) => {
            return FolderCompareEntry {
                relative_path: rel_path.to_owned(),
                status: FolderEntryStatus::Pending,
                basis: ComparisonBasis::NotCompared,
                left: Some(l_info),
                right: Some(r_info),
                is_binary: false,
                detail: Some("cancelled".to_owned()),
            };
        }
        Err(e) => return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string()),
    };
    let (rh, rbin) = match sha256_reader_cancellable(&mut rf, cancel) {
        Ok(Some(v)) => v,
        Ok(None) => {
            return FolderCompareEntry {
                relative_path: rel_path.to_owned(),
                status: FolderEntryStatus::Pending,
                basis: ComparisonBasis::NotCompared,
                left: Some(l_info),
                right: Some(r_info),
                is_binary: lbin,
                detail: Some("cancelled".to_owned()),
            };
        }
        Err(e) => return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string()),
    };

    FolderCompareEntry {
        relative_path: rel_path.to_owned(),
        status: if lh == rh {
            FolderEntryStatus::Identical
        } else {
            FolderEntryStatus::Different
        },
        basis: ComparisonBasis::Sha256,
        left: Some(l_info),
        right: Some(r_info),
        is_binary: lbin || rbin,
        detail: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn compare_files_text(
    left_dir: Option<&SafeDir>,
    right_dir: Option<&SafeDir>,
    name: &OsStr,
    rel_path: &str,
    l_info: SideEntryInfo,
    r_info: SideEntryInfo,
    config: &FolderCompareConfig,
    budget: &dyn FolderMemoryBudget,
    cancel: &AtomicBool,
) -> FolderCompareEntry {
    // Files exceeding text_compare_max_bytes (default 64 MiB) safely fall back to streaming bytes.
    if l_info.size > config.limits.text_compare_max_bytes
        || r_info.size > config.limits.text_compare_max_bytes
    {
        if l_info.size != r_info.size {
            return FolderCompareEntry {
                relative_path: rel_path.to_owned(),
                status: FolderEntryStatus::Different,
                basis: ComparisonBasis::LargeFileByteFallback,
                left: Some(l_info),
                right: Some(r_info),
                is_binary: false,
                detail: Some("> 64 MiB: fell back to byte comparison".to_owned()),
            };
        }
        let mut entry = compare_files_exact_bytes(
            left_dir,
            right_dir,
            name,
            rel_path,
            l_info,
            r_info,
            ComparisonBasis::LargeFileByteFallback,
            cancel,
        );
        entry.detail = Some("> 64 MiB: fell back to byte comparison".to_owned());
        return entry;
    }

    // B-A5-02: Pre-reserve checked peak memory (both raw bytes + worst-case decoded UTF-8 +
    // boundary tables + streaming line normalization margin) BEFORE reading either file into memory.
    // On overflow or insufficient shared budget, fall back safely to 64 KiB streaming byte compare
    // with explicit `ComparisonBasis::BudgetByteFallback` (never misreported as logical text match).
    let Some(needed_bytes) = estimate_text_compare_peak_bytes(l_info.size, r_info.size) else {
        let mut entry = compare_files_exact_bytes(
            left_dir,
            right_dir,
            name,
            rel_path,
            l_info,
            r_info,
            ComparisonBasis::BudgetByteFallback,
            cancel,
        );
        entry.detail = Some("budget calculation overflow: fell back to byte comparison".to_owned());
        return entry;
    };
    let Some(_text_lease) = budget.try_reserve(needed_bytes) else {
        if l_info.size != r_info.size {
            return FolderCompareEntry {
                relative_path: rel_path.to_owned(),
                status: FolderEntryStatus::Different,
                basis: ComparisonBasis::BudgetByteFallback,
                left: Some(l_info),
                right: Some(r_info),
                is_binary: false,
                detail: Some("memory budget limit: fell back to byte comparison".to_owned()),
            };
        }
        let mut entry = compare_files_exact_bytes(
            left_dir,
            right_dir,
            name,
            rel_path,
            l_info,
            r_info,
            ComparisonBasis::BudgetByteFallback,
            cancel,
        );
        entry.detail = Some("memory budget limit: fell back to byte comparison".to_owned());
        return entry;
    };

    let (Some(ld), Some(rd)) = (left_dir, right_dir) else {
        return unreadable_entry(
            rel_path,
            Some(l_info),
            Some(r_info),
            "missing directory handle",
        );
    };

    let l_bytes = match ld
        .read_file_limited(name, l_info.size.min(config.limits.text_compare_max_bytes))
    {
        Ok((b, _)) => b,
        Err(SafeReadError::TooLarge) => {
            drop(_text_lease);
            let mut e = compare_files_exact_bytes(
                left_dir,
                right_dir,
                name,
                rel_path,
                l_info,
                r_info,
                ComparisonBasis::BudgetByteFallback,
                cancel,
            );
            e.detail = Some(
                "file grew past reserved text budget: fell back to byte comparison".to_owned(),
            );
            return e;
        }
        Err(e) => return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string()),
    };
    let r_bytes = match rd
        .read_file_limited(name, r_info.size.min(config.limits.text_compare_max_bytes))
    {
        Ok((b, _)) => b,
        Err(SafeReadError::TooLarge) => {
            drop(l_bytes);
            drop(_text_lease);
            let mut e = compare_files_exact_bytes(
                left_dir,
                right_dir,
                name,
                rel_path,
                l_info,
                r_info,
                ComparisonBasis::BudgetByteFallback,
                cancel,
            );
            e.detail = Some(
                "file grew past reserved text budget: fell back to byte comparison".to_owned(),
            );
            return e;
        }
        Err(e) => return unreadable_entry(rel_path, Some(l_info), Some(r_info), &e.to_string()),
    };

    if cancel.load(Ordering::Relaxed) {
        return FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: FolderEntryStatus::Pending,
            basis: ComparisonBasis::NotCompared,
            left: Some(l_info),
            right: Some(r_info),
            is_binary: false,
            detail: Some("cancelled".to_owned()),
        };
    }

    // Binary probe respecting UTF-16 BOM
    let l_bin =
        looks_binary_respecting_utf16_bom(&l_bytes[..l_bytes.len().min(BINARY_PROBE_BYTES)]);
    let r_bin =
        looks_binary_respecting_utf16_bom(&r_bytes[..r_bytes.len().min(BINARY_PROBE_BYTES)]);
    if l_bin || r_bin {
        let same = l_bytes == r_bytes;
        return FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: if same {
                FolderEntryStatus::Identical
            } else {
                FolderEntryStatus::Different
            },
            basis: ComparisonBasis::BinaryByteFallback,
            left: Some(l_info),
            right: Some(r_info),
            is_binary: true,
            detail: Some("binary file: compared as raw bytes".to_owned()),
        };
    }

    // Fast path: exact bytes identical
    if l_bytes == r_bytes {
        return FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: FolderEntryStatus::Identical,
            basis: ComparisonBasis::TextExactBytes,
            left: Some(l_info),
            right: Some(r_info),
            is_binary: false,
            detail: None,
        };
    }

    let l_dec = DecodedText::decode(l_bytes, None);
    let r_dec = DecodedText::decode(r_bytes, None);

    let opts = config.text_options;
    if !opts.ignore_encoding && l_dec.encoding() != r_dec.encoding() {
        return FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: FolderEntryStatus::Different,
            basis: ComparisonBasis::TextLogicalOnly,
            left: Some(l_info),
            right: Some(r_info),
            is_binary: false,
            detail: Some("encoding differs".to_owned()),
        };
    }
    if !opts.ignore_bom && l_dec.has_bom() != r_dec.has_bom() {
        return FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: FolderEntryStatus::Different,
            basis: ComparisonBasis::TextLogicalOnly,
            left: Some(l_info),
            right: Some(r_info),
            is_binary: false,
            detail: Some("BOM differs".to_owned()),
        };
    }
    if !opts.ignore_line_endings && l_dec.line_endings() != r_dec.line_endings() {
        return FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: FolderEntryStatus::Different,
            basis: ComparisonBasis::TextLogicalOnly,
            left: Some(l_info),
            right: Some(r_info),
            is_binary: false,
            detail: Some("line endings differ".to_owned()),
        };
    }

    match compare_normalized_lines_streaming(&l_dec.text(), &r_dec.text(), opts, cancel) {
        None => FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: FolderEntryStatus::Pending,
            basis: ComparisonBasis::NotCompared,
            left: Some(l_info),
            right: Some(r_info),
            is_binary: false,
            detail: Some("cancelled".to_owned()),
        },
        Some(logical_same) => FolderCompareEntry {
            relative_path: rel_path.to_owned(),
            status: if logical_same {
                FolderEntryStatus::Identical
            } else {
                FolderEntryStatus::Different
            },
            basis: ComparisonBasis::TextLogicalOnly,
            left: Some(l_info),
            right: Some(r_info),
            is_binary: false,
            detail: if logical_same {
                Some("logical text match (raw bytes differ)".to_owned())
            } else {
                None
            },
        },
    }
}

fn compare_normalized_lines_streaming(
    left: &str,
    right: &str,
    opts: FolderTextOptions,
    cancel: &AtomicBool,
) -> Option<bool> {
    let mut l_iter = left.split('\n');
    let mut r_iter = right.split('\n');
    let mut l_buf = String::new();
    let mut r_buf = String::new();
    let mut checked = 0usize;

    let next_norm = |iter: &mut std::str::Split<'_, char>, buf: &mut String| -> bool {
        for raw_line in iter.by_ref() {
            normalize_single_line_into(raw_line, opts, buf);
            if opts.ignore_blank_lines && buf.trim().is_empty() {
                continue;
            }
            return true;
        }
        false
    };

    loop {
        checked += 1;
        if checked.is_multiple_of(1024) && cancel.load(Ordering::Relaxed) {
            return None;
        }
        let has_l = next_norm(&mut l_iter, &mut l_buf);
        let has_r = next_norm(&mut r_iter, &mut r_buf);
        match (has_l, has_r) {
            (false, false) => return Some(true),
            (true, true) => {
                if l_buf != r_buf {
                    return Some(false);
                }
            }
            _ => return Some(false),
        }
    }
}

fn normalize_single_line_into(raw_line: &str, opts: FolderTextOptions, out: &mut String) {
    out.clear();
    let mut slice = if opts.ignore_line_endings {
        raw_line.trim_end_matches('\r')
    } else {
        raw_line
    };
    if opts.ignore_trailing_whitespace {
        slice = slice.trim_end_matches([' ', '\t']);
    }
    if opts.ignore_whitespace_changes {
        let mut in_ws = false;
        for ch in slice.chars() {
            if ch == ' ' || ch == '\t' {
                if !in_ws {
                    out.push(' ');
                    in_ws = true;
                }
            } else {
                if opts.ignore_case {
                    for lc in ch.to_lowercase() {
                        out.push(lc);
                    }
                } else {
                    out.push(ch);
                }
                in_ws = false;
            }
        }
    } else if opts.ignore_case {
        for ch in slice.chars() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    } else {
        out.push_str(slice);
    }
}

/// Checks if a byte prefix looks binary (contains NUL), while NOT misclassifying
/// UTF-16LE (`FF FE`) or UTF-16BE (`FE FF`) BOM-prefixed text files as binary (A-5 §4.2).
pub fn looks_binary_respecting_utf16_bom(prefix: &[u8]) -> bool {
    if prefix.len() >= 2
        && ((prefix[0] == 0xFF && prefix[1] == 0xFE) || (prefix[0] == 0xFE && prefix[1] == 0xFF))
    {
        return false;
    }
    prefix.contains(&0)
}

fn read_full_or_eof(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn sha256_reader_cancellable(
    file: &mut File,
    cancel: &AtomicBool,
) -> io::Result<Option<([u8; 32], bool)>> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut first = true;
    let mut is_binary = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if first {
            first = false;
            is_binary = looks_binary_respecting_utf16_bom(&buf[..n.min(BINARY_PROBE_BYTES)]);
        }
        hasher.update(&buf[..n]);
    }
    Ok(Some((hasher.finalize(), is_binary)))
}

fn unreadable_entry(
    rel_path: &str,
    left: Option<SideEntryInfo>,
    right: Option<SideEntryInfo>,
    reason: &str,
) -> FolderCompareEntry {
    FolderCompareEntry {
        relative_path: rel_path.to_owned(),
        status: FolderEntryStatus::Unreadable,
        basis: ComparisonBasis::NotCompared,
        left,
        right,
        is_binary: false,
        detail: Some(reason.to_owned()),
    }
}

pub fn summarize_entries(entries: &[FolderCompareEntry]) -> FolderCompareSummary {
    let mut s = FolderCompareSummary {
        total: entries.len(),
        ..Default::default()
    };
    for e in entries {
        match e.status {
            FolderEntryStatus::Identical => {
                s.identical += 1;
                if e.basis == ComparisonBasis::QuickMetadataOnly {
                    s.identical_quick += 1;
                }
            }
            FolderEntryStatus::Different => s.different += 1,
            FolderEntryStatus::LeftOnly => s.left_only += 1,
            FolderEntryStatus::RightOnly => s.right_only += 1,
            FolderEntryStatus::TypeMismatch => s.type_mismatch += 1,
            FolderEntryStatus::Unreadable => s.unreadable += 1,
            FolderEntryStatus::Pending | FolderEntryStatus::Comparing => s.pending += 1,
            FolderEntryStatus::Excluded => s.excluded += 1,
        }
    }
    s
}

// ============================================================================
// Safe Copy Plan & Two-Phase Verified Execution (A-5 §6, §7, N-A1-03)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CopyDirection {
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CopySkipReason {
    Excluded,
    Symlink,
    Hardlink,
    SpecialFile,
    TypeMismatch,
    UnverifiedOrPartial,
    ReservedOrUnsafeName,
    NameCollision(String),
    SourceMissing,
    SourceUnreadable(String),
    DestUnreadable(String),
    IdenticalAlready,
    PlanLimitExceeded,
    /// The existing file is marked read-only.
    DestReadOnly,
    /// A file is there that the comparison did not show as this one's other side.
    NotCompared,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CopyAction {
    CreateNew,
    Overwrite,
    CreateParentDir,
    Skip(CopySkipReason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileSnapshot {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub mode: u32,
    pub nlink: u64,
    pub sha256: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirSnapshot {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DestSnapshot {
    Absent,
    Existing(FileSnapshot),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyPlanItem {
    pub relative_path: String,
    pub action: CopyAction,
    pub needs_parent_dirs: Vec<String>,
    pub source_snapshot: Option<FileSnapshot>,
    pub source_dir_snapshot: Option<DirSnapshot>,
    pub dest_snapshot: Option<DestSnapshot>,
    pub planned_bytes: u64,
    pub already_succeeded: bool,
}

impl CopyPlanItem {
    pub fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.relative_path.capacity()
            + self.needs_parent_dirs.capacity() * std::mem::size_of::<String>()
            + self
                .needs_parent_dirs
                .iter()
                .map(String::capacity)
                .sum::<usize>()
            + match &self.action {
                CopyAction::Skip(reason) => skip_heap_bytes(reason),
                _ => 0,
            }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyPlanSummary {
    pub create_new_count: usize,
    pub overwrite_count: usize,
    pub create_parent_dir_count: usize,
    pub skip_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug)]
pub struct CopyPlan {
    pub session_id: u64,
    pub compare_generation: u64,
    pub config_hash: [u8; 32],
    pub direction: CopyDirection,
    pub left_root: PathBuf,
    pub right_root: PathBuf,
    pub left_root_id: (u64, u64),
    pub right_root_id: (u64, u64),
    pub left_mount: std::sync::Arc<crate::MountIdentity>,
    pub right_mount: std::sync::Arc<crate::MountIdentity>,
    pub items: Vec<CopyPlanItem>,
    pub summary: CopyPlanSummary,
    pub overwrite_approved: bool,
    /// RAII memory leases retained for the exact lifetime of this `CopyPlan` (B-A5-02).
    retained_leases: RetainedLeases,
    owner_lease: Option<FolderMemoryLease>,
}

impl CopyPlan {
    pub fn source_root(&self) -> &Path {
        match self.direction {
            CopyDirection::LeftToRight => &self.left_root,
            CopyDirection::RightToLeft => &self.right_root,
        }
    }

    pub fn dest_root(&self) -> &Path {
        match self.direction {
            CopyDirection::LeftToRight => &self.right_root,
            CopyDirection::RightToLeft => &self.left_root,
        }
    }

    pub fn reserved_bytes(&self) -> usize {
        self.retained_leases.charged_bytes()
            + self
                .owner_lease
                .as_ref()
                .map_or(0, FolderMemoryLease::charged_bytes)
    }

    /// Verifies that the copy destination root still resides on the expected OS mount
    /// before executing any copy commit (Phase 8-3). Fails closed with `RootChanged`
    /// if the mount disappeared, switched to a residual local directory, or was replaced.
    pub fn verify_dest_mount_with(
        &self,
        expected: &crate::MountIdentity,
        probe: &dyn crate::MountProbe,
    ) -> Result<crate::MountIdentity, CopyFailureReason> {
        crate::verify_mount_unchanged_with(probe, expected, self.dest_root())
            .map_err(|_| CopyFailureReason::RootChanged)
    }

    pub fn verify_dest_mount(
        &self,
        expected: &crate::MountIdentity,
    ) -> Result<crate::MountIdentity, CopyFailureReason> {
        self.verify_dest_mount_with(expected, &crate::OsMountProbe)
    }

    pub fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .items
                .iter()
                .map(CopyPlanItem::estimated_memory_bytes)
                .sum::<usize>()
    }

    /// Creates a retry plan containing ONLY items that have NOT yet succeeded,
    /// resetting `overwrite_approved` to `false` so fresh approval is required (A-5 §7.4).
    pub fn retry_plan_excluding_succeeded(&self, new_generation: u64) -> Self {
        let remaining: Vec<CopyPlanItem> = self
            .items
            .iter()
            .filter(|i| !i.already_succeeded)
            .cloned()
            .collect();
        let summary = summarize_plan_items(&remaining);
        Self {
            session_id: self.session_id,
            compare_generation: new_generation,
            config_hash: self.config_hash,
            direction: self.direction,
            left_root: self.left_root.clone(),
            right_root: self.right_root.clone(),
            left_root_id: self.left_root_id,
            right_root_id: self.right_root_id,
            left_mount: std::sync::Arc::clone(&self.left_mount),
            right_mount: std::sync::Arc::clone(&self.right_mount),
            items: remaining,
            summary,
            overwrite_approved: false,
            retained_leases: RetainedLeases::default(),
            owner_lease: None,
        }
    }
}

/// Builds a read-only `CopyPlan` for `selected_relative_paths` WITHOUT creating or modifying
/// any files or directories on disk (A-5 §6.2).
#[allow(clippy::too_many_arguments)]
pub fn build_copy_plan(
    session_id: u64,
    compare_generation: u64,
    result: &FolderCompareResult,
    direction: CopyDirection,
    selected_relative_paths: &[String],
    max_items: usize,
    cancel: &AtomicBool,
) -> Result<CopyPlan, FolderCompareError> {
    build_copy_plan_with_budget(
        session_id,
        compare_generation,
        result,
        direction,
        selected_relative_paths,
        max_items,
        &UnlimitedFolderBudget,
        cancel,
    )
}

/// Budget-governed read-only `CopyPlan` builder (B-A5-02 / B-A5-03).
/// Pre-reserves index, expansion, deduplication, and `CopyPlanItem` memory BEFORE allocating,
/// and fails explicitly with `PlanLimitExceeded` or `MemoryBudgetExceeded` instead of silently
/// truncating plans.
#[allow(clippy::too_many_arguments)]
pub fn build_copy_plan_with_budget(
    session_id: u64,
    compare_generation: u64,
    result: &FolderCompareResult,
    direction: CopyDirection,
    selected_relative_paths: &[String],
    max_items: usize,
    budget: &dyn FolderMemoryBudget,
    cancel: &AtomicBool,
) -> Result<CopyPlan, FolderCompareError> {
    let (left_dir, left_root_id, right_dir, right_root_id) =
        verify_distinct_non_overlapping_roots(&result.left_root, &result.right_root)?;

    let owner_lease = reserve_owner(
        shared_value_bytes::<CopyPlan>()
            .checked_add(result.left_root.as_os_str().len())
            .and_then(|n| n.checked_add(result.right_root.as_os_str().len())),
        budget,
    )?;
    let limit = max_items.min(DEFAULT_MAX_COPY_PLAN_ITEMS);
    // Pre-reserve temporary index & streaming hash scratch memory BEFORE building `entry_map`.
    let index_bytes = result
        .entries
        .len()
        .checked_mul(64)
        .and_then(|v| v.checked_add(STREAM_BUFFER_BYTES * 2))
        .ok_or_else(|| {
            FolderCompareError::MemoryBudgetExceeded("copy plan index estimate overflow".to_owned())
        })?;
    let _scratch_lease = budget.try_reserve(index_bytes).ok_or_else(|| {
        FolderCompareError::MemoryBudgetExceeded(
            "insufficient memory budget to index copy plan".to_owned(),
        )
    })?;

    let (src_root_dir, dst_root_dir) = match direction {
        CopyDirection::LeftToRight => (&left_dir, &right_dir),
        CopyDirection::RightToLeft => (&right_dir, &left_dir),
    };

    let entry_map: BTreeMap<&str, &FolderCompareEntry> = result
        .entries
        .iter()
        .map(|e| (e.relative_path.as_str(), e))
        .collect();

    // Expand directory selections into concrete child entries present in `result.entries`
    // while pre-reserving expansion/dedup memory and enforcing `limit` explicitly (no silent truncation).
    let mut expanded: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut expand_reserved: usize = 0;
    let mut expand_used: usize = 0;
    let mut expand_leases = RetainedLeases::default();

    let mut push_expanded = |p: String| -> Result<(), FolderCompareError> {
        if !seen.insert(p.clone()) {
            return Ok(());
        }
        if expanded.len() >= limit {
            return Err(FolderCompareError::PlanLimitExceeded(limit));
        }
        let est = p
            .len()
            .checked_mul(4)
            .and_then(|v| v.checked_add(128))
            .ok_or_else(|| {
                FolderCompareError::MemoryBudgetExceeded("copy expansion size overflow".to_owned())
            })?;
        expand_used = expand_used.checked_add(est).ok_or_else(|| {
            FolderCompareError::MemoryBudgetExceeded("copy expansion total overflow".to_owned())
        })?;
        if expand_used > expand_reserved {
            let need = expand_used - expand_reserved;
            let chunk = need.max(8 * 1024);
            let lease = budget
                .try_reserve(chunk)
                .or_else(|| budget.try_reserve(need))
                .ok_or_else(|| {
                    FolderCompareError::MemoryBudgetExceeded(
                        "copy selection expansion exceeded memory budget".to_owned(),
                    )
                })?;
            let next = expand_reserved.checked_add(lease.bytes()).ok_or_else(|| {
                FolderCompareError::MemoryBudgetExceeded(
                    "copy selection memory overflow".to_owned(),
                )
            })?;
            reserve_retained_slots(&mut expand_leases, 1, budget)?;
            expand_reserved = next;
            expand_leases.push_reserved(lease);
        }
        expanded.push(p);
        Ok(())
    };

    for sel in selected_relative_paths {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Some(entry) = entry_map.get(sel.as_str()) {
            let is_dir = match direction {
                CopyDirection::LeftToRight => entry
                    .left
                    .as_ref()
                    .is_some_and(|i| i.kind == FolderEntryKind::Directory),
                CopyDirection::RightToLeft => entry
                    .right
                    .as_ref()
                    .is_some_and(|i| i.kind == FolderEntryKind::Directory),
            };
            if is_dir {
                let prefix = format!("{sel}/");
                let mut had_child = false;
                for cand in &result.entries {
                    if cand.relative_path.starts_with(&prefix)
                        && !matches!(cand.status, FolderEntryStatus::Excluded)
                    {
                        had_child = true;
                        push_expanded(cand.relative_path.clone())?;
                    }
                }
                if !had_child {
                    push_expanded(sel.clone())?;
                }
            } else {
                push_expanded(sel.clone())?;
            }
        } else {
            push_expanded(sel.clone())?;
        }
    }

    let mut items = Vec::new();
    let mut plan_reserved: usize = 0;
    let mut plan_heap: usize = 0;
    let mut retained_leases = RetainedLeases::default();

    let mut push_plan_item = |item: CopyPlanItem| -> Result<(), FolderCompareError> {
        if items.len() >= limit {
            return Err(FolderCompareError::PlanLimitExceeded(limit));
        }
        let overflow =
            || FolderCompareError::MemoryBudgetExceeded("copy plan memory overflow".to_owned());
        let growth = vector_growth(&items).ok_or_else(overflow)?;
        let heap = plan_heap
            .checked_add(item.estimated_memory_bytes() - std::mem::size_of::<CopyPlanItem>())
            .ok_or_else(overflow)?;
        let peak = peak_for_push(&items, heap, growth).ok_or_else(overflow)?;
        if peak > plan_reserved {
            let need = peak - plan_reserved;
            let lease = budget
                .try_reserve(need.max(8 * 1024))
                .or_else(|| budget.try_reserve(need))
                .ok_or_else(|| {
                    FolderCompareError::MemoryBudgetExceeded(
                        "copy plan exceeded shared memory budget".to_owned(),
                    )
                })?;
            let next = plan_reserved
                .checked_add(lease.bytes())
                .ok_or_else(overflow)?;
            reserve_retained_slots(&mut retained_leases, 1, budget)?;
            plan_reserved = next;
            retained_leases.push_reserved(lease);
        }
        if growth != 0 {
            items.try_reserve_exact(growth - items.len()).map_err(|_| {
                FolderCompareError::MemoryBudgetExceeded(
                    "unable to grow copy plan array".to_owned(),
                )
            })?;
        }
        plan_heap = heap;
        items.push(item);
        Ok(())
    };

    for rel in expanded {
        if cancel.load(Ordering::Relaxed) {
            break;
        }

        let segments = match validate_relative_path(&rel) {
            Ok(s) => s,
            Err(_) => {
                push_plan_item(skip_item(rel, CopySkipReason::ReservedOrUnsafeName))?;
                continue;
            }
        };
        if segments.iter().any(|s| is_reserved_or_unsafe_filename(s)) {
            push_plan_item(skip_item(rel, CopySkipReason::ReservedOrUnsafeName))?;
            continue;
        }

        if let Some(entry) = entry_map.get(rel.as_str()) {
            match entry.status {
                FolderEntryStatus::Excluded => {
                    push_plan_item(skip_item(rel, CopySkipReason::Excluded))?;
                    continue;
                }
                FolderEntryStatus::Pending | FolderEntryStatus::Comparing => {
                    push_plan_item(skip_item(rel, CopySkipReason::UnverifiedOrPartial))?;
                    continue;
                }
                FolderEntryStatus::TypeMismatch => {
                    push_plan_item(skip_item(rel, CopySkipReason::TypeMismatch))?;
                    continue;
                }
                _ => {}
            }
        } else if result.partial {
            push_plan_item(skip_item(rel, CopySkipReason::UnverifiedOrPartial))?;
            continue;
        }

        let (file_name, parent_segs) = segments.split_last().expect("validated non-empty");

        let src_parent = match open_relative_dir(src_root_dir, parent_segs) {
            Ok(d) => d,
            Err(SafeReadError::Symlink) => {
                push_plan_item(skip_item(rel, CopySkipReason::Symlink))?;
                continue;
            }
            Err(e) => {
                push_plan_item(skip_item(
                    rel,
                    CopySkipReason::SourceUnreadable(e.to_string()),
                ))?;
                continue;
            }
        };
        let src_meta = match src_parent.stat_entry(OsStr::new(file_name)) {
            Ok(m) => m,
            Err(SafeReadError::Symlink) => {
                push_plan_item(skip_item(rel, CopySkipReason::Symlink))?;
                continue;
            }
            Err(SafeReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                push_plan_item(skip_item(rel, CopySkipReason::SourceMissing))?;
                continue;
            }
            Err(e) => {
                push_plan_item(skip_item(
                    rel,
                    CopySkipReason::SourceUnreadable(e.to_string()),
                ))?;
                continue;
            }
        };
        match src_meta.kind {
            DirEntryKind::Symlink => {
                push_plan_item(skip_item(rel, CopySkipReason::Symlink))?;
                continue;
            }
            DirEntryKind::Special => {
                push_plan_item(skip_item(rel, CopySkipReason::SpecialFile))?;
                continue;
            }
            DirEntryKind::Dir => {
                let src_dir_snap = DirSnapshot {
                    dev: src_meta.dev,
                    ino: src_meta.ino,
                    mode: src_meta.mode,
                };
                let (dst_parent_opt, missing_parents, parent_err) =
                    inspect_dest_parents_readonly(dst_root_dir, parent_segs);
                if let Some(reason) = parent_err {
                    push_plan_item(skip_item(rel, reason))?;
                } else if let Some(dst_parent) = dst_parent_opt {
                    if let Some(colliding) = find_name_collision(&dst_parent, file_name) {
                        push_plan_item(skip_item(rel, CopySkipReason::NameCollision(colliding)))?;
                        continue;
                    }
                    match dst_parent.stat_entry(OsStr::new(file_name)) {
                        Ok(m) if m.kind == DirEntryKind::Dir => {}
                        Ok(_) => push_plan_item(skip_item(rel, CopySkipReason::TypeMismatch))?,
                        Err(SafeReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                            push_plan_item(CopyPlanItem {
                                relative_path: rel,
                                action: CopyAction::CreateParentDir,
                                needs_parent_dirs: Vec::new(),
                                source_snapshot: None,
                                source_dir_snapshot: Some(src_dir_snap),
                                dest_snapshot: Some(DestSnapshot::Absent),
                                planned_bytes: 0,
                                already_succeeded: false,
                            })?;
                        }
                        Err(SafeReadError::Symlink) => {
                            push_plan_item(skip_item(rel, CopySkipReason::Symlink))?;
                        }
                        Err(e) => {
                            push_plan_item(skip_item(
                                rel,
                                CopySkipReason::DestUnreadable(e.to_string()),
                            ))?;
                        }
                    }
                } else {
                    push_plan_item(CopyPlanItem {
                        relative_path: rel,
                        action: CopyAction::CreateParentDir,
                        needs_parent_dirs: missing_parents,
                        source_snapshot: None,
                        source_dir_snapshot: Some(src_dir_snap),
                        dest_snapshot: Some(DestSnapshot::Absent),
                        planned_bytes: 0,
                        already_succeeded: false,
                    })?;
                }
                continue;
            }
            DirEntryKind::File => {}
        }
        if src_meta.nlink != 1 {
            push_plan_item(skip_item(rel, CopySkipReason::Hardlink))?;
            continue;
        }

        let src_snap = match snapshot_file_from_dir(&src_parent, OsStr::new(file_name), cancel) {
            Ok(Some(snap)) => snap,
            Ok(None) => break,
            Err(reason) => {
                push_plan_item(skip_item(rel, reason))?;
                continue;
            }
        };

        let (dst_parent_opt, missing_parents, parent_err) =
            inspect_dest_parents_readonly(dst_root_dir, parent_segs);
        if let Some(reason) = parent_err {
            push_plan_item(skip_item(rel, reason))?;
            continue;
        }

        if let Some(dst_parent) = dst_parent_opt {
            if let Some(existing_str) = find_name_collision(&dst_parent, file_name) {
                push_plan_item(skip_item(rel, CopySkipReason::NameCollision(existing_str)))?;
                continue;
            }

            match dst_parent.stat_entry(OsStr::new(file_name)) {
                Ok(dst_meta) => match dst_meta.kind {
                    DirEntryKind::Symlink => {
                        push_plan_item(skip_item(rel, CopySkipReason::Symlink))?;
                    }
                    DirEntryKind::Special => {
                        push_plan_item(skip_item(rel, CopySkipReason::SpecialFile))?;
                    }
                    DirEntryKind::Dir => {
                        push_plan_item(skip_item(rel, CopySkipReason::TypeMismatch))?;
                    }
                    DirEntryKind::File => {
                        // The file system may take another spelling for this name. Only a file
                        // that the comparison showed on both sides is overwritten.
                        let compared = entry_map
                            .get(rel.as_str())
                            .is_some_and(|e| e.left.is_some() && e.right.is_some());
                        if !compared {
                            push_plan_item(skip_item(rel, CopySkipReason::NotCompared))?;
                        } else if dst_meta.nlink != 1
                            || (dst_meta.dev == src_snap.dev && dst_meta.ino == src_snap.ino)
                        {
                            push_plan_item(skip_item(rel, CopySkipReason::Hardlink))?;
                        } else if dst_meta.mode & 0o222 == 0 {
                            push_plan_item(skip_item(rel, CopySkipReason::DestReadOnly))?;
                        } else {
                            match snapshot_file_from_dir(&dst_parent, OsStr::new(file_name), cancel)
                            {
                                Ok(Some(dst_snap)) => {
                                    push_plan_item(CopyPlanItem {
                                        relative_path: rel,
                                        action: CopyAction::Overwrite,
                                        needs_parent_dirs: Vec::new(),
                                        source_snapshot: Some(src_snap),
                                        source_dir_snapshot: None,
                                        dest_snapshot: Some(DestSnapshot::Existing(dst_snap)),
                                        planned_bytes: src_snap.size,
                                        already_succeeded: false,
                                    })?;
                                }
                                Ok(None) => break,
                                Err(reason) => push_plan_item(skip_item(rel, reason))?,
                            }
                        }
                    }
                },
                Err(SafeReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                    push_plan_item(CopyPlanItem {
                        relative_path: rel,
                        action: CopyAction::CreateNew,
                        needs_parent_dirs: Vec::new(),
                        source_snapshot: Some(src_snap),
                        source_dir_snapshot: None,
                        dest_snapshot: Some(DestSnapshot::Absent),
                        planned_bytes: src_snap.size,
                        already_succeeded: false,
                    })?;
                }
                Err(SafeReadError::Symlink) => {
                    push_plan_item(skip_item(rel, CopySkipReason::Symlink))?;
                }
                Err(e) => {
                    push_plan_item(skip_item(
                        rel,
                        CopySkipReason::DestUnreadable(e.to_string()),
                    ))?;
                }
            }
        } else {
            push_plan_item(CopyPlanItem {
                relative_path: rel,
                action: CopyAction::CreateNew,
                needs_parent_dirs: missing_parents,
                source_snapshot: Some(src_snap),
                source_dir_snapshot: None,
                dest_snapshot: Some(DestSnapshot::Absent),
                planned_bytes: src_snap.size,
                already_succeeded: false,
            })?;
        }
    }

    drop(seen);
    drop(expand_leases);
    retained_leases.reconcile(plan_heap + items.capacity() * std::mem::size_of::<CopyPlanItem>());
    let summary = summarize_plan_items(&items);
    Ok(CopyPlan {
        session_id,
        compare_generation,
        config_hash: result.config.config_hash(),
        direction,
        left_root: result.left_root.clone(),
        right_root: result.right_root.clone(),
        left_root_id,
        right_root_id,
        left_mount: std::sync::Arc::clone(&result.left_mount),
        right_mount: std::sync::Arc::clone(&result.right_mount),
        items,
        summary,
        overwrite_approved: false,
        retained_leases,
        owner_lease: Some(owner_lease),
    })
}

fn find_name_collision(dir: &SafeDir, target_name: &str) -> Option<String> {
    let existing_names = dir.read_entries().ok()?;
    let target_key = filename_collision_key(target_name);
    for (existing_os, _) in existing_names {
        if let Some(existing_str) = existing_os.to_str()
            && existing_str != target_name
            && filename_collision_key(existing_str) == target_key
        {
            return Some(existing_str.to_owned());
        }
    }
    None
}

fn skip_item(rel: String, reason: CopySkipReason) -> CopyPlanItem {
    CopyPlanItem {
        relative_path: rel,
        action: CopyAction::Skip(reason),
        needs_parent_dirs: Vec::new(),
        source_snapshot: None,
        source_dir_snapshot: None,
        dest_snapshot: None,
        planned_bytes: 0,
        already_succeeded: false,
    }
}

fn summarize_plan_items(items: &[CopyPlanItem]) -> CopyPlanSummary {
    let mut s = CopyPlanSummary {
        create_new_count: 0,
        overwrite_count: 0,
        create_parent_dir_count: 0,
        skip_count: 0,
        total_bytes: 0,
    };
    let mut unique_parents: HashSet<&str> = HashSet::new();
    for item in items {
        for p in &item.needs_parent_dirs {
            unique_parents.insert(p.as_str());
        }
        match item.action {
            CopyAction::CreateNew => {
                s.create_new_count += 1;
                s.total_bytes = s.total_bytes.saturating_add(item.planned_bytes);
            }
            CopyAction::Overwrite => {
                s.overwrite_count += 1;
                s.total_bytes = s.total_bytes.saturating_add(item.planned_bytes);
            }
            CopyAction::CreateParentDir => {
                s.create_parent_dir_count += 1;
            }
            CopyAction::Skip(_) => {
                s.skip_count += 1;
            }
        }
    }
    s.create_parent_dir_count += unique_parents.len();
    s
}

fn open_relative_dir(root: &SafeDir, segs: &[String]) -> Result<SafeDir, SafeReadError> {
    if segs.is_empty() {
        // Re-open root via "." is unsafe; caller passes root_dir directly when parent_segs is empty.
        // Here we handle empty segs by opening "." from root? No, SafeDir doesn't expose dup.
        // Instead, use `open_parent_chain` helper that borrows `&SafeDir` for empty segs.
        return root.open_subdir(OsStr::new("."));
    }
    let mut cur = root.open_subdir(OsStr::new(&segs[0]))?;
    for seg in &segs[1..] {
        cur = cur.open_subdir(OsStr::new(seg))?;
    }
    Ok(cur)
}

fn inspect_dest_parents_readonly(
    dst_root: &SafeDir,
    parent_segs: &[String],
) -> (Option<SafeDir>, Vec<String>, Option<CopySkipReason>) {
    if parent_segs.is_empty() {
        match dst_root.open_subdir(OsStr::new(".")) {
            Ok(d) => return (Some(d), Vec::new(), None),
            Err(e) => {
                return (
                    None,
                    Vec::new(),
                    Some(CopySkipReason::DestUnreadable(e.to_string())),
                );
            }
        }
    }
    let mut cur: Option<SafeDir> = None;
    let mut missing = Vec::new();
    let mut prefix = String::new();
    for (idx, seg) in parent_segs.iter().enumerate() {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        if !missing.is_empty() {
            missing.push(prefix.clone());
            continue;
        }
        let parent_ref = if idx == 0 {
            dst_root
        } else {
            cur.as_ref().expect("previous dir opened")
        };
        match parent_ref.stat_entry(OsStr::new(seg)) {
            Ok(m) => match m.kind {
                DirEntryKind::Dir => match parent_ref.open_subdir(OsStr::new(seg)) {
                    Ok(next) => cur = Some(next),
                    Err(SafeReadError::Symlink) => {
                        return (None, Vec::new(), Some(CopySkipReason::Symlink));
                    }
                    Err(e) => {
                        return (
                            None,
                            Vec::new(),
                            Some(CopySkipReason::DestUnreadable(e.to_string())),
                        );
                    }
                },
                DirEntryKind::Symlink => return (None, Vec::new(), Some(CopySkipReason::Symlink)),
                DirEntryKind::File | DirEntryKind::Special => {
                    return (None, Vec::new(), Some(CopySkipReason::TypeMismatch));
                }
            },
            Err(SafeReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                missing.push(prefix.clone());
            }
            Err(SafeReadError::Symlink) => {
                return (None, Vec::new(), Some(CopySkipReason::Symlink));
            }
            Err(e) => {
                return (
                    None,
                    Vec::new(),
                    Some(CopySkipReason::DestUnreadable(e.to_string())),
                );
            }
        }
    }
    if missing.is_empty() {
        (cur, missing, None)
    } else {
        (None, missing, None)
    }
}

fn snapshot_file_from_dir(
    dir: &SafeDir,
    name: &OsStr,
    cancel: &AtomicBool,
) -> Result<Option<FileSnapshot>, CopySkipReason> {
    let (mut file, meta_before) = dir.open_file_nofollow(name).map_err(|e| match e {
        SafeReadError::Symlink => CopySkipReason::Symlink,
        SafeReadError::SpecialFile => CopySkipReason::SpecialFile,
        other => CopySkipReason::SourceUnreadable(other.to_string()),
    })?;
    if meta_before.nlink != 1 {
        return Err(CopySkipReason::Hardlink);
    }
    let Some((digest, _)) = sha256_reader_cancellable(&mut file, cancel)
        .map_err(|e| CopySkipReason::SourceUnreadable(e.to_string()))?
    else {
        return Ok(None);
    };
    let meta_after = crate::os_meta::file_metadata(&file)
        .map_err(|e| CopySkipReason::SourceUnreadable(e.to_string()))?;
    if meta_after.dev() != meta_before.dev
        || meta_after.ino() != meta_before.ino
        || meta_after.len() != meta_before.size
        || meta_after.mtime() != meta_before.mtime_sec
        || meta_after.mtime_nsec() != meta_before.mtime_nsec
        || meta_after.nlink() != 1
    {
        return Err(CopySkipReason::SourceUnreadable(
            "file changed while snapshotting".to_owned(),
        ));
    }
    Ok(Some(FileSnapshot {
        dev: meta_before.dev,
        ino: meta_before.ino,
        size: meta_before.size,
        mtime_sec: meta_before.mtime_sec,
        mtime_nsec: meta_before.mtime_nsec,
        mode: meta_before.mode,
        nlink: meta_before.nlink,
        sha256: digest,
    }))
}

// ============================================================================
// Execution types, Open Document Guard, and Fault Injection
// ============================================================================

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CopyFailureReason {
    OverwriteNotApproved,
    StaleSessionOrGeneration,
    DirectionMismatch,
    RootChanged,
    ParentDirChanged,
    SourceChangedExternally,
    DestChangedExternally,
    DestAppearedBeforeCreate,
    SymlinkOrHardlinkOrSpecial,
    TypeMismatch,
    NameCollision(String),
    OpenDocumentConflict(String),
    /// The existing file is marked read-only.
    DestReadOnly,
    /// Something of the existing file besides its content cannot be kept (untouched).
    DestAttributesNotKept(String),
    BackupFailed(String),
    TempCreateFailed(String),
    ReadFailed(String),
    WriteFailed(String),
    CommitFailed(String),
    UnsupportedPlatform,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CopyItemOutcome {
    Succeeded {
        backup_path: Option<PathBuf>,
        bytes_copied: u64,
    },
    /// Commit succeeded (destination WAS updated), but post-commit directory fsync, old-file
    /// content verification, or old-file unlink failed. Never deletes unverified old files and
    /// never misreports destination as unchanged (A-5 §7.4 / B-A5-03).
    SucceededWithPostCommitWarning {
        backup_path: Option<PathBuf>,
        preserved_old_path: Option<PathBuf>,
        bytes_copied: u64,
        warning: String,
    },
    /// Failure occurred strictly BEFORE atomic commit; destination original is untouched.
    FailedPreCommit(CopyFailureReason),
    Skipped(CopySkipReason),
    SkippedAlreadySucceeded,
    CancelledUnexecuted,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyItemReport {
    pub relative_path: String,
    pub outcome: CopyItemOutcome,
    /// Relative parent directories newly created before a pre-commit failure (never recursively
    /// deleted automatically; surfaced explicitly per B-A5-03 §4.5).
    pub created_parent_dirs: Vec<String>,
}

/// Intentionally does NOT implement `Clone` so callers MUST share via `Arc<CopyExecutionReport>`
/// instead of performing unreserved full-report clones (B-A5-R1-02).
#[derive(Debug)]
pub struct CopyExecutionReport {
    pub plan_generation: u64,
    pub direction: CopyDirection,
    pub items: Vec<CopyItemReport>,
    pub succeeded_count: usize,
    pub warning_count: usize,
    pub failed_pre_commit_count: usize,
    pub skipped_count: usize,
    pub cancelled_count: usize,
    pub errors_truncated: bool,
    /// RAII memory leases retained for the exact lifetime of this report (B-A5-R1-02).
    retained_lease: FolderMemoryLease,
}

impl CopyExecutionReport {
    pub fn reserved_bytes(&self) -> usize {
        self.retained_lease.charged_bytes()
    }

    /// Exact retained managed-heap footprint of `self.items` including `Vec` capacities and
    /// all owned `String` / `PathBuf` capacities (B-A5-R1-02).
    pub fn exact_retained_bytes(&self) -> usize {
        let mut total = shared_value_bytes::<Self>().saturating_add(
            self.items
                .capacity()
                .saturating_mul(std::mem::size_of::<CopyItemReport>()),
        );
        for item in &self.items {
            total = total.saturating_add(item.exact_heap_bytes());
        }
        total.max(64) + self.retained_lease.management_bytes()
    }

    fn reconcile_reservation(&mut self) {
        let payload = self.exact_retained_bytes() - self.retained_lease.management_bytes();
        self.retained_lease.shrink_to(payload);
    }

    pub fn lease_handle_heap_bytes(&self) -> usize {
        self.retained_lease.management_bytes()
    }
}

impl CopyItemReport {
    fn exact_heap_bytes(&self) -> usize {
        let mut total = self.relative_path.capacity();
        total = total.saturating_add(
            self.created_parent_dirs
                .capacity()
                .saturating_mul(std::mem::size_of::<String>()),
        );
        for p in &self.created_parent_dirs {
            total = total.saturating_add(p.capacity());
        }
        total = total.saturating_add(outcome_heap_bytes(&self.outcome));
        total
    }
}

fn path_buf_heap_bytes(p: &PathBuf) -> usize {
    p.as_os_str().len().max(p.capacity())
}

fn outcome_heap_bytes(outcome: &CopyItemOutcome) -> usize {
    match outcome {
        CopyItemOutcome::Succeeded { backup_path, .. } => {
            backup_path.as_ref().map_or(0, path_buf_heap_bytes)
        }
        CopyItemOutcome::SucceededWithPostCommitWarning {
            backup_path,
            preserved_old_path,
            warning,
            ..
        } => backup_path
            .as_ref()
            .map_or(0, path_buf_heap_bytes)
            .saturating_add(preserved_old_path.as_ref().map_or(0, path_buf_heap_bytes))
            .saturating_add(warning.capacity()),
        CopyItemOutcome::FailedPreCommit(reason) => match reason {
            CopyFailureReason::NameCollision(s)
            | CopyFailureReason::DestAttributesNotKept(s)
            | CopyFailureReason::OpenDocumentConflict(s)
            | CopyFailureReason::BackupFailed(s)
            | CopyFailureReason::TempCreateFailed(s)
            | CopyFailureReason::ReadFailed(s)
            | CopyFailureReason::WriteFailed(s)
            | CopyFailureReason::CommitFailed(s) => s.capacity(),
            _ => 0,
        },
        CopyItemOutcome::Skipped(skip) => skip_heap_bytes(skip),
        CopyItemOutcome::SkippedAlreadySucceeded | CopyItemOutcome::CancelledUnexecuted => 0,
    }
}

fn skip_heap_bytes(skip: &CopySkipReason) -> usize {
    match skip {
        CopySkipReason::SourceUnreadable(s)
        | CopySkipReason::DestUnreadable(s)
        | CopySkipReason::NameCollision(s) => s.capacity(),
        _ => 0,
    }
}

fn bound_outcome_messages(outcome: CopyItemOutcome) -> CopyItemOutcome {
    match outcome {
        CopyItemOutcome::SucceededWithPostCommitWarning {
            backup_path,
            preserved_old_path,
            bytes_copied,
            warning,
        } => CopyItemOutcome::SucceededWithPostCommitWarning {
            backup_path,
            preserved_old_path,
            bytes_copied,
            warning: truncate_utf8_to_max_bytes(warning, MAX_REPORT_MESSAGE_BYTES),
        },
        CopyItemOutcome::FailedPreCommit(reason) => {
            let bounded = match reason {
                CopyFailureReason::NameCollision(s) => CopyFailureReason::NameCollision(
                    truncate_utf8_to_max_bytes(s, MAX_REPORT_MESSAGE_BYTES),
                ),
                CopyFailureReason::DestAttributesNotKept(s) => {
                    CopyFailureReason::DestAttributesNotKept(truncate_utf8_to_max_bytes(
                        s,
                        MAX_REPORT_MESSAGE_BYTES,
                    ))
                }
                CopyFailureReason::OpenDocumentConflict(s) => {
                    CopyFailureReason::OpenDocumentConflict(truncate_utf8_to_max_bytes(
                        s,
                        MAX_REPORT_MESSAGE_BYTES,
                    ))
                }
                CopyFailureReason::BackupFailed(s) => CopyFailureReason::BackupFailed(
                    truncate_utf8_to_max_bytes(s, MAX_REPORT_MESSAGE_BYTES),
                ),
                CopyFailureReason::TempCreateFailed(s) => CopyFailureReason::TempCreateFailed(
                    truncate_utf8_to_max_bytes(s, MAX_REPORT_MESSAGE_BYTES),
                ),
                CopyFailureReason::ReadFailed(s) => CopyFailureReason::ReadFailed(
                    truncate_utf8_to_max_bytes(s, MAX_REPORT_MESSAGE_BYTES),
                ),
                CopyFailureReason::WriteFailed(s) => CopyFailureReason::WriteFailed(
                    truncate_utf8_to_max_bytes(s, MAX_REPORT_MESSAGE_BYTES),
                ),
                CopyFailureReason::CommitFailed(s) => CopyFailureReason::CommitFailed(
                    truncate_utf8_to_max_bytes(s, MAX_REPORT_MESSAGE_BYTES),
                ),
                other => other,
            };
            CopyItemOutcome::FailedPreCommit(bounded)
        }
        CopyItemOutcome::Skipped(skip) => {
            let bounded = match skip {
                CopySkipReason::SourceUnreadable(s) => CopySkipReason::SourceUnreadable(
                    truncate_utf8_to_max_bytes(s, MAX_REPORT_MESSAGE_BYTES),
                ),
                CopySkipReason::DestUnreadable(s) => CopySkipReason::DestUnreadable(
                    truncate_utf8_to_max_bytes(s, MAX_REPORT_MESSAGE_BYTES),
                ),
                CopySkipReason::NameCollision(s) => CopySkipReason::NameCollision(
                    truncate_utf8_to_max_bytes(s, MAX_REPORT_MESSAGE_BYTES),
                ),
                other => other,
            };
            CopyItemOutcome::Skipped(bounded)
        }
        other => other,
    }
}

/// Checked worst-case heap estimate for the entire [`CopyExecutionReport`] computed BEFORE
/// executing any disk mutation (B-A5-R1-02).
///
/// Accounts for:
/// - `CopyExecutionReport` struct + `Vec<CopyItemReport>` backing capacity
/// - Every item's `relative_path`, worst-case `created_parent_dirs` Vec and strings,
///   worst-case `backup_path` (under `recovery_store_root_len`), worst-case `preserved_old_path`
///   (under destination root + relative path + temp suffix), and bounded warning/error strings.
///
/// Returns `None` on arithmetic overflow (fail-closed).
pub fn estimate_copy_report_worst_case_bytes(
    plan: &CopyPlan,
    recovery_store_root_len: usize,
) -> Option<usize> {
    let cap_items = plan.items.len();
    if cap_items > DEFAULT_MAX_COPY_PLAN_ITEMS {
        return None;
    }
    let dst_root_len = match plan.direction {
        CopyDirection::LeftToRight => plan.right_root.as_os_str().len(),
        CopyDirection::RightToLeft => plan.left_root.as_os_str().len(),
    };
    let mut total = shared_value_bytes::<CopyExecutionReport>()
        .checked_add(cap_items.checked_mul(std::mem::size_of::<CopyItemReport>())?)?;
    // Backup path worst case: recovery_root + "/backups/<doc-id>/<ts>-<sha>.bak" (~384B margin)
    let backup_path_max = recovery_store_root_len.checked_add(384)?;
    for item in plan.items.iter().take(cap_items) {
        let rel_len = item.relative_path.len();
        let parent_depth = item.relative_path.bytes().filter(|&b| b == b'/').count();
        // `created_parent_dirs` Vec can grow geometrically (up to 2x depth) plus each prefix string.
        let parent_vec_cap = parent_depth
            .checked_mul(2)?
            .max(if parent_depth > 0 { 4 } else { 0 });
        let parents_bytes = parent_vec_cap
            .checked_mul(std::mem::size_of::<String>())?
            .checked_add(parent_depth.checked_mul(rel_len.checked_add(16)?)?)?;
        let preserved_old_max = dst_root_len.checked_add(rel_len)?.checked_add(192)?;
        // Bounded warning/error string + path allocation slack (Vec/String growth).
        let item_bytes = rel_len
            .checked_add(parents_bytes)?
            .checked_add(backup_path_max)?
            .checked_add(preserved_old_max)?
            .checked_add(MAX_REPORT_MESSAGE_BYTES)?
            .checked_add(256)?;
        total = total.checked_add(item_bytes)?;
    }
    Some(total.max(64))
}

/// Runtime context checked immediately before executing a `CopyPlan`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CopyExecutionContext {
    pub current_session_id: u64,
    pub current_compare_generation: u64,
    pub current_config_hash: [u8; 32],
    pub expected_direction: CopyDirection,
}

/// Callback checking whether `dest_path` is currently open in the editor in a state that forbids
/// overwriting (dirty unsaved edits, save in progress, IME composition, or unresolved conflict),
/// and acquiring a short-lived RAII commit reservation bridging final recheck through atomic commit
/// (B-A5-01).
pub trait CopyDocumentGuard {
    fn check_destination_writable(&self, dest_path: &Path) -> Result<(), String>;

    fn acquire_commit_reservation(
        &self,
        dest_path: &Path,
        _dest_identity: Option<(u64, u64)>,
    ) -> Result<Box<dyn Any + Send>, String> {
        self.check_destination_writable(dest_path)?;
        Ok(Box::new(()))
    }
}

impl CopyDocumentGuard for () {
    fn check_destination_writable(&self, _dest_path: &Path) -> Result<(), String> {
        Ok(())
    }
}

/// Deterministic fault injection hooks for A-5 §10.4 / A-5-R1 §4.6 tests. No-op `()` in production.
pub trait CopyFaultInjector {
    fn before_item(&self, _rel_path: &str) {}
    fn on_source_read(&self, _rel_path: &str) -> io::Result<()> {
        Ok(())
    }
    fn during_source_stream(&self, _rel_path: &str) {}
    fn on_backup(&self, _rel_path: &str) -> io::Result<()> {
        Ok(())
    }
    fn on_temp_create(&self, _rel_path: &str) -> io::Result<()> {
        Ok(())
    }
    fn on_temp_write(&self, _rel_path: &str) -> io::Result<()> {
        Ok(())
    }
    /// Runs after temp sync and immediately BEFORE the final pre-commit destination/root/parent
    /// re-verification (B-A5-03).
    fn before_precommit_dest_recheck(&self, _rel_path: &str) {}
    /// Runs immediately AFTER acquiring the short-lived commit reservation and BEFORE final
    /// destination SHA-256 verification (B-A5-R1-01 deterministic arbitration test hook).
    fn after_commit_reservation_before_sha256(&self, _rel_path: &str) {}
    fn before_commit(&self, _rel_path: &str) -> io::Result<()> {
        Ok(())
    }
    fn on_post_commit_sync(&self, _rel_path: &str) -> io::Result<()> {
        Ok(())
    }
    /// Runs immediately after `RENAME_SWAP` and BEFORE verifying the swapped-out old file
    /// at `swapped_temp_name` (B-A5-03).
    fn after_swap_before_old_verify(&self, _rel_path: &str, _swapped_temp_name: &OsStr) {}
    fn on_old_unlink(&self, _rel_path: &str) -> io::Result<()> {
        Ok(())
    }
}

impl CopyFaultInjector for () {}

/// Executes an approved `CopyPlan` with strict pre-execution memory reservation for the full
/// [`CopyExecutionReport`] (B-A5-R1-02).
///
/// Reserves the worst-case report footprint BEFORE touching the filesystem:
/// - If the shared memory budget cannot cover the report, returns `Err(MemoryBudgetExceeded)`
///   with ZERO disk mutations.
/// - Because the report memory is already reserved before commit, post-commit outcomes, warnings,
///   `preserved_old_path`, and retry state can NEVER be lost due to late OOM.
/// - On completion, shrinks the retained lease in place to the exact retained report footprint
///   and binds the lease lifetime directly to `CopyExecutionReport`.
pub fn execute_copy_plan_with_budget(
    plan: &mut CopyPlan,
    ctx: CopyExecutionContext,
    recovery_store: &RecoveryStore,
    doc_guard: &dyn CopyDocumentGuard,
    faults: &dyn CopyFaultInjector,
    budget: &dyn FolderMemoryBudget,
    cancel: &AtomicBool,
) -> Result<CopyExecutionReport, FolderCompareError> {
    execute_copy_plan_with_budget_and_mount_probe(
        plan,
        ctx,
        recovery_store,
        doc_guard,
        faults,
        budget,
        &crate::OsMountProbe,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn execute_copy_plan_with_budget_and_mount_probe(
    plan: &mut CopyPlan,
    ctx: CopyExecutionContext,
    recovery_store: &RecoveryStore,
    doc_guard: &dyn CopyDocumentGuard,
    faults: &dyn CopyFaultInjector,
    budget: &dyn FolderMemoryBudget,
    mount_probe: &dyn crate::MountProbe,
    cancel: &AtomicBool,
) -> Result<CopyExecutionReport, FolderCompareError> {
    if plan.items.len() > DEFAULT_MAX_COPY_PLAN_ITEMS {
        return Err(FolderCompareError::PlanLimitExceeded(
            DEFAULT_MAX_COPY_PLAN_ITEMS,
        ));
    }
    let _work_lease = budget.try_reserve(STREAM_BUFFER_BYTES * 3).ok_or_else(|| {
        FolderCompareError::MemoryBudgetExceeded(
            "insufficient memory budget for copy execution streaming buffers".to_owned(),
        )
    })?;
    let recovery_root_len = recovery_store.root().as_os_str().len();
    let worst_case_bytes = estimate_copy_report_worst_case_bytes(plan, recovery_root_len)
        .ok_or_else(|| {
            FolderCompareError::MemoryBudgetExceeded(
                "copy execution report memory estimate overflow".to_owned(),
            )
        })?;
    let report_lease = budget.try_reserve(worst_case_bytes).ok_or_else(|| {
        FolderCompareError::MemoryBudgetExceeded(format!(
            "insufficient memory budget to pre-reserve copy report ({worst_case_bytes} B)"
        ))
    })?;

    let mut report = CopyExecutionReport {
        plan_generation: plan.compare_generation,
        direction: plan.direction,
        items: Vec::with_capacity(plan.items.len().min(DEFAULT_MAX_COPY_PLAN_ITEMS)),
        succeeded_count: 0,
        warning_count: 0,
        failed_pre_commit_count: 0,
        skipped_count: 0,
        cancelled_count: 0,
        errors_truncated: false,
        retained_lease: report_lease,
    };

    // 1. Validate plan-level preconditions (fail-closed)
    let plan_err = if plan.session_id != ctx.current_session_id
        || plan.compare_generation != ctx.current_compare_generation
        || plan.config_hash != ctx.current_config_hash
    {
        Some(CopyFailureReason::StaleSessionOrGeneration)
    } else if plan.direction != ctx.expected_direction {
        Some(CopyFailureReason::DirectionMismatch)
    } else if plan.summary.overwrite_count > 0 && !plan.overwrite_approved {
        Some(CopyFailureReason::OverwriteNotApproved)
    } else {
        None
    };

    if let Some(reason) = plan_err {
        for item in &plan.items {
            if item.already_succeeded {
                report.skipped_count += 1;
                push_item_report(
                    &mut report,
                    item.relative_path.clone(),
                    CopyItemOutcome::SkippedAlreadySucceeded,
                    Vec::new(),
                );
            } else {
                report.failed_pre_commit_count += 1;
                push_item_report(
                    &mut report,
                    item.relative_path.clone(),
                    CopyItemOutcome::FailedPreCommit(reason.clone()),
                    Vec::new(),
                );
            }
        }
        report.reconcile_reservation();
        return Ok(report);
    }

    // 2. Re-verify both root directories strictly via OS `(dev, ino)` AND OS mount identity (B-P8-3-02).
    let roots = verify_distinct_non_overlapping_roots(&plan.left_root, &plan.right_root);
    let mounts_ok =
        crate::verify_mount_unchanged_with(mount_probe, &plan.left_mount, &plan.left_root).is_ok()
            && crate::verify_mount_unchanged_with(mount_probe, &plan.right_mount, &plan.right_root)
                .is_ok();
    if !mounts_ok
        || !matches!(roots, Ok(ref v) if v.1 == plan.left_root_id && v.3 == plan.right_root_id)
    {
        for item in &plan.items {
            if item.already_succeeded {
                report.skipped_count += 1;
                push_item_report(
                    &mut report,
                    item.relative_path.clone(),
                    CopyItemOutcome::SkippedAlreadySucceeded,
                    Vec::new(),
                );
            } else {
                report.failed_pre_commit_count += 1;
                push_item_report(
                    &mut report,
                    item.relative_path.clone(),
                    CopyItemOutcome::FailedPreCommit(CopyFailureReason::RootChanged),
                    Vec::new(),
                );
            }
        }
        report.reconcile_reservation();
        return Ok(report);
    }

    let left_root = plan.left_root.clone();
    let right_root = plan.right_root.clone();
    let left_root_id = plan.left_root_id;
    let right_root_id = plan.right_root_id;
    let left_mount = std::sync::Arc::clone(&plan.left_mount);
    let right_mount = std::sync::Arc::clone(&plan.right_mount);
    let direction = plan.direction;

    // 3. Execute item by item (re-verifying root directories on EVERY item per B-A5-03 §4.4)
    for item in &mut plan.items {
        if item.already_succeeded {
            report.skipped_count += 1;
            push_item_report(
                &mut report,
                item.relative_path.clone(),
                CopyItemOutcome::SkippedAlreadySucceeded,
                Vec::new(),
            );
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            report.cancelled_count += 1;
            push_item_report(
                &mut report,
                item.relative_path.clone(),
                CopyItemOutcome::CancelledUnexecuted,
                Vec::new(),
            );
            continue;
        }
        if let CopyAction::Skip(reason) = &item.action {
            report.skipped_count += 1;
            push_item_report(
                &mut report,
                item.relative_path.clone(),
                CopyItemOutcome::Skipped(reason.clone()),
                Vec::new(),
            );
            continue;
        }

        faults.before_item(&item.relative_path);
        if cancel.load(Ordering::Relaxed) {
            report.cancelled_count += 1;
            push_item_report(
                &mut report,
                item.relative_path.clone(),
                CopyItemOutcome::CancelledUnexecuted,
                Vec::new(),
            );
            continue;
        }
        if crate::verify_mount_unchanged_with(mount_probe, &left_mount, &left_root).is_err()
            || crate::verify_mount_unchanged_with(mount_probe, &right_mount, &right_root).is_err()
        {
            report.failed_pre_commit_count += 1;
            push_item_report(
                &mut report,
                item.relative_path.clone(),
                CopyItemOutcome::FailedPreCommit(CopyFailureReason::RootChanged),
                Vec::new(),
            );
            continue;
        }

        let (outcome, created_parents) = execute_single_copy_item(
            item,
            direction,
            &left_root,
            &right_root,
            left_root_id,
            right_root_id,
            recovery_store,
            doc_guard,
            faults,
            cancel,
        );

        match &outcome {
            CopyItemOutcome::Succeeded { .. } => {
                item.already_succeeded = true;
                report.succeeded_count += 1;
            }
            CopyItemOutcome::SucceededWithPostCommitWarning { .. } => {
                item.already_succeeded = true;
                report.warning_count += 1;
            }
            CopyItemOutcome::FailedPreCommit(_) => {
                report.failed_pre_commit_count += 1;
            }
            CopyItemOutcome::Skipped(_) | CopyItemOutcome::SkippedAlreadySucceeded => {
                report.skipped_count += 1;
            }
            CopyItemOutcome::CancelledUnexecuted => {
                report.cancelled_count += 1;
            }
        }
        push_item_report(
            &mut report,
            item.relative_path.clone(),
            outcome,
            created_parents,
        );
    }

    report.reconcile_reservation();
    Ok(report)
}

/// Standalone convenience wrapper using `UnlimitedFolderBudget` (for direct storage-layer callers).
pub fn execute_copy_plan(
    plan: &mut CopyPlan,
    ctx: CopyExecutionContext,
    recovery_store: &RecoveryStore,
    doc_guard: &dyn CopyDocumentGuard,
    faults: &dyn CopyFaultInjector,
    cancel: &AtomicBool,
) -> CopyExecutionReport {
    execute_copy_plan_with_budget(
        plan,
        ctx,
        recovery_store,
        doc_guard,
        faults,
        &UnlimitedFolderBudget,
        cancel,
    )
    .expect("UnlimitedFolderBudget never fails reservation")
}

fn push_item_report(
    report: &mut CopyExecutionReport,
    rel: String,
    outcome: CopyItemOutcome,
    created_parent_dirs: Vec<String>,
) {
    if report.items.len() < DEFAULT_MAX_COPY_PLAN_ITEMS {
        report.items.push(CopyItemReport {
            relative_path: rel,
            outcome: bound_outcome_messages(outcome),
            created_parent_dirs,
        });
    } else {
        report.errors_truncated = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_single_copy_item(
    item: &CopyPlanItem,
    direction: CopyDirection,
    left_root: &Path,
    right_root: &Path,
    expected_left_root_id: (u64, u64),
    expected_right_root_id: (u64, u64),
    recovery_store: &RecoveryStore,
    doc_guard: &dyn CopyDocumentGuard,
    faults: &dyn CopyFaultInjector,
    cancel: &AtomicBool,
) -> (CopyItemOutcome, Vec<String>) {
    let mut created_parents: Vec<String> = Vec::new();
    let fail = |reason: CopyFailureReason, created: Vec<String>| {
        (CopyItemOutcome::FailedPreCommit(reason), created)
    };

    // Re-verify BOTH root directories via OS `(dev, ino)` before starting this item (B-A5-03 §4.4).
    let (left_dir, right_dir) = match verify_distinct_non_overlapping_roots(left_root, right_root) {
        Ok((ld, lid, rd, rid)) if lid == expected_left_root_id && rid == expected_right_root_id => {
            (ld, rd)
        }
        _ => return fail(CopyFailureReason::RootChanged, created_parents),
    };
    let (src_root_dir, dst_root_dir, dst_root_path) = match direction {
        CopyDirection::LeftToRight => (&left_dir, &right_dir, right_root),
        CopyDirection::RightToLeft => (&right_dir, &left_dir, left_root),
    };

    let segments = match validate_relative_path(&item.relative_path) {
        Ok(s) => s,
        Err(_) => {
            return fail(
                CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                created_parents,
            );
        }
    };
    if segments.iter().any(|s| is_reserved_or_unsafe_filename(s)) {
        return fail(
            CopyFailureReason::NameCollision(item.relative_path.clone()),
            created_parents,
        );
    }
    let (file_name, parent_segs) = segments.split_last().expect("validated non-empty");

    // B-A5-03 §4.5: CreateParentDir MUST re-verify source directory existence, kind, and (dev, ino)
    // and check destination collisions/type mismatches before creating any directory.
    if item.action == CopyAction::CreateParentDir {
        let Some(exp_dir) = item.source_dir_snapshot else {
            return fail(CopyFailureReason::SourceChangedExternally, created_parents);
        };
        let src_parent = match open_relative_dir(src_root_dir, parent_segs) {
            Ok(d) => d,
            Err(SafeReadError::Symlink | SafeReadError::SpecialFile) => {
                return fail(
                    CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                    created_parents,
                );
            }
            Err(_) => return fail(CopyFailureReason::SourceChangedExternally, created_parents),
        };
        let src_meta = match src_parent.stat_entry(OsStr::new(file_name)) {
            Ok(m) => m,
            Err(SafeReadError::Symlink | SafeReadError::SpecialFile) => {
                return fail(
                    CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                    created_parents,
                );
            }
            Err(_) => return fail(CopyFailureReason::SourceChangedExternally, created_parents),
        };
        if src_meta.kind != DirEntryKind::Dir
            || src_meta.dev != exp_dir.dev
            || src_meta.ino != exp_dir.ino
        {
            return fail(CopyFailureReason::SourceChangedExternally, created_parents);
        }
        let dst_parent =
            match ensure_dest_parent_chain(dst_root_dir, parent_segs, &mut created_parents) {
                Ok(d) => d,
                Err(SafeWriteError::UnsupportedPlatform) => {
                    return fail(CopyFailureReason::UnsupportedPlatform, created_parents);
                }
                Err(SafeWriteError::Symlink) => {
                    return fail(
                        CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                        created_parents,
                    );
                }
                Err(SafeWriteError::SpecialFile) => {
                    return fail(CopyFailureReason::TypeMismatch, created_parents);
                }
                Err(e) => {
                    return fail(
                        CopyFailureReason::WriteFailed(e.to_string()),
                        created_parents,
                    );
                }
            };
        if let Some(colliding) = find_name_collision(&dst_parent, file_name) {
            return fail(CopyFailureReason::NameCollision(colliding), created_parents);
        }
        match dst_parent.stat_entry(OsStr::new(file_name)) {
            Err(SafeReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(m) if m.kind == DirEntryKind::Dir => {
                return fail(CopyFailureReason::DestAppearedBeforeCreate, created_parents);
            }
            Ok(m) if m.kind == DirEntryKind::Symlink => {
                return fail(
                    CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                    created_parents,
                );
            }
            Ok(_) => return fail(CopyFailureReason::TypeMismatch, created_parents),
            Err(SafeReadError::Symlink) => {
                return fail(
                    CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                    created_parents,
                );
            }
            Err(e) => {
                return fail(
                    CopyFailureReason::WriteFailed(e.to_string()),
                    created_parents,
                );
            }
        }
        return match dst_parent.ensure_subdir_nofollow(OsStr::new(file_name)) {
            Ok((_, created)) => {
                if created {
                    let _ = dst_parent.sync_dir();
                }
                (
                    CopyItemOutcome::Succeeded {
                        backup_path: None,
                        bytes_copied: 0,
                    },
                    created_parents,
                )
            }
            Err(SafeWriteError::UnsupportedPlatform) => {
                fail(CopyFailureReason::UnsupportedPlatform, created_parents)
            }
            Err(SafeWriteError::Symlink) => fail(
                CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                created_parents,
            ),
            Err(SafeWriteError::SpecialFile) => {
                fail(CopyFailureReason::TypeMismatch, created_parents)
            }
            Err(e) => fail(
                CopyFailureReason::WriteFailed(e.to_string()),
                created_parents,
            ),
        };
    }

    let Some(expected_src) = item.source_snapshot else {
        return fail(CopyFailureReason::SourceChangedExternally, created_parents);
    };
    let Some(expected_dst) = item.dest_snapshot else {
        return fail(CopyFailureReason::DestChangedExternally, created_parents);
    };

    // Check open editor documents BEFORE touching destination filesystem
    let full_dst_path = dst_root_path.join(&item.relative_path);
    if let Err(msg) = doc_guard.check_destination_writable(&full_dst_path) {
        return fail(
            CopyFailureReason::OpenDocumentConflict(msg),
            created_parents,
        );
    }

    // 1. Open source ONCE via SafeDir + O_NOFOLLOW and verify metadata against plan snapshot
    let src_parent = match open_relative_dir(src_root_dir, parent_segs) {
        Ok(d) => d,
        Err(SafeReadError::Symlink | SafeReadError::SpecialFile) => {
            return fail(
                CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                created_parents,
            );
        }
        Err(_) => return fail(CopyFailureReason::SourceChangedExternally, created_parents),
    };
    if let Err(e) = faults.on_source_read(&item.relative_path) {
        return fail(
            CopyFailureReason::ReadFailed(e.to_string()),
            created_parents,
        );
    }
    let (mut src_file, src_meta) = match src_parent.open_file_nofollow(OsStr::new(file_name)) {
        Ok(v) => v,
        Err(SafeReadError::Symlink | SafeReadError::SpecialFile) => {
            return fail(
                CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                created_parents,
            );
        }
        Err(_) => return fail(CopyFailureReason::SourceChangedExternally, created_parents),
    };
    if src_meta.nlink != 1 {
        return fail(
            CopyFailureReason::SymlinkOrHardlinkOrSpecial,
            created_parents,
        );
    }
    if src_meta.dev != expected_src.dev
        || src_meta.ino != expected_src.ino
        || src_meta.size != expected_src.size
        || src_meta.mtime_sec != expected_src.mtime_sec
        || src_meta.mtime_nsec != expected_src.mtime_nsec
        || src_meta.mode != expected_src.mode
    {
        return fail(CopyFailureReason::SourceChangedExternally, created_parents);
    }

    // 2. Ensure destination parent chain strictly via SafeDir (O_NOFOLLOW | O_DIRECTORY per step)
    let dst_parent = match ensure_dest_parent_chain(dst_root_dir, parent_segs, &mut created_parents)
    {
        Ok(d) => d,
        Err(SafeWriteError::UnsupportedPlatform) => {
            return fail(CopyFailureReason::UnsupportedPlatform, created_parents);
        }
        Err(SafeWriteError::Symlink) => {
            return fail(
                CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                created_parents,
            );
        }
        Err(SafeWriteError::SpecialFile) => {
            return fail(CopyFailureReason::TypeMismatch, created_parents);
        }
        Err(e) => {
            return fail(
                CopyFailureReason::WriteFailed(e.to_string()),
                created_parents,
            );
        }
    };
    let Ok(dst_parent_id) = dst_parent.identity() else {
        return fail(CopyFailureReason::ParentDirChanged, created_parents);
    };
    let dst_parent_path = if parent_segs.is_empty() {
        dst_root_path.to_path_buf()
    } else {
        let mut p = dst_root_path.to_path_buf();
        for seg in parent_segs {
            p.push(seg);
        }
        p
    };

    if let Some(existing_str) = find_name_collision(&dst_parent, file_name) {
        return fail(
            CopyFailureReason::NameCollision(existing_str),
            created_parents,
        );
    }

    // 3. Re-verify destination state and take FD-based backup if Overwrite
    let mut backup_path: Option<PathBuf> = None;
    let mut expected_overwrite_snap: Option<FileSnapshot> = None;
    let target_mode: u32;

    match (&item.action, expected_dst) {
        (CopyAction::CreateNew, DestSnapshot::Absent) => {
            match dst_parent.stat_entry(OsStr::new(file_name)) {
                Err(SafeReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return fail(CopyFailureReason::DestAppearedBeforeCreate, created_parents);
                }
                Err(SafeReadError::Symlink) => {
                    return fail(
                        CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                        created_parents,
                    );
                }
                Err(e) => {
                    return fail(
                        CopyFailureReason::WriteFailed(e.to_string()),
                        created_parents,
                    );
                }
            }
            target_mode = (expected_src.mode & 0o777) | 0o600;
        }
        (CopyAction::Overwrite, DestSnapshot::Existing(exp_dst)) => {
            let (mut dst_file, dst_meta) =
                match dst_parent.open_file_nofollow(OsStr::new(file_name)) {
                    Ok(v) => v,
                    Err(SafeReadError::Symlink | SafeReadError::SpecialFile) => {
                        return fail(
                            CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                            created_parents,
                        );
                    }
                    Err(_) => {
                        return fail(CopyFailureReason::DestChangedExternally, created_parents);
                    }
                };
            if dst_meta.nlink != 1 {
                return fail(
                    CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                    created_parents,
                );
            }
            if !meta_matches_snapshot(&dst_meta, &exp_dst) {
                return fail(CopyFailureReason::DestChangedExternally, created_parents);
            }
            if let Err(e) = faults.on_backup(&item.relative_path) {
                return fail(
                    CopyFailureReason::BackupFailed(e.to_string()),
                    created_parents,
                );
            }
            let backup_doc_id = make_copy_backup_doc_id(&item.relative_path);
            let (bak_path, _) = match recovery_store.backup_original_file_from_reader(
                &backup_doc_id,
                &mut dst_file,
                exp_dst.size,
                &exp_dst.sha256,
            ) {
                Ok(v) => v,
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("changed during backup") || msg.contains("grew during backup") {
                        return fail(CopyFailureReason::DestChangedExternally, created_parents);
                    }
                    return fail(CopyFailureReason::BackupFailed(msg), created_parents);
                }
            };
            backup_path = Some(bak_path);
            expected_overwrite_snap = Some(exp_dst);
            target_mode = exp_dst.mode & 0o777;
        }
        _ => return fail(CopyFailureReason::DestChangedExternally, created_parents),
    }

    // 4. Create exclusive temp file inside destination parent directory (same filesystem)
    if let Err(e) = faults.on_temp_create(&item.relative_path) {
        return fail(
            CopyFailureReason::TempCreateFailed(e.to_string()),
            created_parents,
        );
    }
    let mut temp = match dst_parent.create_temp_exclusive(".momiji-copy-") {
        Ok(t) => t,
        Err(SafeWriteError::UnsupportedPlatform) => {
            return fail(CopyFailureReason::UnsupportedPlatform, created_parents);
        }
        Err(e) => {
            return fail(
                CopyFailureReason::TempCreateFailed(e.to_string()),
                created_parents,
            );
        }
    };

    // 4b. Phase 9-3-R1 (P93-IA-05): what the existing file has besides its content is kept, or
    // the copy is refused here, before anything of the destination changed.
    if item.action == CopyAction::Overwrite
        && let Err(e) = dst_parent.keep_attributes_of(&mut temp, OsStr::new(file_name))
    {
        return fail(attributes_failure(e), created_parents);
    }

    // 5. Stream-copy from the ALREADY-OPENED verified `src_file` FD into `temp` (64 KiB chunks)
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut bytes_copied: u64 = 0;
    let mut hooked_mid_stream = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return (CopyItemOutcome::CancelledUnexecuted, created_parents);
        }
        let n = match src_file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return fail(
                    CopyFailureReason::ReadFailed(e.to_string()),
                    created_parents,
                );
            }
        };
        if !hooked_mid_stream {
            hooked_mid_stream = true;
            faults.during_source_stream(&item.relative_path);
        }
        if let Err(e) = faults.on_temp_write(&item.relative_path) {
            return fail(
                CopyFailureReason::WriteFailed(e.to_string()),
                created_parents,
            );
        }
        if let Err(e) = temp.file_mut().write_all(&buf[..n]) {
            return fail(
                CopyFailureReason::WriteFailed(e.to_string()),
                created_parents,
            );
        }
        hasher.update(&buf[..n]);
        bytes_copied = bytes_copied.saturating_add(n as u64);
        if bytes_copied > expected_src.size {
            return fail(CopyFailureReason::SourceChangedExternally, created_parents);
        }
    }

    // 6. Verify streamed digest and post-read source FD metadata
    let copied_sha = hasher.finalize();
    if bytes_copied != expected_src.size || copied_sha != expected_src.sha256 {
        return fail(CopyFailureReason::SourceChangedExternally, created_parents);
    }
    let src_after = match crate::os_meta::file_metadata(&src_file) {
        Ok(m) => m,
        Err(_) => return fail(CopyFailureReason::SourceChangedExternally, created_parents),
    };
    if src_after.dev() != expected_src.dev
        || src_after.ino() != expected_src.ino
        || src_after.len() != expected_src.size
        || src_after.mtime() != expected_src.mtime_sec
        || src_after.mtime_nsec() != expected_src.mtime_nsec
        || src_after.nlink() != 1
    {
        return fail(CopyFailureReason::SourceChangedExternally, created_parents);
    }

    if let Err(e) = temp.set_mode(target_mode) {
        return fail(
            CopyFailureReason::WriteFailed(e.to_string()),
            created_parents,
        );
    }
    if let Err(e) = temp.apply_kept_attributes() {
        return fail(attributes_failure(e), created_parents);
    }
    if let Err(e) = temp.sync_all() {
        return fail(
            CopyFailureReason::WriteFailed(e.to_string()),
            created_parents,
        );
    }

    // 7. B-A5-03 & B-A5-01: Final pre-commit re-verification under short-lived commit reservation!
    faults.before_precommit_dest_recheck(&item.relative_path);
    if cancel.load(Ordering::Relaxed) {
        return (CopyItemOutcome::CancelledUnexecuted, created_parents);
    }

    // 7a. Acquire short-lived RAII commit reservation from live Document registry (prevents
    // concurrent edits/saves/IME/duplicate copies during final recheck -> atomic commit).
    let dest_id_hint = expected_overwrite_snap.map(|s| (s.dev, s.ino));
    let _commit_reservation =
        match doc_guard.acquire_commit_reservation(&full_dst_path, dest_id_hint) {
            Ok(g) => g,
            Err(msg) => {
                return fail(
                    CopyFailureReason::OpenDocumentConflict(msg),
                    created_parents,
                );
            }
        };
    faults.after_commit_reservation_before_sha256(&item.relative_path);

    // 7b. Re-verify BOTH root directories and destination parent directory `(dev, ino)`!
    let fresh_roots = verify_distinct_non_overlapping_roots(left_root, right_root);
    let fresh_dst_root = match fresh_roots {
        Ok((ld, lid, rd, rid)) if lid == expected_left_root_id && rid == expected_right_root_id => {
            match direction {
                CopyDirection::LeftToRight => rd,
                CopyDirection::RightToLeft => ld,
            }
        }
        _ => return fail(CopyFailureReason::RootChanged, created_parents),
    };
    let fresh_dst_parent = match open_relative_dir(&fresh_dst_root, parent_segs) {
        Ok(d) => d,
        Err(SafeReadError::Symlink | SafeReadError::SpecialFile) => {
            return fail(
                CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                created_parents,
            );
        }
        Err(_) => return fail(CopyFailureReason::ParentDirChanged, created_parents),
    };
    if fresh_dst_parent.identity().ok() != Some(dst_parent_id) {
        return fail(CopyFailureReason::ParentDirChanged, created_parents);
    }

    // 7c. Re-verify destination state immediately before commit (including streaming SHA-256
    // for Overwrite so post-backup / mid-transfer destination mutations are rejected pre-commit!).
    if let Some(colliding) = find_name_collision(&dst_parent, file_name) {
        return fail(CopyFailureReason::NameCollision(colliding), created_parents);
    }
    match item.action {
        CopyAction::CreateNew => match dst_parent.stat_entry(OsStr::new(file_name)) {
            Err(SafeReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => return fail(CopyFailureReason::DestAppearedBeforeCreate, created_parents),
            Err(SafeReadError::Symlink) => {
                return fail(
                    CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                    created_parents,
                );
            }
            Err(e) => {
                return fail(
                    CopyFailureReason::WriteFailed(e.to_string()),
                    created_parents,
                );
            }
        },
        CopyAction::Overwrite => {
            let Some(exp_dst) = expected_overwrite_snap else {
                return fail(CopyFailureReason::DestChangedExternally, created_parents);
            };
            match verify_file_matches_snapshot_streaming(
                &dst_parent,
                OsStr::new(file_name),
                &exp_dst,
                cancel,
            ) {
                Ok(true) => {}
                Ok(false) => return (CopyItemOutcome::CancelledUnexecuted, created_parents),
                Err(reason) => return fail(reason, created_parents),
            }
        }
        _ => {
            return fail(
                CopyFailureReason::CommitFailed("unexpected copy action".to_owned()),
                created_parents,
            );
        }
    }

    if let Err(e) = faults.before_commit(&item.relative_path) {
        return fail(
            CopyFailureReason::CommitFailed(e.to_string()),
            created_parents,
        );
    }
    if cancel.load(Ordering::Relaxed) {
        return (CopyItemOutcome::CancelledUnexecuted, created_parents);
    }

    // 8. Atomic commit (`RENAME_EXCL` for CreateNew, `RENAME_SWAP` for Overwrite)
    match item.action {
        CopyAction::CreateNew => {
            if let Err(err) = dst_parent.publish_new_exclusive(&mut temp, OsStr::new(file_name)) {
                return fail(
                    match err {
                        SafeWriteError::AlreadyExists => {
                            CopyFailureReason::DestAppearedBeforeCreate
                        }
                        SafeWriteError::Symlink => CopyFailureReason::SymlinkOrHardlinkOrSpecial,
                        SafeWriteError::UnsupportedPlatform => {
                            CopyFailureReason::UnsupportedPlatform
                        }
                        other => CopyFailureReason::CommitFailed(other.to_string()),
                    },
                    created_parents,
                );
            }
            if let Err(e) = faults
                .on_post_commit_sync(&item.relative_path)
                .and_then(|()| dst_parent.sync_dir())
            {
                return (
                    CopyItemOutcome::SucceededWithPostCommitWarning {
                        backup_path,
                        preserved_old_path: None,
                        bytes_copied,
                        warning: format!("post-commit directory fsync failed: {e}"),
                    },
                    created_parents,
                );
            }
            (
                CopyItemOutcome::Succeeded {
                    backup_path,
                    bytes_copied,
                },
                created_parents,
            )
        }
        CopyAction::Overwrite => {
            if let Err(err) = dst_parent.swap_existing_atomic(&mut temp, OsStr::new(file_name)) {
                return fail(
                    match err {
                        SafeWriteError::Io(e) => CopyFailureReason::CommitFailed(e.to_string()),
                        other => attributes_failure(other),
                    },
                    created_parents,
                );
            }
            // COMMIT POINT PASSED: destination now points to the newly copied file, and
            // `temp.name()` holds the swapped-out previous destination file (`temp.cleanup` is false).
            let swapped_old_path = dst_parent_path.join(temp.name());

            if let Err(e) = faults
                .on_post_commit_sync(&item.relative_path)
                .and_then(|()| dst_parent.sync_dir())
            {
                return (
                    CopyItemOutcome::SucceededWithPostCommitWarning {
                        backup_path,
                        preserved_old_path: Some(swapped_old_path),
                        bytes_copied,
                        warning: format!(
                            "post-commit directory fsync failed (old file preserved): {e}"
                        ),
                    },
                    created_parents,
                );
            }

            // B-A5-03 §4.3: Verify swapped-out old file content (metadata + streaming SHA-256)
            // BEFORE unlinking. On ANY mismatch or verification error, PRESERVE the old file
            // without deleting it and without rolling back the committed destination.
            faults.after_swap_before_old_verify(&item.relative_path, temp.name());
            if let Some(exp_dst) = expected_overwrite_snap {
                let no_cancel = AtomicBool::new(false);
                match verify_file_matches_snapshot_streaming(
                    &dst_parent,
                    temp.name(),
                    &exp_dst,
                    &no_cancel,
                ) {
                    Ok(true) => {}
                    Ok(false) | Err(_) => {
                        return (
                            CopyItemOutcome::SucceededWithPostCommitWarning {
                                backup_path,
                                preserved_old_path: Some(swapped_old_path),
                                bytes_copied,
                                warning: "post-swap old file did not match approved backup snapshot; preserved unlinked for manual recovery".to_owned(),
                            },
                            created_parents,
                        );
                    }
                }
                if let Err(e) = faults
                    .on_old_unlink(&item.relative_path)
                    .map_err(SafeWriteError::Io)
                    .and_then(|()| {
                        dst_parent.unlink_verified_entry(temp.name(), exp_dst.dev, exp_dst.ino)
                    })
                {
                    return (
                        CopyItemOutcome::SucceededWithPostCommitWarning {
                            backup_path,
                            preserved_old_path: Some(swapped_old_path),
                            bytes_copied,
                            warning: format!(
                                "post-commit old file unlink failed (old file preserved; if it is not at the reported path it was moved into a private .momiji-rm-* folder next to it): {e}"
                            ),
                        },
                        created_parents,
                    );
                }
                if let Err(e) = dst_parent.sync_dir() {
                    return (
                        CopyItemOutcome::SucceededWithPostCommitWarning {
                            backup_path,
                            preserved_old_path: None,
                            bytes_copied,
                            warning: format!("post-commit final directory fsync failed: {e}"),
                        },
                        created_parents,
                    );
                }
            }
            (
                CopyItemOutcome::Succeeded {
                    backup_path,
                    bytes_copied,
                },
                created_parents,
            )
        }
        _ => fail(
            CopyFailureReason::CommitFailed("unexpected copy action".to_owned()),
            created_parents,
        ),
    }
}

fn attributes_failure(error: SafeWriteError) -> CopyFailureReason {
    match error {
        SafeWriteError::ReadOnly => CopyFailureReason::DestReadOnly,
        SafeWriteError::AttributesNotKept(what) => CopyFailureReason::DestAttributesNotKept(what),
        SafeWriteError::MissingTarget | SafeWriteError::Conflict(_) => {
            CopyFailureReason::DestChangedExternally
        }
        SafeWriteError::Symlink | SafeWriteError::SpecialFile => {
            CopyFailureReason::SymlinkOrHardlinkOrSpecial
        }
        SafeWriteError::UnsupportedPlatform => CopyFailureReason::UnsupportedPlatform,
        other => CopyFailureReason::WriteFailed(other.to_string()),
    }
}

fn meta_matches_snapshot(meta: &DirEntryMeta, snap: &FileSnapshot) -> bool {
    meta.kind == DirEntryKind::File
        && meta.nlink == 1
        && meta.dev == snap.dev
        && meta.ino == snap.ino
        && meta.size == snap.size
        && meta.mtime_sec == snap.mtime_sec
        && meta.mtime_nsec == snap.mtime_nsec
        && meta.mode == snap.mode
}

/// Verifies that `name` inside `dir` is a single-link regular file matching `expected`
/// (`dev`, `ino`, `size`, `mtime`, `mode`, and streaming 64 KiB `SHA-256`).
/// Returns `Ok(true)` if matched, `Ok(false)` if cancelled, or `Err(CopyFailureReason)`.
fn verify_file_matches_snapshot_streaming(
    dir: &SafeDir,
    name: &OsStr,
    expected: &FileSnapshot,
    cancel: &AtomicBool,
) -> Result<bool, CopyFailureReason> {
    let (mut file, meta_before) = dir.open_file_nofollow(name).map_err(|e| match e {
        SafeReadError::Symlink | SafeReadError::SpecialFile => {
            CopyFailureReason::SymlinkOrHardlinkOrSpecial
        }
        _ => CopyFailureReason::DestChangedExternally,
    })?;
    if meta_before.nlink != 1 {
        return Err(CopyFailureReason::SymlinkOrHardlinkOrSpecial);
    }
    if !meta_matches_snapshot(&meta_before, expected) {
        return Err(CopyFailureReason::DestChangedExternally);
    }
    let Some((digest, _)) = sha256_reader_cancellable(&mut file, cancel)
        .map_err(|_| CopyFailureReason::DestChangedExternally)?
    else {
        return Ok(false);
    };
    if digest != expected.sha256 {
        return Err(CopyFailureReason::DestChangedExternally);
    }
    let meta_after = crate::os_meta::file_metadata(&file)
        .map_err(|_| CopyFailureReason::DestChangedExternally)?;
    if meta_after.dev() != expected.dev
        || meta_after.ino() != expected.ino
        || meta_after.len() != expected.size
        || meta_after.mtime() != expected.mtime_sec
        || meta_after.mtime_nsec() != expected.mtime_nsec
        || meta_after.nlink() != 1
    {
        return Err(CopyFailureReason::DestChangedExternally);
    }
    Ok(true)
}

fn ensure_dest_parent_chain(
    dst_root: &SafeDir,
    parent_segs: &[String],
    created_out: &mut Vec<String>,
) -> Result<SafeDir, SafeWriteError> {
    if parent_segs.is_empty() {
        return dst_root.open_subdir(OsStr::new(".")).map_err(|e| match e {
            SafeReadError::Symlink => SafeWriteError::Symlink,
            SafeReadError::SpecialFile => SafeWriteError::SpecialFile,
            SafeReadError::PermissionDenied => SafeWriteError::PermissionDenied,
            SafeReadError::Io(ioe) => SafeWriteError::Io(ioe),
            SafeReadError::TooLarge => SafeWriteError::Conflict("too large".to_owned()),
        });
    }
    let mut prefix = parent_segs[0].clone();
    let (mut cur, created_first) = dst_root.ensure_subdir_nofollow(OsStr::new(&parent_segs[0]))?;
    if created_first {
        created_out.push(prefix.clone());
        let _ = dst_root.sync_dir();
    }
    for seg in &parent_segs[1..] {
        prefix.push('/');
        prefix.push_str(seg);
        let (next, created) = cur.ensure_subdir_nofollow(OsStr::new(seg))?;
        if created {
            created_out.push(prefix.clone());
            let _ = cur.sync_dir();
        }
        cur = next;
    }
    Ok(cur)
}

fn make_copy_backup_doc_id(relative_path: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"momiji-folder-copy-backup:");
    h.update(relative_path.as_bytes());
    let hex = encode_hex(&h.finalize());
    format!("fcopy-{}", &hex[..16])
}

#[cfg(all(test, windows))]
mod windows_name_tests {
    use super::*;

    #[test]
    fn names_that_differ_only_in_case_are_one_file() {
        let base = std::env::temp_dir().join(format!("momiji-case-{}", std::process::id()));
        let (left, right) = (base.join("l"), base.join("r"));
        std::fs::create_dir_all(left.join("Src")).unwrap();
        std::fs::create_dir_all(right.join("src")).unwrap();
        std::fs::write(left.join("Readme.md"), "same").unwrap();
        std::fs::write(right.join("README.md"), "same").unwrap();
        std::fs::write(left.join("Src").join("a.c"), "one").unwrap();
        std::fs::write(right.join("src").join("a.c"), "two").unwrap();
        std::fs::write(left.join("X.BAK"), "x").unwrap();
        // The Kelvin sign folds to "k" but is another name for the file system.
        std::fs::write(left.join("k.txt"), "k").unwrap();
        std::fs::write(right.join("k.txt"), "k").unwrap();
        std::fs::write(right.join("\u{212a}.txt"), "kelvin").unwrap();
        let config = FolderCompareConfig {
            method: FolderCompareMethod::ExactBytes,
            exclude: FolderExcludeConfig {
                patterns: vec!["*.bak".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let result = compare_folders(&left, &right, &config, &AtomicBool::new(false), |_| {});
        std::fs::remove_dir_all(&base).unwrap();
        let status = |name: &str| {
            let entries = &result.as_ref().unwrap().entries;
            let entry = entries.iter().find(|e| e.relative_path == name);
            entry.map(|e| e.status.clone())
        };
        assert_eq!(status("Readme.md"), Some(FolderEntryStatus::Identical));
        assert_eq!(status("README.md"), None);
        assert_eq!(status("Src/a.c"), Some(FolderEntryStatus::Different));
        assert_eq!(status("k.txt"), Some(FolderEntryStatus::Identical));
        assert_eq!(status("\u{212a}.txt"), Some(FolderEntryStatus::RightOnly));
        assert_eq!(status("X.BAK"), Some(FolderEntryStatus::Excluded));
    }
}
