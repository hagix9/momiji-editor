// SPDX-License-Identifier: Apache-2.0

//! Phase 8-2 sync-folder runtime.
//!
//! All sync-only background I/O (root registration validation, root
//! revalidation, document-membership resolution and conflict-candidate scans)
//! goes through one bounded request manager. A request reserves a conservative
//! upper bound of every heap allocation it can retain or transiently create
//! *before* any owned copy is constructed. The reservation stays held while the
//! background task runs, while its result is being applied, and until the GUI
//! explicitly releases it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use momiji_storage::sync::{
    DocumentResolution, MAX_CONFLICT_CANDIDATES, MAX_SYNC_PATH_BYTES, MAX_SYNC_ROOTS,
    SyncDirIdentity, SyncDisplayState, SyncRoot, SyncRootError, SyncService, ValidatedSyncRoot,
    allocated_size_path, allocated_size_str, allocated_size_vec, allocation_upper_bound_vec,
};

pub const SYNC_MAX_ACTIVE_TASKS: usize = 2;
pub const SYNC_MAX_QUEUED_TASKS: usize = 4;
pub const SYNC_MAX_MANAGEMENT_BYTES: usize = 16 * 1024 * 1024;
pub const SYNC_FOCUS_RECHECK_COOLDOWN_SECS: u64 = 30;
pub const SYNC_MAX_DISPLAY_NAME_BYTES: usize = 512;
pub const SYNC_MAX_DOCUMENT_CACHE_ENTRIES: usize = 64;
pub const SYNC_MAX_DOCUMENT_CACHE_BYTES: usize = 4 * 1024 * 1024;
pub const SYNC_MAX_CONFLICT_HINTS: usize = 128;
pub const SYNC_MAX_CONFLICT_HINT_BYTES: usize = 2 * 1024 * 1024;
/// Production deadline for a sync task. Reaching it discards the result but
/// does not pretend that an unreturned OS I/O has stopped.
pub const SYNC_TASK_TIMEOUT: Duration = Duration::from_secs(5);
/// A resolved document location is re-resolved after this interval instead of
/// being trusted indefinitely.
pub const SYNC_DOCUMENT_CACHE_TTL: Duration = Duration::from_secs(30);
const SYNC_MAX_PROTECTED_PATHS: usize = 16;
const SYNC_MAX_PROTECTED_BYTES: usize = 1024 * 1024;
const PATH_ALLOCATION_BOUND: usize = 16 * 1024;
const NAME_ALLOCATION_BOUND: usize = 4 * 1024;
const VEC_BUFFER_BOUND: usize = 64 * 1024;

const ERROR_MESSAGE_BOUND: usize = 4096;

#[cfg(feature = "gui-test")]
mod test_gate {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, OnceLock};

    static HOLD: AtomicBool = AtomicBool::new(false);
    static ENTERED: AtomicUsize = AtomicUsize::new(0);
    static GATE: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();

    fn gate() -> &'static (Mutex<()>, Condvar) {
        GATE.get_or_init(|| (Mutex::new(()), Condvar::new()))
    }

    pub(super) fn hold(value: bool) {
        HOLD.store(value, Ordering::SeqCst);
        ENTERED.store(0, Ordering::SeqCst);
        if !value {
            release();
        }
    }

    pub(super) fn release() {
        HOLD.store(false, Ordering::SeqCst);
        let (lock, cv) = gate();
        let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
        cv.notify_all();
    }

    pub(super) fn entered() -> usize {
        ENTERED.load(Ordering::SeqCst)
    }

    pub(super) fn wait_if_held() {
        ENTERED.fetch_add(1, Ordering::SeqCst);
        if !HOLD.load(Ordering::SeqCst) {
            return;
        }
        let (lock, cv) = gate();
        let mut guard = lock.lock().unwrap_or_else(|error| error.into_inner());
        while HOLD.load(Ordering::SeqCst) {
            guard = cv.wait(guard).unwrap_or_else(|error| error.into_inner());
        }
    }
}

#[cfg(feature = "gui-test")]
pub fn test_gate_wait_if_held() {
    test_gate::wait_if_held();
}

#[cfg(feature = "gui-test")]
pub fn set_sync_test_hold(hold: bool) {
    test_gate::hold(hold);
}

#[cfg(feature = "gui-test")]
pub fn release_sync_test_hold() {
    test_gate::release();
}

#[cfg(feature = "gui-test")]
pub fn sync_test_entered() -> usize {
    test_gate::entered()
}

const ROOT_PREFIX: &str = "sync.root.";
const ROOT_COUNT_KEY: &str = "sync.roots.count";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SyncRootStatus {
    Pending,
    Queued,
    Checking,
    Valid,
    Invalid(SyncRootError),
}

impl SyncRootStatus {
    pub fn label(&self, japanese: bool) -> String {
        match self {
            Self::Pending => {
                if japanese {
                    "未確認".into()
                } else {
                    "Unchecked".into()
                }
            }
            Self::Queued => {
                if japanese {
                    "確認待ち".into()
                } else {
                    "Queued".into()
                }
            }
            Self::Checking => {
                if japanese {
                    "確認中".into()
                } else {
                    "Checking".into()
                }
            }
            Self::Valid => {
                if japanese {
                    "利用可能".into()
                } else {
                    "Available".into()
                }
            }
            Self::Invalid(error) => error.message(japanese),
        }
    }

    pub fn is_valid(&self) -> bool {
        matches!(self, Self::Valid)
    }
}

#[derive(Clone, Debug)]
pub struct SyncRootEntry {
    pub id: u64,
    pub root: SyncRoot,
    pub status: SyncRootStatus,
    pub check_seq: u64,
    pub last_checked: Option<Instant>,
}

/// A sync-only background task. Payloads are snapshots so the GUI never
/// performs filesystem I/O itself.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SyncTaskKind {
    RootValidation {
        root_id: u64,
        root: SyncRoot,
        protected: Vec<PathBuf>,
        others: Vec<SyncRoot>,
    },
    RootRegistration {
        candidate: PathBuf,
        protected: Vec<PathBuf>,
        existing: Vec<SyncRoot>,
        display_name: String,
        service: SyncService,
    },
    DocumentPath {
        path: PathBuf,
        roots: Vec<(u64, SyncRoot)>,
        protected: Vec<PathBuf>,
    },
    ConflictScan {
        path: PathBuf,
        roots: Vec<(u64, SyncRoot)>,
        protected: Vec<PathBuf>,
        root_id: u64,
        root_identity: SyncDirIdentity,
    },
}

/// Small descriptor retained while the larger task payload runs.
#[derive(Clone, Debug)]
pub enum TaskSummary {
    RootValidation {
        root_id: u64,
    },
    RootRegistration {
        candidate: PathBuf,
        display_name: String,
        service: SyncService,
    },
    DocumentPath {
        path: PathBuf,
    },
    ConflictScan {
        path: PathBuf,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncStart {
    pub request_id: u64,
    pub generation: u64,
    pub protected_generation: u64,
    pub task: SyncTaskKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SubmitOutcome {
    Started(SyncStart),
    Queued,
    Full,
}

/// Distinguishes why a sync task result was accepted or rejected so GUI callers
/// never confuse a superseded/stale result with a real management-limit error
/// (N-P8-2-R4-01).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyncApplyOutcome {
    Applied,
    Superseded,
    StaleGeneration,
    ProtectionUnavailable,
    LimitExceeded,
    InvalidInput,
}

#[derive(Clone, Debug)]
pub struct FinishOutcome {
    pub request_id: u64,
    pub generation: u64,
    pub protected_generation: u64,
    pub summary: TaskSummary,
    pub next: Option<SyncStart>,
    pub timed_out: bool,
    pub already_timed_out_by_timer: bool,
    pub timeout_applied: bool,
    pub superseded: bool,
}

#[derive(Clone, Debug)]
struct QueuedTask {
    request_id: u64,
    generation: u64,
    protected_generation: u64,
    summary: TaskSummary,
    task: SyncTaskKind,
    charge: usize,
    actual: usize,
    deadline: Instant,
    superseded: bool,
}

#[derive(Clone, Debug)]
struct ActiveTask {
    request_id: u64,
    generation: u64,
    protected_generation: u64,
    summary: TaskSummary,
    charge: usize,
    actual: usize,
    deadline: Instant,
    timed_out: bool,
    superseded: bool,
}

#[derive(Clone, Debug)]
struct FinishingTask {
    request_id: u64,
    charge: usize,
    actual: usize,
    superseded: bool,
}

#[derive(Clone, Debug)]
pub struct DocumentLocation {
    pub canonical: PathBuf,
    pub root_id: Option<u64>,
    pub root_identity: Option<SyncDirIdentity>,
    pub unavailable: bool,
    pub root_unavailable: bool,
    pub generation: u64,
    pub protected_generation: u64,
    pub request_id: u64,
    pub checked_at: Instant,
}

#[derive(Clone, Debug)]
pub struct ConflictHint {
    pub paths: Vec<PathBuf>,
    pub truncated: bool,
    pub generation: u64,
    pub protected_generation: u64,
    pub request_id: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyncResourceSnapshot {
    pub active: usize,
    pub queued: usize,
    pub reserved_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SyncDocConditions {
    pub dirty: bool,
    pub save_uncertain: bool,
    pub external_modified: bool,
    pub conflict_candidate: bool,
    pub file_unavailable: bool,
    pub loading: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtectedPathsError {
    NotConfigured,
    TooMany,
    TooLong,
    BudgetExceeded,
}

impl ProtectedPathsError {
    pub const fn message(self, japanese: bool) -> &'static str {
        match (self, japanese) {
            (Self::NotConfigured, true) => "私有領域の保護情報が未設定です",
            (Self::NotConfigured, false) => "Private-path protection is not configured",
            (Self::TooMany, true) => "私有領域の保護対象が多すぎるため同期を停止しました",
            (Self::TooMany, false) => "Too many private paths; sync is disabled",
            (Self::TooLong, true) => "私有領域の保護対象パスが長すぎるため同期を停止しました",
            (Self::TooLong, false) => "A private path is too long; sync is disabled",
            (Self::BudgetExceeded, true) => {
                "私有領域の保護情報を安全に保持できないため同期を停止しました"
            }
            (Self::BudgetExceeded, false) => {
                "Private-path protection cannot be retained safely; sync is disabled"
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct SyncRuntime {
    roots: Vec<SyncRootEntry>,
    next_id: u64,
    next_request_id: u64,
    root_generation: u64,
    protected_generation: u64,
    protected: Vec<PathBuf>,
    protected_ready: bool,
    protected_error: Option<ProtectedPathsError>,
    active: Vec<ActiveTask>,
    queue: Vec<QueuedTask>,
    finishing: Vec<FinishingTask>,
    /// Oldest first. The path key is stored once; there is no parallel order
    /// vector holding a second copy.
    document_cache: Vec<(PathBuf, DocumentLocation)>,
    conflict_hints: Vec<(PathBuf, ConflictHint)>,
    timeout_events: u32,
    peak_reserved: usize,
}

#[derive(Clone, Copy, Debug)]
enum TaskClass {
    RootValidation,
    RootRegistration,
    DocumentPath,
    ConflictScan,
}

impl Default for SyncRuntime {
    fn default() -> Self {
        Self {
            roots: Vec::with_capacity(MAX_SYNC_ROOTS),
            next_id: 0,
            next_request_id: 1,
            root_generation: 0,
            protected_generation: 0,
            protected: Vec::with_capacity(SYNC_MAX_PROTECTED_PATHS),
            protected_ready: false,
            protected_error: None,
            active: Vec::with_capacity(SYNC_MAX_ACTIVE_TASKS),
            queue: Vec::with_capacity(SYNC_MAX_QUEUED_TASKS),
            finishing: Vec::with_capacity(SYNC_MAX_ACTIVE_TASKS * 4),
            document_cache: Vec::with_capacity(SYNC_MAX_DOCUMENT_CACHE_ENTRIES),
            conflict_hints: Vec::with_capacity(SYNC_MAX_CONFLICT_HINTS),
            timeout_events: 0,
            peak_reserved: 0,
        }
    }
}

impl SyncRuntime {
    pub fn from_entries(entries: &BTreeMap<String, String>) -> Self {
        let mut runtime = Self::default();
        let count = entries
            .get(ROOT_COUNT_KEY)
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
            .min(MAX_SYNC_ROOTS);
        for index in 0..count {
            let key = |field: &str| entries.get(&format!("{ROOT_PREFIX}{index}.{field}"));
            let Some(path) = key("path").filter(|p| {
                !p.is_empty() && p.len() <= MAX_SYNC_PATH_BYTES && Path::new(p).is_absolute()
            }) else {
                continue;
            };
            let path = Self::fixed_path(Path::new(path));
            let display_name_raw = key("name")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && s.len() <= SYNC_MAX_DISPLAY_NAME_BYTES)
                .unwrap_or_else(|| {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("sync")
                        .to_owned()
                });
            let display_name = if display_name_raw.len() <= SYNC_MAX_DISPLAY_NAME_BYTES {
                Self::fixed_name(&display_name_raw)
            } else {
                Self::fixed_name("sync")
            };
            let service = key("service")
                .map(|s| SyncService::parse(s))
                .unwrap_or_default();
            let enabled = key("enabled").map(|v| v != "false").unwrap_or(true);
            let device = key("device")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let inode = key("inode")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let entry = SyncRootEntry {
                id: runtime.next_id,
                root: SyncRoot {
                    canonical: Self::fixed_path(&path),
                    path,
                    display_name,
                    service,
                    enabled,
                    identity: SyncDirIdentity { device, inode },
                },
                status: SyncRootStatus::Pending,
                check_seq: 0,
                last_checked: None,
            };
            let bound = Self::root_entry_bound(&entry);
            if runtime.roots.len() >= MAX_SYNC_ROOTS
                || runtime.reserved_bytes().saturating_add(bound) > SYNC_MAX_MANAGEMENT_BYTES
            {
                break;
            }
            runtime.roots.push(entry);
            runtime.next_id += 1;
            runtime.note_peak();
        }
        runtime
    }

    pub fn encode_entries(&self, entries: &mut BTreeMap<String, String>) {
        let stale: Vec<String> = entries
            .keys()
            .filter(|key| key.as_str() == ROOT_COUNT_KEY || key.starts_with(ROOT_PREFIX))
            .cloned()
            .collect();
        for key in stale {
            entries.remove(&key);
        }
        entries.insert(ROOT_COUNT_KEY.into(), self.roots.len().to_string());
        for (index, entry) in self.roots.iter().enumerate() {
            let base = format!("{ROOT_PREFIX}{index}");
            entries.insert(
                format!("{base}.path"),
                entry.root.path.to_string_lossy().into_owned(),
            );
            entries.insert(format!("{base}.name"), entry.root.display_name.clone());
            entries.insert(
                format!("{base}.service"),
                entry.root.service.as_str().to_owned(),
            );
            entries.insert(format!("{base}.enabled"), entry.root.enabled.to_string());
            entries.insert(
                format!("{base}.device"),
                entry.root.identity.device.to_string(),
            );
            entries.insert(
                format!("{base}.inode"),
                entry.root.identity.inode.to_string(),
            );
        }
    }

    fn invalidate_for_protection_change(&mut self) {
        self.protected_generation = self.protected_generation.wrapping_add(1);
        self.cancel_all();
        // B-P8-2-R4-01: Reset ALL roots' validation status (including previously `Valid` roots)
        // to `Pending` and clear `last_checked` so stale protection-based validation is never
        // displayed as available. Preserves `enabled` flags and root registration settings.
        for entry in &mut self.roots {
            entry.status = SyncRootStatus::Pending;
            entry.last_checked = None;
        }
    }

    pub fn set_protected_paths(&mut self, mut protected: Vec<PathBuf>) -> bool {
        protected.sort();
        protected.dedup();
        if protected.len() > SYNC_MAX_PROTECTED_PATHS {
            let was_same_err = !self.protected_ready
                && self.protected_error == Some(ProtectedPathsError::TooMany)
                && self.protected.is_empty();
            self.protected.clear();
            self.protected_ready = false;
            self.protected_error = Some(ProtectedPathsError::TooMany);
            if !was_same_err {
                self.invalidate_for_protection_change();
            }
            return false;
        }
        if protected
            .iter()
            .any(|path| path.as_os_str().len() > MAX_SYNC_PATH_BYTES)
        {
            let was_same_err = !self.protected_ready
                && self.protected_error == Some(ProtectedPathsError::TooLong)
                && self.protected.is_empty();
            self.protected.clear();
            self.protected_ready = false;
            self.protected_error = Some(ProtectedPathsError::TooLong);
            if !was_same_err {
                self.invalidate_for_protection_change();
            }
            return false;
        }
        // Identical logical protected set while already ready: do NOT bump generation or cancel
        // active/queued requests (B-P8-2-R3-02 §5.1).
        if self.protected_ready
            && self.protected_error.is_none()
            && self.protected.len() == protected.len()
            && self
                .protected
                .iter()
                .zip(protected.iter())
                .all(|(existing, incoming)| existing == incoming)
        {
            return true;
        }
        // Reserve BOTH the 1 MiB protected-paths cap AND the 16 MiB total management cap,
        // accounting for simultaneous existence of old + new protected paths (B-P8-2-R3-01 §4.4).
        let new_bound = Self::vec_bound::<PathBuf>(SYNC_MAX_PROTECTED_PATHS)
            .saturating_add(protected.len().saturating_mul(PATH_ALLOCATION_BOUND));
        if new_bound > SYNC_MAX_PROTECTED_BYTES
            || self.reserved_bytes().saturating_add(new_bound) > SYNC_MAX_MANAGEMENT_BYTES
        {
            self.protected.clear();
            self.protected_ready = false;
            self.protected_error = Some(ProtectedPathsError::BudgetExceeded);
            self.invalidate_for_protection_change();
            return false;
        }
        // Normalize every PathBuf to bounded fixed capacity and retain inside the existing
        // fixed-capacity `self.protected` Vec so oversized input PathBuf/Vec capacities are
        // NEVER inherited (B-P8-2-R3-01 §4.4).
        self.protected.clear();
        for path in &protected {
            self.protected.push(Self::fixed_path(path));
        }
        self.protected_ready = true;
        self.protected_error = None;
        self.invalidate_for_protection_change();
        self.note_peak();
        true
    }

    pub fn protected_generation(&self) -> u64 {
        self.protected_generation
    }

    pub fn sync_available(&self) -> bool {
        self.protected_ready && self.protected_error.is_none()
    }

    pub fn protected_error(&self) -> Option<ProtectedPathsError> {
        if self.protected_ready {
            None
        } else {
            Some(
                self.protected_error
                    .unwrap_or(ProtectedPathsError::NotConfigured),
            )
        }
    }

    pub fn roots(&self) -> &[SyncRootEntry] {
        &self.roots
    }

    pub fn root(&self, id: u64) -> Option<&SyncRootEntry> {
        self.roots.iter().find(|entry| entry.id == id)
    }

    pub fn has_roots(&self) -> bool {
        !self.roots.is_empty()
    }

    pub fn enabled_count(&self) -> usize {
        self.roots.iter().filter(|entry| entry.root.enabled).count()
    }

    pub fn invalid_count(&self) -> usize {
        self.roots
            .iter()
            .filter(|entry| matches!(entry.status, SyncRootStatus::Invalid(_)))
            .count()
    }

    pub fn can_add(&self) -> bool {
        self.roots.len() < MAX_SYNC_ROOTS
    }

    pub fn root_generation(&self) -> u64 {
        self.root_generation
    }

    fn vec_bound<T>(len: usize) -> usize {
        allocation_upper_bound_vec(len.saturating_mul(std::mem::size_of::<T>()))
    }

    fn fixed_path(path: &Path) -> PathBuf {
        let mut out = PathBuf::with_capacity(MAX_SYNC_PATH_BYTES + 2);
        out.push(path);
        out
    }

    fn fixed_name(name: &str) -> String {
        let mut out = String::with_capacity(SYNC_MAX_DISPLAY_NAME_BYTES);
        out.push_str(name);
        out
    }

    fn clone_root_fixed(root: &SyncRoot) -> SyncRoot {
        SyncRoot {
            path: Self::fixed_path(&root.path),
            canonical: Self::fixed_path(&root.canonical),
            display_name: Self::fixed_name(&root.display_name),
            service: root.service,
            enabled: root.enabled,
            identity: root.identity,
        }
    }

    fn fixed_roots<'a>(roots: impl Iterator<Item = (u64, &'a SyncRoot)>) -> Vec<(u64, SyncRoot)> {
        let mut out = Vec::with_capacity(MAX_SYNC_ROOTS);
        out.extend(roots.map(|(id, root)| (id, Self::clone_root_fixed(root))));
        out
    }

    fn fixed_root_list<'a>(roots: impl Iterator<Item = &'a SyncRoot>) -> Vec<SyncRoot> {
        let mut out = Vec::with_capacity(MAX_SYNC_ROOTS);
        out.extend(roots.map(Self::clone_root_fixed));
        out
    }

    fn fixed_protected(protected: &[PathBuf]) -> Vec<PathBuf> {
        let mut out = Vec::with_capacity(SYNC_MAX_PROTECTED_PATHS);
        out.extend(protected.iter().map(|path| Self::fixed_path(path)));
        out
    }

    fn root_bound(_root: &SyncRoot) -> usize {
        Self::root_fixed_bound()
    }

    fn root_actual(root: &SyncRoot) -> usize {
        allocated_size_path(&root.path)
            .saturating_add(allocated_size_path(&root.canonical))
            .saturating_add(allocated_size_str(&root.display_name))
            .saturating_add(std::mem::size_of::<SyncRoot>())
    }

    fn root_entry_bound(entry: &SyncRootEntry) -> usize {
        Self::root_bound(&entry.root).saturating_add(std::mem::size_of::<SyncRootEntry>())
    }

    fn root_entry_actual(entry: &SyncRootEntry) -> usize {
        Self::root_actual(&entry.root).saturating_add(std::mem::size_of::<SyncRootEntry>())
    }

    fn root_base_actual(&self) -> usize {
        allocated_size_vec(&self.roots).saturating_add(
            self.roots
                .iter()
                .map(Self::root_entry_actual)
                .sum::<usize>(),
        )
    }

    fn document_entry_bound(_path: &Path, _canonical: &Path) -> usize {
        PATH_ALLOCATION_BOUND
            .saturating_mul(2)
            .saturating_add(std::mem::size_of::<(PathBuf, DocumentLocation)>())
    }

    #[allow(clippy::ptr_arg)] // measures the buffers the `PathBuf`s hold
    fn document_entry_actual(path: &PathBuf, canonical: &PathBuf) -> usize {
        allocated_size_path(path)
            .saturating_add(allocated_size_path(canonical))
            .saturating_add(std::mem::size_of::<(PathBuf, DocumentLocation)>())
    }

    fn document_cache_actual(&self) -> usize {
        allocated_size_vec(&self.document_cache).saturating_add(
            self.document_cache
                .iter()
                .map(|(path, location)| Self::document_entry_actual(path, &location.canonical))
                .sum::<usize>(),
        )
    }

    fn hint_bound_for_count(candidate_count: usize) -> usize {
        let count = candidate_count.min(MAX_CONFLICT_CANDIDATES);
        PATH_ALLOCATION_BOUND
            .saturating_add(Self::vec_bound::<PathBuf>(count))
            .saturating_add(count.saturating_mul(PATH_ALLOCATION_BOUND))
            .saturating_add(std::mem::size_of::<(PathBuf, ConflictHint)>())
    }

    #[allow(clippy::ptr_arg)] // measures the buffer the `PathBuf` holds
    fn hint_actual(path: &PathBuf, hint: &ConflictHint) -> usize {
        allocated_size_path(path)
            .saturating_add(allocated_size_vec(&hint.paths))
            .saturating_add(hint.paths.iter().map(allocated_size_path).sum::<usize>())
            .saturating_add(std::mem::size_of::<(PathBuf, ConflictHint)>())
    }

    fn hints_actual(&self) -> usize {
        allocated_size_vec(&self.conflict_hints).saturating_add(
            self.conflict_hints
                .iter()
                .map(|(path, hint)| Self::hint_actual(path, hint))
                .sum::<usize>(),
        )
    }

    fn protected_actual(&self) -> usize {
        allocated_size_vec(&self.protected).saturating_add(
            self.protected
                .iter()
                .map(allocated_size_path)
                .sum::<usize>(),
        )
    }

    pub fn base_bytes(&self) -> usize {
        self.root_base_actual()
            .saturating_add(self.document_cache_actual())
            .saturating_add(self.hints_actual())
            .saturating_add(self.protected_actual())
            .saturating_add(self.container_bytes())
    }

    fn container_bytes(&self) -> usize {
        allocated_size_vec(&self.active)
            .saturating_add(allocated_size_vec(&self.queue))
            .saturating_add(allocated_size_vec(&self.finishing))
    }

    fn active_reserved(&self) -> usize {
        self.active.iter().map(|task| task.charge).sum()
    }

    fn queued_reserved(&self) -> usize {
        self.queue.iter().map(|task| task.charge).sum()
    }

    fn finishing_reserved(&self) -> usize {
        self.finishing.iter().map(|task| task.charge).sum()
    }

    fn note_peak(&mut self) {
        self.peak_reserved = self.peak_reserved.max(self.reserved_bytes());
    }

    pub fn peak_reserved(&self) -> usize {
        self.peak_reserved
    }

    pub fn reserved_bytes(&self) -> usize {
        self.base_bytes()
            .saturating_add(self.active_reserved())
            .saturating_add(self.queued_reserved())
            .saturating_add(self.finishing_reserved())
    }

    /// Actual retained heap bytes of the management structures. Transient
    /// work areas are covered by the reservation, not by this value.
    pub fn actual_bytes(&self) -> usize {
        self.base_bytes()
            .saturating_add(self.active.iter().map(|task| task.actual).sum::<usize>())
            .saturating_add(self.queue.iter().map(|task| task.actual).sum::<usize>())
            .saturating_add(self.finishing.iter().map(|task| task.actual).sum::<usize>())
    }

    fn summary_actual(summary: &TaskSummary) -> usize {
        match summary {
            TaskSummary::RootValidation { .. } => 0,
            TaskSummary::RootRegistration {
                candidate,
                display_name,
                ..
            } => allocated_size_path(candidate).saturating_add(allocated_size_str(display_name)),
            TaskSummary::DocumentPath { path } => allocated_size_path(path),
            TaskSummary::ConflictScan { path } => allocated_size_path(path),
        }
    }

    fn task_actual(task: &SyncTaskKind) -> usize {
        match task {
            SyncTaskKind::RootValidation {
                root,
                protected,
                others,
                ..
            } => Self::root_actual(root)
                .saturating_add(allocated_size_vec(protected))
                .saturating_add(protected.iter().map(allocated_size_path).sum::<usize>())
                .saturating_add(allocated_size_vec(others))
                .saturating_add(others.iter().map(Self::root_actual).sum::<usize>()),
            SyncTaskKind::RootRegistration {
                candidate,
                protected,
                existing,
                display_name,
                ..
            } => allocated_size_path(candidate)
                .saturating_add(allocated_size_str(display_name))
                .saturating_add(allocated_size_vec(protected))
                .saturating_add(protected.iter().map(allocated_size_path).sum::<usize>())
                .saturating_add(allocated_size_vec(existing))
                .saturating_add(existing.iter().map(Self::root_actual).sum::<usize>()),
            SyncTaskKind::DocumentPath {
                path,
                roots,
                protected,
            } => allocated_size_path(path)
                .saturating_add(allocated_size_vec(roots))
                .saturating_add(
                    roots
                        .iter()
                        .map(|(_, root)| Self::root_actual(root))
                        .sum::<usize>(),
                )
                .saturating_add(allocated_size_vec(protected))
                .saturating_add(protected.iter().map(allocated_size_path).sum::<usize>()),
            SyncTaskKind::ConflictScan {
                path,
                roots,
                protected,
                ..
            } => allocated_size_path(path)
                .saturating_add(allocated_size_vec(roots))
                .saturating_add(
                    roots
                        .iter()
                        .map(|(_, root)| Self::root_actual(root))
                        .sum::<usize>(),
                )
                .saturating_add(allocated_size_vec(protected))
                .saturating_add(protected.iter().map(allocated_size_path).sum::<usize>()),
        }
    }

    fn root_fixed_bound() -> usize {
        PATH_ALLOCATION_BOUND
            .saturating_mul(2)
            .saturating_add(NAME_ALLOCATION_BOUND)
            .saturating_add(std::mem::size_of::<SyncRoot>())
    }

    fn resolve_work_bound() -> usize {
        VEC_BUFFER_BOUND.saturating_add(PATH_ALLOCATION_BOUND)
    }

    fn root_check_work_bound() -> usize {
        Self::resolve_work_bound()
            .saturating_add(
                (SYNC_MAX_PROTECTED_PATHS + MAX_SYNC_ROOTS + 1)
                    .saturating_mul(PATH_ALLOCATION_BOUND.saturating_mul(2)),
            )
            .saturating_add(ERROR_MESSAGE_BOUND)
    }

    fn membership_work_bound() -> usize {
        Self::resolve_work_bound()
            .saturating_add(MAX_SYNC_ROOTS.saturating_mul(PATH_ALLOCATION_BOUND.saturating_mul(3)))
            .saturating_add(SYNC_MAX_PROTECTED_PATHS.saturating_mul(PATH_ALLOCATION_BOUND))
            .saturating_add(ERROR_MESSAGE_BOUND)
    }

    fn scan_work_bound() -> usize {
        PATH_ALLOCATION_BOUND
            .saturating_mul(4)
            .saturating_add(ERROR_MESSAGE_BOUND)
    }

    fn result_bound_for_class(class: TaskClass) -> usize {
        match class {
            TaskClass::RootValidation | TaskClass::RootRegistration => PATH_ALLOCATION_BOUND
                .saturating_mul(2)
                .saturating_add(std::mem::size_of::<ValidatedSyncRoot>())
                .saturating_add(ERROR_MESSAGE_BOUND),
            TaskClass::DocumentPath => PATH_ALLOCATION_BOUND
                .saturating_add(PATH_ALLOCATION_BOUND)
                .saturating_add(std::mem::size_of::<DocumentResolution>())
                .saturating_add(ERROR_MESSAGE_BOUND),
            TaskClass::ConflictScan => VEC_BUFFER_BOUND
                .saturating_add(MAX_CONFLICT_CANDIDATES.saturating_mul(PATH_ALLOCATION_BOUND))
                .saturating_add(std::mem::size_of::<Vec<PathBuf>>())
                .saturating_add(ERROR_MESSAGE_BOUND),
        }
    }

    fn actual(task: &SyncTaskKind, summary: &TaskSummary) -> usize {
        Self::task_actual(task).saturating_add(Self::summary_actual(summary))
    }

    fn can_accept(&self, charge: usize) -> bool {
        self.reserved_bytes().saturating_add(charge) <= SYNC_MAX_MANAGEMENT_BYTES
            && (self.active.len() < SYNC_MAX_ACTIVE_TASKS
                || self.queue.len() < SYNC_MAX_QUEUED_TASKS)
    }

    fn enqueue(
        &mut self,
        generation: u64,
        summary: TaskSummary,
        task: SyncTaskKind,
        charge: usize,
    ) -> SubmitOutcome {
        self.enqueue_at(generation, summary, task, charge, Instant::now())
    }

    fn mark_older_same_target_superseded(&mut self, summary: &TaskSummary, newer_request_id: u64) {
        let same_target = |other: &TaskSummary| match (summary, other) {
            (TaskSummary::DocumentPath { path: a }, TaskSummary::DocumentPath { path: b }) => {
                a == b
            }
            (TaskSummary::ConflictScan { path: a }, TaskSummary::ConflictScan { path: b }) => {
                a == b
            }
            _ => false,
        };
        for task in &mut self.active {
            if task.request_id < newer_request_id && same_target(&task.summary) {
                task.superseded = true;
            }
        }
        for task in &mut self.queue {
            if task.request_id < newer_request_id && same_target(&task.summary) {
                task.superseded = true;
            }
        }
    }

    fn is_request_superseded(&self, request_id: u64) -> bool {
        self.finishing
            .iter()
            .any(|task| task.request_id == request_id && task.superseded)
            || self
                .active
                .iter()
                .any(|task| task.request_id == request_id && task.superseded)
            || self
                .queue
                .iter()
                .any(|task| task.request_id == request_id && task.superseded)
    }

    fn enqueue_at(
        &mut self,
        generation: u64,
        summary: TaskSummary,
        task: SyncTaskKind,
        charge: usize,
        now: Instant,
    ) -> SubmitOutcome {
        if !self.sync_available() || !self.can_accept(charge) {
            return SubmitOutcome::Full;
        }
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1).max(1);
        let protected_generation = self.protected_generation;
        let actual = Self::actual(&task, &summary);
        if actual > charge {
            #[cfg(test)]
            eprintln!(
                "SYNC_ACTUAL_OVER charge={charge} actual={actual} reserved={}",
                self.reserved_bytes()
            );
            // Defensive: the documented upper bound was not sufficient.
            return SubmitOutcome::Full;
        }
        let deadline = now + SYNC_TASK_TIMEOUT;
        if self.active.len() >= SYNC_MAX_ACTIVE_TASKS && self.queue.len() >= SYNC_MAX_QUEUED_TASKS {
            return SubmitOutcome::Full;
        }
        // B-P8-2-R4-02: Permanently mark any older in-flight or queued request for the same
        // target path & kind as `superseded` BEFORE inserting the newer request. Even if the
        // newer request later finishes with 0 candidates, gets evicted, fails, or hits budget
        // limits, the older request can NEVER become valid again.
        self.mark_older_same_target_superseded(&summary, request_id);
        if self.active.len() < SYNC_MAX_ACTIVE_TASKS {
            self.active.push(ActiveTask {
                request_id,
                generation,
                protected_generation,
                summary,
                charge,
                actual,
                deadline,
                timed_out: false,
                superseded: false,
            });
            self.note_peak();
            SubmitOutcome::Started(SyncStart {
                request_id,
                generation,
                protected_generation,
                task,
            })
        } else {
            self.queue.push(QueuedTask {
                request_id,
                generation,
                protected_generation,
                summary,
                task,
                charge,
                actual,
                deadline,
                superseded: false,
            });
            self.note_peak();
            SubmitOutcome::Queued
        }
    }

    fn root_check_charge() -> usize {
        Self::root_fixed_bound()
            .saturating_add(Self::vec_bound::<PathBuf>(SYNC_MAX_PROTECTED_PATHS))
            .saturating_add(SYNC_MAX_PROTECTED_PATHS.saturating_mul(PATH_ALLOCATION_BOUND))
            .saturating_add(Self::vec_bound::<SyncRoot>(MAX_SYNC_ROOTS))
            .saturating_add(MAX_SYNC_ROOTS.saturating_mul(Self::root_fixed_bound()))
            .saturating_add(Self::root_check_work_bound())
            .saturating_add(Self::result_bound_for_class(TaskClass::RootValidation))
    }

    fn registration_charge() -> usize {
        Self::root_fixed_bound()
            .saturating_add(Self::vec_bound::<PathBuf>(SYNC_MAX_PROTECTED_PATHS))
            .saturating_add(SYNC_MAX_PROTECTED_PATHS.saturating_mul(PATH_ALLOCATION_BOUND))
            .saturating_add(Self::vec_bound::<SyncRoot>(MAX_SYNC_ROOTS))
            .saturating_add(MAX_SYNC_ROOTS.saturating_mul(Self::root_fixed_bound()))
            .saturating_add(Self::root_check_work_bound())
            .saturating_add(Self::result_bound_for_class(TaskClass::RootRegistration))
    }

    fn document_charge() -> usize {
        Self::root_fixed_bound()
            .saturating_add(Self::vec_bound::<(u64, SyncRoot)>(MAX_SYNC_ROOTS))
            .saturating_add(MAX_SYNC_ROOTS.saturating_mul(Self::root_fixed_bound()))
            .saturating_add(Self::vec_bound::<PathBuf>(SYNC_MAX_PROTECTED_PATHS))
            .saturating_add(SYNC_MAX_PROTECTED_PATHS.saturating_mul(PATH_ALLOCATION_BOUND))
            .saturating_add(Self::membership_work_bound())
            .saturating_add(Self::result_bound_for_class(TaskClass::DocumentPath))
    }

    fn conflict_charge() -> usize {
        PATH_ALLOCATION_BOUND
            .saturating_add(Self::vec_bound::<(u64, SyncRoot)>(MAX_SYNC_ROOTS))
            .saturating_add(MAX_SYNC_ROOTS.saturating_mul(Self::root_fixed_bound()))
            .saturating_add(Self::vec_bound::<PathBuf>(SYNC_MAX_PROTECTED_PATHS))
            .saturating_add(SYNC_MAX_PROTECTED_PATHS.saturating_mul(PATH_ALLOCATION_BOUND))
            .saturating_add(Self::membership_work_bound())
            .saturating_add(Self::scan_work_bound())
            .saturating_add(Self::result_bound_for_class(TaskClass::ConflictScan))
    }

    pub fn submit_root_check(&mut self, root_id: u64) -> SubmitOutcome {
        let already_pending = self.active.iter().any(|task| {
            matches!(
                task.summary,
                TaskSummary::RootValidation { root_id: id } if id == root_id
            )
        }) || self.queue.iter().any(|task| {
            matches!(
                task.summary,
                TaskSummary::RootValidation { root_id: id } if id == root_id
            )
        });
        if !self.sync_available() {
            return SubmitOutcome::Full;
        }
        if already_pending {
            return SubmitOutcome::Queued;
        }
        let Some(entry) = self.root(root_id) else {
            return SubmitOutcome::Full;
        };
        let charge = Self::root_check_charge();
        if !self.can_accept(charge) {
            return SubmitOutcome::Full;
        }
        let protected = Self::fixed_protected(&self.protected);
        let others = Self::fixed_root_list(
            self.roots
                .iter()
                .filter(|entry| entry.id != root_id)
                .map(|entry| &entry.root),
        );
        let root = Self::clone_root_fixed(&entry.root);
        let summary = TaskSummary::RootValidation { root_id };
        let task = SyncTaskKind::RootValidation {
            root_id,
            root,
            protected,
            others,
        };
        let generation = {
            let Some(entry) = self.roots.iter_mut().find(|entry| entry.id == root_id) else {
                return SubmitOutcome::Full;
            };
            entry.check_seq = entry.check_seq.wrapping_add(1);
            entry.check_seq
        };
        let outcome = self.enqueue(generation, summary, task, charge);
        if matches!(outcome, SubmitOutcome::Full) {
            if let Some(entry) = self.roots.iter_mut().find(|entry| entry.id == root_id) {
                entry.check_seq = entry.check_seq.wrapping_sub(1);
            }
        } else if let Some(entry) = self.roots.iter_mut().find(|entry| entry.id == root_id) {
            entry.status = SyncRootStatus::Checking;
        }
        outcome
    }

    pub fn submit_document_check(&mut self, path: &Path) -> SubmitOutcome {
        if !self.sync_available() {
            return SubmitOutcome::Full;
        }
        let charge = Self::document_charge();
        if !self.can_accept(charge) {
            #[cfg(test)]
            eprintln!(
                "SYNC_CANNOT_ACCEPT charge={charge} reserved={}",
                self.reserved_bytes()
            );
            return SubmitOutcome::Full;
        }
        let roots = Self::fixed_roots(
            self.roots
                .iter()
                .filter(|entry| entry.root.enabled)
                .map(|entry| (entry.id, &entry.root)),
        );
        let protected = Self::fixed_protected(&self.protected);
        let summary = TaskSummary::DocumentPath {
            path: Self::fixed_path(path),
        };
        let task = SyncTaskKind::DocumentPath {
            path: Self::fixed_path(path),
            roots,
            protected,
        };
        self.enqueue(self.root_generation, summary, task, charge)
    }

    pub fn submit_conflict_scan(&mut self, path: &Path) -> SubmitOutcome {
        if !self.sync_available() {
            return SubmitOutcome::Full;
        }
        let Some(location) = self.document_location(path) else {
            return SubmitOutcome::Full;
        };
        if location.unavailable || location.root_unavailable {
            return SubmitOutcome::Full;
        }
        let Some(root_id) = location.root_id else {
            return SubmitOutcome::Full;
        };
        let Some(root_identity) = location.root_identity else {
            return SubmitOutcome::Full;
        };
        let Some(root) = self.root(root_id) else {
            return SubmitOutcome::Full;
        };
        if !root.root.enabled || root.root.identity != root_identity {
            return SubmitOutcome::Full;
        }
        let charge = Self::conflict_charge();
        if !self.can_accept(charge) {
            return SubmitOutcome::Full;
        }
        let roots = Self::fixed_roots(
            self.roots
                .iter()
                .filter(|entry| entry.root.enabled)
                .map(|entry| (entry.id, &entry.root)),
        );
        let protected = Self::fixed_protected(&self.protected);
        let summary = TaskSummary::ConflictScan {
            path: Self::fixed_path(path),
        };
        let task = SyncTaskKind::ConflictScan {
            path: Self::fixed_path(path),
            roots,
            protected,
            root_id,
            root_identity,
        };
        self.enqueue(self.root_generation, summary, task, charge)
    }

    pub fn submit_root_registration(
        &mut self,
        candidate: &Path,
        display_name: Option<&str>,
        service: SyncService,
    ) -> SubmitOutcome {
        if !self.sync_available() {
            return SubmitOutcome::Full;
        }
        let name_bound = display_name.map_or(0, |name| name.len());
        if name_bound > SYNC_MAX_DISPLAY_NAME_BYTES {
            return SubmitOutcome::Full;
        }
        let charge = Self::registration_charge();
        if !self.can_accept(charge) {
            return SubmitOutcome::Full;
        }
        let name = display_name.map(|name| name.to_owned()).unwrap_or_else(|| {
            candidate
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("sync")
                .to_owned()
        });
        let name = if name.len() > SYNC_MAX_DISPLAY_NAME_BYTES {
            Self::fixed_name("sync")
        } else {
            Self::fixed_name(&name)
        };
        let protected = Self::fixed_protected(&self.protected);
        let existing = Self::fixed_root_list(self.roots.iter().map(|entry| &entry.root));
        let candidate_fixed = Self::fixed_path(candidate);
        let summary = TaskSummary::RootRegistration {
            candidate: Self::fixed_path(candidate),
            display_name: Self::fixed_name(&name),
            service,
        };
        let task = SyncTaskKind::RootRegistration {
            candidate: candidate_fixed,
            protected,
            existing,
            display_name: name,
            service,
        };
        self.enqueue(self.root_generation, summary, task, charge)
    }

    pub fn add_validated(
        &mut self,
        validated: ValidatedSyncRoot,
        display_name: &str,
        service: SyncService,
    ) -> Option<u64> {
        if !self.can_add() {
            return None;
        }
        let display_name = display_name.trim();
        if display_name.len() > SYNC_MAX_DISPLAY_NAME_BYTES {
            return None;
        }
        let root = SyncRoot {
            path: Self::fixed_path(&validated.path),
            canonical: Self::fixed_path(&validated.canonical),
            display_name: Self::fixed_name(display_name),
            service,
            enabled: true,
            identity: validated.identity,
        };
        for existing in &self.roots {
            if root.canonical == existing.root.canonical
                || (root.identity.is_known() && root.identity == existing.root.identity)
                || root.canonical.starts_with(&existing.root.canonical)
                || existing.root.canonical.starts_with(&root.canonical)
            {
                return None;
            }
        }
        let entry = SyncRootEntry {
            id: self.next_id,
            root,
            status: SyncRootStatus::Valid,
            check_seq: 0,
            last_checked: Some(Instant::now()),
        };
        let bound = Self::root_entry_bound(&entry);
        if self.reserved_bytes().saturating_add(bound) > SYNC_MAX_MANAGEMENT_BYTES {
            return None;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.roots.push(entry);
        self.note_peak();
        self.root_generation = self.root_generation.wrapping_add(1);
        self.document_cache.clear();
        Some(id)
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let Some(index) = self.roots.iter().position(|entry| entry.id == id) else {
            return false;
        };
        let root_path = self.roots[index].root.canonical.clone();
        self.roots.remove(index);
        self.root_generation = self.root_generation.wrapping_add(1);
        self.document_cache.clear();
        self.conflict_hints
            .retain(|(path, _)| !path.starts_with(&root_path));
        if self.roots.is_empty() {
            self.conflict_hints.clear();
        }
        true
    }

    pub fn set_enabled(&mut self, id: u64, enabled: bool) -> bool {
        let Some(entry) = self.roots.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        entry.root.enabled = enabled;
        entry.check_seq = entry.check_seq.wrapping_add(1);
        entry.status = SyncRootStatus::Pending;
        self.root_generation = self.root_generation.wrapping_add(1);
        self.document_cache.clear();
        true
    }

    pub fn set_service(&mut self, id: u64, service: SyncService) {
        if let Some(entry) = self.roots.iter_mut().find(|entry| entry.id == id) {
            entry.root.service = service;
        }
    }

    pub fn set_display_name(&mut self, id: u64, name: &str) -> bool {
        if name.len() > SYNC_MAX_DISPLAY_NAME_BYTES {
            return false;
        }
        if !self.roots.iter().any(|entry| entry.id == id) {
            return false;
        }
        let Some(index) = self.roots.iter().position(|entry| entry.id == id) else {
            return false;
        };
        if self.reserved_bytes().saturating_add(NAME_ALLOCATION_BOUND) > SYNC_MAX_MANAGEMENT_BYTES {
            return false;
        }
        let new_name = Self::fixed_name(name);
        let old_actual = allocated_size_str(&self.roots[index].root.display_name);
        let new_actual = allocated_size_str(&new_name);
        let projected = self
            .reserved_bytes()
            .saturating_sub(old_actual)
            .saturating_add(new_actual);
        if projected > SYNC_MAX_MANAGEMENT_BYTES {
            return false;
        }
        self.roots[index].root.display_name = new_name;
        true
    }

    pub fn invalidate_all(&mut self) {
        self.root_generation = self.root_generation.wrapping_add(1);
        for entry in &mut self.roots {
            entry.check_seq = entry.check_seq.wrapping_add(1);
            if entry.root.enabled {
                entry.status = SyncRootStatus::Pending;
            }
        }
        self.queue.clear();
        self.document_cache.clear();
    }

    pub fn invalidate(&mut self, id: u64) {
        if let Some(entry) = self.roots.iter_mut().find(|entry| entry.id == id) {
            entry.check_seq = entry.check_seq.wrapping_add(1);
            entry.status = SyncRootStatus::Pending;
        }
        self.queue.retain(|task| {
            !matches!(
                task.summary,
                TaskSummary::RootValidation { root_id } if root_id == id
            )
        });
        self.document_cache.clear();
        self.root_generation = self.root_generation.wrapping_add(1);
    }

    /// Cancel logical work. In-flight tasks keep their active slot and charge
    /// until the real background task reports completion. Queued requests and
    /// their charges are discarded.
    pub fn cancel_all(&mut self) {
        self.root_generation = self.root_generation.wrapping_add(1);
        for entry in &mut self.roots {
            entry.check_seq = entry.check_seq.wrapping_add(1);
            if matches!(
                entry.status,
                SyncRootStatus::Checking | SyncRootStatus::Queued
            ) {
                entry.status = SyncRootStatus::Pending;
            }
        }
        self.queue.clear();
        self.document_cache.clear();
        self.conflict_hints.clear();
    }

    pub fn expire_overdue(&mut self) {
        self.expire_overdue_at(Instant::now());
    }

    pub fn has_pending_requests(&self) -> bool {
        self.active.iter().any(|task| !task.timed_out) || !self.queue.is_empty()
    }

    pub fn next_deadline_in(&self) -> Option<Duration> {
        let now = Instant::now();
        self.active
            .iter()
            .filter(|task| !task.timed_out)
            .map(|task| task.deadline)
            .chain(self.queue.iter().map(|task| task.deadline))
            .map(|deadline| deadline.saturating_duration_since(now))
            .min()
    }

    pub fn take_timeout_events(&mut self) -> u32 {
        std::mem::take(&mut self.timeout_events)
    }

    pub fn expire_overdue_at(&mut self, now: Instant) {
        // B-P8-2-R3-01 §4.3 & N-P8-2-R5-01: Keep queued task & its charge in `self.queue` WHILE
        // running `apply_timeout_task`, and increment `timeout_events` ONLY when a currently valid,
        // non-superseded request's timeout was actually applied (never for superseded / stale-gen /
        // protection-unavailable requests).
        let mut index = 0;
        while index < self.queue.len() {
            if self.queue[index].deadline <= now {
                let mut applied = false;
                if !self.queue[index].superseded {
                    let summary = std::mem::replace(
                        &mut self.queue[index].summary,
                        TaskSummary::RootValidation { root_id: 0 },
                    );
                    let generation = self.queue[index].generation;
                    let protected_generation = self.queue[index].protected_generation;
                    let request_id = self.queue[index].request_id;
                    applied = self.apply_timeout_task(
                        &summary,
                        generation,
                        protected_generation,
                        request_id,
                        false,
                    );
                    self.queue[index].summary = summary;
                }
                self.queue.remove(index);
                if applied {
                    self.timeout_events = self.timeout_events.saturating_add(1);
                }
            } else {
                index += 1;
            }
        }
        for index in 0..self.active.len() {
            if self.active[index].timed_out || self.active[index].deadline > now {
                continue;
            }
            self.active[index].timed_out = true;
            if !self.active[index].superseded {
                let summary = std::mem::replace(
                    &mut self.active[index].summary,
                    TaskSummary::RootValidation { root_id: 0 },
                );
                let generation = self.active[index].generation;
                let protected_generation = self.active[index].protected_generation;
                let request_id = self.active[index].request_id;
                let applied = self.apply_timeout_task(
                    &summary,
                    generation,
                    protected_generation,
                    request_id,
                    true,
                );
                self.active[index].summary = summary;
                if applied {
                    self.timeout_events = self.timeout_events.saturating_add(1);
                }
            }
        }
    }

    fn has_newer_document_request(&self, path: &Path, request_id: u64) -> bool {
        self.active.iter().any(|task| {
            task.request_id > request_id
                && matches!(&task.summary, TaskSummary::DocumentPath { path: p } if p == path)
        }) || self.queue.iter().any(|task| {
            task.request_id > request_id
                && matches!(&task.summary, TaskSummary::DocumentPath { path: p } if p == path)
        }) || self.document_cache.iter().any(|(existing, loc)| {
            existing == path
                && loc.generation == self.root_generation
                && loc.protected_generation == self.protected_generation
                && loc.request_id >= request_id
        })
    }

    fn has_newer_conflict_request(&self, path: &Path, request_id: u64) -> bool {
        self.active.iter().any(|task| {
            task.request_id > request_id
                && matches!(&task.summary, TaskSummary::ConflictScan { path: p } if p == path)
        }) || self.queue.iter().any(|task| {
            task.request_id > request_id
                && matches!(&task.summary, TaskSummary::ConflictScan { path: p } if p == path)
        }) || self.conflict_hints.iter().any(|(existing, hint)| {
            existing == path
                && hint.generation == self.root_generation
                && hint.protected_generation == self.protected_generation
                && hint.request_id >= request_id
        })
    }

    fn is_queued_task_valid(&self, task: &QueuedTask) -> bool {
        if !self.sync_available()
            || task.superseded
            || task.protected_generation != self.protected_generation
        {
            return false;
        }
        match &task.summary {
            TaskSummary::RootValidation { root_id } => self
                .roots
                .iter()
                .find(|entry| entry.id == *root_id)
                .is_some_and(|entry| entry.check_seq == task.generation && entry.root.enabled),
            TaskSummary::RootRegistration { .. }
            | TaskSummary::DocumentPath { .. }
            | TaskSummary::ConflictScan { .. } => task.generation == self.root_generation,
        }
    }

    fn apply_timeout_task(
        &mut self,
        summary: &TaskSummary,
        generation: u64,
        protected_generation: u64,
        request_id: u64,
        active_task: bool,
    ) -> bool {
        if !self.sync_available() || protected_generation != self.protected_generation {
            return false;
        }
        match summary {
            TaskSummary::RootValidation { root_id } => {
                if let Some(entry) = self.roots.iter_mut().find(|entry| entry.id == *root_id)
                    && entry.check_seq == generation
                {
                    entry.check_seq = entry.check_seq.wrapping_add(1);
                    entry.status = if active_task {
                        SyncRootStatus::Invalid(SyncRootError::TimedOut)
                    } else {
                        SyncRootStatus::Pending
                    };
                    return true;
                }
                false
            }
            TaskSummary::RootRegistration { .. } => generation == self.root_generation,
            TaskSummary::DocumentPath { path } => {
                if generation != self.root_generation {
                    return false;
                }
                if self.has_newer_document_request(path, request_id) {
                    return false;
                }
                self.insert_document_location(
                    path.clone(),
                    DocumentLocation {
                        canonical: Self::fixed_path(path),
                        root_id: None,
                        root_identity: None,
                        unavailable: true,
                        root_unavailable: false,
                        generation: self.root_generation,
                        protected_generation: self.protected_generation,
                        request_id,
                        checked_at: Instant::now(),
                    },
                )
            }
            TaskSummary::ConflictScan { path } => {
                // B-P8-2-R3-01 §4.2 & B-P8-2-R3-03 §6.2: Always route through the common
                // budget-checked and generation/request-id validated conflict hint path.
                self.apply_conflict_result_with_request(
                    path.clone(),
                    Vec::new(),
                    true,
                    request_id,
                    generation,
                    protected_generation,
                )
            }
        }
    }

    /// Completes a real background task. The charge is transferred atomically to
    /// `self.finishing` BEFORE any timeout processing or starting the next task,
    /// and stays held until [`Self::release_finished`] is called after GUI application
    /// (B-P8-2-R3-01 §4.3).
    pub fn finish(&mut self, request_id: u64) -> Option<FinishOutcome> {
        self.finish_at(request_id, Instant::now())
    }

    pub fn finish_at(&mut self, request_id: u64, now: Instant) -> Option<FinishOutcome> {
        let index = self
            .active
            .iter()
            .position(|task| task.request_id == request_id)?;
        // Defensive: `self.finishing` has fixed capacity `SYNC_MAX_ACTIVE_TASKS * 4 = 8`.
        // Ensure we never reallocate `self.finishing`.
        if self.finishing.len() >= self.finishing.capacity() {
            return None;
        }
        let task = self.active.remove(index);
        // Transfer charge into `self.finishing` IMMEDIATELY before any timeout processing or
        // `start_next_at`, so reservation never drops even briefly while `task` is live.
        self.finishing.push(FinishingTask {
            request_id,
            charge: task.charge,
            actual: task.actual,
            superseded: task.superseded,
        });
        let already_timed_out_by_timer = task.timed_out;
        let timed_out = already_timed_out_by_timer || now >= task.deadline;
        let mut timeout_applied = false;
        if timed_out && !already_timed_out_by_timer && !task.superseded {
            timeout_applied = self.apply_timeout_task(
                &task.summary,
                task.generation,
                task.protected_generation,
                task.request_id,
                true,
            );
            if timeout_applied {
                self.timeout_events = self.timeout_events.saturating_add(1);
            }
        }
        let next = self.start_next_at(now);
        self.note_peak();
        Some(FinishOutcome {
            request_id,
            generation: task.generation,
            protected_generation: task.protected_generation,
            summary: task.summary,
            next,
            timed_out,
            already_timed_out_by_timer,
            timeout_applied,
            superseded: task.superseded,
        })
    }

    /// Releases a finishing result only after the GUI has applied or discarded
    /// it. Unknown or duplicate releases do nothing.
    pub fn release_finished(&mut self, request_id: u64) -> bool {
        let Some(index) = self
            .finishing
            .iter()
            .position(|task| task.request_id == request_id)
        else {
            return false;
        };
        self.finishing.remove(index);
        true
    }

    /// Starts the next valid, non-expired queued task (bounded by `SYNC_MAX_QUEUED_TASKS`).
    /// Never starts queued tasks when `!self.sync_available()`, when generation/protection
    /// changed, or when `deadline <= now` (B-P8-2-R3-02 §5.3 & B-P8-2-R3-03 §6.1).
    fn start_next_at(&mut self, now: Instant) -> Option<SyncStart> {
        if !self.sync_available() || self.active.len() >= SYNC_MAX_ACTIVE_TASKS {
            return None;
        }
        let mut steps = 0usize;
        while !self.queue.is_empty() && steps < SYNC_MAX_QUEUED_TASKS {
            steps += 1;
            if !self.is_queued_task_valid(&self.queue[0]) {
                self.queue.remove(0);
                continue;
            }
            if self.queue[0].deadline <= now {
                // Keep charge in `self.queue[0]` during `apply_timeout_task`!
                let summary = std::mem::replace(
                    &mut self.queue[0].summary,
                    TaskSummary::RootValidation { root_id: 0 },
                );
                let generation = self.queue[0].generation;
                let protected_generation = self.queue[0].protected_generation;
                let request_id = self.queue[0].request_id;
                let applied = self.apply_timeout_task(
                    &summary,
                    generation,
                    protected_generation,
                    request_id,
                    false,
                );
                self.queue[0].summary = summary;
                self.queue.remove(0);
                if applied {
                    self.timeout_events = self.timeout_events.saturating_add(1);
                }
                continue;
            }
            let queued = self.queue.remove(0);
            let start = SyncStart {
                request_id: queued.request_id,
                generation: queued.generation,
                protected_generation: queued.protected_generation,
                task: queued.task,
            };
            self.active.push(ActiveTask {
                request_id: queued.request_id,
                generation: queued.generation,
                protected_generation: queued.protected_generation,
                summary: queued.summary,
                charge: queued.charge,
                actual: queued.actual,
                deadline: queued.deadline,
                timed_out: false,
                superseded: queued.superseded,
            });
            return Some(start);
        }
        None
    }

    pub fn apply_root_result(
        &mut self,
        root_id: u64,
        generation: u64,
        result: Result<ValidatedSyncRoot, SyncRootError>,
    ) {
        let prot_gen = self.protected_generation;
        self.apply_root_result_checked(root_id, generation, prot_gen, result);
    }

    pub fn apply_root_result_checked(
        &mut self,
        root_id: u64,
        generation: u64,
        protected_generation: u64,
        result: Result<ValidatedSyncRoot, SyncRootError>,
    ) -> bool {
        if !self.sync_available() || protected_generation != self.protected_generation {
            return false;
        }
        if let Some(entry) = self.roots.iter_mut().find(|entry| entry.id == root_id)
            && entry.check_seq == generation
        {
            entry.last_checked = Some(Instant::now());
            match result {
                Ok(validated) => {
                    if validated.canonical.as_os_str().len() > MAX_SYNC_PATH_BYTES {
                        entry.status = SyncRootStatus::Invalid(SyncRootError::TooLong);
                        return true;
                    }
                    let canonical = Self::fixed_path(&validated.canonical);
                    let changed = entry.root.canonical != canonical
                        || entry.root.identity != validated.identity;
                    entry.root.canonical = canonical;
                    entry.root.identity = validated.identity;
                    entry.status = SyncRootStatus::Valid;
                    if changed {
                        self.root_generation = self.root_generation.wrapping_add(1);
                        self.document_cache.clear();
                    }
                    self.note_peak();
                }
                Err(error) => entry.status = SyncRootStatus::Invalid(error),
            }
            return true;
        }
        false
    }

    pub fn apply_document_result(
        &mut self,
        path: PathBuf,
        generation: u64,
        result: Result<DocumentResolution, SyncRootError>,
    ) {
        let prot_gen = self.protected_generation;
        let req_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1).max(1);
        self.mark_older_same_target_superseded(
            &TaskSummary::DocumentPath { path: path.clone() },
            req_id,
        );
        let _ = self.apply_document_result_outcome(path, req_id, generation, prot_gen, result);
    }

    pub fn apply_document_result_checked(
        &mut self,
        path: PathBuf,
        request_id: u64,
        generation: u64,
        protected_generation: u64,
        result: Result<DocumentResolution, SyncRootError>,
    ) -> bool {
        self.apply_document_result_outcome(
            path,
            request_id,
            generation,
            protected_generation,
            result,
        ) == SyncApplyOutcome::Applied
    }

    pub fn apply_document_result_outcome(
        &mut self,
        path: PathBuf,
        request_id: u64,
        generation: u64,
        protected_generation: u64,
        result: Result<DocumentResolution, SyncRootError>,
    ) -> SyncApplyOutcome {
        if !self.sync_available() || protected_generation != self.protected_generation {
            return SyncApplyOutcome::ProtectionUnavailable;
        }
        if generation != self.root_generation {
            return SyncApplyOutcome::StaleGeneration;
        }
        if self.is_request_superseded(request_id)
            || self.has_newer_document_request(&path, request_id)
        {
            return SyncApplyOutcome::Superseded;
        }
        let location = match result {
            Ok(resolution) => {
                if resolution.canonical.as_os_str().len() > MAX_SYNC_PATH_BYTES {
                    return SyncApplyOutcome::InvalidInput;
                }
                let (root_id, root_identity, unavailable, root_unavailable) = match resolution.root
                {
                    None => (None, None, false, false),
                    Some((requested_id, identity)) => {
                        match self.roots.iter().find(|entry| entry.id == requested_id) {
                            Some(entry)
                                if entry.root.enabled
                                    && entry.root.identity == identity
                                    && resolution.canonical.starts_with(&entry.root.canonical) =>
                            {
                                (Some(requested_id), Some(identity), false, false)
                            }
                            _ => (None, None, false, true),
                        }
                    }
                };
                DocumentLocation {
                    canonical: Self::fixed_path(&resolution.canonical),
                    root_id,
                    root_identity,
                    unavailable,
                    root_unavailable,
                    generation: self.root_generation,
                    protected_generation: self.protected_generation,
                    request_id,
                    checked_at: Instant::now(),
                }
            }
            Err(_) => DocumentLocation {
                canonical: Self::fixed_path(&path),
                root_id: None,
                root_identity: None,
                unavailable: true,
                root_unavailable: false,
                generation: self.root_generation,
                protected_generation: self.protected_generation,
                request_id,
                checked_at: Instant::now(),
            },
        };
        if self.insert_document_location(path, location) {
            SyncApplyOutcome::Applied
        } else {
            SyncApplyOutcome::LimitExceeded
        }
    }

    fn insert_document_location(&mut self, path: PathBuf, mut location: DocumentLocation) -> bool {
        if path.as_os_str().len() > MAX_SYNC_PATH_BYTES
            || location.canonical.as_os_str().len() > MAX_SYNC_PATH_BYTES
        {
            return false;
        }
        let bound = Self::document_entry_bound(&path, &location.canonical);
        if self.reserved_bytes().saturating_add(bound) > SYNC_MAX_MANAGEMENT_BYTES {
            return false;
        }
        let norm_path = Self::fixed_path(&path);
        location.canonical = Self::fixed_path(&location.canonical);
        if let Some(index) = self
            .document_cache
            .iter()
            .position(|(existing, _)| existing == &norm_path)
        {
            self.document_cache.remove(index);
        }
        while self.document_cache.len() >= SYNC_MAX_DOCUMENT_CACHE_ENTRIES
            || self.document_cache_actual().saturating_add(bound) > SYNC_MAX_DOCUMENT_CACHE_BYTES
        {
            if self.document_cache.is_empty() {
                break;
            }
            self.document_cache.remove(0);
        }
        if self.document_cache.len() >= SYNC_MAX_DOCUMENT_CACHE_ENTRIES
            || self.document_cache_actual().saturating_add(bound) > SYNC_MAX_DOCUMENT_CACHE_BYTES
        {
            return false;
        }
        self.document_cache.push((norm_path, location));
        self.note_peak();
        true
    }

    pub fn document_location(&self, path: &Path) -> Option<&DocumentLocation> {
        if !self.sync_available() {
            return None;
        }
        self.document_cache
            .iter()
            .find(|(key, _)| key == path)
            .map(|(_, location)| location)
            .filter(|location| {
                location.generation == self.root_generation
                    && location.protected_generation == self.protected_generation
                    && location.checked_at.elapsed() <= SYNC_DOCUMENT_CACHE_TTL
            })
    }

    pub fn document_pending(&self, path: &Path) -> bool {
        self.active
            .iter()
            .any(|task| matches!(&task.summary, TaskSummary::DocumentPath { path: p } if p == path))
            || self.queue.iter().any(
                |task| matches!(&task.summary, TaskSummary::DocumentPath { path: p } if p == path),
            )
    }

    /// Common budget-checked, generation- and request-id-validated conflict hint application
    /// returning an explicit [`SyncApplyOutcome`] so callers distinguish superseded/stale
    /// results from real management-limit rejections (B-P8-2-R4-02 & N-P8-2-R4-01).
    pub fn apply_conflict_result_outcome(
        &mut self,
        path: PathBuf,
        candidates: Vec<PathBuf>,
        truncated: bool,
        request_id: u64,
        generation: u64,
        protected_generation: u64,
    ) -> SyncApplyOutcome {
        if !self.sync_available() || protected_generation != self.protected_generation {
            return SyncApplyOutcome::ProtectionUnavailable;
        }
        if generation != self.root_generation {
            return SyncApplyOutcome::StaleGeneration;
        }
        if self.is_request_superseded(request_id)
            || self.has_newer_conflict_request(&path, request_id)
        {
            return SyncApplyOutcome::Superseded;
        }
        self.store_conflict_hint_outcome(
            path,
            candidates,
            truncated,
            request_id,
            generation,
            protected_generation,
        )
    }

    pub fn apply_conflict_result_with_request(
        &mut self,
        path: PathBuf,
        candidates: Vec<PathBuf>,
        truncated: bool,
        request_id: u64,
        generation: u64,
        protected_generation: u64,
    ) -> bool {
        self.apply_conflict_result_outcome(
            path,
            candidates,
            truncated,
            request_id,
            generation,
            protected_generation,
        ) == SyncApplyOutcome::Applied
    }

    pub fn set_conflict_hints(
        &mut self,
        path: PathBuf,
        candidates: Vec<PathBuf>,
        truncated: bool,
    ) -> bool {
        let req_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1).max(1);
        self.mark_older_same_target_superseded(
            &TaskSummary::ConflictScan { path: path.clone() },
            req_id,
        );
        let generation = self.root_generation;
        let prot_gen = self.protected_generation;
        self.store_conflict_hint_outcome(path, candidates, truncated, req_id, generation, prot_gen)
            == SyncApplyOutcome::Applied
    }

    fn store_conflict_hint_outcome(
        &mut self,
        path: PathBuf,
        candidates: Vec<PathBuf>,
        truncated: bool,
        request_id: u64,
        generation: u64,
        protected_generation: u64,
    ) -> SyncApplyOutcome {
        if path.as_os_str().len() > MAX_SYNC_PATH_BYTES
            || candidates
                .iter()
                .any(|c| c.as_os_str().len() > MAX_SYNC_PATH_BYTES)
        {
            return SyncApplyOutcome::InvalidInput;
        }
        if candidates.len() > MAX_CONFLICT_CANDIDATES {
            return SyncApplyOutcome::LimitExceeded;
        }
        if candidates.is_empty() && !truncated {
            self.conflict_hints
                .retain(|(existing, _)| existing != &path);
            return SyncApplyOutcome::Applied;
        }
        let bound = Self::hint_bound_for_count(candidates.len());
        if bound > SYNC_MAX_CONFLICT_HINT_BYTES {
            return SyncApplyOutcome::LimitExceeded;
        }
        let existing_pos = self
            .conflict_hints
            .iter()
            .position(|(existing, _)| existing == &path);
        let old_bytes = existing_pos
            .map(|idx| Self::hint_actual(&self.conflict_hints[idx].0, &self.conflict_hints[idx].1))
            .unwrap_or(0);
        let count_after = if existing_pos.is_some() {
            self.conflict_hints.len()
        } else {
            self.conflict_hints.len().saturating_add(1)
        };
        if count_after > SYNC_MAX_CONFLICT_HINTS {
            return SyncApplyOutcome::LimitExceeded;
        }
        let fits_with_existing = self
            .hints_actual()
            .saturating_sub(old_bytes)
            .saturating_add(bound)
            <= SYNC_MAX_CONFLICT_HINT_BYTES
            && self.reserved_bytes().saturating_add(bound) <= SYNC_MAX_MANAGEMENT_BYTES;

        if !fits_with_existing {
            // Re-check using FULL `reserved_bytes()` (including active + queued + finishing
            // charges) BEFORE clearing existing hints! If it still cannot fit, fail closed
            // WITHOUT destroying existing valid hints (B-P8-2-R3-01 §4.1).
            let hints_only_data = self
                .hints_actual()
                .saturating_sub(allocated_size_vec(&self.conflict_hints));
            let reserved_if_cleared = self.reserved_bytes().saturating_sub(hints_only_data);
            if reserved_if_cleared.saturating_add(bound) > SYNC_MAX_MANAGEMENT_BYTES {
                return SyncApplyOutcome::LimitExceeded;
            }
            self.conflict_hints.clear();
        } else if let Some(idx) = existing_pos {
            self.conflict_hints.remove(idx);
        }

        if self.conflict_hints.len() >= SYNC_MAX_CONFLICT_HINTS {
            return SyncApplyOutcome::LimitExceeded;
        }
        let norm_path = Self::fixed_path(&path);
        let mut norm_candidates = Vec::with_capacity(candidates.len());
        for c in &candidates {
            norm_candidates.push(Self::fixed_path(c));
        }
        let hint = ConflictHint {
            paths: norm_candidates,
            truncated,
            generation,
            protected_generation,
            request_id,
        };
        self.conflict_hints.push((norm_path, hint));
        self.note_peak();
        SyncApplyOutcome::Applied
    }

    #[cfg(any(test, feature = "gui-test"))]
    pub fn conflict_hint_keys(&self) -> Vec<PathBuf> {
        self.conflict_hints
            .iter()
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub fn conflict_hint(&self, path: &Path) -> Option<&[PathBuf]> {
        self.conflict_hints
            .iter()
            .find(|(key, _)| key == path)
            .map(|(_, hint)| hint.paths.as_slice())
    }

    pub fn conflict_hint_truncated(&self, path: &Path) -> bool {
        self.conflict_hints
            .iter()
            .find(|(key, _)| key == path)
            .is_some_and(|(_, hint)| hint.truncated)
    }

    pub fn clear_conflict_hints(&mut self) {
        self.conflict_hints.clear();
    }

    pub fn recheck_due(&self, id: u64) -> bool {
        self.root(id).is_some_and(|entry| {
            entry.last_checked.is_none_or(|checked| {
                checked.elapsed().as_secs() >= SYNC_FOCUS_RECHECK_COOLDOWN_SECS
            })
        })
    }

    pub fn resources(&self) -> SyncResourceSnapshot {
        SyncResourceSnapshot {
            active: self.active.len(),
            queued: self.queue.len(),
            reserved_bytes: self.reserved_bytes(),
        }
    }

    pub fn display_state(
        &self,
        path: Option<&Path>,
        conditions: SyncDocConditions,
    ) -> SyncDisplayState {
        let Some(path) = path else {
            return SyncDisplayState::NotManaged;
        };
        let Some(location) = self.document_location(path) else {
            return if self.roots.iter().any(|entry| entry.root.enabled) {
                SyncDisplayState::RootChecking
            } else {
                SyncDisplayState::NotManaged
            };
        };
        if location.unavailable {
            return SyncDisplayState::FileUnavailable;
        }
        if location.root_unavailable {
            return SyncDisplayState::RootUnavailable;
        }
        let Some(root_id) = location.root_id else {
            return SyncDisplayState::NotManaged;
        };
        let Some(entry) = self.roots.iter().find(|entry| entry.id == root_id) else {
            return SyncDisplayState::NotManaged;
        };
        if !entry.root.enabled {
            return SyncDisplayState::NotManaged;
        }
        if location.root_identity != Some(entry.root.identity) {
            return SyncDisplayState::RootUnavailable;
        }
        if matches!(entry.status, SyncRootStatus::Invalid(_)) {
            return SyncDisplayState::RootUnavailable;
        }
        if conditions.external_modified {
            return SyncDisplayState::ExternalModified;
        }
        if conditions.conflict_candidate {
            return SyncDisplayState::ConflictCandidate;
        }
        if conditions.file_unavailable {
            return SyncDisplayState::FileUnavailable;
        }
        if conditions.save_uncertain {
            return SyncDisplayState::ManagedSaveUncertain;
        }
        if conditions.loading {
            return SyncDisplayState::Loading;
        }
        if conditions.dirty {
            return SyncDisplayState::ManagedDirty;
        }
        match entry.status {
            SyncRootStatus::Pending | SyncRootStatus::Queued | SyncRootStatus::Checking => {
                SyncDisplayState::RootChecking
            }
            _ => SyncDisplayState::ManagedLocalSaved,
        }
    }

    #[cfg(any(test, feature = "gui-test"))]
    pub fn push_test_root(&mut self, path: &str) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.roots.push(SyncRootEntry {
            id,
            root: SyncRoot {
                path: PathBuf::from(path),
                canonical: PathBuf::from(path),
                display_name: path.into(),
                service: SyncService::Other,
                enabled: true,
                identity: SyncDirIdentity {
                    device: 1,
                    inode: id + 1,
                },
            },
            status: SyncRootStatus::Pending,
            check_seq: 0,
            last_checked: None,
        });
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_runtime() -> SyncRuntime {
        let mut runtime = SyncRuntime::default();
        assert!(runtime.set_protected_paths(Vec::new()));
        runtime
    }

    fn validated(path: &str) -> ValidatedSyncRoot {
        ValidatedSyncRoot {
            path: PathBuf::from(path),
            canonical: PathBuf::from(path),
            identity: SyncDirIdentity {
                device: 1,
                inode: 1,
            },
        }
    }

    fn started_id(outcome: SubmitOutcome) -> u64 {
        match outcome {
            SubmitOutcome::Started(start) => start.request_id,
            _ => panic!("expected started"),
        }
    }

    #[test]
    fn settings_round_trip_preserves_roots_and_identity() {
        let mut runtime = ready_runtime();
        let id = runtime
            .add_validated(
                // Only absolute paths are loaded again, and `/tmp` is not one on Windows.
                validated(if cfg!(windows) {
                    "C:/tmp/momiji-sync-root"
                } else {
                    "/tmp/momiji-sync-root"
                }),
                "同期",
                SyncService::Dropbox,
            )
            .unwrap();
        assert_eq!(runtime.root(id).unwrap().status, SyncRootStatus::Valid);
        let mut entries = BTreeMap::new();
        runtime.encode_entries(&mut entries);
        let loaded = SyncRuntime::from_entries(&entries);
        assert_eq!(loaded.roots().len(), 1);
        let root = &loaded.roots()[0];
        assert_eq!(root.root.display_name, "同期");
        assert_eq!(root.root.service, SyncService::Dropbox);
        assert_eq!(
            root.root.identity,
            SyncDirIdentity {
                device: 1,
                inode: 1
            }
        );
        assert_eq!(root.status, SyncRootStatus::Pending);
        assert!(root.root.enabled);
    }

    #[test]
    fn queue_and_budget_are_bounded_and_do_not_over_release() {
        let mut runtime = ready_runtime();
        for index in 0..8 {
            let _ = runtime.push_test_root(&format!("/tmp/momiji-mix-{index}"));
        }
        let mut started = Vec::new();
        let mut queued = 0;
        for index in 0..6 {
            let path = PathBuf::from(format!("/tmp/momiji-mix/a{index}.txt"));
            match runtime.submit_document_check(&path) {
                SubmitOutcome::Started(start) => started.push(start.request_id),
                SubmitOutcome::Queued => queued += 1,
                SubmitOutcome::Full => panic!("unexpected full"),
            }
        }
        assert_eq!(started.len(), 2);
        assert_eq!(queued, 4);
        assert_eq!(runtime.resources().active, 2);
        assert_eq!(runtime.resources().queued, 4);
        assert!(runtime.reserved_bytes() <= SYNC_MAX_MANAGEMENT_BYTES);
        assert!(runtime.actual_bytes() <= runtime.reserved_bytes());
        let extra = PathBuf::from("/tmp/momiji-mix/extra.txt");
        assert_eq!(runtime.submit_document_check(&extra), SubmitOutcome::Full);
        runtime.cancel_all();
        assert_eq!(runtime.resources().active, 2);
        assert_eq!(runtime.resources().queued, 0);
        for id in started {
            assert!(runtime.finish(id).is_some());
            assert!(runtime.release_finished(id));
        }
        assert_eq!(runtime.resources().active, 0);
        assert_eq!(runtime.resources().reserved_bytes, runtime.base_bytes());
    }

    #[test]
    fn budget_boundary_is_exact() {
        let runtime = ready_runtime();
        let reserved = runtime.reserved_bytes();
        let room = SYNC_MAX_MANAGEMENT_BYTES - reserved;
        assert!(runtime.can_accept(room));
        assert!(!runtime.can_accept(room + 1));
    }

    #[test]
    fn actual_capacity_is_covered_by_reservation() {
        let mut runtime = ready_runtime();
        let long = "/".to_owned() + &"a".repeat(MAX_SYNC_PATH_BYTES - 16);
        let mut protected = Vec::new();
        for index in 0..5 {
            protected.push(PathBuf::from(format!("{long}-p{index}")));
        }
        runtime.set_protected_paths(protected);
        for index in 0..8 {
            let root = PathBuf::from(format!("{long}-r{index}"));
            let _ = runtime
                .add_validated(
                    ValidatedSyncRoot {
                        path: root.clone(),
                        canonical: root,
                        identity: SyncDirIdentity {
                            device: 1,
                            inode: index + 1,
                        },
                    },
                    &"n".repeat(SYNC_MAX_DISPLAY_NAME_BYTES),
                    SyncService::Other,
                )
                .unwrap();
        }
        let doc = PathBuf::from(format!("{long}-doc"));
        let outcome = runtime.submit_document_check(&doc);
        assert!(matches!(outcome, SubmitOutcome::Started(_)));
        assert!(runtime.reserved_bytes() <= SYNC_MAX_MANAGEMENT_BYTES);
        assert!(runtime.actual_bytes() <= runtime.reserved_bytes());
    }

    #[test]
    fn capacity_greater_than_len_is_accounted_from_actual_allocation() {
        let mut runtime = ready_runtime();
        let mut path = PathBuf::with_capacity(MAX_SYNC_PATH_BYTES);
        path.push("/tmp/capacity-root");
        assert!(path.capacity() > path.as_os_str().len());
        let _ = runtime
            .add_validated(
                ValidatedSyncRoot {
                    path: path.clone(),
                    canonical: path,
                    identity: SyncDirIdentity {
                        device: 2,
                        inode: 2,
                    },
                },
                "root",
                SyncService::Other,
            )
            .unwrap();
        assert!(runtime.base_bytes() > MAX_SYNC_PATH_BYTES / 2);
        let doc = PathBuf::from("/tmp/capacity-root/a.txt");
        let _ = runtime.submit_document_check(&doc);
        assert!(runtime.actual_bytes() <= runtime.reserved_bytes());
    }

    #[test]
    fn reservation_failure_does_not_change_state() {
        let mut runtime = ready_runtime();
        for index in 0..8 {
            let _ = runtime.push_test_root(&format!("/tmp/momiji-full-{index}"));
        }
        for index in 0..6 {
            let path = PathBuf::from(format!("/tmp/momiji-full/{index}"));
            let _ = runtime.submit_document_check(&path);
        }
        let before = runtime.resources();
        let extra = PathBuf::from("/tmp/momiji-full/extra");
        assert_eq!(runtime.submit_document_check(&extra), SubmitOutcome::Full);
        assert_eq!(runtime.resources(), before);
    }

    #[test]
    fn finish_unknown_or_duplicate_does_not_release_another_slot() {
        let mut runtime = ready_runtime();
        let _ = runtime.push_test_root("/tmp/momiji-finish");
        let doc = PathBuf::from("/tmp/momiji-finish/a");
        let id = started_id(runtime.submit_document_check(&doc));
        assert!(runtime.finish(id + 999).is_none());
        let finished = runtime.finish(id).unwrap();
        assert_eq!(finished.request_id, id);
        assert!(!finished.timed_out);
        assert!(runtime.finish(id).is_none());
        assert!(runtime.release_finished(id));
        assert!(!runtime.release_finished(id));
        assert_eq!(runtime.resources().active, 0);
    }

    #[test]
    fn finish_keeps_charge_until_result_release_and_next_request() {
        let mut runtime = ready_runtime();
        let _ = runtime.push_test_root("/tmp/momiji-overlap");
        let first = started_id(runtime.submit_document_check(Path::new("/tmp/momiji-overlap/a")));
        let second = started_id(runtime.submit_document_check(Path::new("/tmp/momiji-overlap/b")));
        let _ = runtime.submit_document_check(Path::new("/tmp/momiji-overlap/c"));
        let before = runtime.reserved_bytes();
        let finished = runtime.finish(first).unwrap();
        assert!(finished.next.is_some());
        assert_eq!(runtime.resources().active, 2);
        assert_eq!(runtime.resources().queued, 0);
        assert_eq!(runtime.reserved_bytes(), before);
        let third = runtime.resources().active;
        assert_eq!(third, 2);
        let finished_second = runtime.finish(second).unwrap();
        assert!(finished_second.next.is_none());
        assert!(runtime.release_finished(first));
        assert!(runtime.reserved_bytes() > runtime.base_bytes());
        let remaining = runtime
            .active
            .iter()
            .map(|task| task.request_id)
            .collect::<Vec<_>>();
        for id in remaining {
            assert!(runtime.finish(id).is_some());
            assert!(runtime.release_finished(id));
        }
        assert!(runtime.release_finished(second));
        assert_eq!(runtime.resources().active, 0);
        assert_eq!(runtime.resources().reserved_bytes, runtime.base_bytes());
    }

    #[test]
    fn cancel_keeps_active_and_discards_queued() {
        let mut runtime = ready_runtime();
        let _ = runtime.push_test_root("/tmp/momiji-cancel");
        let a = started_id(runtime.submit_document_check(Path::new("/tmp/momiji-cancel/a")));
        let b = started_id(runtime.submit_document_check(Path::new("/tmp/momiji-cancel/b")));
        assert_eq!(
            runtime.submit_document_check(Path::new("/tmp/momiji-cancel/c")),
            SubmitOutcome::Queued
        );
        runtime.cancel_all();
        assert_eq!(runtime.resources().active, 2);
        assert_eq!(runtime.resources().queued, 0);
        assert!(runtime.finish(a).is_some());
        assert_eq!(runtime.resources().active, 1);
        assert!(runtime.finish(b).is_some());
        assert_eq!(runtime.resources().active, 0);
    }

    #[test]
    fn conflict_scan_requires_current_valid_membership() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-scan-valid");
        let identity = runtime.root(id).unwrap().root.identity;
        let path = PathBuf::from("/tmp/momiji-scan-valid/a.txt");
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Ok(DocumentResolution {
                canonical: path.clone(),
                root: Some((id, identity)),
            }),
        );
        assert!(matches!(
            runtime.submit_conflict_scan(&path),
            SubmitOutcome::Started(_)
        ));
        let active = runtime
            .active
            .iter()
            .map(|task| task.request_id)
            .collect::<Vec<_>>();
        for request in active {
            assert!(runtime.finish(request).is_some());
            assert!(runtime.release_finished(request));
        }
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Ok(DocumentResolution {
                canonical: path.clone(),
                root: Some((
                    id,
                    SyncDirIdentity {
                        device: 99,
                        inode: 99,
                    },
                )),
            }),
        );
        assert_eq!(runtime.submit_conflict_scan(&path), SubmitOutcome::Full);
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Err(SyncRootError::TimedOut),
        );
        assert_eq!(runtime.submit_conflict_scan(&path), SubmitOutcome::Full);
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Ok(DocumentResolution {
                canonical: path.clone(),
                root: Some((id, identity)),
            }),
        );
        if let Some((_, location)) = runtime.document_cache.first_mut() {
            location.checked_at = Instant::now() - SYNC_DOCUMENT_CACHE_TTL - Duration::from_secs(1);
        }
        assert_eq!(runtime.submit_conflict_scan(&path), SubmitOutcome::Full);
    }

    #[test]
    fn conflict_hint_entry_cap_rejects_without_reallocation() {
        let mut runtime = ready_runtime();
        assert_eq!(runtime.conflict_hints.capacity(), SYNC_MAX_CONFLICT_HINTS);
        for index in 0..SYNC_MAX_CONFLICT_HINTS {
            let path = PathBuf::from(format!("/tmp/momiji-hint-entry-{index}.txt"));
            assert!(runtime.set_conflict_hints(
                path,
                vec![PathBuf::from(format!(
                    "/tmp/momiji-hint-entry-{index} (conflicted copy).txt"
                ))],
                false
            ));
        }
        assert_eq!(runtime.conflict_hints.len(), SYNC_MAX_CONFLICT_HINTS);
        let overflow = PathBuf::from("/tmp/momiji-hint-entry-overflow.txt");
        assert!(!runtime.set_conflict_hints(
            overflow,
            vec![PathBuf::from(
                "/tmp/momiji-hint-entry-overflow (conflicted copy).txt"
            )],
            false
        ));
        assert_eq!(runtime.conflict_hints.capacity(), SYNC_MAX_CONFLICT_HINTS);
    }

    #[test]
    fn fixed_capacity_containers_do_not_reallocate_on_bounded_use() {
        let mut runtime = ready_runtime();
        assert_eq!(runtime.active.capacity(), SYNC_MAX_ACTIVE_TASKS);
        assert_eq!(runtime.queue.capacity(), SYNC_MAX_QUEUED_TASKS);
        assert_eq!(
            runtime.document_cache.capacity(),
            SYNC_MAX_DOCUMENT_CACHE_ENTRIES
        );
        assert_eq!(runtime.conflict_hints.capacity(), SYNC_MAX_CONFLICT_HINTS);
        assert_eq!(runtime.protected.capacity(), SYNC_MAX_PROTECTED_PATHS);
        for index in 0..SYNC_MAX_PROTECTED_PATHS {
            assert!(
                runtime.set_protected_paths(
                    (0..=index)
                        .map(|i| PathBuf::from(format!("/tmp/momiji-fixed-protected-{i}")))
                        .collect()
                )
            );
            assert_eq!(runtime.protected.len(), index + 1);
            assert_eq!(runtime.protected.capacity(), SYNC_MAX_PROTECTED_PATHS);
        }
        assert!(
            !runtime.set_protected_paths(
                (0..=SYNC_MAX_PROTECTED_PATHS)
                    .map(|i| PathBuf::from(format!("/tmp/momiji-fixed-protected-{i}")))
                    .collect()
            )
        );
        assert!(runtime.protected.is_empty());
        assert!(!runtime.sync_available());
    }

    #[test]
    fn protected_path_overflow_fails_closed_without_truncation() {
        let mut runtime = SyncRuntime::default();
        let paths: Vec<PathBuf> = (0..=SYNC_MAX_PROTECTED_PATHS)
            .map(|index| PathBuf::from(format!("/tmp/momiji-protected-{index}")))
            .collect();
        let last = paths.last().unwrap().clone();
        assert!(!runtime.set_protected_paths(paths));
        assert!(!runtime.sync_available());
        assert!(matches!(
            runtime.protected_error(),
            Some(ProtectedPathsError::TooMany)
        ));
        let doc = PathBuf::from("/tmp/momiji-protected-doc");
        assert_eq!(runtime.submit_document_check(&doc), SubmitOutcome::Full);
        assert_eq!(
            runtime.submit_root_registration(&last, None, SyncService::Other),
            SubmitOutcome::Full
        );
        assert!(runtime.set_protected_paths(vec![PathBuf::from("/tmp/momiji-private")]));
        assert!(runtime.sync_available());
    }

    #[test]
    fn old_generation_timeout_does_not_overwrite_new_state() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-timeout-gen");
        let request = started_id(runtime.submit_root_check(id));
        runtime.cancel_all();
        runtime.expire_overdue_at(Instant::now() + SYNC_TASK_TIMEOUT + Duration::from_secs(1));
        assert!(matches!(
            runtime.root(id).unwrap().status,
            SyncRootStatus::Pending
        ));
        let finished = runtime.finish(request).unwrap();
        assert!(finished.timed_out);
        assert!(runtime.release_finished(request));
        assert!(matches!(
            runtime.root(id).unwrap().status,
            SyncRootStatus::Pending
        ));
    }

    #[test]
    fn queued_timeout_clears_waiting_state_and_charges() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-timeout-queued-root");
        let a = started_id(runtime.submit_document_check(Path::new("/tmp/momiji-q/a")));
        let b = started_id(runtime.submit_document_check(Path::new("/tmp/momiji-q/b")));
        assert_eq!(runtime.submit_root_check(id), SubmitOutcome::Queued);
        assert_eq!(runtime.resources().queued, 1);
        runtime.expire_overdue_at(Instant::now() + SYNC_TASK_TIMEOUT + Duration::from_secs(1));
        assert_eq!(runtime.resources().queued, 0);
        assert!(matches!(
            runtime.root(id).unwrap().status,
            SyncRootStatus::Pending
        ));
        for request in [a, b] {
            assert!(runtime.finish(request).is_some());
            assert!(runtime.release_finished(request));
        }
    }

    #[test]
    fn timeout_marks_root_and_discards_delayed_result() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-timeout-root");
        let request = started_id(runtime.submit_root_check(id));
        runtime.expire_overdue_at(Instant::now() + SYNC_TASK_TIMEOUT + Duration::from_secs(1));
        assert!(matches!(
            runtime.root(id).unwrap().status,
            SyncRootStatus::Invalid(SyncRootError::TimedOut)
        ));
        assert_eq!(runtime.resources().active, 1);
        let finished = runtime.finish(request).unwrap();
        assert!(finished.timed_out);
        assert!(runtime.release_finished(request));
        assert_eq!(runtime.resources().active, 0);
    }

    #[test]
    fn timeout_marks_document_unavailable_until_real_completion() {
        let mut runtime = ready_runtime();
        let _ = runtime.push_test_root("/tmp/momiji-timeout-doc");
        let doc = PathBuf::from("/tmp/momiji-timeout-doc/a");
        let request = started_id(runtime.submit_document_check(&doc));
        runtime.expire_overdue_at(Instant::now() + SYNC_TASK_TIMEOUT + Duration::from_secs(1));
        assert!(
            runtime
                .document_location(&doc)
                .is_some_and(|location| location.unavailable)
        );
        assert_eq!(runtime.resources().active, 1);
        let finished = runtime.finish(request).unwrap();
        assert!(finished.timed_out);
        assert!(runtime.release_finished(request));
    }

    #[test]
    fn timeout_drops_queued_requests_but_keeps_active() {
        let mut runtime = ready_runtime();
        let _ = runtime.push_test_root("/tmp/momiji-timeout-queue");
        for index in 0..6 {
            let path = PathBuf::from(format!("/tmp/momiji-timeout-queue/{index}"));
            let _ = runtime.submit_document_check(&path);
        }
        assert_eq!(runtime.resources().active, 2);
        assert_eq!(runtime.resources().queued, 4);
        runtime.expire_overdue_at(Instant::now() + SYNC_TASK_TIMEOUT + Duration::from_secs(1));
        assert_eq!(runtime.resources().active, 2);
        assert_eq!(runtime.resources().queued, 0);
    }

    #[test]
    fn stale_generation_does_not_apply_document_or_hint_result() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-gen");
        let identity = runtime.root(id).unwrap().root.identity;
        let generation = runtime.root_generation();
        runtime.invalidate_all();
        runtime.apply_document_result(
            PathBuf::from("/tmp/momiji-gen/a"),
            generation,
            Ok(DocumentResolution {
                canonical: PathBuf::from("/tmp/momiji-gen/a"),
                root: Some((id, identity)),
            }),
        );
        assert!(
            runtime
                .document_location(Path::new("/tmp/momiji-gen/a"))
                .is_none()
        );
        runtime.apply_document_result(
            PathBuf::from("/tmp/momiji-gen/a"),
            runtime.root_generation(),
            Ok(DocumentResolution {
                canonical: PathBuf::from("/tmp/momiji-gen/a"),
                root: Some((id, identity)),
            }),
        );
        assert!(
            runtime
                .document_location(Path::new("/tmp/momiji-gen/a"))
                .is_some()
        );
    }

    #[test]
    fn display_never_claims_cloud_sync_success() {
        let mut runtime = ready_runtime();
        let id = runtime
            .add_validated(validated("/tmp/momiji-display"), "d", SyncService::Other)
            .unwrap();
        let identity = runtime.root(id).unwrap().root.identity;
        let path = PathBuf::from("/tmp/momiji-display/a.txt");
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Ok(DocumentResolution {
                canonical: path.clone(),
                root: Some((id, identity)),
            }),
        );
        let clean = SyncDocConditions::default();
        assert_eq!(
            runtime.display_state(Some(&path), clean),
            SyncDisplayState::ManagedLocalSaved
        );
        assert_eq!(
            runtime.display_state(
                Some(&path),
                SyncDocConditions {
                    dirty: true,
                    ..clean
                }
            ),
            SyncDisplayState::ManagedDirty
        );
        runtime.set_enabled(id, false);
        assert_eq!(
            runtime.display_state(Some(&path), clean),
            SyncDisplayState::NotManaged
        );
    }

    #[test]
    fn invalid_root_is_shown_as_unavailable_not_synced() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-invalid-shown");
        let identity = runtime.root(id).unwrap().root.identity;
        let request = started_id(runtime.submit_root_check(id));
        let finished = runtime.finish(request).unwrap();
        let path = PathBuf::from("/tmp/momiji-invalid-shown/a.txt");
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Ok(DocumentResolution {
                canonical: path.clone(),
                root: Some((id, identity)),
            }),
        );
        runtime.apply_root_result(id, finished.generation, Err(SyncRootError::Missing));
        assert!(matches!(
            runtime.root(id).unwrap().status,
            SyncRootStatus::Invalid(SyncRootError::Missing)
        ));
        assert_eq!(
            runtime.display_state(Some(&path), SyncDocConditions::default()),
            SyncDisplayState::RootUnavailable
        );
        assert!(runtime.release_finished(request));
    }

    #[test]
    fn conflict_hints_are_per_path_and_clearable() {
        let mut runtime = ready_runtime();
        let path = PathBuf::from("/tmp/momiji-root/a.txt");
        runtime.set_conflict_hints(
            path.clone(),
            vec![PathBuf::from("/tmp/momiji-root/a (conflicted copy).txt")],
            false,
        );
        assert_eq!(runtime.conflict_hint(&path).unwrap().len(), 1);
        runtime.clear_conflict_hints();
        assert!(runtime.conflict_hint(&path).is_none());
    }

    #[test]
    fn display_distinguishes_identity_change_and_unavailable() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-display-identity");
        let old_identity = SyncDirIdentity {
            device: 9,
            inode: 9,
        };
        let path = PathBuf::from("/tmp/momiji-display-identity/a");
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Ok(DocumentResolution {
                canonical: path.clone(),
                root: Some((id, old_identity)),
            }),
        );
        let location = runtime.document_location(&path).unwrap();
        assert_eq!(location.root_id, None);
        assert!(location.root_unavailable);
        assert_eq!(
            runtime.display_state(Some(&path), SyncDocConditions::default()),
            SyncDisplayState::RootUnavailable
        );
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Err(SyncRootError::TimedOut),
        );
        assert_eq!(
            runtime.display_state(Some(&path), SyncDocConditions::default()),
            SyncDisplayState::FileUnavailable
        );
    }

    #[test]
    fn partial_conflict_results_keep_all_four_cases() {
        let mut runtime = ready_runtime();
        let path = PathBuf::from("/tmp/momiji-hints/a.txt");
        assert!(runtime.set_conflict_hints(path.clone(), Vec::new(), false));
        assert!(runtime.conflict_hint(&path).is_none());
        assert!(runtime.set_conflict_hints(path.clone(), Vec::new(), true));
        assert_eq!(runtime.conflict_hint(&path).unwrap().len(), 0);
        assert!(runtime.conflict_hint_truncated(&path));
        assert!(runtime.set_conflict_hints(
            path.clone(),
            vec![PathBuf::from("/tmp/momiji-hints/a (1).txt")],
            false
        ));
        assert_eq!(runtime.conflict_hint(&path).unwrap().len(), 1);
        assert!(!runtime.conflict_hint_truncated(&path));
        assert!(runtime.set_conflict_hints(
            path.clone(),
            vec![PathBuf::from("/tmp/momiji-hints/a (2).txt")],
            true
        ));
        assert_eq!(runtime.conflict_hint(&path).unwrap().len(), 1);
        assert!(runtime.conflict_hint_truncated(&path));
    }

    #[test]
    fn conflict_hints_cap_and_clear_do_not_touch_files() {
        let mut runtime = ready_runtime();
        let root = runtime.push_test_root("/tmp/momiji-hints-cap");
        let path = PathBuf::from("/tmp/momiji-hints-cap/a.txt");
        let candidates: Vec<PathBuf> = (0..MAX_CONFLICT_CANDIDATES)
            .map(|i| PathBuf::from(format!("/tmp/momiji-hints-cap/a ({i}).txt")))
            .collect();
        assert!(runtime.set_conflict_hints(path.clone(), candidates, true));
        assert_eq!(
            runtime.conflict_hint(&path).unwrap().len(),
            MAX_CONFLICT_CANDIDATES
        );
        assert!(runtime.conflict_hint_truncated(&path));
        let too_many: Vec<PathBuf> = (0..=MAX_CONFLICT_CANDIDATES)
            .map(|i| PathBuf::from(format!("/tmp/momiji-hints-cap/b ({i}).txt")))
            .collect();
        assert!(!runtime.set_conflict_hints(path.clone(), too_many, false));
        assert!(runtime.set_conflict_hints(path.clone(), Vec::new(), false));
        assert!(runtime.conflict_hint(&path).is_none());
        assert!(runtime.remove(root));
        assert_eq!(runtime.resources().reserved_bytes, runtime.base_bytes());
    }

    #[test]
    fn removing_last_root_clears_hints_and_reservations() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-remove");
        runtime.set_conflict_hints(
            PathBuf::from("/tmp/momiji-remove/a.txt"),
            vec![PathBuf::from("/tmp/momiji-remove/a (conflicted copy).txt")],
            false,
        );
        assert!(runtime.reserved_bytes() > 0);
        assert!(runtime.remove(id));
        assert!(runtime.roots().is_empty());
        assert_eq!(runtime.resources().active, 0);
        assert_eq!(runtime.resources().queued, 0);
        assert_eq!(runtime.resources().reserved_bytes, runtime.base_bytes());
    }

    #[test]
    fn stale_result_does_not_mark_valid() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-stale");
        let request = started_id(runtime.submit_root_check(id));
        let finished = runtime.finish(request).unwrap();
        assert!(!finished.timed_out);
        let generation = finished.generation;
        runtime.apply_root_result(
            id,
            generation.wrapping_add(1),
            Ok(validated("/tmp/momiji-stale")),
        );
        assert!(matches!(
            runtime.root(id).unwrap().status,
            SyncRootStatus::Checking
        ));
        runtime.apply_root_result(id, generation, Ok(validated("/tmp/momiji-stale")));
        assert_eq!(runtime.root(id).unwrap().status, SyncRootStatus::Valid);
        assert!(runtime.release_finished(request));
    }

    #[test]
    fn long_name_is_rejected_before_allocation() {
        let mut runtime = ready_runtime();
        let id = runtime
            .add_validated(validated("/tmp/momiji-name"), "x", SyncService::Other)
            .unwrap();
        assert!(!runtime.set_display_name(id, &"a".repeat(SYNC_MAX_DISPLAY_NAME_BYTES + 1)));
        assert_eq!(runtime.root(id).unwrap().root.display_name, "x");
    }

    #[test]
    fn display_priority_matrix_is_explicit() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-priority");
        let identity = runtime.root(id).unwrap().root.identity;
        let path = PathBuf::from("/tmp/momiji-priority/a");
        assert_eq!(
            runtime.display_state(Some(&path), SyncDocConditions::default()),
            SyncDisplayState::RootChecking
        );
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Ok(DocumentResolution {
                canonical: path.clone(),
                root: Some((id, identity)),
            }),
        );
        assert_eq!(
            runtime.display_state(
                Some(&path),
                SyncDocConditions {
                    loading: true,
                    ..Default::default()
                }
            ),
            SyncDisplayState::Loading
        );
        assert_eq!(
            runtime.display_state(
                Some(&path),
                SyncDocConditions {
                    save_uncertain: true,
                    ..Default::default()
                }
            ),
            SyncDisplayState::ManagedSaveUncertain
        );
        assert_eq!(
            runtime.display_state(
                Some(&path),
                SyncDocConditions {
                    external_modified: true,
                    ..Default::default()
                }
            ),
            SyncDisplayState::ExternalModified
        );
        assert_eq!(
            runtime.display_state(
                Some(&path),
                SyncDocConditions {
                    conflict_candidate: true,
                    ..Default::default()
                }
            ),
            SyncDisplayState::ConflictCandidate
        );
        assert_eq!(
            runtime.display_state(
                Some(&path),
                SyncDocConditions {
                    dirty: true,
                    ..Default::default()
                }
            ),
            SyncDisplayState::ManagedDirty
        );
        if let Some(entry) = runtime.roots.iter_mut().find(|entry| entry.id == id) {
            entry.status = SyncRootStatus::Invalid(SyncRootError::Missing);
        }
        assert_eq!(
            runtime.display_state(Some(&path), SyncDocConditions::default()),
            SyncDisplayState::RootUnavailable
        );
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Err(SyncRootError::TimedOut),
        );
        assert_eq!(
            runtime.display_state(Some(&path), SyncDocConditions::default()),
            SyncDisplayState::FileUnavailable
        );
    }

    #[test]
    fn document_cache_ttl_expires_without_polling() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-ttl");
        let identity = runtime.root(id).unwrap().root.identity;
        let path = PathBuf::from("/tmp/momiji-ttl/a");
        runtime.apply_document_result(
            path.clone(),
            runtime.root_generation(),
            Ok(DocumentResolution {
                canonical: path.clone(),
                root: Some((id, identity)),
            }),
        );
        assert!(runtime.document_location(&path).is_some());
        if let Some((_, location)) = runtime.document_cache.first_mut() {
            location.checked_at = Instant::now() - SYNC_DOCUMENT_CACHE_TTL - Duration::from_secs(1);
        }
        assert!(runtime.document_location(&path).is_none());
    }

    #[test]
    fn simultaneous_roots_cache_hints_and_requests_stay_bounded() {
        let mut runtime = ready_runtime();
        let long = "/".to_owned() + &"a".repeat(MAX_SYNC_PATH_BYTES - 16);
        runtime.set_protected_paths(
            (0..5)
                .map(|index| PathBuf::from(format!("{long}-p{index}")))
                .collect(),
        );
        for index in 0..8 {
            let root = PathBuf::from(format!("{long}-r{index}"));
            let id = runtime
                .add_validated(
                    ValidatedSyncRoot {
                        path: root.clone(),
                        canonical: root,
                        identity: SyncDirIdentity {
                            device: 1,
                            inode: index + 1,
                        },
                    },
                    &"n".repeat(SYNC_MAX_DISPLAY_NAME_BYTES),
                    SyncService::Other,
                )
                .unwrap();
            let identity = runtime.root(id).unwrap().root.identity;
            for doc_index in 0..8 {
                let path = PathBuf::from(format!("{long}-d{index}-{doc_index}"));
                runtime.apply_document_result(
                    path.clone(),
                    runtime.root_generation(),
                    Ok(DocumentResolution {
                        canonical: path,
                        root: Some((id, identity)),
                    }),
                );
            }
            let hint_path = PathBuf::from(format!("{long}-h{index}"));
            assert!(runtime.set_conflict_hints(
                hint_path,
                vec![PathBuf::from(format!("{long}-c{index}"))],
                false
            ));
        }
        for index in 0..6 {
            let path = PathBuf::from(format!("{long}-task{index}"));
            let _ = runtime.submit_document_check(&path);
        }
        assert!(runtime.reserved_bytes() <= SYNC_MAX_MANAGEMENT_BYTES);
        assert!(runtime.actual_bytes() <= runtime.reserved_bytes());
        assert!(runtime.resources().active <= SYNC_MAX_ACTIVE_TASKS);
        assert!(runtime.resources().queued <= SYNC_MAX_QUEUED_TASKS);
        assert!(runtime.document_cache.len() <= SYNC_MAX_DOCUMENT_CACHE_ENTRIES);
        assert!(runtime.conflict_hints.len() <= SYNC_MAX_CONFLICT_HINTS);
    }

    #[test]
    fn repeated_add_remove_leaves_no_residual() {
        let mut runtime = ready_runtime();
        for round in 0..40 {
            let id = runtime
                .add_validated(
                    ValidatedSyncRoot {
                        path: PathBuf::from(format!("/tmp/momiji-repeat-{round}")),
                        canonical: PathBuf::from(format!("/tmp/momiji-repeat-{round}")),
                        identity: SyncDirIdentity {
                            device: 10,
                            inode: round + 1,
                        },
                    },
                    "repeat",
                    SyncService::Other,
                )
                .unwrap();
            let request = started_id(runtime.submit_root_check(id));
            let finished = runtime.finish(request).unwrap();
            runtime.apply_root_result(
                id,
                finished.generation,
                Ok(ValidatedSyncRoot {
                    path: PathBuf::from(format!("/tmp/momiji-repeat-{round}")),
                    canonical: PathBuf::from(format!("/tmp/momiji-repeat-{round}")),
                    identity: SyncDirIdentity {
                        device: 10,
                        inode: round + 1,
                    },
                }),
            );
            assert!(runtime.release_finished(request));
            let _ = runtime.set_conflict_hints(
                PathBuf::from(format!("/tmp/momiji-repeat-{round}/a")),
                vec![PathBuf::from(format!(
                    "/tmp/momiji-repeat-{round}/a (conflicted copy).txt"
                ))],
                false,
            );
            assert!(runtime.remove(id));
            assert!(runtime.roots().is_empty());
            assert_eq!(runtime.resources().active, 0);
            assert_eq!(runtime.resources().queued, 0);
            assert_eq!(runtime.resources().reserved_bytes, runtime.base_bytes());
        }
    }

    #[test]
    fn document_cache_is_bounded_and_ordered_without_duplicate_path_storage() {
        let mut runtime = ready_runtime();
        let id = runtime.push_test_root("/tmp/momiji-cache");
        let identity = runtime.root(id).unwrap().root.identity;
        for index in 0..(SYNC_MAX_DOCUMENT_CACHE_ENTRIES + 8) {
            let path = PathBuf::from(format!("/tmp/momiji-cache/{index}"));
            runtime.apply_document_result(
                path.clone(),
                runtime.root_generation(),
                Ok(DocumentResolution {
                    canonical: path,
                    root: Some((id, identity)),
                }),
            );
        }
        assert_eq!(
            runtime.document_cache.len(),
            SYNC_MAX_DOCUMENT_CACHE_ENTRIES
        );
        assert!(runtime.document_cache_actual() <= SYNC_MAX_DOCUMENT_CACHE_BYTES);
        assert!(runtime.reserved_bytes() <= SYNC_MAX_MANAGEMENT_BYTES);
    }
}
