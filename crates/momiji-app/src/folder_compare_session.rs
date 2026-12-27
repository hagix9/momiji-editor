// SPDX-License-Identifier: Apache-2.0

//! Asynchronous folder comparison & safe copy session controller (Additional Phase A-5 / A-5-R1).
//!
//! Safety & resource invariants (B-A5-02):
//! - Reuses the shared process-wide `WorkerPool` (max 2 concurrent workers) and shared 64 MiB
//!   `SessionMemoryBudget` across all folder comparison sessions and workers.
//! - Reserves memory BEFORE allocation for directory walks, text decode buffers, copy plan
//!   indexing/expansion/items, and single-entry re-comparisons.
//! - Holds comparison results in `Arc<FolderCompareResult>` so copy plan preparation NEVER
//!   performs an unreserved full `FolderCompareResult::clone()`.
//! - Never blocks the GUI thread with `thread::join`, always rejects stale generations, and
//!   returns reserved bytes to 0 on stale drop, cancel, error, or tab close.

use std::any::Any;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use momiji_storage::RecoveryStore;
use momiji_storage::folder_compare::{
    ComparisonBasis, CopyDirection, CopyDocumentGuard, CopyExecutionContext, CopyExecutionReport,
    CopyFaultInjector, CopyPlan, DEFAULT_MAX_COPY_PLAN_ITEMS, FolderCompareConfig,
    FolderCompareEntry, FolderCompareError, FolderCompareMethod, FolderCompareResult,
    FolderEntryStatus, FolderProgress, LeasedFolderEntry, STREAM_BUFFER_BYTES,
    build_copy_plan_with_budget, compare_folders_with_budget_and_mount_probe,
    compare_single_relative_path_leased_with_budget, execute_copy_plan_with_budget_and_mount_probe,
};

use crate::diff_session::{
    SessionMemoryBudget, WorkerKind, WorkerPermit, WorkerPool, global_shared_memory_budget,
    global_worker_pool,
};

static NEXT_FOLDER_SESSION_ID: AtomicU64 = AtomicU64::new(1);

// ============================================================================
// B-A5-01 / B-A5-R1-01: Live Document Registry & Atomic Mutual Exclusion
// ============================================================================

/// Kind of Document mutation being arbitrated against active safe-copy commit reservations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentMutationKind {
    Edit,
    Ime,
    Reload,
}

#[derive(Clone, Debug)]
pub struct LiveDocumentEntry {
    pub path: PathBuf,
    pub abs_path: PathBuf,
    pub identity: Option<(u64, u64)>,
    pub dirty: bool,
    pub saving: bool,
    pub ime_composing: bool,
    pub has_conflict: bool,
}

impl LiveDocumentEntry {
    fn is_protected(&self) -> bool {
        self.dirty || self.saving || self.ime_composing || self.has_conflict
    }

    fn matches(&self, path: &Path, abs: &Path, id: Option<(u64, u64)>) -> bool {
        paths_or_identity_match(&self.path, &self.abs_path, self.identity, path, abs, id)
    }
}

#[derive(Clone, Debug)]
struct CopyCommitReservation {
    id: u64,
    path: PathBuf,
    abs_path: PathBuf,
    identity: Option<(u64, u64)>,
}

impl CopyCommitReservation {
    fn matches(&self, path: &Path, abs: &Path, id: Option<(u64, u64)>) -> bool {
        paths_or_identity_match(&self.path, &self.abs_path, self.identity, path, abs, id)
    }
}

#[derive(Clone, Debug)]
struct PathMatchKey {
    path: PathBuf,
    abs_path: PathBuf,
    identity: Option<(u64, u64)>,
}

#[derive(Clone, Debug)]
struct ActiveSaveReservation {
    id: u64,
    target: PathMatchKey,
    source: Option<PathMatchKey>,
}

impl ActiveSaveReservation {
    fn matches_target(&self, path: &Path, abs: &Path, id: Option<(u64, u64)>) -> bool {
        paths_or_identity_match(
            &self.target.path,
            &self.target.abs_path,
            self.target.identity,
            path,
            abs,
            id,
        )
    }

    fn matches(&self, path: &Path, abs: &Path, id: Option<(u64, u64)>) -> bool {
        if self.matches_target(path, abs, id) {
            return true;
        }
        if let Some(src) = &self.source
            && paths_or_identity_match(&src.path, &src.abs_path, src.identity, path, abs, id)
        {
            return true;
        }
        false
    }
}

fn paths_or_identity_match(
    p1: &Path,
    abs1: &Path,
    id1: Option<(u64, u64)>,
    p2: &Path,
    abs2: &Path,
    id2: Option<(u64, u64)>,
) -> bool {
    if p1 == p2 || abs1 == abs2 || p1 == abs2 || abs1 == p2 {
        return true;
    }
    if let (Some(a), Some(b)) = (id1, id2)
        && a == b
    {
        return true;
    }
    false
}

/// Pure lexical path normalization (zero filesystem syscalls) so equivalent spellings such as
/// `/dir/./file` and `/dir/sub/../file` still collide under `LiveDocumentRegistry` save
/// reservations without risking a blocking `lstat` on network filesystems (Phase 8-6-2B B-01).
pub fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::RootDir)) && !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() { abs } else { out }
}

pub fn stat_file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let meta = momiji_storage::os_meta::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

struct LiveDocumentRegistryInner {
    entries: Vec<LiveDocumentEntry>,
    reservations: Vec<CopyCommitReservation>,
    active_saves: Vec<ActiveSaveReservation>,
    next_res_id: u64,
    next_save_id: u64,
}

/// Process-local live arbitration registry coordinating `App` Document mutations / saves / IME /
/// conflict reloads with background safe-copy commit reservations (B-A5-01 / B-A5-R1-01).
///
/// Lock discipline:
/// - NEVER performs filesystem I/O, SHA-256 hashing, `fsync`, backups, or blocking waits while
///   holding `self.inner`. All `std::path::absolute` / `symlink_metadata` lookups happen BEFORE
///   locking.
/// - All permission checks and state registrations execute atomically under the SAME mutex lock,
///   eliminating race windows between check and state transition.
pub struct LiveDocumentRegistry {
    inner: Mutex<LiveDocumentRegistryInner>,
}

impl LiveDocumentRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(LiveDocumentRegistryInner {
                entries: Vec::new(),
                reservations: Vec::new(),
                active_saves: Vec::new(),
                next_res_id: 1,
                next_save_id: 1,
            }),
        })
    }

    /// Synchronizes the open-document table without disturbing active copy or save reservations.
    pub fn replace_entries(&self, entries: Vec<LiveDocumentEntry>) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.entries = entries;
    }

    /// A disk observation changes no document or file. Record it even if the
    /// observed change is the current copy; reload/save still require arbitration.
    pub fn record_observed_conflict(&self, path: &Path) {
        let id = stat_file_identity(path);
        self.record_observed_conflict_with_identity(path, id);
    }

    /// Non-blocking GUI-thread variant (Phase 8-6-2B A-02): uses the cached `(dev, ino)`
    /// identity without issuing a synchronous `lstat` on network filesystems.
    pub fn record_observed_conflict_with_identity(&self, path: &Path, id: Option<(u64, u64)>) {
        let abs = normalize_lexical_path(path);
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut matched = false;
        for entry in &mut g.entries {
            if entry.matches(path, &abs, id) {
                entry.has_conflict = true;
                matched = true;
            }
        }
        if !matched {
            g.entries.push(LiveDocumentEntry {
                path: path.to_path_buf(),
                abs_path: abs,
                identity: id,
                dirty: false,
                saving: false,
                ime_composing: false,
                has_conflict: true,
            });
        }
    }

    /// Atomically checks that `path` is NOT currently held by an active safe-copy commit
    /// reservation AND registers the Document as protected (`dirty` / `ime_composing` / `saving`)
    /// under the SAME mutex lock (B-A5-R1-01).
    ///
    /// Unrelated documents never match active reservations and proceed in O(N_reservations).
    pub fn try_begin_document_mutation(
        &self,
        path: &Path,
        kind: DocumentMutationKind,
    ) -> Result<(), String> {
        let id = stat_file_identity(path);
        self.try_begin_document_mutation_with_identity(path, id, kind)
    }

    /// Non-blocking GUI-thread variant (Phase 8-6-2B A-02 / B-02): arbitrates using the
    /// cached `(dev, ino)` identity and lexically normalized path with zero filesystem syscalls.
    pub fn try_begin_document_mutation_with_identity(
        &self,
        path: &Path,
        id: Option<(u64, u64)>,
        kind: DocumentMutationKind,
    ) -> Result<(), String> {
        let abs = normalize_lexical_path(path);
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if g.reservations.iter().any(|r| r.matches(path, &abs, id)) {
            return Err(
                "safe folder copy commit reservation is currently active for this file".to_owned(),
            );
        }
        let mut matched_any = false;
        for entry in &mut g.entries {
            if entry.matches(path, &abs, id) {
                matched_any = true;
                match kind {
                    DocumentMutationKind::Edit => entry.dirty = true,
                    DocumentMutationKind::Ime => entry.ime_composing = true,
                    DocumentMutationKind::Reload => entry.saving = true,
                }
            }
        }
        if !matched_any {
            g.entries.push(LiveDocumentEntry {
                path: path.to_path_buf(),
                abs_path: abs,
                identity: id,
                dirty: kind == DocumentMutationKind::Edit,
                saving: kind == DocumentMutationKind::Reload,
                ime_composing: kind == DocumentMutationKind::Ime,
                has_conflict: false,
            });
        }
        Ok(())
    }

    /// Atomically checks that neither `target_path` (including Save As destination) nor
    /// `current_path` is held by an active copy commit reservation (or concurrent save to
    /// `target_path`), AND registers an RAII [`SaveReservationGuard`] under the SAME mutex lock
    /// (B-A5-R1-01).
    pub fn try_begin_save(
        self: &Arc<Self>,
        current_path: Option<&Path>,
        target_path: &Path,
    ) -> Result<SaveReservationGuard, String> {
        let target_id = stat_file_identity(target_path);
        let current_id = current_path.and_then(stat_file_identity);
        self.try_begin_save_with_identities(current_path, current_id, target_path, target_id)
    }

    /// Non-blocking GUI-thread variant (Phase 8-6-2B A-02 / B-01 / B-02): arbitrates using
    /// lexically normalized paths and cached `(dev, ino)` identities with zero filesystem syscalls.
    /// The returned [`SaveReservationGuard`] remains alive until the background save worker
    /// actually exits (even across logical timeouts), preventing a second save from racing a
    /// stalled worker targeting the same destination.
    pub fn try_begin_save_with_identities(
        self: &Arc<Self>,
        current_path: Option<&Path>,
        current_id: Option<(u64, u64)>,
        target_path: &Path,
        target_id: Option<(u64, u64)>,
    ) -> Result<SaveReservationGuard, String> {
        let target_abs = normalize_lexical_path(target_path);
        let source_info = current_path.map(|cp| PathMatchKey {
            path: cp.to_path_buf(),
            abs_path: normalize_lexical_path(cp),
            identity: current_id,
        });

        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if g.reservations
            .iter()
            .any(|r| r.matches(target_path, &target_abs, target_id))
        {
            return Err(
                "safe folder copy commit reservation is currently active for save target"
                    .to_owned(),
            );
        }
        if let Some(src) = &source_info
            && g.reservations
                .iter()
                .any(|r| r.matches(&src.path, &src.abs_path, src.identity))
        {
            return Err(
                "safe folder copy commit reservation is currently active for source document"
                    .to_owned(),
            );
        }
        if g.active_saves
            .iter()
            .any(|s| s.matches_target(target_path, &target_abs, target_id))
        {
            return Err("another save is already active for this destination".to_owned());
        }

        let save_id = g.next_save_id;
        g.next_save_id = g.next_save_id.saturating_add(1);
        #[cfg(feature = "gui-test")]
        save_events::record(format!("acq {save_id} {}", target_abs.display()));
        g.active_saves.push(ActiveSaveReservation {
            id: save_id,
            target: PathMatchKey {
                path: target_path.to_path_buf(),
                abs_path: target_abs.clone(),
                identity: target_id,
            },
            source: source_info.clone(),
        });
        for entry in &mut g.entries {
            if entry.matches(target_path, &target_abs, target_id)
                || source_info
                    .as_ref()
                    .is_some_and(|src| entry.matches(&src.path, &src.abs_path, src.identity))
            {
                entry.saving = true;
            }
        }
        Ok(SaveReservationGuard {
            registry: Arc::clone(self),
            save_id,
        })
    }

    /// O(N_reservations) non-blocking check for whether `path` currently has an active copy
    /// commit reservation.
    pub fn is_path_reserved_for_copy(&self, path: &Path) -> bool {
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let id = stat_file_identity(path);
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.reservations.iter().any(|r| r.matches(path, &abs, id))
    }

    pub fn active_reservation_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reservations
            .len()
    }

    pub fn active_save_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_saves
            .len()
    }

    fn check_live_writable(
        &self,
        dest_path: &Path,
        dest_id: Option<(u64, u64)>,
    ) -> Result<(), String> {
        let abs = std::path::absolute(dest_path).unwrap_or_else(|_| dest_path.to_path_buf());
        let id = dest_id.or_else(|| stat_file_identity(dest_path));
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in &g.entries {
            if entry.is_protected() && entry.matches(dest_path, &abs, id) {
                return Err(format!(
                    "destination open in editor with protected state (dirty={}, saving={}, ime={}, conflict={})",
                    entry.dirty, entry.saving, entry.ime_composing, entry.has_conflict
                ));
            }
        }
        if g.active_saves
            .iter()
            .any(|s| s.matches(dest_path, &abs, id))
        {
            return Err("destination has an active save or Save As in progress".to_owned());
        }
        if g.reservations
            .iter()
            .any(|r| r.matches(dest_path, &abs, id))
        {
            return Err(
                "another safe copy commit is already active for this destination".to_owned(),
            );
        }
        Ok(())
    }

    /// Atomically verifies that `dest_path` has NO protected Document state, NO active save /
    /// Save As reservation, and NO concurrent copy reservation, and registers a short-lived RAII
    /// [`CopyCommitReservationGuard`] under the SAME mutex lock (B-A5-R1-01).
    pub fn acquire_reservation(
        self: &Arc<Self>,
        dest_path: &Path,
        dest_id: Option<(u64, u64)>,
    ) -> Result<CopyCommitReservationGuard, String> {
        let abs = std::path::absolute(dest_path).unwrap_or_else(|_| dest_path.to_path_buf());
        let id = dest_id.or_else(|| stat_file_identity(dest_path));
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in &g.entries {
            if entry.is_protected() && entry.matches(dest_path, &abs, id) {
                return Err(format!(
                    "destination open in editor with protected state at commit (dirty={}, saving={}, ime={}, conflict={})",
                    entry.dirty, entry.saving, entry.ime_composing, entry.has_conflict
                ));
            }
        }
        if g.active_saves
            .iter()
            .any(|s| s.matches(dest_path, &abs, id))
        {
            return Err("destination has an active save or Save As at commit".to_owned());
        }
        if g.reservations
            .iter()
            .any(|r| r.matches(dest_path, &abs, id))
        {
            return Err(
                "concurrent copy reservation already active for this destination".to_owned(),
            );
        }
        let res_id = g.next_res_id;
        g.next_res_id = g.next_res_id.saturating_add(1);
        g.reservations.push(CopyCommitReservation {
            id: res_id,
            path: dest_path.to_path_buf(),
            abs_path: abs,
            identity: id,
        });
        Ok(CopyCommitReservationGuard {
            registry: Arc::clone(self),
            res_id,
        })
    }

    fn release_reservation(&self, res_id: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.reservations.retain(|r| r.id != res_id);
    }

    fn release_save(&self, save_id: u64) {
        #[cfg(feature = "gui-test")]
        save_events::record(format!("rel {save_id}"));
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.active_saves.retain(|s| s.id != save_id);
    }

    #[cfg(feature = "gui-test")]
    pub fn debug_active_save_targets(&self) -> Vec<String> {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.active_saves
            .iter()
            .map(|s| s.target.path.display().to_string())
            .collect()
    }
}

#[cfg(feature = "gui-test")]
pub mod save_events {
    use std::sync::{Mutex, OnceLock};

    fn log() -> &'static Mutex<Vec<String>> {
        static LOG: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
        LOG.get_or_init(|| Mutex::new(Vec::new()))
    }

    pub(super) fn record(event: String) {
        let mut g = log().lock().unwrap_or_else(|p| p.into_inner());
        if g.len() >= 512 {
            g.remove(0);
        }
        g.push(event);
    }

    pub fn snapshot() -> Vec<String> {
        log().lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn reset() {
        log().lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}

/// RAII commit reservation released unconditionally on Drop (normal exit, error, cancel, panic).
pub struct CopyCommitReservationGuard {
    registry: Arc<LiveDocumentRegistry>,
    res_id: u64,
}

impl Drop for CopyCommitReservationGuard {
    fn drop(&mut self) {
        self.registry.release_reservation(self.res_id);
    }
}

/// RAII save / Save As reservation released unconditionally on Drop (completion, abort, error,
/// tab close, panic).
pub struct SaveReservationGuard {
    registry: Arc<LiveDocumentRegistry>,
    save_id: u64,
}

impl Drop for SaveReservationGuard {
    fn drop(&mut self) {
        self.registry.release_save(self.save_id);
    }
}

/// Production `CopyDocumentGuard` backed directly by [`LiveDocumentRegistry`] (B-A5-01 / B-A5-R1-01).
pub struct LiveDocumentGuard {
    registry: Arc<LiveDocumentRegistry>,
}

impl LiveDocumentGuard {
    pub fn new(registry: Arc<LiveDocumentRegistry>) -> Self {
        Self { registry }
    }
}

impl CopyDocumentGuard for LiveDocumentGuard {
    fn check_destination_writable(&self, dest_path: &Path) -> Result<(), String> {
        self.registry.check_live_writable(dest_path, None)
    }

    fn acquire_commit_reservation(
        &self,
        dest_path: &Path,
        dest_identity: Option<(u64, u64)>,
    ) -> Result<Box<dyn Any + Send>, String> {
        let guard = self
            .registry
            .acquire_reservation(dest_path, dest_identity)?;
        Ok(Box::new(guard))
    }
}

/// Fixed working-memory reservation for copy execution streaming buffers (256 KiB).
const COPY_EXEC_WORK_BYTES: usize = STREAM_BUFFER_BYTES * 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FolderFilter {
    All,
    DifferentOnly,
    LeftOnly,
    RightOnly,
    HideIdentical,
    ErrorsOnly,
}

impl FolderFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::DifferentOnly => "diff",
            Self::LeftOnly => "left_only",
            Self::RightOnly => "right_only",
            Self::HideIdentical => "hide_identical",
            Self::ErrorsOnly => "errors",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "diff" => Self::DifferentOnly,
            "left_only" => Self::LeftOnly,
            "right_only" => Self::RightOnly,
            "hide_identical" => Self::HideIdentical,
            "errors" => Self::ErrorsOnly,
            _ => Self::All,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FolderSortColumn {
    Path,
    Status,
    LeftSize,
    RightSize,
    LeftMtime,
    RightMtime,
}

impl FolderSortColumn {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Status => "status",
            Self::LeftSize => "left_size",
            Self::RightSize => "right_size",
            Self::LeftMtime => "left_mtime",
            Self::RightMtime => "right_mtime",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "status" => Self::Status,
            "left_size" => Self::LeftSize,
            "right_size" => Self::RightSize,
            "left_mtime" => Self::LeftMtime,
            "right_mtime" => Self::RightMtime,
            _ => Self::Path,
        }
    }
}

#[derive(Debug)]
pub enum FolderSessionEvent {
    CompareCompleted {
        generation: u64,
        cancelled: bool,
        partial: bool,
    },
    CompareFailed {
        generation: u64,
        message: String,
    },
    EntryRefreshed {
        generation: u64,
        relative_path: String,
    },
    EntryRefreshFailed {
        generation: u64,
        relative_path: String,
        message: String,
    },
    CopyPlanReady {
        generation: u64,
    },
    CopyPlanFailed {
        generation: u64,
        message: String,
    },
    CopyCompleted {
        generation: u64,
        report: Arc<CopyExecutionReport>,
    },
    CopyFailed {
        generation: u64,
        message: String,
    },
}

enum WorkerOutcome {
    Compare {
        generation: u64,
        result: Result<FolderCompareResult, FolderCompareError>,
    },
    SingleEntry {
        generation: u64,
        relative_path: String,
        result: Result<Option<LeasedFolderEntry>, FolderCompareError>,
    },
    CopyPlan {
        generation: u64,
        plan: Result<CopyPlan, FolderCompareError>,
    },
    CopyExec {
        generation: u64,
        updated_plan: CopyPlan,
        report: Result<Arc<CopyExecutionReport>, FolderCompareError>,
    },
}

struct SharedWorkerMailbox {
    progress: Option<FolderProgress>,
    outcome: Option<WorkerOutcome>,
    running: bool,
}

pub struct FolderCompareSession {
    session_id: u64,
    left_root: PathBuf,
    right_root: PathBuf,
    config: FolderCompareConfig,
    compare_generation: u64,
    filter: FolderFilter,
    sort_column: FolderSortColumn,
    sort_ascending: bool,
    search_query: String,
    selected_paths: BTreeSet<String>,
    last_selected_index: Option<usize>,

    worker_pool: Arc<WorkerPool>,
    budget: SessionMemoryBudget,
    /// Shared via `Arc` so copy plan preparation NEVER clones the full result (B-A5-02).
    displayed_result: Option<Arc<FolderCompareResult>>,
    pending_plan: Option<CopyPlan>,
    /// Shared via `Arc` so GUI delivery NEVER performs an unreserved `report.clone()` (B-A5-R1-02).
    last_copy_report: Option<Arc<CopyExecutionReport>>,

    active_cancel: Option<Arc<AtomicBool>>,
    mailbox: Arc<Mutex<SharedWorkerMailbox>>,
    pending_compare_retry: bool,
    closed: bool,
}

impl FolderCompareSession {
    /// Creates a session bound to the process-wide shared `WorkerPool` (max 2) and
    /// process-wide shared 64 MiB `SessionMemoryBudget` (B-A5-02).
    pub fn new(left_root: PathBuf, right_root: PathBuf, config: FolderCompareConfig) -> Self {
        Self::with_pool_and_shared_budget(
            left_root,
            right_root,
            config,
            global_worker_pool(),
            global_shared_memory_budget(),
        )
    }

    pub fn with_pool_and_budget(
        left_root: PathBuf,
        right_root: PathBuf,
        config: FolderCompareConfig,
        worker_pool: Arc<WorkerPool>,
        budget_bytes: usize,
    ) -> Self {
        Self::with_pool_and_shared_budget(
            left_root,
            right_root,
            config,
            worker_pool,
            SessionMemoryBudget::new(budget_bytes),
        )
    }

    pub(crate) fn with_pool_and_shared_budget(
        left_root: PathBuf,
        right_root: PathBuf,
        config: FolderCompareConfig,
        worker_pool: Arc<WorkerPool>,
        budget: SessionMemoryBudget,
    ) -> Self {
        let session_id = NEXT_FOLDER_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            session_id,
            left_root,
            right_root,
            config,
            compare_generation: 1,
            filter: FolderFilter::All,
            sort_column: FolderSortColumn::Path,
            sort_ascending: true,
            search_query: String::new(),
            selected_paths: BTreeSet::new(),
            last_selected_index: None,
            worker_pool,
            budget,
            displayed_result: None,
            pending_plan: None,
            last_copy_report: None,
            active_cancel: None,
            mailbox: Arc::new(Mutex::new(SharedWorkerMailbox {
                progress: None,
                outcome: None,
                running: false,
            })),
            pending_compare_retry: false,
            closed: false,
        }
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn left_root(&self) -> &Path {
        &self.left_root
    }

    pub fn right_root(&self) -> &Path {
        &self.right_root
    }

    pub fn config(&self) -> &FolderCompareConfig {
        &self.config
    }

    pub fn compare_generation(&self) -> u64 {
        self.compare_generation
    }

    pub fn filter(&self) -> FolderFilter {
        self.filter
    }

    pub fn set_filter(&mut self, filter: FolderFilter) {
        self.filter = filter;
    }

    pub fn sort_column(&self) -> FolderSortColumn {
        self.sort_column
    }

    pub fn sort_ascending(&self) -> bool {
        self.sort_ascending
    }

    pub fn set_sort(&mut self, col: FolderSortColumn, ascending: bool) {
        self.sort_column = col;
        self.sort_ascending = ascending;
    }

    pub fn toggle_sort(&mut self, col: FolderSortColumn) {
        if self.sort_column == col {
            self.sort_ascending = !self.sort_ascending;
        } else {
            self.sort_column = col;
            self.sort_ascending = true;
        }
    }

    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    pub fn set_search_query(&mut self, q: String) {
        self.search_query = q;
    }

    pub fn selected_paths(&self) -> &BTreeSet<String> {
        &self.selected_paths
    }

    pub fn clear_selection(&mut self) {
        self.selected_paths.clear();
        self.last_selected_index = None;
    }

    pub fn select_single(&mut self, visible_idx: usize, rel_path: String) {
        self.selected_paths.clear();
        self.selected_paths.insert(rel_path);
        self.last_selected_index = Some(visible_idx);
    }

    pub fn toggle_select(&mut self, visible_idx: usize, rel_path: String) {
        if !self.selected_paths.remove(&rel_path) {
            self.selected_paths.insert(rel_path);
        }
        self.last_selected_index = Some(visible_idx);
    }

    pub fn select_range(&mut self, visible_indices: &[usize], to_visible_idx: usize) {
        let Some(res) = &self.displayed_result else {
            return;
        };
        let from = self.last_selected_index.unwrap_or(to_visible_idx);
        let (lo, hi) = if from <= to_visible_idx {
            (from, to_visible_idx)
        } else {
            (to_visible_idx, from)
        };
        self.selected_paths.clear();
        for &entry_idx in &visible_indices[lo..=hi.min(visible_indices.len().saturating_sub(1))] {
            if let Some(e) = res.entries.get(entry_idx) {
                self.selected_paths.insert(e.relative_path.clone());
            }
        }
    }

    pub fn result(&self) -> Option<&FolderCompareResult> {
        self.displayed_result.as_deref()
    }

    pub fn entries(&self) -> Option<&[FolderCompareEntry]> {
        self.displayed_result
            .as_deref()
            .map(|r| r.entries.as_slice())
    }

    pub fn pending_copy_plan(&self) -> Option<&CopyPlan> {
        self.pending_plan.as_ref()
    }

    pub fn last_copy_report(&self) -> Option<&CopyExecutionReport> {
        self.last_copy_report.as_deref()
    }

    pub fn last_copy_report_arc(&self) -> Option<Arc<CopyExecutionReport>> {
        self.last_copy_report.as_ref().map(Arc::clone)
    }

    pub fn clear_last_copy_report(&mut self) {
        self.last_copy_report = None;
    }

    pub fn is_running(&self) -> bool {
        self.mailbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .running
            || self.pending_compare_retry
    }

    pub fn progress(&self) -> Option<FolderProgress> {
        self.mailbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .progress
            .clone()
    }

    pub fn reserved_bytes(&self) -> usize {
        self.budget.snapshot().1
    }

    pub fn budget_snapshot(&self) -> (usize, usize, usize, usize) {
        self.budget.snapshot()
    }

    pub fn bump_generation_and_invalidate_plan(&mut self) {
        self.compare_generation = self.compare_generation.saturating_add(1);
        self.pending_plan = None;
    }

    pub fn set_roots(&mut self, left: PathBuf, right: PathBuf) {
        self.left_root = left;
        self.right_root = right;
        self.bump_generation_and_invalidate_plan();
        self.displayed_result = None;
        self.selected_paths.clear();
    }

    pub fn swap_roots(&mut self) {
        std::mem::swap(&mut self.left_root, &mut self.right_root);
        self.bump_generation_and_invalidate_plan();
        self.displayed_result = None;
        self.selected_paths.clear();
    }

    pub fn set_method(&mut self, method: FolderCompareMethod) {
        if self.config.method != method {
            self.config.method = method;
            self.bump_generation_and_invalidate_plan();
        }
    }

    pub fn set_recursive(&mut self, recursive: bool) {
        if self.config.recursive != recursive {
            self.config.recursive = recursive;
            self.bump_generation_and_invalidate_plan();
        }
    }

    pub fn set_include_hidden(&mut self, include_hidden: bool) {
        if self.config.exclude.include_hidden != include_hidden {
            self.config.exclude.include_hidden = include_hidden;
            self.bump_generation_and_invalidate_plan();
        }
    }

    pub fn set_exclude_patterns(&mut self, patterns: Vec<String>) {
        if self.config.exclude.patterns != patterns {
            self.config.exclude.patterns = patterns;
            self.bump_generation_and_invalidate_plan();
        }
    }

    pub fn cancel(&mut self) {
        self.pending_compare_retry = false;
        if let Some(flag) = &self.active_cancel {
            flag.store(true, Ordering::Release);
        }
    }

    /// Non-blocking teardown for tab close / app exit. NEVER calls `thread::join` on GUI thread.
    pub fn close_nonblocking(&mut self) {
        self.closed = true;
        self.cancel();
        self.displayed_result = None;
        self.pending_plan = None;
        self.last_copy_report = None;
        let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
        mb.outcome = None;
        mb.progress = None;
    }

    /// Starts an asynchronous folder comparison using the shared `WorkerPool` and shared
    /// 64 MiB `SessionMemoryBudget` (pre-reserving BEFORE allocating).
    pub fn start_compare(&mut self) -> Result<bool, String> {
        if self.closed {
            return Err("session closed".to_owned());
        }
        self.cancel();
        self.bump_generation_and_invalidate_plan();
        self.try_spawn_compare()
    }

    fn try_spawn_compare(&mut self) -> Result<bool, String> {
        if self
            .mailbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .running
        {
            self.pending_compare_retry = true;
            return Ok(false);
        }
        let Some(permit) = self
            .worker_pool
            .try_acquire_typed(WorkerKind::FolderCompare)
        else {
            self.pending_compare_retry = true;
            return Ok(false);
        };
        self.pending_compare_retry = false;

        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Some(Arc::clone(&cancel));
        {
            let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
            mb.running = true;
            mb.progress = None;
            mb.outcome = None;
        }

        let generation = self.compare_generation;
        let left = self.left_root.clone();
        let right = self.right_root.clone();
        let config = self.config.clone();
        let mailbox = Arc::clone(&self.mailbox);
        let budget = self.budget.clone();

        let spawn = thread::Builder::new()
            .name(format!("momiji-fdiff-{}-{generation}", self.session_id))
            .spawn(move || {
                let _permit: WorkerPermit = permit;
                let res = compare_folders_with_budget_and_mount_probe(
                    &left,
                    &right,
                    &config,
                    &budget,
                    &crate::mount_runtime::AppMountProbe,
                    &cancel,
                    |prog| {
                        if let Ok(mut mb) = mailbox.lock() {
                            mb.progress = Some(prog.clone());
                        }
                    },
                );
                if let Ok(mut mb) = mailbox.lock() {
                    mb.outcome = Some(WorkerOutcome::Compare {
                        generation,
                        result: res,
                    });
                    mb.running = false;
                }
            });
        if let Err(err) = spawn {
            let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
            mb.running = false;
            return Err(format!("failed to spawn folder compare worker: {err}"));
        }
        Ok(true)
    }

    /// Re-compares a single relative path in the background under the shared budget.
    pub fn refresh_single_entry(&mut self, relative_path: String) -> bool {
        if self.closed || self.displayed_result.is_none() {
            return false;
        }
        if self
            .mailbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .running
        {
            return false;
        }
        let Some(permit) = self
            .worker_pool
            .try_acquire_typed(WorkerKind::FolderCompare)
        else {
            return false;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Some(Arc::clone(&cancel));
        {
            let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
            mb.running = true;
            mb.outcome = None;
        }
        let generation = self.compare_generation;
        let left = self.left_root.clone();
        let right = self.right_root.clone();
        let config = self.config.clone();
        let mailbox = Arc::clone(&self.mailbox);
        let budget = self.budget.clone();
        let rel = relative_path.clone();

        let spawn = thread::Builder::new()
            .name(format!("momiji-fref-{}-{generation}", self.session_id))
            .spawn(move || {
                let _permit = permit;
                let result = compare_single_relative_path_leased_with_budget(
                    &left, &right, &rel, &config, &budget, &cancel,
                );
                if let Ok(mut mb) = mailbox.lock() {
                    mb.outcome = Some(WorkerOutcome::SingleEntry {
                        generation,
                        relative_path: rel,
                        result,
                    });
                    mb.running = false;
                }
            });
        if spawn.is_err() {
            let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
            mb.running = false;
            return false;
        }
        true
    }

    /// Prepares a read-only `CopyPlan` asynchronously in the background using `Arc::clone`
    /// (ZERO full-result clone!) and pre-reserving copy plan memory from the shared budget (B-A5-02).
    pub fn prepare_copy_plan(
        &mut self,
        direction: CopyDirection,
        selected: Vec<String>,
    ) -> Result<bool, String> {
        if self.closed {
            return Err("session closed".to_owned());
        }
        let Some(result_arc) = self.displayed_result.as_ref().map(Arc::clone) else {
            return Err("no comparison result available".to_owned());
        };
        if self
            .mailbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .running
        {
            return Err("another folder operation is currently running".to_owned());
        }
        let Some(permit) = self.worker_pool.try_acquire_typed(WorkerKind::FolderCopy) else {
            return Ok(false);
        };
        self.pending_plan = None;

        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Some(Arc::clone(&cancel));
        {
            let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
            mb.running = true;
            mb.outcome = None;
        }
        let sid = self.session_id;
        let generation = self.compare_generation;
        let mailbox = Arc::clone(&self.mailbox);
        let budget = self.budget.clone();

        let spawn = thread::Builder::new()
            .name(format!("momiji-fplan-{sid}-{generation}"))
            .spawn(move || {
                let _permit = permit;
                let plan_res = build_copy_plan_with_budget(
                    sid,
                    generation,
                    &result_arc,
                    direction,
                    &selected,
                    DEFAULT_MAX_COPY_PLAN_ITEMS,
                    &budget,
                    &cancel,
                );
                if let Ok(mut mb) = mailbox.lock() {
                    mb.outcome = Some(WorkerOutcome::CopyPlan {
                        generation,
                        plan: plan_res,
                    });
                    mb.running = false;
                }
            });
        if let Err(err) = spawn {
            let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
            mb.running = false;
            return Err(format!("failed to spawn copy plan worker: {err}"));
        }
        Ok(true)
    }

    pub fn set_overwrite_approved(&mut self, approved: bool) {
        if let Some(plan) = &mut self.pending_plan {
            plan.overwrite_approved = approved;
        }
    }

    pub fn discard_copy_plan(&mut self) {
        self.pending_plan = None;
    }

    /// Executes the currently staged `CopyPlan` asynchronously on the shared `WorkerPool`.
    pub fn execute_staged_copy_plan(
        &mut self,
        recovery_store: Arc<RecoveryStore>,
        doc_guard: Arc<dyn CopyDocumentGuard + Send + Sync>,
        faults: Arc<dyn CopyFaultInjector + Send + Sync>,
    ) -> Result<bool, String> {
        if self.closed {
            return Err("session closed".to_owned());
        }
        if self
            .mailbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .running
        {
            return Err("another folder operation is currently running".to_owned());
        }
        let Some(mut plan) = self.pending_plan.take() else {
            return Err("no staged copy plan".to_owned());
        };
        let Some(permit) = self.worker_pool.try_acquire_typed(WorkerKind::FolderCopy) else {
            self.pending_plan = Some(plan);
            return Ok(false);
        };
        let Some(work_lease) = self.budget.try_acquire(COPY_EXEC_WORK_BYTES) else {
            drop(permit);
            self.pending_plan = Some(plan);
            return Err("copy execution memory budget exceeded".to_owned());
        };

        let ctx = CopyExecutionContext {
            current_session_id: self.session_id,
            current_compare_generation: self.compare_generation,
            current_config_hash: self.config.config_hash(),
            expected_direction: plan.direction,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Some(Arc::clone(&cancel));
        {
            let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
            mb.running = true;
            mb.outcome = None;
        }
        let generation = self.compare_generation;
        let mailbox = Arc::clone(&self.mailbox);
        let budget = self.budget.clone();

        let spawn = thread::Builder::new()
            .name(format!("momiji-fcopy-{}-{generation}", self.session_id))
            .spawn(move || {
                let _permit = permit;
                let _work_lease = work_lease;
                let report = execute_copy_plan_with_budget_and_mount_probe(
                    &mut plan,
                    ctx,
                    &recovery_store,
                    doc_guard.as_ref(),
                    faults.as_ref(),
                    &budget,
                    &crate::mount_runtime::AppMountProbe,
                    &cancel,
                )
                .map(Arc::new);
                if let Ok(mut mb) = mailbox.lock() {
                    mb.outcome = Some(WorkerOutcome::CopyExec {
                        generation,
                        updated_plan: plan,
                        report,
                    });
                    mb.running = false;
                }
            });
        if let Err(err) = spawn {
            let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
            mb.running = false;
            return Err(format!("failed to spawn copy worker: {err}"));
        }
        Ok(true)
    }

    /// Polls for completed background work (non-blocking). Drops stale generations immediately
    /// so their `FolderMemoryLease`s return to the shared budget.
    pub fn poll(&mut self) -> Option<FolderSessionEvent> {
        if self.closed {
            return None;
        }
        let outcome = {
            let mut mb = self.mailbox.lock().unwrap_or_else(|p| p.into_inner());
            mb.outcome.take()
        };
        if let Some(outcome) = outcome {
            let ev = match outcome {
                WorkerOutcome::Compare { generation, result } => {
                    if generation != self.compare_generation {
                        // Drop stale result and release its internal leases immediately.
                        drop(result);
                        None
                    } else {
                        match result {
                            Ok(r) => {
                                let cancelled = r.cancelled;
                                let partial = r.partial;
                                self.displayed_result = Some(Arc::new(r));
                                Some(FolderSessionEvent::CompareCompleted {
                                    generation,
                                    cancelled,
                                    partial,
                                })
                            }
                            Err(e) => Some(FolderSessionEvent::CompareFailed {
                                generation,
                                message: e.to_string(),
                            }),
                        }
                    }
                }
                WorkerOutcome::SingleEntry {
                    generation,
                    relative_path,
                    result,
                } => {
                    if generation != self.compare_generation {
                        // Drop stale leased entry and release its reservation immediately.
                        drop(result);
                        None
                    } else {
                        match result {
                            Ok(leased_opt) => {
                                if let Some(arc_res) = &mut self.displayed_result {
                                    if let Some(res) = Arc::get_mut(arc_res) {
                                        match res.apply_single_entry_update(
                                            &relative_path,
                                            leased_opt,
                                            &self.budget,
                                        ) {
                                            Ok(()) => Some(FolderSessionEvent::EntryRefreshed {
                                                generation,
                                                relative_path,
                                            }),
                                            Err(err) => {
                                                Some(FolderSessionEvent::EntryRefreshFailed {
                                                    generation,
                                                    relative_path,
                                                    message: err.to_string(),
                                                })
                                            }
                                        }
                                    } else {
                                        // Result Arc is shared elsewhere (e.g. background plan);
                                        // never perform an unreserved clone, surface explicitly.
                                        drop(leased_opt);
                                        Some(FolderSessionEvent::EntryRefreshFailed {
                                            generation,
                                            relative_path,
                                            message: "comparison result is currently shared; re-compare to refresh".to_owned(),
                                        })
                                    }
                                } else {
                                    drop(leased_opt);
                                    None
                                }
                            }
                            Err(err) => Some(FolderSessionEvent::EntryRefreshFailed {
                                generation,
                                relative_path,
                                message: err.to_string(),
                            }),
                        }
                    }
                }
                WorkerOutcome::CopyPlan { generation, plan } => {
                    if generation != self.compare_generation {
                        drop(plan);
                        None
                    } else {
                        match plan {
                            Ok(p) => {
                                self.pending_plan = Some(p);
                                Some(FolderSessionEvent::CopyPlanReady { generation })
                            }
                            Err(e) => Some(FolderSessionEvent::CopyPlanFailed {
                                generation,
                                message: e.to_string(),
                            }),
                        }
                    }
                }
                WorkerOutcome::CopyExec {
                    generation,
                    updated_plan,
                    report,
                } => {
                    if generation != self.compare_generation {
                        drop(updated_plan);
                        drop(report);
                        None
                    } else {
                        self.pending_plan = Some(updated_plan);
                        match report {
                            Ok(report_arc) => {
                                self.last_copy_report = Some(Arc::clone(&report_arc));
                                Some(FolderSessionEvent::CopyCompleted {
                                    generation,
                                    report: report_arc,
                                })
                            }
                            Err(err) => Some(FolderSessionEvent::CopyFailed {
                                generation,
                                message: err.to_string(),
                            }),
                        }
                    }
                }
            };
            if self.pending_compare_retry {
                let _ = self.try_spawn_compare();
            }
            return ev;
        }
        if self.pending_compare_retry {
            let _ = self.try_spawn_compare();
        }
        None
    }

    /// Computes filtered, searched, and sorted entry indices for virtualized GUI rendering.
    pub fn visible_entry_indices(&self) -> Vec<usize> {
        let Some(res) = &self.displayed_result else {
            return Vec::new();
        };
        let q = self.search_query.trim().to_lowercase();
        let mut indices: Vec<usize> = res
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                let pass_filter = match self.filter {
                    FolderFilter::All => true,
                    FolderFilter::DifferentOnly => e.status == FolderEntryStatus::Different,
                    FolderFilter::LeftOnly => e.status == FolderEntryStatus::LeftOnly,
                    FolderFilter::RightOnly => e.status == FolderEntryStatus::RightOnly,
                    FolderFilter::HideIdentical => e.status != FolderEntryStatus::Identical,
                    FolderFilter::ErrorsOnly => matches!(
                        e.status,
                        FolderEntryStatus::TypeMismatch | FolderEntryStatus::Unreadable
                    ),
                };
                if !pass_filter {
                    return false;
                }
                if !q.is_empty() && !e.relative_path.to_lowercase().contains(&q) {
                    return false;
                }
                true
            })
            .map(|(i, _)| i)
            .collect();

        let col = self.sort_column;
        let asc = self.sort_ascending;
        indices.sort_by(|&a, &b| {
            let ea = &res.entries[a];
            let eb = &res.entries[b];
            let ord = match col {
                FolderSortColumn::Path => ea.relative_path.cmp(&eb.relative_path),
                FolderSortColumn::Status => status_sort_rank(ea.status, ea.basis)
                    .cmp(&status_sort_rank(eb.status, eb.basis))
                    .then_with(|| ea.relative_path.cmp(&eb.relative_path)),
                FolderSortColumn::LeftSize => ea
                    .left
                    .map_or(0, |i| i.size)
                    .cmp(&eb.left.map_or(0, |i| i.size))
                    .then_with(|| ea.relative_path.cmp(&eb.relative_path)),
                FolderSortColumn::RightSize => ea
                    .right
                    .map_or(0, |i| i.size)
                    .cmp(&eb.right.map_or(0, |i| i.size))
                    .then_with(|| ea.relative_path.cmp(&eb.relative_path)),
                FolderSortColumn::LeftMtime => ea
                    .left
                    .map_or((0, 0), |i| (i.mtime_sec, i.mtime_nsec))
                    .cmp(&eb.left.map_or((0, 0), |i| (i.mtime_sec, i.mtime_nsec)))
                    .then_with(|| ea.relative_path.cmp(&eb.relative_path)),
                FolderSortColumn::RightMtime => ea
                    .right
                    .map_or((0, 0), |i| (i.mtime_sec, i.mtime_nsec))
                    .cmp(&eb.right.map_or((0, 0), |i| (i.mtime_sec, i.mtime_nsec)))
                    .then_with(|| ea.relative_path.cmp(&eb.relative_path)),
            };
            if asc { ord } else { ord.reverse() }
        });
        indices
    }
}

impl Drop for FolderCompareSession {
    fn drop(&mut self) {
        self.close_nonblocking();
    }
}

fn status_sort_rank(status: FolderEntryStatus, basis: ComparisonBasis) -> u8 {
    match status {
        FolderEntryStatus::Different => 0,
        FolderEntryStatus::LeftOnly => 1,
        FolderEntryStatus::RightOnly => 2,
        FolderEntryStatus::TypeMismatch => 3,
        FolderEntryStatus::Unreadable => 4,
        FolderEntryStatus::Comparing => 5,
        FolderEntryStatus::Pending => 6,
        FolderEntryStatus::Identical => {
            if basis == ComparisonBasis::QuickMetadataOnly {
                7
            } else {
                8
            }
        }
        FolderEntryStatus::Excluded => 9,
    }
}
