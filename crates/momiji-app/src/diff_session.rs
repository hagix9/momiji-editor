// SPDX-License-Identifier: Apache-2.0

//! Comparison session foundation (Additional Phase A-2 / A-2-R1 / remediated in A-2-R2).
//!
//! Provides:
//! - Strict 9-encoding decoding & binary detection for text comparison
//! - Exact-byte vs logical vs options-normalized equivalence separation
//! - Zero full-text copy on caller thread: `AppView` captures O(1) `Snapshot`,
//!   `ReadOnlyText` shares `Arc<str>`, and all materialization/diffing runs on
//!   background workers under budget & cooperative cancellation (B-A2-01)
//! - Strict single concurrent worker per session (`MAX_CONCURRENT_WORKERS = 1`),
//!   non-blocking GUI teardown, bounded latest-generation-wins result slot, and
//!   session-wide RAII memory budget (`SessionMemoryBudget` / `MemoryLease`)
//!   bounding worker working memory + pending job + uncollected result + displayed result (B-A2-R1-01)
//! - Guarded merge `Transaction` preparation and in-memory `App` application
//!   (no disk save in A-2/A-2-R2; encoding representability and merge temporary budget checked fail-closed).

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use momiji_core::diff::{
    DiffBudget, DiffCompleteness, DiffContext, DiffLimitReason, DiffOptions, DiffResult,
    DiffSessionId, DiffSideIdentity, DiffTargetId, MergeDirection, MergeError, MergeSelection,
    MergeSource, MergeSourceRequest, build_merge_transaction_with_estimate, compute_diff,
    compute_snapshot_diff, estimate_diff_result_bytes, estimate_merge_memory_bytes,
    estimate_transaction_bytes, materialize_snapshot_checked,
};
use momiji_core::{Revision, Snapshot, Transaction};
use momiji_storage::{CodecError, DecodedText, Encoding, LineEndings, encode, sha256_hex};

use crate::{App, AppError, ViewId};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_EXTERNAL_TARGET_ID: AtomicU64 = AtomicU64::new(1);
static DETACHED_STOPPING_WORKERS: AtomicUsize = AtomicUsize::new(0);
static GLOBAL_WORKER_POOL: OnceLock<Arc<WorkerPool>> = OnceLock::new();
static GLOBAL_FOLDER_MEMORY_BUDGET: OnceLock<SessionMemoryBudget> = OnceLock::new();

/// Session-wide hard resource bounds (B-A2-04 / B-A2-R1-01).
/// At most ONE actual comparison worker runs concurrently per session.
pub const MAX_CONCURRENT_WORKERS: usize = 1;
pub const MAX_ACTIVE_WORKERS: usize = 1;
pub const MAX_RETIRED_WORKERS: usize = 0;
pub const MAX_PENDING_DIFF_JOBS: usize = 1;
pub const MAX_UNCOLLECTED_RESULTS: usize = 1;
pub const MAX_DISPLAYED_RESULTS: usize = 1;

/// Process-wide hard cap on total concurrent diff workers across ALL sessions,
/// including active workers, cancelled-but-unexited workers, and detached stopping workers (B-A2-R2-02).
/// Set to 2 to allow responsive tab switching / two simultaneous compare tabs while bounding
/// process-wide worker working memory to at most `2 * 64 MiB = 128 MiB`.
pub const DEFAULT_MAX_GLOBAL_DIFF_WORKERS: usize = 2;

/// Default session-wide estimated memory budget (64 MiB, matching approved `DiffBudget::default()`).
/// Distinct from OS process RSS (which is formally accepted in A-6).
pub const DEFAULT_SESSION_MEMORY_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Returns the process-wide shared diff worker pool (`DEFAULT_MAX_GLOBAL_DIFF_WORKERS`).
pub fn global_worker_pool() -> Arc<WorkerPool> {
    Arc::clone(GLOBAL_WORKER_POOL.get_or_init(|| WorkerPool::new(DEFAULT_MAX_GLOBAL_DIFF_WORKERS)))
}

/// Returns the process-wide shared 64 MiB memory budget governing folder comparison sessions,
/// text comparison buffers, copy plans, and concurrent workers (B-A5-02).
pub(crate) fn global_shared_memory_budget() -> SessionMemoryBudget {
    GLOBAL_FOLDER_MEMORY_BUDGET
        .get_or_init(|| SessionMemoryBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES))
        .clone()
}

/// Public snapshot of the process-wide shared folder memory budget `(max, reserved, peak, leases)`.
pub fn global_shared_memory_budget_snapshot() -> (usize, usize, usize, usize) {
    global_shared_memory_budget().snapshot()
}

/// Returns the number of detached workers currently winding down after `close_nonblocking()` / `Drop`.
pub fn detached_stopping_workers() -> usize {
    DETACHED_STOPPING_WORKERS.load(Ordering::Acquire)
}

// ---------------------------------------------------------------------------
// Process-Wide Worker Permit Pool (B-A2-R2-02 / B-A3-02 / B-A3-04)
// ---------------------------------------------------------------------------

/// Category of background worker governed by the shared `WorkerPool` (B-A3-02 / B-A3-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerKind {
    Compare,
    MergePrepare,
    LoadSource,
    FolderCompare,
    FolderCopy,
}

/// Snapshot of live and peak worker permits across all categories in `WorkerPool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerPoolCounts {
    pub max_workers: usize,
    pub total_in_use: usize,
    pub compare_in_use: usize,
    pub merge_in_use: usize,
    pub load_in_use: usize,
    pub peak_total_in_use: usize,
}

struct WorkerPoolState {
    max_workers: usize,
    in_use: usize,
    compare_in_use: usize,
    merge_in_use: usize,
    load_in_use: usize,
    peak_in_use: usize,
    waiters: Vec<Weak<LatestResultSlot>>,
}

/// Process-wide (or shared) worker concurrency limiter with non-blocking RAII permits.
/// Counts every live worker across comparison, merge preparation, and source loading:
/// active, cancelled-but-unexited, and detached stopping workers (B-A2-R2-02 / B-A3-02).
pub struct WorkerPool {
    state: Mutex<WorkerPoolState>,
}

/// RAII worker launch permit. Held from BEFORE `thread::spawn` until the worker's
/// computation and owned resources have completely exited (even on cancel, panic, or spawn failure).
pub struct WorkerPermit {
    pool: Arc<WorkerPool>,
    kind: WorkerKind,
}

impl WorkerPool {
    pub fn new(max_workers: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WorkerPoolState {
                max_workers: max_workers.max(1),
                in_use: 0,
                compare_in_use: 0,
                merge_in_use: 0,
                load_in_use: 0,
                peak_in_use: 0,
                waiters: Vec::new(),
            }),
        })
    }

    pub fn max_workers(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .max_workers
    }

    /// Number of currently held worker permits across all categories
    /// (active + cancelled-unexited + detached-stopping).
    pub fn in_use(&self) -> usize {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).in_use
    }

    /// Detailed breakdown of live worker permits by category plus peak total concurrency.
    pub fn worker_counts(&self) -> WorkerPoolCounts {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        WorkerPoolCounts {
            max_workers: guard.max_workers,
            total_in_use: guard.in_use,
            compare_in_use: guard.compare_in_use,
            merge_in_use: guard.merge_in_use,
            load_in_use: guard.load_in_use,
            peak_total_in_use: guard.peak_in_use,
        }
    }

    /// Peak concurrent worker permits observed since creation (or last `reset_peak()`).
    pub fn peak_in_use(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peak_in_use
    }

    pub fn reset_peak(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.peak_in_use = guard.in_use;
    }

    fn increment_kind(guard: &mut WorkerPoolState, kind: WorkerKind) {
        guard.in_use += 1;
        match kind {
            WorkerKind::Compare | WorkerKind::FolderCompare => guard.compare_in_use += 1,
            WorkerKind::MergePrepare | WorkerKind::FolderCopy => guard.merge_in_use += 1,
            WorkerKind::LoadSource => guard.load_in_use += 1,
        }
        if guard.in_use > guard.peak_in_use {
            guard.peak_in_use = guard.in_use;
        }
    }

    /// Non-blocking permit acquisition for a specific worker category (never blocks GUI thread).
    pub fn try_acquire_typed(self: &Arc<Self>, kind: WorkerKind) -> Option<WorkerPermit> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_use < guard.max_workers {
            Self::increment_kind(&mut guard, kind);
            Some(WorkerPermit {
                pool: Arc::clone(self),
                kind,
            })
        } else {
            None
        }
    }

    /// Non-blocking permit acquisition (never blocks GUI thread).
    #[cfg(test)]
    fn try_acquire_nonblocking(self: &Arc<Self>) -> Option<WorkerPermit> {
        self.try_acquire_typed(WorkerKind::Compare)
    }

    /// Atomically attempts to acquire a worker permit for `kind` OR registers `slot` as a waiter
    /// under the SAME `WorkerPool` mutex lock (A-3 / B-A3-02 missed-notification elimination).
    fn try_acquire_typed_or_register_waiter(
        self: &Arc<Self>,
        kind: WorkerKind,
        slot: &Arc<LatestResultSlot>,
    ) -> Option<WorkerPermit> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_use < guard.max_workers {
            Self::increment_kind(&mut guard, kind);
            Some(WorkerPermit {
                pool: Arc::clone(self),
                kind,
            })
        } else {
            guard.waiters.retain(|w| w.strong_count() > 0);
            let already = guard
                .waiters
                .iter()
                .any(|w| w.as_ptr() == Arc::as_ptr(slot));
            if !already {
                guard.waiters.push(Arc::downgrade(slot));
            }
            None
        }
    }

    fn release_permit(&self, kind: WorkerKind) {
        let to_wake: Vec<Arc<LatestResultSlot>> = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.in_use = guard.in_use.saturating_sub(1);
            match kind {
                WorkerKind::Compare | WorkerKind::FolderCompare => {
                    guard.compare_in_use = guard.compare_in_use.saturating_sub(1)
                }
                WorkerKind::MergePrepare | WorkerKind::FolderCopy => {
                    guard.merge_in_use = guard.merge_in_use.saturating_sub(1);
                }
                WorkerKind::LoadSource => guard.load_in_use = guard.load_in_use.saturating_sub(1),
            }
            let mut alive = Vec::new();
            let mut kept = Vec::new();
            for weak in guard.waiters.drain(..) {
                if let Some(slot) = weak.upgrade()
                    && !slot.is_closed()
                {
                    alive.push(slot);
                    kept.push(weak);
                }
            }
            guard.waiters = kept;
            alive
        };
        // Notify outside pool mutex to prevent lock-ordering deadlocks.
        for slot in to_wake {
            slot.notify_permit_released();
        }
    }
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        self.pool.release_permit(self.kind);
    }
}

// ---------------------------------------------------------------------------
// Strict encoding decode & binary detection for comparison
// ---------------------------------------------------------------------------

/// Error returned when raw bytes cannot be safely decoded as editable/comparable text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeCompareError {
    /// Input contains NUL bytes (excluding UTF-16 BOM / UTF-16 pattern) and must not be
    /// treated as editable text.
    BinaryInput,
    /// Input contains invalid byte sequences for the selected or detected encoding.
    /// Momiji never silently substitutes U+FFFD for strict comparison decoding.
    InvalidByteSequence { encoding: Encoding, byte: usize },
    /// Encoding detection is ambiguous and requires explicit user selection.
    EncodingNeedsSelection { candidates: Vec<Encoding> },
}

impl fmt::Display for DecodeCompareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BinaryInput => f.write_str("binary input cannot be decoded as text"),
            Self::InvalidByteSequence { encoding, byte } => {
                write!(f, "invalid {encoding:?} byte sequence at offset {byte}")
            }
            Self::EncodingNeedsSelection { candidates } => {
                write!(
                    f,
                    "ambiguous encoding; explicit selection required: {candidates:?}"
                )
            }
        }
    }
}

impl std::error::Error for DecodeCompareError {}

/// Decoded text plus exact raw-byte provenance for comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedComparisonInput {
    pub text: String,
    pub encoding: Encoding,
    pub has_bom: bool,
    pub line_endings: LineEndings,
    pub raw_sha256: String,
    pub raw_len: usize,
}

/// Binary detection consistent with `grep.rs`: checks first 8 KiB for NUL bytes,
/// excluding UTF-16 BOM and UTF-16 even/odd NUL byte patterns.
pub fn looks_binary_for_diff(bytes: &[u8], explicit_encoding: Option<Encoding>) -> bool {
    if matches!(
        explicit_encoding,
        Some(Encoding::Utf16Le | Encoding::Utf16Be)
    ) {
        return false;
    }
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return false;
    }
    let sample = &bytes[..bytes.len().min(8192)];
    if !sample.contains(&0) {
        return false;
    }
    if sample.len() >= 4 && bytes.len().is_multiple_of(2) {
        let pairs = sample.len() / 2;
        let mut even_nul = 0usize;
        let mut odd_nul = 0usize;
        for chunk in sample.as_chunks::<2>().0 {
            if chunk[0] == 0 {
                even_nul += 1;
            }
            if chunk[1] == 0 {
                odd_nul += 1;
            }
        }
        if (odd_nul >= 2 && odd_nul * 3 >= pairs && even_nul == 0)
            || (even_nul >= 2 && even_nul * 3 >= pairs && odd_nul == 0)
        {
            return false;
        }
    }
    true
}

/// Decodes raw bytes strictly across all 9 supported encodings.
/// Rejects binary inputs and invalid byte sequences (no silent U+FFFD substitution).
pub fn decode_bytes_for_comparison(
    bytes: &[u8],
    explicit_encoding: Option<Encoding>,
) -> Result<DecodedComparisonInput, DecodeCompareError> {
    if looks_binary_for_diff(bytes, explicit_encoding) {
        return Err(DecodeCompareError::BinaryInput);
    }

    let decoded = DecodedText::decode(bytes.to_vec(), explicit_encoding);
    if let Some(byte) = decoded.first_invalid_byte() {
        return Err(DecodeCompareError::InvalidByteSequence {
            encoding: decoded.encoding(),
            byte,
        });
    }
    if explicit_encoding.is_none() && decoded.is_read_only() {
        return Err(DecodeCompareError::EncodingNeedsSelection {
            candidates: decoded.detection().candidates.clone(),
        });
    }

    let text = if decoded.has_bom() && matches!(decoded.encoding(), Encoding::Utf8Bom) {
        format!("\u{FEFF}{}", decoded.text())
    } else {
        decoded.text().into_owned()
    };

    Ok(DecodedComparisonInput {
        text,
        encoding: decoded.encoding(),
        has_bom: decoded.has_bom(),
        line_endings: decoded.line_endings(),
        raw_sha256: sha256_hex(bytes),
        raw_len: bytes.len(),
    })
}

/// Exact byte-for-byte comparison helper for binary or exact-byte checks.
pub fn compare_raw_bytes_exact(left: &[u8], right: &[u8]) -> bool {
    left == right
}

/// Verifies that `text` can be strictly encoded into `encoding` without silent fallback.
pub fn verify_encoding_representable(
    text: &str,
    encoding: Encoding,
    has_bom: bool,
) -> Result<Vec<u8>, CodecError> {
    encode(text, encoding, has_bom, None)
}

// ---------------------------------------------------------------------------
// Session-Wide RAII Memory Budget (B-A2-R1-01)
// ---------------------------------------------------------------------------

struct SessionBudgetInner {
    max_bytes: usize,
    reserved_bytes: usize,
    peak_bytes: usize,
    active_leases: usize,
}

#[derive(Clone)]
pub(crate) struct SessionMemoryBudget {
    inner: Arc<Mutex<SessionBudgetInner>>,
}

/// RAII memory reservation handle. Dropping a `MemoryLease` always releases
/// its exact reserved bytes, preventing leaks and double-frees across normal completion,
/// cancel, budget exceeded, error, panic, pending overwrite, stale drop, close, and Drop.
pub(crate) struct MemoryLease {
    budget: SessionMemoryBudget,
    bytes: usize,
}

impl SessionMemoryBudget {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SessionBudgetInner {
                max_bytes,
                reserved_bytes: 0,
                peak_bytes: 0,
                active_leases: 0,
            })),
        }
    }

    fn max_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .max_bytes
    }

    fn set_max_bytes(&self, max_bytes: usize) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.max_bytes = max_bytes;
    }

    fn available_bytes(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.max_bytes.saturating_sub(guard.reserved_bytes)
    }

    pub(crate) fn snapshot(&self) -> (usize, usize, usize, usize) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        (
            guard.max_bytes,
            guard.reserved_bytes,
            guard.peak_bytes,
            guard.active_leases,
        )
    }

    pub(crate) fn try_acquire(&self, bytes: usize) -> Option<MemoryLease> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let next = guard.reserved_bytes.checked_add(bytes)?;
        if next > guard.max_bytes {
            return None;
        }
        guard.reserved_bytes = next;
        if next > guard.peak_bytes {
            guard.peak_bytes = next;
        }
        guard.active_leases += 1;
        Some(MemoryLease {
            budget: self.clone(),
            bytes,
        })
    }

    /// Acquires up to `desired_bytes` (at least `min_bytes`) from remaining session budget.
    fn try_acquire_up_to(&self, min_bytes: usize, desired_bytes: usize) -> Option<MemoryLease> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let avail = guard.max_bytes.saturating_sub(guard.reserved_bytes);
        if avail < min_bytes {
            return None;
        }
        let grant = desired_bytes.min(avail);
        let next = guard.reserved_bytes.checked_add(grant)?;
        guard.reserved_bytes = next;
        if next > guard.peak_bytes {
            guard.peak_bytes = next;
        }
        guard.active_leases += 1;
        Some(MemoryLease {
            budget: self.clone(),
            bytes: grant,
        })
    }
}

impl momiji_storage::folder_compare::FolderMemoryLeaseHandle for MemoryLease {
    fn release(self: Box<Self>) {
        drop(momiji_storage::folder_compare::move_from_lease_box(self));
    }

    fn try_resize(&mut self, new_bytes: usize) -> bool {
        MemoryLease::try_resize(self, new_bytes)
    }
}

impl momiji_storage::folder_compare::FolderMemoryBudget for SessionMemoryBudget {
    fn try_reserve(
        &self,
        bytes: usize,
    ) -> Option<momiji_storage::folder_compare::FolderMemoryLease> {
        let charge = bytes.checked_add(std::mem::size_of::<MemoryLease>())?;
        let lease = self.try_acquire(charge)?;
        Some(momiji_storage::folder_compare::FolderMemoryLease::new_resizable(bytes, lease))
    }
}

impl MemoryLease {
    fn bytes(&self) -> usize {
        self.bytes
    }

    /// Resizes an existing lease (typically shrinking a worker's working-memory lease down
    /// to the exact retained size of the emitted `DiffResult`). Returns `false` if growing
    /// would exceed the session budget.
    fn try_resize(&mut self, new_bytes: usize) -> bool {
        let mut guard = self.budget.inner.lock().unwrap_or_else(|p| p.into_inner());
        if new_bytes <= self.bytes {
            let diff = self.bytes - new_bytes;
            guard.reserved_bytes = guard.reserved_bytes.saturating_sub(diff);
            self.bytes = new_bytes;
            return true;
        }
        let extra = new_bytes - self.bytes;
        let Some(next) = guard.reserved_bytes.checked_add(extra) else {
            return false;
        };
        if next > guard.max_bytes {
            return false;
        }
        guard.reserved_bytes = next;
        if next > guard.peak_bytes {
            guard.peak_bytes = next;
        }
        self.bytes = new_bytes;
        true
    }
}

impl Drop for MemoryLease {
    fn drop(&mut self) {
        let mut guard = self.budget.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.reserved_bytes = guard.reserved_bytes.saturating_sub(self.bytes);
        guard.active_leases = guard.active_leases.saturating_sub(1);
    }
}

/// Unified shared owner coupling `DiffResult` with its RAII `MemoryLease` (B-A3-R1-02).
///
/// Sharing via `Arc<LeasedDiffResult>` guarantees:
/// - The memory reservation stays active until the VERY LAST holder (displayed result,
///   active/queued merge-prepare worker, or detached winding-down worker) drops it.
/// - Cloning the `Arc` never double-counts the same result in `SessionMemoryBudget`.
/// - No API can move `DiffResult` out without its `MemoryLease`.
struct LeasedDiffResult {
    result: DiffResult,
    lease: MemoryLease,
}

impl LeasedDiffResult {
    fn new(result: DiffResult, lease: MemoryLease) -> Arc<Self> {
        Arc::new(Self { result, lease })
    }

    fn bytes(&self) -> usize {
        self.lease.bytes()
    }
}

/// RAII memory reservation handle for GUI display structures (e.g. compressed visual row index)
/// accounted under the SAME session-wide `SessionMemoryBudget` (B-A3-03).
pub struct GuiDisplayLease {
    lease: MemoryLease,
}

impl GuiDisplayLease {
    pub fn bytes(&self) -> usize {
        self.lease.bytes()
    }
}

/// Snapshot of session-wide memory accounting (estimated working + retained bytes; NOT OS RSS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffSessionMemoryUsage {
    pub max_bytes: usize,
    pub reserved_bytes: usize,
    pub peak_bytes: usize,
    pub active_leases: usize,
    pub displayed_result_bytes: usize,
    pub uncollected_result_bytes: usize,
    pub pending_job_bytes: usize,
    pub active_worker_budget_bytes: usize,
}

// ---------------------------------------------------------------------------
// Bounded Latest-Generation-Wins Result Slot with RAII Lease (B-A2-04 / B-A2-R1-01)
// ---------------------------------------------------------------------------

struct ResultSlotState {
    pending_result: Option<(DiffResult, MemoryLease)>,
    highest_generation_seen: u64,
    dropped_older_results: u64,
    panicked_generation: Option<u64>,
    closed: bool,
    worker_running: bool,
    permit_released_seq: u64,
}

struct LatestResultSlot {
    state: Mutex<ResultSlotState>,
    notify: Condvar,
}

impl LatestResultSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(ResultSlotState {
                pending_result: None,
                highest_generation_seen: 0,
                dropped_older_results: 0,
                panicked_generation: None,
                closed: false,
                worker_running: false,
                permit_released_seq: 0,
            }),
            notify: Condvar::new(),
        }
    }

    fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
    }

    fn permit_seq(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .permit_released_seq
    }

    fn notify_permit_released(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.permit_released_seq = guard.permit_released_seq.wrapping_add(1);
        self.notify.notify_all();
    }

    fn mark_worker_started(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.worker_running = true;
    }

    fn mark_worker_exited(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.worker_running = false;
        self.notify.notify_all();
    }

    /// Publishes a completed result together with its RAII `MemoryLease` without ever blocking.
    /// Older generations are immediately dropped (releasing their `MemoryLease` automatically).
    fn publish(&self, result: DiffResult, lease: MemoryLease) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.closed {
            guard.dropped_older_results += 1;
            drop(lease);
            return;
        }
        let result_gen = result.meta.compare_generation;
        if result_gen < guard.highest_generation_seen {
            guard.dropped_older_results += 1;
            drop(lease);
            return;
        }
        if let Some((prev, _)) = &guard.pending_result {
            if prev.meta.compare_generation > result_gen {
                guard.dropped_older_results += 1;
                drop(lease);
                return;
            }
            guard.dropped_older_results += 1;
        }
        guard.highest_generation_seen = result_gen;
        // Assigning replaces and drops any previous `(DiffResult, MemoryLease)`, releasing its budget.
        guard.pending_result = Some((result, lease));
        self.notify.notify_all();
    }

    /// Records a worker panic so waiters never hang indefinitely.
    fn record_panic(&self, generation: u64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.closed && generation >= guard.highest_generation_seen {
            guard.highest_generation_seen = generation;
            guard.panicked_generation = Some(generation);
        }
        self.notify.notify_all();
    }

    /// Invalidates any uncollected result older than `min_generation` (releasing its `MemoryLease`).
    fn advance_min_generation(&self, min_generation: u64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if min_generation > guard.highest_generation_seen {
            guard.highest_generation_seen = min_generation;
        }
        if let Some((prev, _)) = &guard.pending_result
            && prev.meta.compare_generation < min_generation
        {
            guard.pending_result = None;
            guard.dropped_older_results += 1;
        }
        if let Some(pgen) = guard.panicked_generation
            && pgen < min_generation
        {
            guard.panicked_generation = None;
        }
    }

    fn clear_uncollected(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.pending_result.take().is_some() {
            guard.dropped_older_results += 1;
        }
    }

    fn take_latest(&self) -> (Option<(DiffResult, MemoryLease)>, Option<u64>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            guard.pending_result.take(),
            guard.panicked_generation.take(),
        )
    }

    fn wait_until_event(
        &self,
        expected_generation: u64,
        observed_permit_seq: u64,
        waiting_for_permit: bool,
        timeout: Duration,
    ) {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.closed
            || guard.pending_result.is_some()
            || guard
                .panicked_generation
                .is_some_and(|g| g >= expected_generation)
            || (!waiting_for_permit && !guard.worker_running)
            || (waiting_for_permit && guard.permit_released_seq != observed_permit_seq)
        {
            return;
        }
        let _ = self.notify.wait_timeout(guard, timeout);
    }

    fn close(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.closed = true;
        if guard.pending_result.take().is_some() {
            guard.dropped_older_results += 1;
        }
        self.notify.notify_all();
    }

    fn stats(&self) -> (usize, usize, u64) {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (count, bytes) = match &guard.pending_result {
            Some((_, lease)) => (1, lease.bytes()),
            None => (0, 0),
        };
        (count, bytes, guard.dropped_older_results)
    }

    fn has_pending(&self) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.pending_result.is_some() || guard.panicked_generation.is_some()
    }
}

// ---------------------------------------------------------------------------
// Comparison Session & Single-Worker Management (B-A2-01, B-A2-04, B-A2-R1-01)
// ---------------------------------------------------------------------------

/// One side of a comparison session.
/// `ReadOnlyText` uses `Arc<str>` for O(1) zero-copy sharing across compare requests (B-A2-01).
#[derive(Debug, Clone)]
pub enum DiffSideSource {
    /// Live document view inside `App` (O(1) `Snapshot` capture on schedule).
    AppView { view: ViewId, read_only: bool },
    /// Immutable external read-only text shared via `Arc<str>` (e.g., clipboard, backup, disk snapshot).
    ReadOnlyText {
        target_id: u64,
        text: Arc<str>,
        encoding: Option<Encoding>,
        has_bom: bool,
        /// Verified raw-byte SHA-256 if backed by exact bytes; `None` if synthetic/unsaved.
        raw_sha256: Option<String>,
    },
}

impl DiffSideSource {
    pub fn read_only_text(
        text: impl Into<Arc<str>>,
        encoding: Option<Encoding>,
        has_bom: bool,
        raw_sha256: Option<String>,
    ) -> Self {
        Self::ReadOnlyText {
            target_id: NEXT_EXTERNAL_TARGET_ID.fetch_add(1, Ordering::Relaxed),
            text: text.into(),
            encoding,
            has_bom,
            raw_sha256,
        }
    }

    pub fn from_decoded(decoded: DecodedComparisonInput) -> Self {
        Self::ReadOnlyText {
            target_id: NEXT_EXTERNAL_TARGET_ID.fetch_add(1, Ordering::Relaxed),
            text: Arc::from(decoded.text),
            encoding: Some(decoded.encoding),
            has_bom: decoded.has_bom,
            raw_sha256: Some(decoded.raw_sha256),
        }
    }

    /// Returns the shared `Arc<str>` pointer address for `ReadOnlyText` (for sharing verification).
    pub fn shared_text_ptr(&self) -> Option<*const u8> {
        match self {
            Self::ReadOnlyText { text, .. } => Some(text.as_ptr()),
            Self::AppView { .. } => None,
        }
    }
}

/// Topology reserved for future 3-way merge extension.
#[derive(Debug, Clone)]
pub enum DiffTopology {
    TwoWay {
        left: DiffSideSource,
        right: DiffSideSource,
    },
}

/// Snapshot of live bounded resource counts held by a `DiffSession` (B-A2-04 / B-A2-R1-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffSessionResourceCounts {
    pub active_workers: usize,
    pub retired_workers: usize,
    pub pending_jobs: usize,
    pub uncollected_results: usize,
    pub displayed_results: usize,
    pub total_held_job_pairs: usize,
}

/// Errors from comparison session operations.
#[derive(Debug)]
pub enum DiffSessionError {
    SessionClosed,
    App(AppError),
    Merge(MergeError),
    NoDiffResult,
    TargetNotAppView,
    UnrepresentableInTarget(CodecError),
    WorkerPanicked { generation: u64 },
    MemoryBudgetExceeded,
}

impl fmt::Display for DiffSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionClosed => f.write_str("diff session is closed"),
            Self::App(e) => write!(f, "app error: {e}"),
            Self::Merge(e) => write!(f, "merge error: {e}"),
            Self::NoDiffResult => f.write_str("no completed diff result available"),
            Self::TargetNotAppView => f.write_str("merge target side is not an editable App view"),
            Self::UnrepresentableInTarget(e) => {
                write!(
                    f,
                    "merged text cannot be represented in target encoding: {e}"
                )
            }
            Self::WorkerPanicked { generation } => {
                write!(
                    f,
                    "diff background worker panicked at generation {generation}"
                )
            }
            Self::MemoryBudgetExceeded => {
                f.write_str("operation exceeds session-wide memory budget")
            }
        }
    }
}

impl std::error::Error for DiffSessionError {}

impl From<AppError> for DiffSessionError {
    fn from(e: AppError) -> Self {
        Self::App(e)
    }
}

impl From<MergeError> for DiffSessionError {
    fn from(e: MergeError) -> Self {
        Self::Merge(e)
    }
}

/// Zero-copy payload captured on caller thread (B-A2-01).
/// Never materializes full document text on the caller/GUI thread.
enum CapturedPayload {
    Snapshot(Snapshot),
    SharedText(Arc<str>),
}

impl CapturedPayload {
    /// Right-size shared worker requests so a small comparison leaves space
    /// for other tabs and copies. The core still enforces the actual lease.
    fn shared_working_target(&self) -> usize {
        let (bytes, lines) = match self {
            Self::Snapshot(snapshot) => (snapshot.byte_len(), snapshot.line_count()),
            Self::SharedText(text) => (text.len(), text.len().saturating_add(1)),
        };
        // Raw and normalized buffers plus space for line metadata and result rows.
        bytes
            .saturating_mul(4)
            .saturating_add(lines.saturating_mul(512))
    }
}

struct CapturedSide {
    identity: DiffSideIdentity,
    payload: CapturedPayload,
    verified_raw_sha256: Option<String>,
}

struct PendingJob {
    generation: u64,
    left: CapturedSide,
    right: CapturedSide,
    options: DiffOptions,
    budget: DiffBudget,
    /// RAII lease accounting for this pending job's metadata & retained snapshot handle.
    lease: MemoryLease,
}

struct ActiveWorker {
    handle: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    /// Shared flag set to true if the session drops/closes non-blockingly while this worker
    /// is still winding down, so the worker decrements `DETACHED_STOPPING_WORKERS` on exit.
    detached_flag: Arc<AtomicBool>,
    /// Working budget bytes currently leased to this worker (for diagnostics).
    leased_budget_bytes: usize,
}

/// Conservative metadata overhead of one queued `PendingJob` (distinct from shared `Document`/`Arc<str>`).
fn pending_job_metadata_bytes() -> usize {
    std::mem::size_of::<PendingJob>()
}

/// Executes a captured job on a background worker thread using the session-clamped `effective_budget`.
fn execute_captured_job(
    session_id: DiffSessionId,
    job: PendingJob,
    effective_budget: DiffBudget,
    cancel: &AtomicBool,
) -> DiffResult {
    let exact_bytes_equal = match (
        &job.left.verified_raw_sha256,
        &job.right.verified_raw_sha256,
    ) {
        (Some(l), Some(r)) => Some(l == r),
        _ => None,
    };
    let context = DiffContext {
        session_id: Some(session_id),
        compare_generation: job.generation,
        left: Some(job.left.identity),
        right: Some(job.right.identity),
        exact_bytes_equal,
    };

    // Release pending-job metadata lease as soon as the job finishes (RAII).
    let _pending_lease = job.lease;

    match (&job.left.payload, &job.right.payload) {
        (CapturedPayload::Snapshot(l_snap), CapturedPayload::Snapshot(r_snap)) => {
            compute_snapshot_diff(
                l_snap,
                r_snap,
                job.options,
                effective_budget,
                Some(cancel),
                context,
            )
        }
        (CapturedPayload::SharedText(l_txt), CapturedPayload::SharedText(r_txt)) => compute_diff(
            l_txt,
            r_txt,
            job.options,
            effective_budget,
            Some(cancel),
            context,
        ),
        (CapturedPayload::Snapshot(l_snap), CapturedPayload::SharedText(r_txt)) => {
            match materialize_snapshot_checked(l_snap, effective_budget, Some(cancel)) {
                Ok(l_txt) => {
                    let rem_budget = DiffBudget {
                        max_memory_bytes: effective_budget
                            .max_memory_bytes
                            .saturating_sub(l_txt.len()),
                        ..effective_budget
                    };
                    compute_diff(
                        &l_txt,
                        r_txt,
                        job.options,
                        rem_budget,
                        Some(cancel),
                        context,
                    )
                }
                Err(completeness) => aborted_result(completeness, job.options, context),
            }
        }
        (CapturedPayload::SharedText(l_txt), CapturedPayload::Snapshot(r_snap)) => {
            match materialize_snapshot_checked(r_snap, effective_budget, Some(cancel)) {
                Ok(r_txt) => {
                    let rem_budget = DiffBudget {
                        max_memory_bytes: effective_budget
                            .max_memory_bytes
                            .saturating_sub(r_txt.len()),
                        ..effective_budget
                    };
                    compute_diff(
                        l_txt,
                        &r_txt,
                        job.options,
                        rem_budget,
                        Some(cancel),
                        context,
                    )
                }
                Err(completeness) => aborted_result(completeness, job.options, context),
            }
        }
    }
}

fn aborted_result(
    completeness: DiffCompleteness,
    options: DiffOptions,
    context: DiffContext,
) -> DiffResult {
    DiffResult {
        meta: momiji_core::diff::DiffResultMeta {
            session_id: context.session_id,
            compare_generation: context.compare_generation,
            left: context.left,
            right: context.right,
            options,
            limit_reason: completeness.limit_reason(),
            completeness,
            equivalence: momiji_core::diff::DiffEquivalence::Different,
            stats: momiji_core::diff::DiffStats::default(),
        },
        hunks: Vec::new(),
        left_line_count: 0,
        right_line_count: 0,
    }
}

/// Stateful comparison session enforcing:
/// - Strict single concurrent background worker per session (`MAX_CONCURRENT_WORKERS = 1`)
/// - Process-wide worker concurrency cap via shared `WorkerPool` / RAII `WorkerPermit` (B-A2-R2-02)
/// - Session-wide RAII memory budget (`SessionMemoryBudget` / `MemoryLease`)
/// - Bounded 1-slot pending job & 1-slot latest-generation-wins result handoff
/// - Non-blocking GUI teardown (`close_nonblocking` / `Drop`) and pre-reserved RAII merge transactions.
pub struct DiffSession {
    id: DiffSessionId,
    topology: DiffTopology,
    options: DiffOptions,
    budget: DiffBudget,
    session_budget: SessionMemoryBudget,
    process_shared_budget: bool,
    worker_pool: Arc<WorkerPool>,
    compare_generation: u64,
    closed: bool,
    /// Displayed result coupled atomically with its RAII `MemoryLease` (B-A3-R1-02).
    /// Sharing via `Arc<LeasedDiffResult>` keeps the budget reserved until the last holder drops.
    latest_result: Option<Arc<LeasedDiffResult>>,
    /// Single active background worker (max 1; includes cancelled-but-not-yet-exited worker).
    active_worker: Option<ActiveWorker>,
    /// Bounded 1-slot pending job (replaces previous unstarted job on rapid edits).
    pending_job: Option<PendingJob>,
    /// Bounded 1-slot latest-generation-wins result handoff.
    result_slot: Arc<LatestResultSlot>,
    /// Single active background merge-prepare worker governed by `WorkerPool` (max 1, B-A3-02).
    active_merge_worker: Option<ActiveMergeWorker>,
    /// Bounded 1-slot waiting merge-prepare request (replaced on newer requests, B-A3-02).
    pending_merge_request: Option<QueuedMergeRequest>,
    stale_results_dropped: u64,
    coalesced_jobs: u64,
}

struct ActiveMergeWorker {
    generation: u64,
    cancel: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    detached_flag: Arc<AtomicBool>,
    outcome: Arc<Mutex<Option<Result<LeasedMergeTransaction, DiffSessionError>>>>,
    handle: JoinHandle<()>,
}

struct QueuedMergeRequest {
    generation: u64,
    direction: MergeDirection,
    selection: MergeSelection,
    cur_left: DiffSideIdentity,
    cur_right: DiffSideIdentity,
    target_view: ViewId,
    target_encoding: Encoding,
    target_snap: Snapshot,
    source_payload: CapturedPayload,
    /// Shared `Arc<LeasedDiffResult>` keeps the DiffResult's MemoryLease alive until
    /// this merge request / worker finishes and drops it (B-A3-R1-02).
    diff_arc: Arc<LeasedDiffResult>,
    /// RAII lease accounting for queued merge-prepare metadata under `SessionMemoryBudget`.
    lease: MemoryLease,
}

fn queued_merge_metadata_bytes() -> usize {
    std::mem::size_of::<QueuedMergeRequest>()
}

impl DiffSession {
    pub fn new(left: DiffSideSource, right: DiffSideSource, options: DiffOptions) -> Self {
        Self::new_with_worker_pool(left, right, options, global_worker_pool())
    }

    #[cfg(all(any(target_os = "macos", windows), feature = "native"))]
    pub(crate) fn for_native_shell(
        left: DiffSideSource,
        right: DiffSideSource,
        options: DiffOptions,
    ) -> Self {
        let mut session = Self::new(left, right, options);
        session.session_budget = global_shared_memory_budget();
        session.process_shared_budget = true;
        session
    }

    /// Creates a comparison session bound to a specific shared `WorkerPool`
    /// (production callers use `DiffSession::new`, which shares `global_worker_pool()`).
    pub fn new_with_worker_pool(
        left: DiffSideSource,
        right: DiffSideSource,
        options: DiffOptions,
        worker_pool: Arc<WorkerPool>,
    ) -> Self {
        Self {
            id: DiffSessionId(NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)),
            topology: DiffTopology::TwoWay { left, right },
            options,
            budget: DiffBudget::default(),
            session_budget: SessionMemoryBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES),
            process_shared_budget: false,
            worker_pool,
            compare_generation: 0,
            closed: false,
            latest_result: None,
            active_worker: None,
            pending_job: None,
            result_slot: Arc::new(LatestResultSlot::new()),
            active_merge_worker: None,
            pending_merge_request: None,
            stale_results_dropped: 0,
            coalesced_jobs: 0,
        }
    }

    pub fn worker_pool(&self) -> &Arc<WorkerPool> {
        &self.worker_pool
    }

    pub fn id(&self) -> DiffSessionId {
        self.id
    }

    pub fn options(&self) -> DiffOptions {
        self.options
    }

    pub fn budget(&self) -> DiffBudget {
        self.budget
    }

    pub fn set_budget(&mut self, budget: DiffBudget) {
        self.budget = budget;
    }

    pub fn session_memory_budget_bytes(&self) -> usize {
        self.session_budget.max_bytes()
    }

    /// Configures the session-wide estimated memory ceiling (also clamps future worker budgets).
    pub fn set_session_memory_budget(&mut self, max_bytes: usize) {
        self.session_budget.set_max_bytes(max_bytes);
    }

    pub fn compare_generation(&self) -> u64 {
        self.compare_generation
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn latest_result(&self) -> Option<&DiffResult> {
        self.latest_result.as_ref().map(|r| &r.result)
    }

    /// Returns true while a background comparison worker is running or queued.
    pub fn is_running(&self) -> bool {
        !self.closed && (self.active_worker.is_some() || self.pending_job.is_some())
    }

    /// Returns true while this session has a pending comparison waiting for a global worker permit.
    pub fn is_waiting_for_permit(&self) -> bool {
        !self.closed && self.active_worker.is_none() && self.pending_job.is_some()
    }

    /// Reserves `bytes` from this session's unified `SessionMemoryBudget` BEFORE allocating
    /// GUI display index structures (B-A3-03). Returns `None` if budget would be exceeded.
    pub fn try_acquire_gui_display_lease(&self, bytes: usize) -> Option<GuiDisplayLease> {
        self.session_budget
            .try_acquire(bytes)
            .map(|lease| GuiDisplayLease { lease })
    }

    /// Returns true while an asynchronous merge preparation is running or queued.
    pub fn has_pending_merge_prepare(&self) -> bool {
        !self.closed && (self.active_merge_worker.is_some() || self.pending_merge_request.is_some())
    }

    /// Returns true while a merge preparation is waiting for a global worker permit.
    pub fn is_merge_waiting_for_permit(&self) -> bool {
        !self.closed && self.active_merge_worker.is_none() && self.pending_merge_request.is_some()
    }

    /// Returns true ONLY when the GUI should keep a lightweight background polling timer active
    /// (zero idle polling when no work is in flight or waiting for a permit).
    pub fn needs_background_polling(&self) -> bool {
        !self.closed
            && (self.active_worker.is_some()
                || self.pending_job.is_some()
                || self.result_slot.has_pending()
                || self.active_merge_worker.is_some()
                || self.pending_merge_request.is_some())
    }

    /// Returns true if the displayed `latest_result` is stale relative to current session
    /// generation, options, or left/right document revisions/identities.
    pub fn is_result_stale(&self, app: &App) -> bool {
        let Some(entry) = &self.latest_result else {
            return false;
        };
        let res = &entry.result;
        if res.meta.compare_generation != self.compare_generation
            || res.meta.options != self.options
        {
            return true;
        }
        match self.current_identities(app) {
            Ok((cur_left, cur_right)) => {
                res.meta.left != Some(cur_left) || res.meta.right != Some(cur_right)
            }
            Err(_) => true,
        }
    }

    /// Returns current left and right `DiffSideIdentity` snapshots from `app`.
    pub fn side_identities(
        &self,
        app: &App,
    ) -> Result<(DiffSideIdentity, DiffSideIdentity), DiffSessionError> {
        self.current_identities(app)
    }

    pub fn stale_results_dropped(&self) -> u64 {
        let (_, _, slot_dropped) = self.result_slot.stats();
        self.stale_results_dropped + slot_dropped
    }

    pub fn coalesced_jobs(&self) -> u64 {
        self.coalesced_jobs
    }

    pub fn pending_queue_len(&self) -> usize {
        usize::from(self.pending_job.is_some())
    }

    /// Returns exact live resource counts bounded by `MAX_*` constants (B-A2-04 / B-A2-R1-01).
    pub fn resource_counts(&self) -> DiffSessionResourceCounts {
        let active_workers = usize::from(self.active_worker.is_some());
        let retired_workers = 0;
        let pending_jobs = usize::from(self.pending_job.is_some());
        let (uncollected_results, _, _) = self.result_slot.stats();
        let displayed_results = usize::from(self.latest_result.is_some());
        DiffSessionResourceCounts {
            active_workers,
            retired_workers,
            pending_jobs,
            uncollected_results,
            displayed_results,
            total_held_job_pairs: active_workers + pending_jobs,
        }
    }

    /// Returns detailed session-wide memory accounting (estimated bytes, distinct from OS RSS).
    pub fn memory_usage(&self) -> DiffSessionMemoryUsage {
        let (max_bytes, reserved_bytes, peak_bytes, active_leases) = self.session_budget.snapshot();
        let displayed_result_bytes = self.latest_result.as_ref().map_or(0, |entry| entry.bytes());
        let (_, uncollected_result_bytes, _) = self.result_slot.stats();
        let pending_job_bytes = self.pending_job.as_ref().map_or(0, |job| job.lease.bytes());
        let active_worker_budget_bytes = self
            .active_worker
            .as_ref()
            .map_or(0, |w| w.leased_budget_bytes);
        DiffSessionMemoryUsage {
            max_bytes,
            reserved_bytes,
            peak_bytes,
            active_leases,
            displayed_result_bytes,
            uncollected_result_bytes,
            pending_job_bytes,
            active_worker_budget_bytes,
        }
    }

    pub fn topology(&self) -> &DiffTopology {
        &self.topology
    }

    /// Updates comparison options and invalidates any previous diff result (N-A1-01).
    pub fn set_options(&mut self, options: DiffOptions) {
        if self.options != options {
            self.options = options;
            self.invalidate_active_work();
        }
    }

    /// Swaps left and right targets and invalidates any previous diff result (N-A1-01).
    pub fn swap_sides(&mut self) {
        let DiffTopology::TwoWay { left, right } = &mut self.topology;
        std::mem::swap(left, right);
        self.invalidate_active_work();
    }

    /// Replaces one or both comparison targets and invalidates any previous diff result (N-A1-01).
    pub fn set_sides(&mut self, left: DiffSideSource, right: DiffSideSource) {
        self.topology = DiffTopology::TwoWay { left, right };
        self.invalidate_active_work();
    }

    /// Requests cooperative cancellation of the currently running worker and invalidates
    /// the current generation without blocking the caller thread.
    pub fn cancel_current(&mut self) {
        self.invalidate_active_work();
    }

    /// Requests cooperative cancellation and waits for the active worker to actually stop,
    /// returning the measured worker-stop duration.
    pub fn cancel_and_wait_worker(&mut self) -> Duration {
        let start = Instant::now();
        self.invalidate_active_work();
        self.join_active_worker();
        start.elapsed()
    }

    /// Non-blocking close boundary safe for GUI event loops (B-A2-04 / B-A2-R1-01):
    /// signals cancellation, clears pending & displayed results (releasing their RAII leases),
    /// closes the result slot, reaps an already-finished worker, and returns immediately
    /// without blocking on `join()`.
    pub fn close_nonblocking(&mut self) {
        self.closed = true;
        self.latest_result = None;
        self.invalidate_active_work();
        self.result_slot.close();
        self.reap_finished_worker();
        // If the single worker is still winding down, detach it cleanly and track its exit.
        if let Some(worker) = self.active_worker.take() {
            if worker.finished.load(Ordering::Acquire) || worker.handle.is_finished() {
                let _ = worker.handle.join();
            } else {
                DETACHED_STOPPING_WORKERS.fetch_add(1, Ordering::AcqRel);
                worker.detached_flag.store(true, Ordering::Release);
                // Re-check in case worker exited right before `detached_flag` became visible.
                if worker.finished.load(Ordering::Acquire)
                    && worker
                        .detached_flag
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    DETACHED_STOPPING_WORKERS.fetch_sub(1, Ordering::AcqRel);
                    let _ = worker.handle.join();
                }
            }
        }
        // Detach any winding-down merge-prepare worker non-blockingly as well (B-A3-02).
        self.detach_active_merge_worker_nonblocking();
    }

    /// Closes the session permanently, cancels active compare & merge workers, and joins until stopped.
    pub fn close(&mut self) {
        self.closed = true;
        self.latest_result = None;
        self.invalidate_active_work();
        self.result_slot.close();
        self.join_active_worker();
        self.join_active_merge_worker();
    }

    /// Requests cooperative cancellation of any in-flight or queued merge preparation without blocking.
    pub fn cancel_merge_prepare(&mut self) {
        self.pending_merge_request = None;
        if let Some(mw) = &self.active_merge_worker {
            mw.cancel.store(true, Ordering::Relaxed);
            // Drop any uncollected prepared transaction immediately to release its MemoryLease.
            let _ = mw.outcome.lock().unwrap_or_else(|p| p.into_inner()).take();
        }
        self.reap_finished_merge_worker();
    }

    /// Requests cancellation of any active merge-prepare worker and waits for real thread exit.
    pub fn cancel_merge_and_wait_worker(&mut self) -> Duration {
        let start = Instant::now();
        self.cancel_merge_prepare();
        self.join_active_merge_worker();
        start.elapsed()
    }

    fn invalidate_active_work(&mut self) {
        self.compare_generation = self.compare_generation.saturating_add(1);
        self.cancel_merge_prepare();
        if self.pending_job.take().is_some() {
            self.coalesced_jobs += 1;
        }
        self.result_slot
            .advance_min_generation(self.compare_generation);
        if let Some(worker) = &self.active_worker {
            worker.cancel.store(true, Ordering::Relaxed);
        }
        self.reap_finished_worker();
    }

    /// Non-blocking check: joins and removes `active_worker` ONLY if it has actually finished.
    fn reap_finished_worker(&mut self) {
        let finished = self
            .active_worker
            .as_ref()
            .is_some_and(|w| w.finished.load(Ordering::Acquire) || w.handle.is_finished());
        if finished && let Some(worker) = self.active_worker.take() {
            let _ = worker.handle.join();
        }
    }

    fn reap_finished_merge_worker(&mut self) {
        let finished = self
            .active_merge_worker
            .as_ref()
            .is_some_and(|w| w.finished.load(Ordering::Acquire) || w.handle.is_finished());
        if finished && let Some(worker) = self.active_merge_worker.take() {
            let _ = worker
                .outcome
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            let _ = worker.handle.join();
        }
    }

    fn detach_active_merge_worker_nonblocking(&mut self) {
        if let Some(worker) = self.active_merge_worker.take() {
            worker.cancel.store(true, Ordering::Relaxed);
            let _ = worker
                .outcome
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if worker.finished.load(Ordering::Acquire) || worker.handle.is_finished() {
                let _ = worker.handle.join();
            } else {
                DETACHED_STOPPING_WORKERS.fetch_add(1, Ordering::AcqRel);
                worker.detached_flag.store(true, Ordering::Release);
                if worker.finished.load(Ordering::Acquire)
                    && worker
                        .detached_flag
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    DETACHED_STOPPING_WORKERS.fetch_sub(1, Ordering::AcqRel);
                    let _ = worker.handle.join();
                }
            }
        }
    }

    fn join_active_worker(&mut self) {
        if let Some(worker) = self.active_worker.take() {
            let _ = worker.handle.join();
        }
    }

    fn join_active_merge_worker(&mut self) {
        if let Some(worker) = self.active_merge_worker.take() {
            worker.cancel.store(true, Ordering::Relaxed);
            let _ = worker
                .outcome
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            let _ = worker.handle.join();
        }
    }

    /// O(1) zero-copy capture on caller thread (B-A2-01).
    fn capture_side(app: &App, source: &DiffSideSource) -> Result<CapturedSide, DiffSessionError> {
        match source {
            DiffSideSource::AppView { view, read_only } => {
                let doc_id = app.view(*view)?.document;
                let entry = app.document(doc_id)?;
                let snap = entry.editor.snapshot();
                let rev = snap.revision();
                let is_dirty = entry.editor.is_dirty();
                let info = app.file_info(*view)?;
                let app_read_only = entry.editor.is_read_only();
                let verified_raw_sha256 = if !is_dirty {
                    info.baseline_sha256.clone()
                } else {
                    None
                };
                Ok(CapturedSide {
                    identity: DiffSideIdentity {
                        target_id: DiffTargetId::Document(rev.document_id()),
                        revision: Some(rev),
                        read_only: *read_only || app_read_only,
                    },
                    payload: CapturedPayload::Snapshot(snap),
                    verified_raw_sha256,
                })
            }
            DiffSideSource::ReadOnlyText {
                target_id,
                text,
                raw_sha256,
                ..
            } => Ok(CapturedSide {
                identity: DiffSideIdentity {
                    target_id: DiffTargetId::External(*target_id),
                    revision: None,
                    read_only: true,
                },
                payload: CapturedPayload::SharedText(Arc::clone(text)),
                verified_raw_sha256: raw_sha256.clone(),
            }),
        }
    }

    /// Releases stale uncollected/displayed results when needed to stay within the
    /// session-wide memory budget before accepting or starting a newer generation.
    fn reclaim_stale_results_if_needed(&mut self, needed_bytes: usize) {
        if self.session_budget.available_bytes() >= needed_bytes {
            return;
        }
        self.result_slot.clear_uncollected();
        if self.session_budget.available_bytes() >= needed_bytes {
            return;
        }
        if let Some(displayed) = &self.latest_result
            && displayed.result.meta.compare_generation < self.compare_generation
        {
            self.latest_result = None;
        }
    }

    /// Product async entry point: O(1) capture + single-worker dispatch (B-A2-01 / B-A2-04 / B-A2-R1-01).
    ///
    /// Guarantees:
    /// - At most 1 actual worker runs concurrently (cancelled-but-unexited worker counts as running).
    /// - Old pending job is always replaced (releasing its RAII lease).
    /// - Never blocks the caller/GUI thread on `join()`.
    pub fn schedule_compare(&mut self, app: &App) -> Result<u64, DiffSessionError> {
        if self.closed {
            return Err(DiffSessionError::SessionClosed);
        }

        let DiffTopology::TwoWay { left, right } = &self.topology;
        let left_cap = Self::capture_side(app, left)?;
        let right_cap = Self::capture_side(app, right)?;

        self.compare_generation = self.compare_generation.saturating_add(1);
        let generation = self.compare_generation;
        self.result_slot.advance_min_generation(generation);

        // Always discard any superseded pending job (dropping its RAII lease immediately).
        if self.pending_job.take().is_some() {
            self.coalesced_jobs += 1;
        }

        // Request cancellation of any currently running worker and reap if already exited.
        if let Some(worker) = &self.active_worker {
            worker.cancel.store(true, Ordering::Relaxed);
        }
        self.reap_finished_worker();

        // Reserve metadata lease for the new job under the session-wide budget.
        let meta_bytes = pending_job_metadata_bytes();
        self.reclaim_stale_results_if_needed(meta_bytes);
        let Some(job_lease) = self.session_budget.try_acquire(meta_bytes) else {
            // Even metadata exceeds the session-wide ceiling: publish explicit BudgetExceeded.
            let ctx = DiffContext {
                session_id: Some(self.id),
                compare_generation: generation,
                left: Some(left_cap.identity),
                right: Some(right_cap.identity),
                exact_bytes_equal: None,
            };
            let res = aborted_result(
                DiffCompleteness::BudgetExceeded(DiffLimitReason::MemoryBudgetExceeded),
                self.options,
                ctx,
            );
            let zero_lease = self
                .session_budget
                .try_acquire(0)
                .expect("zero-byte lease always succeeds");
            self.result_slot.publish(res, zero_lease);
            return Ok(generation);
        };

        let mut worker_budget = self.budget;
        if self.process_shared_budget {
            let target = left_cap
                .payload
                .shared_working_target()
                .saturating_add(right_cap.payload.shared_working_target())
                .saturating_add(512 * 1024);
            worker_budget.max_memory_bytes = worker_budget.max_memory_bytes.min(target);
        }
        let job = PendingJob {
            generation,
            left: left_cap,
            right: right_cap,
            options: self.options,
            budget: worker_budget,
            lease: job_lease,
        };

        // Strict single-worker invariant: if the old worker has not exited yet, keep only
        // this latest job in the 1-slot pending queue and launch it once the old worker stops.
        if self.active_worker.is_some() {
            self.pending_job = Some(job);
            return Ok(generation);
        }

        self.spawn_job(job);
        Ok(generation)
    }

    fn spawn_job(&mut self, job: PendingJob) {
        debug_assert!(self.active_worker.is_none());
        if self.closed {
            return;
        }

        // B-A2-R2-02 + A-3 missed-notification elimination:
        // Acquire a non-blocking process-wide worker permit OR register as a waiter
        // ATOMICALLY under the same `WorkerPool` mutex lock, eliminating any race window
        // between permit check and waiter registration.
        let Some(permit) = self
            .worker_pool
            .try_acquire_typed_or_register_waiter(WorkerKind::Compare, &self.result_slot)
        else {
            self.pending_job = Some(job);
            return;
        };

        let generation = job.generation;
        let options = job.options;
        let context = DiffContext {
            session_id: Some(self.id),
            compare_generation: generation,
            left: Some(job.left.identity),
            right: Some(job.right.identity),
            exact_bytes_equal: None,
        };

        // Determine remaining session-wide memory budget available for this worker,
        // reserving headroom for at most 1 future pending-job metadata slot so a running
        // worker never starves a newer compare request's O(1) coalescing slot.
        let headroom_for_pending = pending_job_metadata_bytes();
        let avail_after_headroom = self
            .session_budget
            .available_bytes()
            .saturating_sub(headroom_for_pending);
        let desired_worker_mem = job.budget.max_memory_bytes.min(avail_after_headroom);
        let min_viable_worker_mem =
            std::mem::size_of::<DiffResult>().min(desired_worker_mem.max(1));

        self.reclaim_stale_results_if_needed(
            desired_worker_mem.saturating_add(headroom_for_pending),
        );
        let avail_after_reclaim = self
            .session_budget
            .available_bytes()
            .saturating_sub(headroom_for_pending);
        let desired_worker_mem = job.budget.max_memory_bytes.min(avail_after_reclaim);

        let Some(mut worker_lease) = self
            .session_budget
            .try_acquire_up_to(min_viable_worker_mem, desired_worker_mem)
        else {
            // Session-wide memory budget exhausted; drop `permit` & `job` immediately.
            let res = aborted_result(
                DiffCompleteness::BudgetExceeded(DiffLimitReason::MemoryBudgetExceeded),
                options,
                context,
            );
            drop(job);
            drop(permit);
            let zero_lease = self
                .session_budget
                .try_acquire(0)
                .expect("zero-byte lease always succeeds");
            self.result_slot.publish(res, zero_lease);
            return;
        };

        let leased_budget_bytes = worker_lease.bytes();
        let effective_budget = DiffBudget {
            max_memory_bytes: leased_budget_bytes,
            ..job.budget
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let finished = Arc::new(AtomicBool::new(false));
        let finished_worker = Arc::clone(&finished);
        let detached_flag = Arc::new(AtomicBool::new(false));
        let detached_worker = Arc::clone(&detached_flag);
        let slot = Arc::clone(&self.result_slot);
        let session_id = self.id;

        slot.mark_worker_started();

        let worker_context = context.clone();
        let spawn_result = thread::Builder::new().spawn(move || {
            // RAII exit guard: field drop order is declaration order, so `slot.mark_worker_exited()`
            // runs inside `drop()`, and `_permit` is dropped LAST after all owned worker resources
            // are released — eliminating any race between exit notification and permit reuse.
            struct WorkerExitGuard {
                finished: Arc<AtomicBool>,
                detached: Arc<AtomicBool>,
                slot: Arc<LatestResultSlot>,
                permit: Option<WorkerPermit>,
            }
            impl Drop for WorkerExitGuard {
                fn drop(&mut self) {
                    self.finished.store(true, Ordering::Release);
                    if self
                        .detached
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        DETACHED_STOPPING_WORKERS.fetch_sub(1, Ordering::AcqRel);
                    }
                    self.slot.mark_worker_exited();
                    // Release process-wide worker permit LAST so any woken session sees
                    // `finished == true` and all worker memory already released.
                    drop(self.permit.take());
                }
            }

            let _exit_guard = WorkerExitGuard {
                finished: finished_worker,
                detached: detached_worker,
                slot: Arc::clone(&slot),
                permit: Some(permit),
            };

            let outcome = catch_unwind(AssertUnwindSafe(move || {
                let mut result =
                    execute_captured_job(session_id, job, effective_budget, &cancel_worker);
                // Convert the worker's working-memory lease into the exact retained result lease.
                let retained_bytes = estimate_diff_result_bytes(&result);
                let fits = retained_bytes.is_some_and(|b| worker_lease.try_resize(b));
                if !fits {
                    result = aborted_result(
                        DiffCompleteness::BudgetExceeded(DiffLimitReason::MemoryBudgetExceeded),
                        options,
                        worker_context,
                    );
                    let _ = worker_lease.try_resize(0);
                }
                (result, worker_lease)
            }));

            match outcome {
                Ok((result, result_lease)) => slot.publish(result, result_lease),
                Err(_) => slot.record_panic(generation),
            }
        });

        match spawn_result {
            Ok(handle) => {
                self.active_worker = Some(ActiveWorker {
                    handle,
                    cancel,
                    finished,
                    detached_flag,
                    leased_budget_bytes,
                });
            }
            Err(err) => {
                // Thread spawn failed: `permit`, `worker_lease`, and `job` were already
                // dropped by the failed closure move; mark worker exited and surface error.
                self.result_slot.mark_worker_exited();
                let res = aborted_result(
                    DiffCompleteness::Error(format!("failed to spawn diff worker: {err}")),
                    options,
                    context,
                );
                let zero_lease = self
                    .session_budget
                    .try_acquire(0)
                    .expect("zero-byte lease always succeeds");
                self.result_slot.publish(res, zero_lease);
            }
        }
    }

    /// Synchronous comparison helper intended for deterministic unit/integration tests.
    /// Production GUI code MUST use `schedule_compare()` + `poll_results()` (B-A2-01).
    pub fn run_compare_sync(&mut self, app: &App) -> Result<&DiffResult, DiffSessionError> {
        if self.closed {
            return Err(DiffSessionError::SessionClosed);
        }
        self.invalidate_active_work();
        self.join_active_worker();

        let DiffTopology::TwoWay { left, right } = &self.topology;
        let left_cap = Self::capture_side(app, left)?;
        let right_cap = Self::capture_side(app, right)?;

        let meta_bytes = pending_job_metadata_bytes();
        self.reclaim_stale_results_if_needed(meta_bytes);
        let Some(job_lease) = self.session_budget.try_acquire(meta_bytes) else {
            return Err(DiffSessionError::MemoryBudgetExceeded);
        };

        let desired = self
            .budget
            .max_memory_bytes
            .min(self.session_budget.max_bytes());
        self.reclaim_stale_results_if_needed(desired);
        let Some(mut worker_lease) = self.session_budget.try_acquire_up_to(
            std::mem::size_of::<DiffResult>().min(desired.max(1)),
            desired,
        ) else {
            drop(job_lease);
            return Err(DiffSessionError::MemoryBudgetExceeded);
        };

        let effective_budget = DiffBudget {
            max_memory_bytes: worker_lease.bytes(),
            ..self.budget
        };
        let cancel = AtomicBool::new(false);
        let job = PendingJob {
            generation: self.compare_generation,
            left: left_cap,
            right: right_cap,
            options: self.options,
            budget: self.budget,
            lease: job_lease,
        };
        let mut result = execute_captured_job(self.id, job, effective_budget, &cancel);
        let retained_bytes = estimate_diff_result_bytes(&result);
        if !retained_bytes.is_some_and(|b| worker_lease.try_resize(b)) {
            let ctx = DiffContext {
                session_id: Some(self.id),
                compare_generation: self.compare_generation,
                left: result.meta.left,
                right: result.meta.right,
                exact_bytes_equal: None,
            };
            result = aborted_result(
                DiffCompleteness::BudgetExceeded(DiffLimitReason::MemoryBudgetExceeded),
                self.options,
                ctx,
            );
            let _ = worker_lease.try_resize(0);
        }
        self.latest_result = Some(LeasedDiffResult::new(result, worker_lease));
        Ok(&self.latest_result.as_ref().expect("just stored").result)
    }

    /// Polls the bounded latest-generation result slot, reaps a finished worker,
    /// launches any waiting pending job once the previous worker has stopped,
    /// rejects stale results (N-A1-01), and propagates worker panics explicitly (B-A2-04).
    pub fn poll_results(&mut self, app: &App) -> Result<bool, DiffSessionError> {
        if self.closed {
            return Err(DiffSessionError::SessionClosed);
        }
        self.reap_finished_worker();

        // Take any arrived result first so its old lease can be reclaimed/accepted before spawning.
        let (maybe_result, maybe_panic_gen) = self.result_slot.take_latest();
        let mut updated = false;
        if let Some(pgen) = maybe_panic_gen
            && pgen == self.compare_generation
        {
            return Err(DiffSessionError::WorkerPanicked { generation: pgen });
        }
        if let Some((result, lease)) = maybe_result {
            updated = self.try_accept_result_with_lease(app, result, lease)?;
        }

        // Launch the latest pending job ONLY after the previous worker has actually exited.
        if self.active_worker.is_none()
            && !self.closed
            && let Some(job) = self.pending_job.take()
        {
            self.spawn_job(job);
        }

        // Also advance any queued merge-prepare request waiting for a permit (B-A3-02).
        if self.active_merge_worker.is_none()
            && !self.closed
            && let Some(req) = self.pending_merge_request.take()
        {
            self.spawn_merge_prepare(req);
        }

        Ok(updated)
    }

    /// Waits up to `timeout` for the latest generation's worker result (or panic) to arrive.
    pub fn wait_for_latest(
        &mut self,
        app: &App,
        timeout: Duration,
    ) -> Result<Option<&DiffResult>, DiffSessionError> {
        if self.closed {
            return Err(DiffSessionError::SessionClosed);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let permit_seq = self.result_slot.permit_seq();
            self.poll_results(app)?;
            if let Some(entry) = &self.latest_result
                && entry.result.meta.compare_generation == self.compare_generation
            {
                return Ok(self.latest_result.as_ref().map(|r| &r.result));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let waiting_for_permit = self.active_worker.is_none() && self.pending_job.is_some();
            let remaining = deadline.saturating_duration_since(Instant::now());
            self.result_slot.wait_until_event(
                self.compare_generation,
                permit_seq,
                waiting_for_permit,
                remaining.min(Duration::from_millis(10)),
            );
        }
    }

    /// Validates an incoming `DiffResult` against current session ID, generation,
    /// options, and current left/right targets & revisions (N-A1-01).
    pub fn try_accept_result(
        &mut self,
        app: &App,
        result: DiffResult,
    ) -> Result<bool, DiffSessionError> {
        let bytes = estimate_diff_result_bytes(&result).unwrap_or(usize::MAX);
        self.reclaim_stale_results_if_needed(bytes);
        let Some(lease) = self.session_budget.try_acquire(bytes) else {
            self.stale_results_dropped += 1;
            return Ok(false);
        };
        self.try_accept_result_with_lease(app, result, lease)
    }

    fn try_accept_result_with_lease(
        &mut self,
        app: &App,
        result: DiffResult,
        lease: MemoryLease,
    ) -> Result<bool, DiffSessionError> {
        if self.closed {
            self.stale_results_dropped += 1;
            drop(lease);
            return Ok(false);
        }
        let meta = &result.meta;
        if meta.session_id != Some(self.id)
            || meta.compare_generation != self.compare_generation
            || meta.options != self.options
        {
            self.stale_results_dropped += 1;
            drop(lease);
            return Ok(false);
        }
        let (cur_left, cur_right) = self.current_identities(app)?;
        if meta.left != Some(cur_left) || meta.right != Some(cur_right) {
            self.stale_results_dropped += 1;
            drop(lease);
            return Ok(false);
        }
        if matches!(meta.completeness, DiffCompleteness::Cancelled) {
            self.stale_results_dropped += 1;
            drop(lease);
            return Ok(false);
        }
        // Replacing `latest_result` drops our Arc handle; if a background merge worker still
        // holds `Arc<LeasedDiffResult>`, its `MemoryLease` remains reserved until that worker drops it (B-A3-R1-02).
        self.latest_result = Some(LeasedDiffResult::new(result, lease));
        Ok(true)
    }

    fn current_identities(
        &self,
        app: &App,
    ) -> Result<(DiffSideIdentity, DiffSideIdentity), DiffSessionError> {
        let DiffTopology::TwoWay { left, right } = &self.topology;
        let l = Self::identity_of(app, left)?;
        let r = Self::identity_of(app, right)?;
        Ok((l, r))
    }

    fn identity_of(
        app: &App,
        source: &DiffSideSource,
    ) -> Result<DiffSideIdentity, DiffSessionError> {
        match source {
            DiffSideSource::AppView { view, read_only } => {
                let doc_id = app.view(*view)?.document;
                let entry = app.document(doc_id)?;
                let snap = entry.editor.snapshot();
                let rev = snap.revision();
                let app_ro = entry.editor.is_read_only();
                Ok(DiffSideIdentity {
                    target_id: DiffTargetId::Document(rev.document_id()),
                    revision: Some(rev),
                    read_only: *read_only || app_ro,
                })
            }
            DiffSideSource::ReadOnlyText { target_id, .. } => Ok(DiffSideIdentity {
                target_id: DiffTargetId::External(*target_id),
                revision: None,
                read_only: true,
            }),
        }
    }

    fn check_no_ime_composition(
        app: &App,
        source: &DiffSideSource,
    ) -> Result<(), DiffSessionError> {
        if let DiffSideSource::AppView { view, .. } = source
            && app.ime_state(*view)?.marked.is_some()
        {
            return Err(DiffSessionError::App(AppError::CompositionInProgress));
        }
        Ok(())
    }

    fn validate_selection_in_diff(
        diff: &DiffResult,
        selection: &MergeSelection,
    ) -> Result<(), DiffSessionError> {
        match selection {
            MergeSelection::SingleHunk(id) => {
                let hunk = diff
                    .hunk(*id)
                    .ok_or(DiffSessionError::Merge(MergeError::HunkNotFound(*id)))?;
                if !hunk.mergeable {
                    return Err(DiffSessionError::Merge(MergeError::HunkNotMergeable(*id)));
                }
            }
            MergeSelection::MultipleHunks(ids) => {
                if ids.is_empty() {
                    return Err(DiffSessionError::Merge(MergeError::EmptySelection));
                }
                for &id in ids {
                    let hunk = diff
                        .hunk(id)
                        .ok_or(DiffSessionError::Merge(MergeError::HunkNotFound(id)))?;
                    if !hunk.mergeable {
                        return Err(DiffSessionError::Merge(MergeError::HunkNotMergeable(id)));
                    }
                }
            }
            MergeSelection::AllHunks => {
                if diff.hunks.is_empty() {
                    return Err(DiffSessionError::Merge(MergeError::EmptySelection));
                }
                for hunk in &diff.hunks {
                    if !hunk.mergeable {
                        return Err(DiffSessionError::Merge(MergeError::HunkNotMergeable(
                            hunk.id,
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Builds a validated merge `Transaction` wrapped in a RAII `LeasedMergeTransaction`
    /// without mutating `App` or disk (B-A2-R2-01 / A-3 pre-apply guard metadata).
    ///
    /// Order of operations (strictly pre-allocated & zero read-only duplication):
    /// 1. Reject closed sessions or active IME composition on either side.
    /// 2. Borrow source zero-copy (`MergeSource::Snapshot` or `MergeSource::Text(&Arc<str>)`).
    /// 3. Compute zero-allocation peak memory estimate (`estimate_merge_memory_bytes`, checked arithmetic).
    /// 4. Acquire `MemoryLease` from the session-wide budget BEFORE allocating `Transaction`.
    /// 5. Build `Transaction` via `build_merge_transaction_with_estimate`.
    /// 6. Verify target encoding representability on edited replacement slices (fail-closed).
    /// 7. Resize lease to actual retained `Transaction` bytes and transfer ownership into
    ///    `LeasedMergeTransaction` together with all pre-apply re-verification metadata.
    pub fn prepare_merge_transaction(
        &self,
        app: &App,
        direction: MergeDirection,
        selection: MergeSelection,
    ) -> Result<LeasedMergeTransaction, DiffSessionError> {
        if self.closed {
            return Err(DiffSessionError::SessionClosed);
        }
        let leased_diff = self
            .latest_result
            .as_ref()
            .ok_or(DiffSessionError::NoDiffResult)?;
        let diff = &leased_diff.result;

        let DiffTopology::TwoWay { left, right } = &self.topology;
        // Reject uncommitted IME composition on either side (A-3 §7.1 / §7.3).
        Self::check_no_ime_composition(app, left)?;
        Self::check_no_ime_composition(app, right)?;

        let (cur_left, cur_right) = self.current_identities(app)?;

        let (source_side, target_view) = match (direction, left, right) {
            (MergeDirection::LeftToRight, src, DiffSideSource::AppView { view, .. }) => {
                (src, *view)
            }
            (MergeDirection::RightToLeft, DiffSideSource::AppView { view, .. }, src) => {
                (src, *view)
            }
            _ => return Err(DiffSessionError::TargetNotAppView),
        };

        let target_snap = app.snapshot(target_view)?;
        if app.view_state(target_view)?.save == crate::SaveStatus::InProgress {
            return Err(DiffSessionError::App(AppError::SaveInProgress));
        }
        let target_info = app.file_info(target_view)?;
        let target_is_utf8 = matches!(target_info.encoding, Encoding::Utf8 | Encoding::Utf8Bom);

        // Zero-copy source handle: NEVER calls `Document::new(text)` on `ReadOnlyText`.
        let source_snap_owned: Option<Snapshot> = match source_side {
            DiffSideSource::AppView { view, .. } => Some(app.snapshot(*view)?),
            DiffSideSource::ReadOnlyText { .. } => None,
        };
        let source = match (source_side, &source_snap_owned) {
            (DiffSideSource::AppView { .. }, Some(snap)) => MergeSource::Snapshot(snap),
            (DiffSideSource::ReadOnlyText { text, .. }, None) => MergeSource::Text(text.as_ref()),
            _ => unreachable!(),
        };

        let source_req = MergeSourceRequest {
            session_id: Some(self.id),
            expected_generation: self.compare_generation,
            expected_options: self.options,
            current_left: cur_left,
            current_right: cur_right,
            direction,
            selection: selection.clone(),
            source,
            target_snapshot: &target_snap,
        };

        // 1. Pre-allocation zero-copy memory estimation (checked arithmetic).
        let estimate = estimate_merge_memory_bytes(diff, &source_req, target_is_utf8).map_err(
            |e| match e {
                MergeError::MemoryBudgetExceeded => DiffSessionError::MemoryBudgetExceeded,
                other => DiffSessionError::Merge(other),
            },
        )?;

        // 2. Reserve peak budget BEFORE allocating any replacement strings or `Edit` vectors!
        let mut lease = self
            .session_budget
            .try_acquire(estimate.total_peak_bytes)
            .ok_or(DiffSessionError::MemoryBudgetExceeded)?;

        // 3. Build Transaction with exact pre-computed capacities (zero growth / zero format! realloc).
        let tx = build_merge_transaction_with_estimate(diff, &source_req, &estimate)?;

        // 4. Fail-closed streaming encoding representability check on edited replacement slices
        //    (B-A2-01 / A-4 §3: ZERO encoded output Vec<u8> allocation; per-scalar scratch <= 16 B
        //    covered by `estimate.encoding_scratch_bytes`).
        if !target_is_utf8 {
            for edit in &tx.edits {
                if !edit.replacement.is_empty() {
                    momiji_storage::validate_representable(&edit.replacement, target_info.encoding)
                        .map_err(DiffSessionError::UnrepresentableInTarget)?;
                }
            }
        }

        // 5. Defensive post-build check and resize lease to actual retained Transaction bytes.
        let actual_retained =
            estimate_transaction_bytes(&tx).ok_or(DiffSessionError::MemoryBudgetExceeded)?;
        if !lease.try_resize(actual_retained) {
            return Err(DiffSessionError::MemoryBudgetExceeded);
        }

        Ok(LeasedMergeTransaction {
            session_id: self.id,
            compare_generation: self.compare_generation,
            options: self.options,
            left_identity: cur_left,
            right_identity: cur_right,
            direction,
            selection,
            target_view,
            target_encoding: target_info.encoding,
            expected_revision: target_snap.revision(),
            transaction: tx,
            lease,
        })
    }

    /// Re-verifies ALL 12 mandatory pre-apply safety conditions immediately before applying
    /// a prepared `LeasedMergeTransaction` (A-3 §7.3).
    ///
    /// Called while holding `&mut App` so no concurrent edit can interleave between this
    /// verification and `app.apply_checked_transaction(...)`.
    fn verify_leased_merge_preconditions(
        &self,
        app: &App,
        leased: &LeasedMergeTransaction,
    ) -> Result<(), DiffSessionError> {
        // 1. Session liveness.
        if self.closed {
            return Err(DiffSessionError::SessionClosed);
        }
        // 2. Session ID match.
        if leased.session_id != self.id {
            return Err(DiffSessionError::Merge(MergeError::SessionMismatch));
        }
        // 3. Compare generation match.
        if leased.compare_generation != self.compare_generation {
            return Err(DiffSessionError::Merge(MergeError::StaleGeneration));
        }
        // 4. Compare options match.
        if leased.options != self.options {
            return Err(DiffSessionError::Merge(MergeError::OptionsChanged));
        }
        // 5. Latest result exists, matches generation/options, and completeness is merge-safe.
        let leased_diff = self
            .latest_result
            .as_ref()
            .ok_or(DiffSessionError::NoDiffResult)?;
        let diff = &leased_diff.result;
        if diff.meta.session_id != Some(self.id) {
            return Err(DiffSessionError::Merge(MergeError::SessionMismatch));
        }
        if diff.meta.compare_generation != leased.compare_generation {
            return Err(DiffSessionError::Merge(MergeError::StaleGeneration));
        }
        if diff.meta.options != leased.options {
            return Err(DiffSessionError::Merge(MergeError::OptionsChanged));
        }
        if !diff.meta.completeness.is_merge_safe() {
            return Err(DiffSessionError::Merge(MergeError::ResultNotMergeable(
                diff.meta.completeness.clone(),
            )));
        }

        // 6. Left/right identities (target_id, revision, read_only) & direction / target_view.
        let DiffTopology::TwoWay { left, right } = &self.topology;
        let (cur_left, cur_right) = self.current_identities(app)?;
        if cur_left.target_id != leased.left_identity.target_id
            || cur_right.target_id != leased.right_identity.target_id
        {
            return Err(DiffSessionError::Merge(MergeError::TargetChanged));
        }
        if cur_left.target_id == cur_right.target_id {
            return Err(DiffSessionError::Merge(MergeError::SelfMergeNotAllowed));
        }
        if cur_left.revision != leased.left_identity.revision
            || cur_right.revision != leased.right_identity.revision
        {
            return Err(DiffSessionError::Merge(MergeError::StaleRevision));
        }
        let expected_target_view = match (leased.direction, left, right) {
            (MergeDirection::LeftToRight, _, DiffSideSource::AppView { view, .. }) => *view,
            (MergeDirection::RightToLeft, DiffSideSource::AppView { view, .. }, _) => *view,
            _ => return Err(DiffSessionError::TargetNotAppView),
        };
        if expected_target_view != leased.target_view {
            return Err(DiffSessionError::Merge(MergeError::TargetChanged));
        }
        let target_read_only = match leased.direction {
            MergeDirection::LeftToRight => cur_right.read_only,
            MergeDirection::RightToLeft => cur_left.read_only,
        };
        if target_read_only
            || cur_left.read_only != leased.left_identity.read_only
            || cur_right.read_only != leased.right_identity.read_only
        {
            return Err(DiffSessionError::Merge(MergeError::TargetReadOnly));
        }

        // 7. Selected hunks still exist and are mergeable in the current diff result.
        Self::validate_selection_in_diff(diff, &leased.selection)?;

        // 8. No active IME composition on either source or target side, and target is not saving.
        Self::check_no_ime_composition(app, left)?;
        Self::check_no_ime_composition(app, right)?;
        if app.view_state(leased.target_view)?.save == crate::SaveStatus::InProgress {
            return Err(DiffSessionError::App(AppError::SaveInProgress));
        }

        // 9. Target encoding unchanged and representable (no silent fallback to UTF-8).
        let target_info = app.file_info(leased.target_view)?;
        if target_info.encoding != leased.target_encoding {
            return Err(DiffSessionError::Merge(MergeError::TargetChanged));
        }
        if !matches!(target_info.encoding, Encoding::Utf8 | Encoding::Utf8Bom) {
            for edit in &leased.transaction.edits {
                if !edit.replacement.is_empty() {
                    momiji_storage::validate_representable(&edit.replacement, target_info.encoding)
                        .map_err(DiffSessionError::UnrepresentableInTarget)?;
                }
            }
        }

        // 10. Target snapshot revision still matches expected_revision.
        if app.snapshot(leased.target_view)?.revision() != leased.expected_revision {
            return Err(DiffSessionError::Merge(MergeError::StaleRevision));
        }

        Ok(())
    }

    /// Production pre-apply guarded merge commit (A-3 §7.3):
    /// Re-verifies ALL 12 safety conditions immediately before applying while holding `&mut App`
    /// so no edit can interleave, prevents double-application by consuming `leased` and advancing
    /// `compare_generation`, and releases `MemoryLease` cleanly on both success and failure.
    pub fn apply_leased_merge(
        &mut self,
        app: &mut App,
        leased: LeasedMergeTransaction,
    ) -> Result<(), DiffSessionError> {
        let verify = self.verify_leased_merge_preconditions(app, &leased);
        let LeasedMergeTransaction {
            target_view,
            expected_revision,
            transaction,
            lease,
            ..
        } = leased;
        if let Err(err) = verify {
            drop(lease);
            return Err(err);
        }
        let apply_res = app.apply_checked_transaction(target_view, expected_revision, transaction);
        drop(lease);
        apply_res?;
        // Advance generation so any other transaction prepared against the old generation
        // cannot be double-applied.
        self.invalidate_active_work();
        Ok(())
    }

    /// Schedules asynchronous merge `Transaction` preparation under the shared `WorkerPool`
    /// (`WorkerKind::MergePrepare`, B-A3-02) so large multi-hunk scans, encoding checks, and
    /// replacement string builds NEVER stall the GUI event loop or bypass the process-wide
    /// worker concurrency cap.
    ///
    /// Guarantees:
    /// - At most 1 active merge-prepare worker per session + 1 bounded waiting slot.
    /// - Shares `WorkerPool` capacity with comparison & source-loading workers.
    /// - Newer requests cancel any running merge worker and replace any queued waiting request.
    /// - Holds `WorkerPermit` until real worker thread exit (including cancel, error, panic).
    /// - On completion, `poll_prepared_merge(app)` runs full 12-point pre-apply re-verification.
    pub fn schedule_merge_prepare(
        &mut self,
        app: &App,
        direction: MergeDirection,
        selection: MergeSelection,
    ) -> Result<u64, DiffSessionError> {
        if self.closed {
            return Err(DiffSessionError::SessionClosed);
        }
        let leased_diff = self
            .latest_result
            .as_ref()
            .ok_or(DiffSessionError::NoDiffResult)?;
        let diff = &leased_diff.result;
        if diff.meta.compare_generation != self.compare_generation {
            return Err(DiffSessionError::Merge(MergeError::StaleGeneration));
        }
        if !diff.meta.completeness.is_merge_safe() {
            return Err(DiffSessionError::Merge(MergeError::ResultNotMergeable(
                diff.meta.completeness.clone(),
            )));
        }
        let DiffTopology::TwoWay { left, right } = &self.topology;
        Self::check_no_ime_composition(app, left)?;
        Self::check_no_ime_composition(app, right)?;
        let (cur_left, cur_right) = self.current_identities(app)?;
        if cur_left.target_id == cur_right.target_id {
            return Err(DiffSessionError::Merge(MergeError::SelfMergeNotAllowed));
        }
        let (source_side, target_view) = match (direction, left, right) {
            (MergeDirection::LeftToRight, src, DiffSideSource::AppView { view, .. }) => {
                (src, *view)
            }
            (MergeDirection::RightToLeft, DiffSideSource::AppView { view, .. }, src) => {
                (src, *view)
            }
            _ => return Err(DiffSessionError::TargetNotAppView),
        };
        let target_read_only = match direction {
            MergeDirection::LeftToRight => cur_right.read_only,
            MergeDirection::RightToLeft => cur_left.read_only,
        };
        if target_read_only {
            return Err(DiffSessionError::Merge(MergeError::TargetReadOnly));
        }
        Self::validate_selection_in_diff(diff, &selection)?;

        // O(1) zero-copy captures on the GUI thread.
        let target_snap = app.snapshot(target_view)?;
        let target_encoding = app.file_info(target_view)?.encoding;
        let source_payload = match source_side {
            DiffSideSource::AppView { view, .. } => CapturedPayload::Snapshot(app.snapshot(*view)?),
            DiffSideSource::ReadOnlyText { text, .. } => {
                CapturedPayload::SharedText(Arc::clone(text))
            }
        };
        let diff_arc = Arc::clone(leased_diff);
        let generation = self.compare_generation;

        // Cancel any superseded active merge worker and replace any waiting merge request.
        self.pending_merge_request = None;
        if let Some(mw) = &self.active_merge_worker {
            mw.cancel.store(true, Ordering::Relaxed);
            let _ = mw.outcome.lock().unwrap_or_else(|p| p.into_inner()).take();
        }
        self.reap_finished_merge_worker();

        let req_lease = self
            .session_budget
            .try_acquire(queued_merge_metadata_bytes())
            .ok_or(DiffSessionError::MemoryBudgetExceeded)?;

        let req = QueuedMergeRequest {
            generation,
            direction,
            selection,
            cur_left,
            cur_right,
            target_view,
            target_encoding,
            target_snap,
            source_payload,
            diff_arc,
            lease: req_lease,
        };

        // Strict single merge-prepare worker per session: if old worker hasn't exited yet,
        // keep only this latest request in the 1-slot waiting queue.
        if self.active_merge_worker.is_some() {
            self.pending_merge_request = Some(req);
            return Ok(generation);
        }

        self.spawn_merge_prepare(req);
        Ok(generation)
    }

    fn spawn_merge_prepare(&mut self, req: QueuedMergeRequest) {
        debug_assert!(self.active_merge_worker.is_none());
        if self.closed || req.generation != self.compare_generation {
            return;
        }

        // B-A3-02: Acquire a WorkerPool permit OR atomically register as a waiter.
        let Some(permit) = self
            .worker_pool
            .try_acquire_typed_or_register_waiter(WorkerKind::MergePrepare, &self.result_slot)
        else {
            self.pending_merge_request = Some(req);
            return;
        };

        let session_id = self.id;
        let generation = req.generation;
        let options = self.options;
        let session_budget = self.session_budget.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_w = Arc::clone(&cancel);
        let finished = Arc::new(AtomicBool::new(false));
        let finished_w = Arc::clone(&finished);
        let detached_flag = Arc::new(AtomicBool::new(false));
        let detached_w = Arc::clone(&detached_flag);
        let outcome: Arc<Mutex<Option<Result<LeasedMergeTransaction, DiffSessionError>>>> =
            Arc::new(Mutex::new(None));
        let outcome_w = Arc::clone(&outcome);
        let slot = Arc::clone(&self.result_slot);

        let spawn_result = thread::Builder::new().spawn(move || {
            // RAII exit guard ensures `WorkerPermit` is released LAST, strictly AFTER
            // all worker allocations (`diff_arc`, `tx`, `req.lease`) have been dropped.
            struct MergeWorkerExitGuard {
                finished: Arc<AtomicBool>,
                detached: Arc<AtomicBool>,
                slot: Arc<LatestResultSlot>,
                permit: Option<WorkerPermit>,
            }
            impl Drop for MergeWorkerExitGuard {
                fn drop(&mut self) {
                    self.finished.store(true, Ordering::Release);
                    if self
                        .detached
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        DETACHED_STOPPING_WORKERS.fetch_sub(1, Ordering::AcqRel);
                    }
                    self.slot.notify_permit_released();
                    drop(self.permit.take());
                }
            }

            let _exit_guard = MergeWorkerExitGuard {
                finished: finished_w,
                detached: detached_w,
                slot,
                permit: Some(permit),
            };

            let cancel_post = Arc::clone(&cancel_w);
            let res = catch_unwind(AssertUnwindSafe(move || {
                // Release queued metadata lease when worker finishes.
                let _req_lease = req.lease;
                if cancel_w.load(Ordering::Relaxed) {
                    return Err(DiffSessionError::Merge(MergeError::StaleGeneration));
                }
                let target_is_utf8 =
                    matches!(req.target_encoding, Encoding::Utf8 | Encoding::Utf8Bom);
                let source = match &req.source_payload {
                    CapturedPayload::Snapshot(snap) => MergeSource::Snapshot(snap),
                    CapturedPayload::SharedText(text) => MergeSource::Text(text.as_ref()),
                };
                let mut selection = req.selection;
                if let MergeSelection::MultipleHunks(ids) = &mut selection {
                    ids.sort_unstable();
                    ids.dedup();
                }
                let source_req = MergeSourceRequest {
                    session_id: Some(session_id),
                    expected_generation: generation,
                    expected_options: options,
                    current_left: req.cur_left,
                    current_right: req.cur_right,
                    direction: req.direction,
                    selection,
                    source,
                    target_snapshot: &req.target_snap,
                };
                let estimate = momiji_core::diff::estimate_merge_memory_bytes_cancellable(
                    &req.diff_arc.result,
                    &source_req,
                    target_is_utf8,
                    Some(&cancel_w),
                )
                .map_err(|e| match e {
                    MergeError::MemoryBudgetExceeded => DiffSessionError::MemoryBudgetExceeded,
                    other => DiffSessionError::Merge(other),
                })?;
                if cancel_w.load(Ordering::Relaxed) {
                    return Err(DiffSessionError::Merge(MergeError::StaleGeneration));
                }
                let mut lease = session_budget
                    .try_acquire(estimate.total_peak_bytes)
                    .ok_or(DiffSessionError::MemoryBudgetExceeded)?;
                let tx = momiji_core::diff::build_merge_transaction_with_estimate_cancellable(
                    &req.diff_arc.result,
                    &source_req,
                    &estimate,
                    Some(&cancel_w),
                )?;
                if cancel_w.load(Ordering::Relaxed) {
                    drop(lease);
                    return Err(DiffSessionError::Merge(MergeError::StaleGeneration));
                }
                if !target_is_utf8 {
                    for edit in &tx.edits {
                        if cancel_w.load(Ordering::Relaxed) {
                            drop(lease);
                            return Err(DiffSessionError::Merge(MergeError::StaleGeneration));
                        }
                        if !edit.replacement.is_empty() {
                            momiji_storage::validate_representable(
                                &edit.replacement,
                                req.target_encoding,
                            )
                            .map_err(DiffSessionError::UnrepresentableInTarget)?;
                        }
                    }
                }
                let actual_retained = estimate_transaction_bytes(&tx)
                    .ok_or(DiffSessionError::MemoryBudgetExceeded)?;
                if !lease.try_resize(actual_retained) {
                    return Err(DiffSessionError::MemoryBudgetExceeded);
                }
                if cancel_w.load(Ordering::Relaxed) {
                    drop(lease);
                    return Err(DiffSessionError::Merge(MergeError::StaleGeneration));
                }
                Ok(LeasedMergeTransaction {
                    session_id,
                    compare_generation: generation,
                    options,
                    left_identity: req.cur_left,
                    right_identity: req.cur_right,
                    direction: req.direction,
                    selection: source_req.selection,
                    target_view: req.target_view,
                    target_encoding: req.target_encoding,
                    expected_revision: req.target_snap.revision(),
                    transaction: tx,
                    lease,
                })
            }))
            .unwrap_or(Err(DiffSessionError::WorkerPanicked { generation }));

            // Only publish if not cancelled (otherwise drop immediately to release MemoryLease).
            if !cancel_post.load(Ordering::Relaxed) {
                *outcome_w.lock().unwrap_or_else(|p| p.into_inner()) = Some(res);
            }
        });

        match spawn_result {
            Ok(handle) => {
                self.active_merge_worker = Some(ActiveMergeWorker {
                    generation,
                    cancel,
                    finished,
                    detached_flag,
                    outcome,
                    handle,
                });
            }
            Err(_) => {
                // Spawn failed: permit & req dropped automatically.
            }
        }
    }

    /// Polls an in-flight asynchronous merge preparation. Once ready, applies it atomically
    /// through `apply_leased_merge()` (with full 12-point pre-apply re-verification),
    /// and launches any queued merge request once the previous worker has exited.
    pub fn poll_prepared_merge(&mut self, app: &mut App) -> Option<Result<(), DiffSessionError>> {
        let ready = self
            .active_merge_worker
            .as_ref()
            .is_some_and(|w| w.finished.load(Ordering::Acquire) || w.handle.is_finished());
        if !ready {
            // If no active worker, try launching any permit-waiting queued merge request.
            if self.active_merge_worker.is_none()
                && !self.closed
                && let Some(req) = self.pending_merge_request.take()
            {
                self.spawn_merge_prepare(req);
            }
            return None;
        }
        let worker = self.active_merge_worker.take()?;
        let cancelled = worker.cancel.load(Ordering::Relaxed);
        let outcome = worker
            .outcome
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let _ = worker.handle.join();

        // Launch any waiting merge request now that the old worker has fully exited.
        if !self.closed
            && let Some(req) = self.pending_merge_request.take()
        {
            self.spawn_merge_prepare(req);
        }

        if cancelled || self.closed || worker.generation != self.compare_generation {
            drop(outcome);
            return None;
        }
        let Some(result) = outcome else {
            return Some(Err(DiffSessionError::WorkerPanicked {
                generation: worker.generation,
            }));
        };
        match result {
            Ok(leased) => Some(self.apply_leased_merge(app, leased)),
            Err(err) => Some(Err(err)),
        }
    }

    /// Applies a validated merge `Transaction` atomically to the in-memory `App` target document
    /// (supports single-step Undo/Redo; never writes to disk in A-2/A-3).
    /// Runs the full 12-point pre-apply re-verification under `&mut App` before applying.
    pub fn apply_merge_to_app(
        &self,
        app: &mut App,
        direction: MergeDirection,
        selection: MergeSelection,
    ) -> Result<(), DiffSessionError> {
        let leased = self.prepare_merge_transaction(app, direction, selection)?;
        let verify = self.verify_leased_merge_preconditions(app, &leased);
        let LeasedMergeTransaction {
            target_view,
            expected_revision,
            transaction,
            lease,
            ..
        } = leased;
        if let Err(err) = verify {
            drop(lease);
            return Err(err);
        }
        let res = app.apply_checked_transaction(target_view, expected_revision, transaction);
        drop(lease);
        res?;
        Ok(())
    }
}

/// RAII owner coupling a prepared merge `Transaction` with its session-wide `MemoryLease`
/// and full pre-apply re-verification metadata (B-A2-R2-01 / A-3 §7.3).
/// The reservation remains held for the exact lifetime of this struct — whether kept by the caller,
/// dropped unused, or applied to `App` (after which `Document`'s own `HistoryLimits` owns undo memory).
pub struct LeasedMergeTransaction {
    session_id: DiffSessionId,
    compare_generation: u64,
    options: DiffOptions,
    left_identity: DiffSideIdentity,
    right_identity: DiffSideIdentity,
    direction: MergeDirection,
    selection: MergeSelection,
    target_view: ViewId,
    target_encoding: Encoding,
    expected_revision: Revision,
    transaction: Transaction,
    lease: MemoryLease,
}

impl LeasedMergeTransaction {
    pub fn session_id(&self) -> DiffSessionId {
        self.session_id
    }

    pub fn compare_generation(&self) -> u64 {
        self.compare_generation
    }

    pub fn direction(&self) -> MergeDirection {
        self.direction
    }

    pub fn target_view(&self) -> ViewId {
        self.target_view
    }

    pub fn target_encoding(&self) -> Encoding {
        self.target_encoding
    }

    pub fn expected_revision(&self) -> Revision {
        self.expected_revision
    }

    pub fn transaction(&self) -> &Transaction {
        &self.transaction
    }

    /// Bytes currently reserved in the session-wide budget for this live `Transaction`.
    pub fn reserved_bytes(&self) -> usize {
        self.lease.bytes()
    }

    /// Production-safe application: delegates to `DiffSession::apply_leased_merge`,
    /// re-verifying all 12 pre-apply safety conditions atomically under `&mut App`.
    pub fn apply_verified(
        self,
        session: &mut DiffSession,
        app: &mut App,
    ) -> Result<(), DiffSessionError> {
        session.apply_leased_merge(app, self)
    }

    /// Low-level target-revision-only application retained for A-2-R3/R4 unit compatibility.
    /// Production GUI code MUST use `DiffSession::apply_leased_merge` or `apply_verified`.
    pub fn apply(self, app: &mut App) -> Result<(), AppError> {
        let Self {
            target_view,
            expected_revision,
            transaction,
            lease,
            ..
        } = self;
        let res = app.apply_checked_transaction(target_view, expected_revision, transaction);
        drop(lease);
        res
    }
}

impl Drop for DiffSession {
    fn drop(&mut self) {
        // Non-blocking teardown avoids deadlocks or GUI event-loop stalls on Drop (B-A2-04).
        self.close_nonblocking();
    }
}

// ---------------------------------------------------------------------------
// Safe Bounded Asynchronous Comparison Source Loading (B-A3-04 / B-A3-R1-03 / B-A3-R1-04)
// ---------------------------------------------------------------------------

/// Default maximum bytes read when loading a comparison target or disk original.
pub const DEFAULT_MAX_COMPARE_LOAD_BYTES: u64 = momiji_storage::DEFAULT_MAX_EDITABLE_BYTES;

/// Default shared memory budget for `ComparisonLoadManager` (64 MiB; covers raw bytes,
/// Vec->Arc coexistence, decoded text, temporary decode buffers, queued metadata,
/// uncollected results, and pending two-sided load pairs).
pub const DEFAULT_COMPARE_LOAD_BUDGET_BYTES: usize = DEFAULT_SESSION_MEMORY_BUDGET_BYTES;

/// Mode for loading a file into a comparison pane or bounded conflict-reload path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComparisonLoadMode {
    /// Load as an editable `OpenDocument` (respecting existing read-only / encoding rules).
    EditableDocument,
    /// Load as a strict read-only disk snapshot (e.g. "Saved on Disk" comparison).
    ReadOnlyDiskSnapshot,
    /// Load ONCE under the shared comparison load budget & WorkerPool while strictly
    /// verifying that the actually read bytes & metadata match `approved_fingerprint` (B-A4-R1-01).
    ConflictDiscardReload {
        approved_fingerprint: Box<momiji_storage::FileFingerprint>,
        fallback_encoding: Option<Encoding>,
    },
}

/// Successfully loaded comparison target payload.
pub enum LoadedComparisonTarget {
    Document(crate::OpenDocument),
    ReadOnlyDecoded(DecodedComparisonInput),
}

/// RAII memory reservation handle for loaded comparison sources under `ComparisonLoadManager`'s
/// shared `SessionMemoryBudget` (B-A3-R1-03).
pub struct LoadMemoryLease {
    lease: MemoryLease,
}

impl LoadMemoryLease {
    pub fn bytes(&self) -> usize {
        self.lease.bytes()
    }
}

/// Loaded comparison target coupled atomically with its `LoadMemoryLease` (B-A3-R1-03).
pub struct LeasedLoadedTarget {
    pub target: LoadedComparisonTarget,
    pub lease: LoadMemoryLease,
}

/// Immediate rejection reason when `ComparisonLoadManager::schedule_load()` cannot accept a request
/// (B-A3-R1-04 / B-A3-R2-02: never silently drops oldest queued requests or uncollected events).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadScheduleError {
    QueueFull,
    MemoryBudgetExceeded,
    RequestIdExhausted,
    Closed,
}

impl fmt::Display for LoadScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull => {
                f.write_str("comparison load queue or outstanding request limit is full")
            }
            Self::MemoryBudgetExceeded => {
                f.write_str("comparison load exceeds shared memory budget")
            }
            Self::RequestIdExhausted => f.write_str("comparison load request ID space exhausted"),
            Self::Closed => f.write_str("comparison load manager is closed"),
        }
    }
}

impl std::error::Error for LoadScheduleError {}

/// Fail-closed error from bounded comparison source loading (B-A3-04 / B-A3-R1-03).
#[derive(Debug)]
pub enum ComparisonLoadError {
    Cancelled,
    File(momiji_storage::FileError),
    Decode(DecodeCompareError),
    MemoryBudgetExceeded,
    SpawnFailed,
    WorkerPanicked,
}

impl fmt::Display for ComparisonLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("comparison source loading was cancelled"),
            Self::File(e) => write!(f, "file load error: {e}"),
            Self::Decode(e) => write!(f, "strict decode error: {e}"),
            Self::MemoryBudgetExceeded => f.write_str("comparison source exceeds memory budget"),
            Self::SpawnFailed => f.write_str("failed to spawn comparison load worker"),
            Self::WorkerPanicked => f.write_str("comparison load worker panicked"),
        }
    }
}

impl std::error::Error for ComparisonLoadError {}

/// Guaranteed terminal outcome for EVERY accepted load request (B-A3-R1-04).
#[allow(clippy::large_enum_variant)] // short-lived terminal value; boxing would complicate the recovery match
pub enum LoadTerminalOutcome {
    Completed(LeasedLoadedTarget),
    Failed(ComparisonLoadError),
    Cancelled,
    Superseded,
    WorkerPanicked,
    SessionClosed,
}

/// Conservative checked upper bound for `Document::new()` (Ropey 1.6.1 `Rope::from_str`)
/// plus `opened_entry()` / `App::attach_opened()` managed heap allocations (B-A3-R3-01).
///
/// Derivation from Cargo.lock-pinned Ropey 1.6.1 (`src/tree/mod.rs`, `src/rope_builder.rs`,
/// 64-bit target):
/// - Every `Arc<Node>` (Leaf or Internal) is compile-time asserted to 1,024 bytes.
/// - `NodeText` (`SmallVec<[u8; MAX_BYTES]>`) stays 100% inline during `from_str` (0 spill).
/// - Worst-case UTF-8 4-byte / CRLF boundary split leaves >= `MAX_BYTES - 3` (>= 980 B/leaf).
/// - `MAX_CHILDREN = 24`, `MIN_CHILDREN = 12` => internal nodes <= L/11 + tree height.
/// - Combined node upper bound: (12/11)*(1024/980)*text_len + 10*1024 ~= 1.14*text_len + 10 KiB.
/// - `1.25 * text_len + 16 KiB` provides ~10% proportional headroom and covers empty/small
///   documents, tree height transitions, `fix_tree_seam`, bounded 256 B shebang `first_line`,
///   `TrackedText`, and `App` `BTreeMap` registration overhead.
pub fn estimate_editable_document_attach_bytes(
    text_len: usize,
    materializes_text: bool,
) -> Option<usize> {
    // Rope build overhead (text + 1/4 + fixed slack), plus the transient decoded-text
    // materialization when the source is Lazy (R6 cycle 2: the String is built during
    // attach and dropped afterwards, so the attach peak includes it exactly once).
    let transient = if materializes_text { text_len } else { 0 };
    text_len
        .checked_add(text_len / 4)?
        .checked_add(16 * 1024)?
        .checked_add(transient)
}

/// Pre-flight checked-arithmetic stage-peak memory estimator for loading a file of `file_len`
/// bytes (B-A3-R1-03 / B-A3-R2-01 / B-A3-R3-01).
///
/// Accounts explicitly for managed Rust container capacities across every lifecycle stage:
/// - Stage A (raw file read -> `Arc<[u8]>`): exact `Vec<u8>` + `Arc<[u8]>` coexistence (`2 * raw_len`)
/// - Stage B (2-pass exact decode + `Vec<Boundary>` table proportional to input size)
/// - Stage C (mode-specific materialization):
///   - `ReadOnlyDiskSnapshot`: `LoadedFile` + exact-reserved read-only owned `String` (with BOM)
///     coexistence BEFORE `drop(loaded)`, AND `String -> Arc<str>` handoff coexistence in GUI
///   - `EditableDocument`: `LoadedFile` (`raw` + `text` + `boundaries`) + `Document::new` Rope build
///     via `estimate_editable_document_attach_bytes`
///
/// Note: `encoding_rs` static conversion tables are fixed ROM data; per-character `decode_rs`
/// calls on non-ASCII legacy bytes allocate at most one short transient `String` (<= 16 B) that
/// is dropped immediately on return, well within `metadata_overhead` (1,024 B).
/// `JIS_0212` `OnceLock` in `codec.rs` is only used during encoding, never during decoding.
/// Allocator-internal bucket rounding and OS-level process RSS are distinct from this managed bound.
pub fn estimate_load_peak_bytes(
    file_len: u64,
    explicit_encoding: Option<Encoding>,
    mode: ComparisonLoadMode,
) -> Option<usize> {
    let raw_len = usize::try_from(file_len).ok()?;
    let metadata_overhead = 1024usize;
    let raw_peak = raw_len.checked_mul(2)?.checked_add(metadata_overhead)?;
    let decoded_max = momiji_storage::worst_case_decoded_utf8_bytes(raw_len, explicit_encoding)?;
    let boundaries_max = momiji_storage::max_boundary_table_bytes(raw_len)?;

    let stage_decode_base = raw_len
        .checked_add(decoded_max)?
        .checked_add(boundaries_max)?
        .checked_add(metadata_overhead)?;

    match mode {
        ComparisonLoadMode::ReadOnlyDiskSnapshot => {
            // Stage B: LoadedFile + newly exact-reserved owned String (including 3-byte UTF-8 BOM).
            let ro_string_max = decoded_max.checked_add(3)?;
            let stage_clone = stage_decode_base.checked_add(ro_string_max)?;
            // Stage C: GUI `DiffSideSource::from_decoded` converts `String` -> `Arc<str>` (2x coexist).
            let stage_arc_handoff = ro_string_max.checked_mul(2)?.checked_add(128)?;
            Some(raw_peak.max(stage_clone).max(stage_arc_handoff))
        }
        ComparisonLoadMode::EditableDocument | ComparisonLoadMode::ConflictDiscardReload { .. } => {
            // Stage C: `OpenDocument` retained in `DocumentStorage` + `Document::new` Rope build.
            // `stage_decode_base` already reserves `decoded_max` once; with Lazy sources
            // that term now represents the attach-time transient materialization instead
            // of a decode-time retained String, so the attach overhead must not add it again.
            let rope_build_overhead = estimate_editable_document_attach_bytes(decoded_max, false)?;
            let stage_doc_attach = stage_decode_base.checked_add(rope_build_overhead)?;
            Some(raw_peak.max(stage_doc_attach))
        }
    }
}

fn load_comparison_source_with_budget(
    path: &std::path::Path,
    explicit_encoding: Option<Encoding>,
    mode: ComparisonLoadMode,
    max_bytes: u64,
    budget: &SessionMemoryBudget,
    cancel: Option<&AtomicBool>,
) -> Result<LeasedLoadedTarget, ComparisonLoadError> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(ComparisonLoadError::Cancelled);
    }
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    if momiji_storage::known_network_mount(path).is_some() {
        return Err(ComparisonLoadError::File(
            momiji_storage::FileError::Conflict(momiji_storage::Conflict::NetworkLocation),
        ));
    }

    // Pre-read metadata check: reject symlink/non-regular/oversize AND reserve full stage-peak
    // budget BEFORE reading a single byte from disk (B-A3-R1-03 / B-A3-R2-01).
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| ComparisonLoadError::File(momiji_storage::FileError::Io(e)))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(ComparisonLoadError::File(
            momiji_storage::FileError::Conflict(momiji_storage::Conflict::UnsafePath),
        ));
    }
    let effective_limit = max_bytes.min(DEFAULT_MAX_COMPARE_LOAD_BYTES);
    let pre_len = meta.len();
    if pre_len > effective_limit {
        return Err(ComparisonLoadError::File(
            momiji_storage::FileError::TooLarge {
                maximum: effective_limit,
            },
        ));
    }

    let peak_bytes = estimate_load_peak_bytes(pre_len, explicit_encoding, mode.clone())
        .ok_or(ComparisonLoadError::MemoryBudgetExceeded)?;
    let mut lease = budget
        .try_acquire(peak_bytes)
        .ok_or(ComparisonLoadError::MemoryBudgetExceeded)?;

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(ComparisonLoadError::Cancelled);
    }

    // Clamp `open_limited` to `pre_len` (within `effective_limit`) so mid-read growth cannot
    // exceed the pre-reserved peak budget; TOCTOU & size growth fail closed in `open_limited`.
    let read_limit = pre_len.min(effective_limit);
    let loaded = match &mode {
        ComparisonLoadMode::ConflictDiscardReload {
            approved_fingerprint,
            fallback_encoding,
        } => momiji_storage::LoadedFile::open_limited_matching_fingerprint(
            path,
            *fallback_encoding,
            read_limit,
            approved_fingerprint,
        )
        .map_err(ComparisonLoadError::File)?,
        ComparisonLoadMode::EditableDocument | ComparisonLoadMode::ReadOnlyDiskSnapshot => {
            momiji_storage::LoadedFile::open_limited(path, explicit_encoding, read_limit)
                .map_err(ComparisonLoadError::File)?
        }
    };

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(ComparisonLoadError::Cancelled);
    }

    // B-A3-R2-01: Keep the FULL `peak_bytes` reservation intact until all temporary clones
    // complete and unneeded buffers are actually dropped!
    match mode {
        ComparisonLoadMode::EditableDocument | ComparisonLoadMode::ConflictDiscardReload { .. } => {
            let breakdown = loaded.decoded().capacity_breakdown();
            let doc_attach_overhead = estimate_editable_document_attach_bytes(
                breakdown.text_len,
                breakdown.text_capacity == 0 && breakdown.text_len > 0,
            )
            .ok_or(ComparisonLoadError::MemoryBudgetExceeded)?;
            // Hold reservation covering BOTH `OpenDocument` actual capacities AND the upcoming
            // `App::attach_opened` Rope construction until GUI finishes attaching the document.
            let retained_until_attach = breakdown
                .total_allocated_bytes()
                .checked_add(doc_attach_overhead)
                .ok_or(ComparisonLoadError::MemoryBudgetExceeded)?;
            if !lease.try_resize(retained_until_attach) {
                return Err(ComparisonLoadError::MemoryBudgetExceeded);
            }
            Ok(LeasedLoadedTarget {
                target: LoadedComparisonTarget::Document(crate::OpenDocument::from_loaded(loaded)),
                lease: LoadMemoryLease { lease },
            })
        }
        ComparisonLoadMode::ReadOnlyDiskSnapshot => {
            if looks_binary_for_diff(loaded.decoded().original_bytes(), explicit_encoding) {
                return Err(ComparisonLoadError::Decode(DecodeCompareError::BinaryInput));
            }
            if let Some(byte) = loaded.decoded().first_invalid_byte() {
                return Err(ComparisonLoadError::Decode(
                    DecodeCompareError::InvalidByteSequence {
                        encoding: loaded.decoded().encoding(),
                        byte,
                    },
                ));
            }
            if explicit_encoding.is_none() && loaded.decoded().is_read_only() {
                return Err(ComparisonLoadError::Decode(
                    DecodeCompareError::EncodingNeedsSelection {
                        candidates: loaded.decoded().detection().candidates.clone(),
                    },
                ));
            }

            let (text, encoding, has_bom, line_endings, raw_sha256, raw_len) = {
                let decoded = loaded.decoded();
                let add_bom = decoded.has_bom() && matches!(decoded.encoding(), Encoding::Utf8Bom);
                let needed = decoded
                    .text()
                    .len()
                    .checked_add(if add_bom { 3 } else { 0 })
                    .ok_or(ComparisonLoadError::MemoryBudgetExceeded)?;
                // Exact-capacity allocation while `peak_bytes` lease still covers coexistence
                // of `loaded` and `text` (zero doubling reallocations).
                let mut text = String::new();
                text.try_reserve_exact(needed)
                    .map_err(|_| ComparisonLoadError::MemoryBudgetExceeded)?;
                if add_bom {
                    text.push('\u{FEFF}');
                }
                text.push_str(&decoded.text());
                (
                    text,
                    decoded.encoding(),
                    decoded.has_bom(),
                    decoded.line_endings(),
                    loaded.baseline_sha256().to_owned(),
                    decoded.original_bytes().len(),
                )
            };

            // Explicitly drop `loaded` (freeing raw Arc<[u8]>, decoded text, and boundary table)
            // BEFORE shrinking the memory reservation!
            drop(loaded);

            // Shrink reservation to cover BOTH the retained `String` capacity AND the transient
            // `String -> Arc<str>` conversion in `DiffSideSource::from_decoded`, plus SHA-256.
            let final_retained = text
                .capacity()
                .checked_add(text.len())
                .and_then(|v| v.checked_add(raw_sha256.capacity()))
                .ok_or(ComparisonLoadError::MemoryBudgetExceeded)?;
            if !lease.try_resize(final_retained) {
                return Err(ComparisonLoadError::MemoryBudgetExceeded);
            }
            Ok(LeasedLoadedTarget {
                target: LoadedComparisonTarget::ReadOnlyDecoded(DecodedComparisonInput {
                    text,
                    encoding,
                    has_bom,
                    line_endings,
                    raw_sha256,
                    raw_len,
                }),
                lease: LoadMemoryLease { lease },
            })
        }
    }
}

/// Standalone checked comparison source loader (pre-reserves exact stage peak bytes BEFORE disk I/O).
pub fn load_comparison_source_checked(
    path: &std::path::Path,
    explicit_encoding: Option<Encoding>,
    mode: ComparisonLoadMode,
    max_bytes: u64,
    memory_budget_bytes: usize,
    cancel: Option<&AtomicBool>,
) -> Result<LoadedComparisonTarget, ComparisonLoadError> {
    let budget = SessionMemoryBudget::new(memory_budget_bytes);
    let leased = load_comparison_source_with_budget(
        path,
        explicit_encoding,
        mode,
        max_bytes,
        &budget,
        cancel,
    )?;
    Ok(leased.target)
}

/// Default bounded pending queue capacity for `ComparisonLoadManager`.
pub const DEFAULT_MAX_QUEUED_LOADS: usize = 8;

/// Default total bounded outstanding request slots (active workers + pending queue +
/// uncollected terminal events). Sized at 2 active (`WorkerPool` cap) + 8 queued +
/// 2 recently completed uncollected pair items = 12 (B-A3-R2-02).
pub const DEFAULT_MAX_OUTSTANDING_LOADS: usize = 12;

/// Completed asynchronous comparison load result tagged with its unique `request_id`
/// and guaranteed terminal outcome (B-A3-R1-04 / B-A3-R2-02).
pub struct CompletedComparisonLoad {
    pub request_id: u64,
    pub path: std::path::PathBuf,
    pub outcome: LoadTerminalOutcome,
}

struct StoredTerminalEvent {
    event: CompletedComparisonLoad,
    _slot_lease: MemoryLease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveLoadCancelReason {
    None,
    Cancelled,
    Superseded,
}

struct ActiveLoadWorker {
    request_id: u64,
    path: std::path::PathBuf,
    cancel: Arc<AtomicBool>,
    cancel_reason: ActiveLoadCancelReason,
    finished: Arc<AtomicBool>,
    detached_flag: Arc<AtomicBool>,
    outcome: Arc<Mutex<Option<Result<LeasedLoadedTarget, ComparisonLoadError>>>>,
    handle: JoinHandle<()>,
    slot_lease: MemoryLease,
}

struct QueuedLoadRequest {
    request_id: u64,
    path: std::path::PathBuf,
    explicit_encoding: Option<Encoding>,
    mode: ComparisonLoadMode,
    max_bytes: u64,
    slot_lease: MemoryLease,
}

enum SpawnLoadResult {
    Spawned,
    NoPermit(MemoryLease),
    SpawnFailed(MemoryLease),
}

/// Bounded asynchronous comparison-source loader governed by the shared `WorkerPool`
/// (`WorkerKind::LoadSource`, B-A3-04) and shared `SessionMemoryBudget`
/// (B-A3-R1-03 / B-A3-R1-04 / B-A3-R2-01 / B-A3-R2-02).
///
/// Guarantees:
/// - Shares `WorkerPool` concurrency limit (default 2) with comparison and merge-prepare workers.
/// - Holds `WorkerPermit` until real thread exit (including cancel, error, panic).
/// - Shares a strict `SessionMemoryBudget` across outstanding request metadata/terminal event
///   slots, in-flight stage peaks, uncollected completed results, and caller-held targets.
/// - Enforces BOTH pending queue cap (`max_queued`) AND total outstanding request cap
///   (`max_outstanding` = active + pending + uncollected terminal events) so uncollected terminal
///   events can NEVER accumulate unboundedly.
/// - Rejects new requests explicitly (`QueueFull` / `MemoryBudgetExceeded` / `RequestIdExhausted`
///   / `Closed`) without ever evicting oldest queued requests or terminal events.
/// - Emits exactly one `LoadTerminalOutcome` for every accepted request (zero loss, zero dup).
/// - Never blocks GUI thread on `close_nonblocking()`, `poll_completed()`, or `Drop`.
pub struct ComparisonLoadManager {
    worker_pool: Arc<WorkerPool>,
    load_budget: SessionMemoryBudget,
    next_request_id: Option<u64>,
    active_workers: Vec<ActiveLoadWorker>,
    pending_requests: Vec<QueuedLoadRequest>,
    terminal_events: Vec<StoredTerminalEvent>,
    max_queued: usize,
    max_outstanding: usize,
    peak_outstanding: usize,
    peak_terminal_events: usize,
    closed: bool,
    notify_slot: Arc<LatestResultSlot>,
}

impl ComparisonLoadManager {
    pub fn new(worker_pool: Arc<WorkerPool>) -> Self {
        Self::new_with_limits(
            worker_pool,
            DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
            DEFAULT_MAX_QUEUED_LOADS,
            DEFAULT_MAX_OUTSTANDING_LOADS,
        )
    }

    pub fn new_with_budget(
        worker_pool: Arc<WorkerPool>,
        budget_bytes: usize,
        max_queued: usize,
    ) -> Self {
        Self::new_with_limits(
            worker_pool,
            budget_bytes,
            max_queued,
            max_queued.saturating_add(4).max(1),
        )
    }

    pub fn new_with_limits(
        worker_pool: Arc<WorkerPool>,
        budget_bytes: usize,
        max_queued: usize,
        max_outstanding: usize,
    ) -> Self {
        Self {
            worker_pool,
            load_budget: SessionMemoryBudget::new(budget_bytes),
            next_request_id: Some(1),
            active_workers: Vec::new(),
            pending_requests: Vec::new(),
            terminal_events: Vec::new(),
            max_queued,
            max_outstanding: max_outstanding.max(1),
            peak_outstanding: 0,
            peak_terminal_events: 0,
            closed: false,
            notify_slot: Arc::new(LatestResultSlot::new()),
        }
    }

    pub fn is_busy(&self) -> bool {
        !self.active_workers.is_empty()
            || !self.pending_requests.is_empty()
            || !self.terminal_events.is_empty()
    }

    pub fn load_budget_usage(&self) -> (usize, usize) {
        let (max_bytes, reserved_bytes, _, _) = self.load_budget.snapshot();
        (reserved_bytes, max_bytes)
    }

    pub fn load_budget_snapshot(&self) -> (usize, usize, usize, usize) {
        self.load_budget.snapshot()
    }

    pub fn max_queued(&self) -> usize {
        self.max_queued
    }

    pub fn max_outstanding(&self) -> usize {
        self.max_outstanding
    }

    pub fn pending_count(&self) -> usize {
        self.pending_requests.len()
    }

    pub fn active_count(&self) -> usize {
        self.active_workers.len()
    }

    pub fn terminal_events_count(&self) -> usize {
        self.terminal_events.len()
    }

    pub fn outstanding_count(&self) -> usize {
        self.active_workers.len() + self.pending_requests.len() + self.terminal_events.len()
    }

    pub fn peak_outstanding(&self) -> usize {
        self.peak_outstanding
    }

    pub fn peak_terminal_events(&self) -> usize {
        self.peak_terminal_events
    }

    fn update_peaks(&mut self) {
        let cur_out = self.outstanding_count();
        if cur_out > self.peak_outstanding {
            self.peak_outstanding = cur_out;
        }
        let cur_term = self.terminal_events.len();
        if cur_term > self.peak_terminal_events {
            self.peak_terminal_events = cur_term;
        }
    }

    fn request_slot_bytes(path: &std::path::Path) -> usize {
        let base = std::mem::size_of::<QueuedLoadRequest>()
            .max(std::mem::size_of::<ActiveLoadWorker>())
            .max(std::mem::size_of::<StoredTerminalEvent>());
        base.saturating_add(path.as_os_str().len())
    }

    pub fn schedule_load(
        &mut self,
        path: std::path::PathBuf,
        explicit_encoding: Option<Encoding>,
        mode: ComparisonLoadMode,
        max_bytes: u64,
    ) -> Result<u64, LoadScheduleError> {
        if self.closed {
            return Err(LoadScheduleError::Closed);
        }
        let Some(request_id) = self.next_request_id else {
            return Err(LoadScheduleError::RequestIdExhausted);
        };
        // Enforce total outstanding request cap (active + pending + uncollected terminal events).
        if self.outstanding_count() >= self.max_outstanding {
            return Err(LoadScheduleError::QueueFull);
        }
        let slot_bytes = Self::request_slot_bytes(&path);

        // Maintain strict FIFO order when requests are already queued; never evict oldest.
        if !self.pending_requests.is_empty() {
            if self.pending_requests.len() >= self.max_queued {
                return Err(LoadScheduleError::QueueFull);
            }
            let Some(slot_lease) = self.load_budget.try_acquire(slot_bytes) else {
                return Err(LoadScheduleError::MemoryBudgetExceeded);
            };
            self.next_request_id = request_id.checked_add(1);
            self.pending_requests.push(QueuedLoadRequest {
                request_id,
                path,
                explicit_encoding,
                mode,
                max_bytes,
                slot_lease,
            });
            self.update_peaks();
            return Ok(request_id);
        }

        // Queue is empty: acquire the outstanding slot lease first, then try immediate spawn.
        let Some(slot_lease) = self.load_budget.try_acquire(slot_bytes) else {
            return Err(LoadScheduleError::MemoryBudgetExceeded);
        };
        match self.try_spawn_load_params(
            request_id,
            &path,
            explicit_encoding,
            mode.clone(),
            max_bytes,
            slot_lease,
        ) {
            SpawnLoadResult::Spawned => {
                self.next_request_id = request_id.checked_add(1);
                self.update_peaks();
                Ok(request_id)
            }
            SpawnLoadResult::SpawnFailed(slot_lease) => {
                self.next_request_id = request_id.checked_add(1);
                self.push_terminal_event(
                    CompletedComparisonLoad {
                        request_id,
                        path,
                        outcome: LoadTerminalOutcome::Failed(ComparisonLoadError::SpawnFailed),
                    },
                    slot_lease,
                );
                Ok(request_id)
            }
            SpawnLoadResult::NoPermit(slot_lease) => {
                if self.pending_requests.len() >= self.max_queued {
                    // `slot_lease` drops immediately on rejection.
                    return Err(LoadScheduleError::QueueFull);
                }
                self.next_request_id = request_id.checked_add(1);
                self.pending_requests.push(QueuedLoadRequest {
                    request_id,
                    path,
                    explicit_encoding,
                    mode,
                    max_bytes,
                    slot_lease,
                });
                self.update_peaks();
                Ok(request_id)
            }
        }
    }

    fn push_terminal_event(&mut self, event: CompletedComparisonLoad, slot_lease: MemoryLease) {
        self.terminal_events.push(StoredTerminalEvent {
            event,
            _slot_lease: slot_lease,
        });
        self.update_peaks();
    }

    fn cancel_request_internal(&mut self, request_id: u64, superseded: bool) {
        if let Some(pos) = self
            .pending_requests
            .iter()
            .position(|r| r.request_id == request_id)
        {
            let req = self.pending_requests.remove(pos);
            let outcome = if superseded {
                LoadTerminalOutcome::Superseded
            } else {
                LoadTerminalOutcome::Cancelled
            };
            // Transfer the exact same `slot_lease` to the stored terminal event.
            self.push_terminal_event(
                CompletedComparisonLoad {
                    request_id: req.request_id,
                    path: req.path,
                    outcome,
                },
                req.slot_lease,
            );
            return;
        }
        for w in &mut self.active_workers {
            if w.request_id == request_id {
                w.cancel.store(true, Ordering::Relaxed);
                if w.cancel_reason == ActiveLoadCancelReason::None {
                    w.cancel_reason = if superseded {
                        ActiveLoadCancelReason::Superseded
                    } else {
                        ActiveLoadCancelReason::Cancelled
                    };
                }
                // Drop any uncollected LeasedLoadedTarget immediately to release data budget,
                // while keeping `WorkerPermit` and `slot_lease` until real worker exit!
                let _ = w.outcome.lock().unwrap_or_else(|p| p.into_inner()).take();
            }
        }
    }

    pub fn cancel_request(&mut self, request_id: u64) {
        self.cancel_request_internal(request_id, false);
    }

    pub fn supersede_request(&mut self, request_id: u64) {
        self.cancel_request_internal(request_id, true);
    }

    pub fn cancel_and_wait_request(&mut self, request_id: u64) -> Duration {
        let start = Instant::now();
        if let Some(pos) = self
            .pending_requests
            .iter()
            .position(|r| r.request_id == request_id)
        {
            let req = self.pending_requests.remove(pos);
            self.push_terminal_event(
                CompletedComparisonLoad {
                    request_id: req.request_id,
                    path: req.path,
                    outcome: LoadTerminalOutcome::Cancelled,
                },
                req.slot_lease,
            );
            return start.elapsed();
        }
        if let Some(pos) = self
            .active_workers
            .iter()
            .position(|w| w.request_id == request_id)
        {
            let worker = self.active_workers.remove(pos);
            worker.cancel.store(true, Ordering::Relaxed);
            let _ = worker
                .outcome
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            let _ = worker.handle.join();
            let outcome = match worker.cancel_reason {
                ActiveLoadCancelReason::Superseded => LoadTerminalOutcome::Superseded,
                ActiveLoadCancelReason::None | ActiveLoadCancelReason::Cancelled => {
                    LoadTerminalOutcome::Cancelled
                }
            };
            self.push_terminal_event(
                CompletedComparisonLoad {
                    request_id: worker.request_id,
                    path: worker.path,
                    outcome,
                },
                worker.slot_lease,
            );
        }
        start.elapsed()
    }

    fn try_spawn_load_params(
        &mut self,
        request_id: u64,
        path: &std::path::Path,
        explicit_encoding: Option<Encoding>,
        mode: ComparisonLoadMode,
        max_bytes: u64,
        slot_lease: MemoryLease,
    ) -> SpawnLoadResult {
        let Some(permit) = self
            .worker_pool
            .try_acquire_typed_or_register_waiter(WorkerKind::LoadSource, &self.notify_slot)
        else {
            return SpawnLoadResult::NoPermit(slot_lease);
        };
        let path_owned = path.to_path_buf();
        let path_w = path_owned.clone();
        let budget = self.load_budget.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_w = Arc::clone(&cancel);
        let finished = Arc::new(AtomicBool::new(false));
        let finished_w = Arc::clone(&finished);
        let detached_flag = Arc::new(AtomicBool::new(false));
        let detached_w = Arc::clone(&detached_flag);
        let outcome: Arc<Mutex<Option<Result<LeasedLoadedTarget, ComparisonLoadError>>>> =
            Arc::new(Mutex::new(None));
        let outcome_w = Arc::clone(&outcome);
        let slot = Arc::clone(&self.notify_slot);

        let spawn_res = thread::Builder::new().spawn(move || {
            struct LoadExitGuard {
                finished: Arc<AtomicBool>,
                detached: Arc<AtomicBool>,
                slot: Arc<LatestResultSlot>,
                permit: Option<WorkerPermit>,
            }
            impl Drop for LoadExitGuard {
                fn drop(&mut self) {
                    self.finished.store(true, Ordering::Release);
                    if self
                        .detached
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        DETACHED_STOPPING_WORKERS.fetch_sub(1, Ordering::AcqRel);
                    }
                    self.slot.notify_permit_released();
                    drop(self.permit.take());
                }
            }

            let _guard = LoadExitGuard {
                finished: finished_w,
                detached: detached_w,
                slot,
                permit: Some(permit),
            };

            let cancel_post = Arc::clone(&cancel_w);
            let res = catch_unwind(AssertUnwindSafe(move || {
                load_comparison_source_with_budget(
                    &path_w,
                    explicit_encoding,
                    mode,
                    max_bytes,
                    &budget,
                    Some(&cancel_w),
                )
            }))
            .unwrap_or(Err(ComparisonLoadError::WorkerPanicked));

            if !cancel_post.load(Ordering::Relaxed) {
                *outcome_w.lock().unwrap_or_else(|p| p.into_inner()) = Some(res);
            }
            // If cancelled, `res` (and its LoadMemoryLease) is dropped immediately here.
        });

        match spawn_res {
            Ok(handle) => {
                self.active_workers.push(ActiveLoadWorker {
                    request_id,
                    path: path_owned,
                    cancel,
                    cancel_reason: ActiveLoadCancelReason::None,
                    finished,
                    detached_flag,
                    outcome,
                    handle,
                    slot_lease,
                });
                SpawnLoadResult::Spawned
            }
            Err(_) => SpawnLoadResult::SpawnFailed(slot_lease),
        }
    }

    pub fn poll_completed(&mut self) -> Vec<CompletedComparisonLoad> {
        // Drain stored terminal events first; dropping each `StoredTerminalEvent` releases its
        // `_slot_lease` and outstanding slot now that the caller has collected it.
        let mut completed: Vec<CompletedComparisonLoad> = self
            .terminal_events
            .drain(..)
            .map(|stored| stored.event)
            .collect();
        let mut i = 0;
        while i < self.active_workers.len() {
            // Only join workers that have already signaled completion (`finished` or `is_finished`)
            // so `poll_completed()` never blocks the GUI thread.
            let done = self.active_workers[i].finished.load(Ordering::Acquire)
                || self.active_workers[i].handle.is_finished();
            if done {
                let worker = self.active_workers.remove(i);
                let cancel_reason = worker.cancel_reason;
                let cancelled = worker.cancel.load(Ordering::Relaxed);
                let raw_outcome = worker
                    .outcome
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take();
                let _ = worker.handle.join();
                // `worker.slot_lease` drops here as the terminal outcome is handed to the caller;
                // for `Completed(leased)`, `leased.lease` continues holding the payload budget.
                let outcome = match cancel_reason {
                    ActiveLoadCancelReason::Superseded => LoadTerminalOutcome::Superseded,
                    ActiveLoadCancelReason::Cancelled => LoadTerminalOutcome::Cancelled,
                    ActiveLoadCancelReason::None if cancelled => LoadTerminalOutcome::Cancelled,
                    ActiveLoadCancelReason::None => match raw_outcome {
                        Some(Ok(leased)) => LoadTerminalOutcome::Completed(leased),
                        Some(Err(ComparisonLoadError::Cancelled)) => LoadTerminalOutcome::Cancelled,
                        Some(Err(ComparisonLoadError::WorkerPanicked)) | None => {
                            LoadTerminalOutcome::WorkerPanicked
                        }
                        Some(Err(err)) => LoadTerminalOutcome::Failed(err),
                    },
                };
                completed.push(CompletedComparisonLoad {
                    request_id: worker.request_id,
                    path: worker.path,
                    outcome,
                });
            } else {
                i += 1;
            }
        }

        // Launch queued requests in strict FIFO order while worker pool permits are available.
        if !self.closed {
            while !self.pending_requests.is_empty() {
                let req = self.pending_requests.remove(0);
                match self.try_spawn_load_params(
                    req.request_id,
                    &req.path,
                    req.explicit_encoding,
                    req.mode.clone(),
                    req.max_bytes,
                    req.slot_lease,
                ) {
                    SpawnLoadResult::Spawned => {}
                    SpawnLoadResult::SpawnFailed(_slot_lease) => {
                        completed.push(CompletedComparisonLoad {
                            request_id: req.request_id,
                            path: req.path,
                            outcome: LoadTerminalOutcome::Failed(ComparisonLoadError::SpawnFailed),
                        });
                    }
                    SpawnLoadResult::NoPermit(slot_lease) => {
                        self.pending_requests.insert(
                            0,
                            QueuedLoadRequest {
                                request_id: req.request_id,
                                path: req.path,
                                explicit_encoding: req.explicit_encoding,
                                mode: req.mode,
                                max_bytes: req.max_bytes,
                                slot_lease,
                            },
                        );
                        break;
                    }
                }
            }
        }
        completed
    }

    /// Explicitly closes the load manager without blocking the GUI thread.
    /// Every still-pending and active request receives a `SessionClosed` terminal event
    /// (carrying its existing `slot_lease`) that callers may still collect via `poll_completed()`.
    /// Active workers that have not yet exited keep their `WorkerPermit` and payload lease until
    /// real thread exit via detached tracking.
    pub fn close_nonblocking(&mut self) {
        self.closed = true;
        let pending = std::mem::take(&mut self.pending_requests);
        for req in pending {
            self.push_terminal_event(
                CompletedComparisonLoad {
                    request_id: req.request_id,
                    path: req.path,
                    outcome: LoadTerminalOutcome::SessionClosed,
                },
                req.slot_lease,
            );
        }
        self.notify_slot.close();
        let active = std::mem::take(&mut self.active_workers);
        for worker in active {
            worker.cancel.store(true, Ordering::Relaxed);
            let _ = worker
                .outcome
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            self.push_terminal_event(
                CompletedComparisonLoad {
                    request_id: worker.request_id,
                    path: worker.path,
                    outcome: LoadTerminalOutcome::SessionClosed,
                },
                worker.slot_lease,
            );
            if worker.finished.load(Ordering::Acquire) || worker.handle.is_finished() {
                let _ = worker.handle.join();
            } else {
                DETACHED_STOPPING_WORKERS.fetch_add(1, Ordering::AcqRel);
                worker.detached_flag.store(true, Ordering::Release);
                if worker.finished.load(Ordering::Acquire)
                    && worker
                        .detached_flag
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    DETACHED_STOPPING_WORKERS.fetch_sub(1, Ordering::AcqRel);
                    let _ = worker.handle.join();
                }
            }
        }
    }
}

impl Drop for ComparisonLoadManager {
    fn drop(&mut self) {
        self.close_nonblocking();
        // Receiver itself is being dropped: discard uncollected terminal events immediately so
        // their slot leases are released deterministically.
        self.terminal_events.clear();
    }
}

// ---------------------------------------------------------------------------
// Deterministic unit tests for LatestResultSlot & SessionMemoryBudget (B-A2-04 / B-A2-R1-01)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use momiji_core::diff::{DiffBudget, DiffContext, DiffOptions, compute_diff};

    use super::*;

    fn dummy_result(session_id: DiffSessionId, generation: u64) -> DiffResult {
        compute_diff(
            "a\n",
            "b\n",
            DiffOptions::default(),
            DiffBudget::default(),
            None,
            DiffContext {
                session_id: Some(session_id),
                compare_generation: generation,
                left: None,
                right: None,
                exact_bytes_equal: None,
            },
        )
    }

    #[test]
    fn b_a2_04_latest_result_slot_never_accumulates_and_prevents_stale_overwrite() {
        let budget = SessionMemoryBudget::new(1024 * 1024);
        let slot = Arc::new(LatestResultSlot::new());
        let sid = DiffSessionId(1);
        let b_start = Arc::new(Barrier::new(2));
        let b_after_new = Arc::new(Barrier::new(2));

        let slot_old = Arc::clone(&slot);
        let budget_old = budget.clone();
        let b1 = Arc::clone(&b_start);
        let b2 = Arc::clone(&b_after_new);
        let old_worker = thread::spawn(move || {
            b1.wait();
            b2.wait();
            let res = dummy_result(sid, 1);
            let lease = budget_old.try_acquire(100).unwrap();
            slot_old.publish(res, lease);
        });

        let slot_new = Arc::clone(&slot);
        let budget_new = budget.clone();
        let b1_n = Arc::clone(&b_start);
        let b2_n = Arc::clone(&b_after_new);
        let new_worker = thread::spawn(move || {
            b1_n.wait();
            let res = dummy_result(sid, 2);
            let lease = budget_new.try_acquire(200).unwrap();
            slot_new.publish(res, lease);
            b2_n.wait();
        });

        old_worker.join().unwrap();
        new_worker.join().unwrap();

        let (count, bytes, dropped) = slot.stats();
        assert_eq!(count, 1);
        assert_eq!(bytes, 200, "older lease must be dropped immediately");
        assert!(dropped >= 1);
        let (latest, panic_gen) = slot.take_latest();
        assert!(panic_gen.is_none());
        let (res, lease) = latest.expect("latest");
        assert_eq!(res.meta.compare_generation, 2);
        drop(lease);
        assert_eq!(
            budget.snapshot().1,
            0,
            "all leases must be cleanly released"
        );
    }

    #[test]
    fn b_a2_04_latest_result_slot_unpolled_flood_stays_bounded_at_one() {
        let budget = SessionMemoryBudget::new(1024 * 1024);
        let slot = LatestResultSlot::new();
        let sid = DiffSessionId(2);
        for g in 1..=500 {
            let lease = budget.try_acquire(128).unwrap();
            slot.publish(dummy_result(sid, g), lease);
            let (count, bytes, _) = slot.stats();
            assert!(count <= MAX_UNCOLLECTED_RESULTS);
            assert_eq!(bytes, 128);
            assert_eq!(budget.snapshot().1, 128);
        }
        let (count, _, dropped) = slot.stats();
        assert_eq!(count, 1);
        assert_eq!(dropped, 499);
        let (res, _) = slot.take_latest();
        let (res, lease) = res.unwrap();
        assert_eq!(res.meta.compare_generation, 500);
        drop(lease);
        assert_eq!(budget.snapshot().1, 0);
        assert_eq!(budget.snapshot().3, 0);
    }

    #[test]
    fn b_a2_04_worker_panic_wakes_waiter_without_hang() {
        let budget = SessionMemoryBudget::new(1024 * 1024);
        let slot = Arc::new(LatestResultSlot::new());
        let slot_w = Arc::clone(&slot);
        let budget_w = budget.clone();
        let b = Arc::new(Barrier::new(2));
        let b_w = Arc::clone(&b);

        let handle = thread::spawn(move || {
            b_w.wait();
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let _lease = budget_w.try_acquire(4096).unwrap();
                panic!("simulated worker panic");
            }));
            if outcome.is_err() {
                slot_w.record_panic(7);
            }
        });

        b.wait();
        slot.wait_until_event(7, 0, false, Duration::from_secs(2));
        handle.join().unwrap();

        let (res, panic_gen) = slot.take_latest();
        assert!(res.is_none());
        assert_eq!(panic_gen, Some(7));
        // RAII lease MUST be released on panic unwind!
        assert_eq!(budget.snapshot().1, 0);
        assert_eq!(budget.snapshot().3, 0);
    }

    #[test]
    fn b_a2_04_close_at_capacity_never_deadlocks() {
        let budget = SessionMemoryBudget::new(1024 * 1024);
        let slot = LatestResultSlot::new();
        slot.publish(
            dummy_result(DiffSessionId(3), 1),
            budget.try_acquire(256).unwrap(),
        );
        slot.close();
        assert_eq!(budget.snapshot().1, 0, "close must release retained lease");
        slot.publish(
            dummy_result(DiffSessionId(3), 2),
            budget.try_acquire(256).unwrap(),
        );
        let (count, bytes, _) = slot.stats();
        assert_eq!(count, 0);
        assert_eq!(bytes, 0);
        assert_eq!(budget.snapshot().1, 0);
    }

    #[test]
    fn b_a2_r1_01_single_worker_concurrency_and_pending_handoff_with_barrier() {
        // Deterministic Barrier test verifying:
        // 1. While old worker is still running (even after cancel), NO second worker spawns.
        // 2. Multiple new compare requests coalesce into 1 pending job.
        // 3. Once old worker actually exits, poll_results launches the latest pending job.
        // 4. Final accepted result matches the latest generation and all RAII leases are accounted.
        let mut app = App::new();
        let d1 = app.create_document("alpha\nbeta\n").unwrap();
        let d2 = app.create_document("alpha\nBETA\n").unwrap();
        let v1 = app.add_view(d1, crate::Mode::Text).unwrap();
        let v2 = app.add_view(d2, crate::Mode::Text).unwrap();

        let mut session = DiffSession::new(
            DiffSideSource::AppView {
                view: v1,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v2,
                read_only: false,
            },
            DiffOptions::default(),
        );

        let b_entered = Arc::new(Barrier::new(2));
        let b_release = Arc::new(Barrier::new(2));
        let b_entered_w = Arc::clone(&b_entered);
        let b_release_w = Arc::clone(&b_release);

        let cancel = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let finished_w = Arc::clone(&finished);
        let detached = Arc::new(AtomicBool::new(false));
        let slot_w = Arc::clone(&session.result_slot);
        let lease_w = session.session_budget.try_acquire(1024).unwrap();

        slot_w.mark_worker_started();
        let handle = thread::spawn(move || {
            let _lease = lease_w;
            b_entered_w.wait();
            b_release_w.wait();
            finished_w.store(true, Ordering::Release);
            slot_w.mark_worker_exited();
        });
        session.active_worker = Some(ActiveWorker {
            handle,
            cancel: Arc::clone(&cancel),
            finished,
            detached_flag: detached,
            leased_budget_bytes: 1024,
        });

        // Wait until old worker is confirmed running.
        b_entered.wait();

        // Issue 5 new compare requests while old worker is STILL running.
        let mut last_gen = 0;
        for _ in 0..5 {
            last_gen = session.schedule_compare(&app).unwrap();
            assert!(
                cancel.load(Ordering::Relaxed),
                "old worker must be cancelled"
            );
            let c = session.resource_counts();
            assert_eq!(c.active_workers, 1, "must never spawn >1 concurrent worker");
            assert_eq!(c.retired_workers, 0);
            assert_eq!(c.pending_jobs, 1, "only latest pending job kept");
        }
        assert_eq!(session.coalesced_jobs(), 4);

        // Release old worker and wait for latest generation to run and complete.
        b_release.wait();
        let latest = session
            .wait_for_latest(&app, Duration::from_secs(5))
            .unwrap()
            .expect("latest pending job must execute after old worker stops");
        assert_eq!(latest.meta.compare_generation, last_gen);
        assert!(latest.meta.completeness.is_complete());

        session.close();
        let mem = session.memory_usage();
        assert_eq!(mem.reserved_bytes, 0, "zero leaked bytes after close");
        assert_eq!(mem.active_leases, 0, "zero leaked leases after close");
    }

    #[test]
    fn b_a2_r1_01_budget_overflow_and_double_free_impossible() {
        let budget = SessionMemoryBudget::new(1024);
        assert!(budget.try_acquire(usize::MAX).is_none());
        let mut lease = budget.try_acquire(512).unwrap();
        assert!(!lease.try_resize(usize::MAX));
        assert!(!lease.try_resize(1025));
        assert!(lease.try_resize(1024));
        assert!(budget.try_acquire(1).is_none());
        assert!(lease.try_resize(256));
        assert_eq!(budget.snapshot().1, 256);
        drop(lease);
        assert_eq!(budget.snapshot().1, 0);
        assert_eq!(budget.snapshot().3, 0);
    }

    #[test]
    fn b_a2_r2_02_worker_pool_cap_across_sessions_detached_close_and_panic_with_barrier() {
        let pool = WorkerPool::new(1);
        let mut app = App::new();
        let d1 = app.create_document("alpha\nbeta\n").unwrap();
        let d2 = app.create_document("alpha\nBETA\n").unwrap();
        let v1 = app.add_view(d1, crate::Mode::Text).unwrap();
        let v2 = app.add_view(d2, crate::Mode::Text).unwrap();

        let mk_session = || {
            DiffSession::new_with_worker_pool(
                DiffSideSource::AppView {
                    view: v1,
                    read_only: false,
                },
                DiffSideSource::AppView {
                    view: v2,
                    read_only: false,
                },
                DiffOptions::default(),
                Arc::clone(&pool),
            )
        };

        let mut s1 = mk_session();
        let mut s2 = mk_session();
        let mut s3 = mk_session();

        // Hold the sole permit in S1 deterministically with Barriers.
        let b_entered = Arc::new(Barrier::new(2));
        let b_release = Arc::new(Barrier::new(2));
        let b_entered_w = Arc::clone(&b_entered);
        let b_release_w = Arc::clone(&b_release);

        let permit = pool.try_acquire_nonblocking().expect("initial permit");
        let cancel = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let finished_w = Arc::clone(&finished);
        let detached = Arc::new(AtomicBool::new(false));
        let detached_w = Arc::clone(&detached);
        let slot_w = Arc::clone(&s1.result_slot);
        slot_w.mark_worker_started();

        let handle = thread::spawn(move || {
            let _permit = permit;
            b_entered_w.wait();
            b_release_w.wait();
            finished_w.store(true, Ordering::Release);
            if detached_w
                .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                DETACHED_STOPPING_WORKERS.fetch_sub(1, Ordering::AcqRel);
            }
            slot_w.mark_worker_exited();
            // `_permit` drops last here and wakes waiting sessions.
        });
        s1.active_worker = Some(ActiveWorker {
            handle,
            cancel,
            finished,
            detached_flag: detached,
            leased_budget_bytes: 0,
        });

        b_entered.wait();
        assert_eq!(pool.in_use(), 1);

        // Close S1 non-blockingly while its worker is STILL alive (detached stopping worker).
        s1.close_nonblocking();
        assert_eq!(
            pool.in_use(),
            1,
            "detached stopping worker MUST still count toward global worker cap"
        );

        // Issue compare requests from S2 and S3 while S1's detached worker holds the permit.
        let g2 = s2.schedule_compare(&app).unwrap();
        let _g3 = s3.schedule_compare(&app).unwrap();
        assert_eq!(pool.in_use(), 1);
        assert_eq!(pool.peak_in_use(), 1, "peak must never exceed pool cap 1");
        assert_eq!(s2.resource_counts().active_workers, 0);
        assert_eq!(s2.resource_counts().pending_jobs, 1);
        assert_eq!(s3.resource_counts().active_workers, 0);
        assert_eq!(s3.resource_counts().pending_jobs, 1);

        // Close S3 while waiting for a permit -> S3's pending job must NEVER launch later.
        s3.close();
        assert_eq!(s3.resource_counts().pending_jobs, 0);
        assert_eq!(s3.memory_usage().reserved_bytes, 0);

        // Release S1's detached worker -> permit is freed -> S2 wakes up and completes g2.
        b_release.wait();
        let res2 = s2
            .wait_for_latest(&app, Duration::from_secs(5))
            .unwrap()
            .expect("S2 must acquire permit and complete after S1 exits");
        assert_eq!(res2.meta.compare_generation, g2);
        assert!(res2.meta.completeness.is_complete());
        assert_eq!(
            pool.peak_in_use(),
            1,
            "peak remained strictly <= 1 throughout"
        );

        s2.close();
        assert_eq!(
            pool.in_use(),
            0,
            "all permits released after sessions close"
        );

        // Verify panic unwind also releases WorkerPermit cleanly.
        let p_panic = pool
            .try_acquire_nonblocking()
            .expect("permit for panic test");
        assert_eq!(pool.in_use(), 1);
        let _ = catch_unwind(AssertUnwindSafe(move || {
            let _held = p_panic;
            panic!("simulated worker panic holding permit");
        }));
        assert_eq!(pool.in_use(), 0, "panic unwind must release WorkerPermit");
    }

    #[test]
    fn b_a3_r1_02_leased_diff_result_barrier_prevents_early_release_and_enforces_sum_budget() {
        // B-A3-R1-02 deterministic Barrier proof:
        // When an active worker holds `Arc<LeasedDiffResult>`, replacing/dropping `latest_result`
        // MUST NOT release the old MemoryLease until the worker actually exits; old + new leases
        // sum strictly against `SessionMemoryBudget` and reject over-budget allocations!
        let budget = SessionMemoryBudget::new(1000);
        let sid = DiffSessionId(901);

        let lease_old = budget.try_acquire(600).expect("acquire old diff lease");
        let old_arc = Arc::new(LeasedDiffResult {
            result: dummy_result(sid, 1),
            lease: lease_old,
        });
        let mut latest_slot: Option<Arc<LeasedDiffResult>> = Some(Arc::clone(&old_arc));
        assert!(latest_slot.is_some());

        // Hand a clone of `old_arc` to a simulated merge-prepare worker pinned at a Barrier.
        let b_entered = Arc::new(Barrier::new(2));
        let b_release = Arc::new(Barrier::new(2));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let worker_arc = Arc::clone(&old_arc);
        let be = Arc::clone(&b_entered);
        let br = Arc::clone(&b_release);
        let cf = Arc::clone(&cancel_flag);
        drop(old_arc);

        let worker = thread::spawn(move || {
            let _held = worker_arc;
            be.wait();
            br.wait();
            assert!(cf.load(Ordering::Acquire));
        });
        b_entered.wait();

        // Invalidate / drop `latest_slot` (simulating recompare, set_options, or close_nonblocking).
        drop(latest_slot.take());
        assert!(latest_slot.is_none());
        let (_, reserved_after_inval, _, leases_after_inval) = budget.snapshot();
        assert_eq!(
            reserved_after_inval, 600,
            "old DiffResult lease MUST remain reserved while worker holds Arc<LeasedDiffResult>"
        );
        assert_eq!(leases_after_inval, 1);

        // Requesting another 500 bytes while old 600 bytes is still held MUST fail (600+500 > 1000).
        assert!(
            budget.try_acquire(500).is_none(),
            "old + new budget must sum strictly and reject over-budget allocation"
        );

        // Requesting 350 bytes succeeds and sums cleanly (600 + 350 = 950 <= 1000).
        let lease_new = budget
            .try_acquire(350)
            .expect("acquire within remaining 400");
        latest_slot = Some(Arc::new(LeasedDiffResult {
            result: dummy_result(sid, 2),
            lease: lease_new,
        }));
        assert_eq!(budget.snapshot().1, 950);
        assert_eq!(budget.snapshot().3, 2);

        // Setting cancel flag alone MUST NOT release old budget while worker is still alive!
        cancel_flag.store(true, Ordering::Release);
        assert_eq!(budget.snapshot().1, 950);

        // Release worker -> worker exits -> old Arc drops -> old 600 bytes freed, new 350 remains!
        b_release.wait();
        worker.join().unwrap();
        assert_eq!(budget.snapshot().1, 350);
        assert_eq!(budget.snapshot().3, 1);

        // Drop new latest_slot -> 0 bytes, 0 active leases!
        drop(latest_slot);
        assert_eq!(budget.snapshot().1, 0);
        assert_eq!(budget.snapshot().3, 0);
    }

    #[test]
    fn b_a3_r2_02_request_id_exhaustion_never_reuses_u64_max() {
        let pool = WorkerPool::new(2);
        let mut loader = ComparisonLoadManager::new_with_limits(
            Arc::clone(&pool),
            DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
            4,
            6,
        );
        // Simulate counter at u64::MAX boundary.
        loader.next_request_id = Some(u64::MAX);

        let enter_b = Arc::new(Barrier::new(3));
        let release_b = Arc::new(Barrier::new(3));
        let mut blockers = Vec::new();
        for _ in 0..2 {
            let p = Arc::clone(&pool);
            let eb = Arc::clone(&enter_b);
            let rb = Arc::clone(&release_b);
            blockers.push(thread::spawn(move || {
                let _permit = p
                    .try_acquire_typed(WorkerKind::Compare)
                    .expect("acquire blocker permit");
                eb.wait();
                rb.wait();
            }));
        }
        enter_b.wait();

        let id = loader
            .schedule_load(
                std::path::PathBuf::from("boundary_max.txt"),
                Some(Encoding::Utf8),
                ComparisonLoadMode::ReadOnlyDiskSnapshot,
                DEFAULT_MAX_COMPARE_LOAD_BYTES,
            )
            .expect("u64::MAX itself is still usable once");
        assert_eq!(id, u64::MAX);

        // Next schedule MUST fail closed with RequestIdExhausted, NEVER reusing u64::MAX!
        let second = loader.schedule_load(
            std::path::PathBuf::from("after_max.txt"),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        );
        assert_eq!(second, Err(LoadScheduleError::RequestIdExhausted));

        loader.cancel_request(id);
        let events = loader.poll_completed();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].request_id, u64::MAX);
        assert!(matches!(events[0].outcome, LoadTerminalOutcome::Cancelled));
        assert_eq!(loader.outstanding_count(), 0);
        assert_eq!(loader.load_budget_usage().0, 0);

        release_b.wait();
        for b in blockers {
            b.join().unwrap();
        }
        assert_eq!(pool.in_use(), 0);
    }
}
