// SPDX-License-Identifier: Apache-2.0

//! Phase 8-3 / 8-3-R1 bounded asynchronous mount-state runtime.
//!
//! Keeps network filesystem probing completely off the GUI thread and separate
//! from `SyncRuntime` (leaving Phase 8-2's 2/4/8/16 MiB budget untouched).
//! Enforces all Phase 8-2 invariants in `MountRuntime` (B-P8-3-03, B-P8-3-04):
//! - Fixed-capacity containers (`active: 2`, `queue: 4`, `finishing: 8`, `docs: 64`)
//!   with zero hidden map-node allocations.
//! - Common pre-allocation budget gate (`<= 4 MiB`) across EVERY insertion/update path,
//!   accounting for actual capacity and transient old+new coexistence.
//! - `active + finishing <= MOUNT_MAX_FINISHING_TASKS` enforced before starting any
//!   active task so `active -> finishing` transfer can never lose a reservation.
//! - `finish_at` enforces deadline expiry even if the GUI timer has not fired yet.
//! - Active slots and reservations stay held until actual worker completion, owned
//!   result drop, and explicit `release_finished` (final request charge == 0 B).
//! - Deduplication blocks re-submitting a path while a worker (even timed-out) is still
//!   running; rejected `force_recheck` never supersedes an existing valid request.
//! - Every direct state update (`record_observed`, `mark_*`, `remove_doc`) supersedes
//!   older in-flight/queued probes for that path so stale results never overwrite newer state.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use momiji_storage::mount::{
    MAX_MOUNT_POINT_BYTES, MountChangeReason, MountIdentity, MountKind, MountProbe,
    NetworkProtocol, OsMountProbe,
};
use momiji_storage::sync::{allocated_size_path, allocated_size_str, allocation_upper_bound};

pub const MOUNT_MAX_ACTIVE_TASKS: usize = 2;
pub const MOUNT_MAX_QUEUED_TASKS: usize = 4;
pub const MOUNT_MAX_FINISHING_TASKS: usize = 8;
pub const MOUNT_MAX_TRACKED_DOCS: usize = 64;
pub const MOUNT_MAX_MANAGEMENT_BYTES: usize = 4 * 1024 * 1024;
pub const MOUNT_TASK_TIMEOUT: Duration = Duration::from_secs(5);

const MOUNT_REQUEST_OVERHEAD_BYTES: usize = 1024;
const MOUNT_RESULT_UPPER_BOUND_BYTES: usize = 8 * 1024;

#[cfg(any(test, feature = "gui-test"))]
mod alloc_metrics {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static IDENTITY_CLONES: AtomicUsize = AtomicUsize::new(0);
    static PATH_ALLOCS: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn record_identity_clone() {
        IDENTITY_CLONES.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_path_alloc() {
        PATH_ALLOCS.fetch_add(1, Ordering::SeqCst);
    }

    pub fn identity_clone_count() -> usize {
        IDENTITY_CLONES.load(Ordering::SeqCst)
    }

    pub fn path_alloc_count() -> usize {
        PATH_ALLOCS.load(Ordering::SeqCst)
    }

    pub fn reset() {
        IDENTITY_CLONES.store(0, Ordering::SeqCst);
        PATH_ALLOCS.store(0, Ordering::SeqCst);
    }
}

#[cfg(any(test, feature = "gui-test"))]
pub fn mount_runtime_identity_clone_count() -> usize {
    alloc_metrics::identity_clone_count()
}

#[cfg(any(test, feature = "gui-test"))]
pub fn mount_runtime_path_alloc_count() -> usize {
    alloc_metrics::path_alloc_count()
}

#[cfg(any(test, feature = "gui-test"))]
pub fn reset_mount_runtime_alloc_metrics() {
    alloc_metrics::reset();
}

fn clone_mount_identity(identity: &MountIdentity) -> MountIdentity {
    #[cfg(any(test, feature = "gui-test"))]
    alloc_metrics::record_identity_clone();
    identity.clone()
}

fn alloc_normalized_path(path: &Path) -> PathBuf {
    #[cfg(any(test, feature = "gui-test"))]
    alloc_metrics::record_path_alloc();
    let mut owned = PathBuf::from(path.as_os_str());
    owned.shrink_to_fit();
    owned
}

fn normalize_path_owned(mut path: PathBuf) -> PathBuf {
    path.shrink_to_fit();
    path
}

fn status_bytes_for_identity(identity: &MountIdentity) -> usize {
    match identity.kind {
        MountKind::Network(_) if identity.is_verified() => identity.allocated_bytes(),
        _ => 0,
    }
}

#[cfg(feature = "gui-test")]
mod test_support {
    use momiji_storage::mount::MountIdentity;
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
    use std::time::Duration;

    pub type TestMountProbeFn = Arc<dyn Fn(&Path) -> io::Result<MountIdentity> + Send + Sync>;

    static HOLD: AtomicBool = AtomicBool::new(false);
    static ENTERED: AtomicUsize = AtomicUsize::new(0);
    static TIMEOUT_OVERRIDE_MS: AtomicU64 = AtomicU64::new(0);
    static GATE: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
    static PROBE: OnceLock<RwLock<Option<TestMountProbeFn>>> = OnceLock::new();

    fn gate() -> &'static (Mutex<()>, Condvar) {
        GATE.get_or_init(|| (Mutex::new(()), Condvar::new()))
    }

    fn probe_slot() -> &'static RwLock<Option<TestMountProbeFn>> {
        PROBE.get_or_init(|| RwLock::new(None))
    }

    pub(super) fn set_hold(value: bool) {
        HOLD.store(value, Ordering::SeqCst);
        ENTERED.store(0, Ordering::SeqCst);
        if !value {
            release();
        }
    }

    pub(super) fn release() {
        HOLD.store(false, Ordering::SeqCst);
        let (lock, cv) = gate();
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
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
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while HOLD.load(Ordering::SeqCst) {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn set_probe(hook: Option<TestMountProbeFn>) {
        let mut guard = probe_slot().write().unwrap_or_else(|e| e.into_inner());
        *guard = hook;
    }

    pub(super) fn current_probe() -> Option<TestMountProbeFn> {
        probe_slot()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn set_timeout_override(timeout: Option<Duration>) {
        let ms = timeout
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1))
            .unwrap_or(0);
        TIMEOUT_OVERRIDE_MS.store(ms, Ordering::SeqCst);
    }

    pub(super) fn effective_timeout() -> Duration {
        let ms = TIMEOUT_OVERRIDE_MS.load(Ordering::SeqCst);
        if ms > 0 {
            Duration::from_millis(ms)
        } else {
            super::MOUNT_TASK_TIMEOUT
        }
    }
}

#[cfg(feature = "gui-test")]
pub fn set_mount_test_hold(hold: bool) {
    test_support::set_hold(hold);
}

#[cfg(feature = "gui-test")]
pub fn release_mount_test_hold() {
    test_support::release();
}

#[cfg(feature = "gui-test")]
pub fn mount_test_entered() -> usize {
    test_support::entered()
}

#[cfg(feature = "gui-test")]
pub fn mount_test_wait_if_held() {
    test_support::wait_if_held();
}

#[cfg(feature = "gui-test")]
pub type TestMountProbeFn =
    std::sync::Arc<dyn Fn(&Path) -> io::Result<MountIdentity> + Send + Sync>;

#[cfg(feature = "gui-test")]
pub fn set_gui_test_mount_probe(hook: Option<TestMountProbeFn>) {
    test_support::set_probe(hook);
}

#[cfg(feature = "gui-test")]
pub fn set_mount_test_timeout(timeout: Option<Duration>) {
    test_support::set_timeout_override(timeout);
}

#[cfg(feature = "gui-test")]
pub mod io_stall_gates {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, OnceLock, RwLock};

    struct PathGate {
        hold: AtomicBool,
        entered: AtomicUsize,
        target: RwLock<Option<PathBuf>>,
        cv_lock: (Mutex<()>, Condvar),
    }

    impl PathGate {
        fn new() -> Self {
            Self {
                hold: AtomicBool::new(false),
                entered: AtomicUsize::new(0),
                target: RwLock::new(None),
                cv_lock: (Mutex::new(()), Condvar::new()),
            }
        }

        fn set(&self, hold: bool, target: Option<PathBuf>) {
            *self.target.write().unwrap_or_else(|e| e.into_inner()) = target;
            self.hold.store(hold, Ordering::SeqCst);
            self.entered.store(0, Ordering::SeqCst);
            if !hold {
                let (lock, cv) = &self.cv_lock;
                let _g = lock.lock().ok();
                cv.notify_all();
            }
        }

        fn release(&self) {
            self.hold.store(false, Ordering::SeqCst);
            let (lock, cv) = &self.cv_lock;
            let _g = lock.lock().ok();
            cv.notify_all();
        }

        fn entered(&self) -> usize {
            self.entered.load(Ordering::SeqCst)
        }

        fn wait_if_held(&self, path: &Path) {
            if !self.hold.load(Ordering::SeqCst) {
                return;
            }
            let target = self
                .target
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(ref t) = target
                && !path.starts_with(t)
                && path != t
            {
                return;
            }
            self.entered.fetch_add(1, Ordering::SeqCst);
            let (lock, cv) = &self.cv_lock;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while self.hold.load(Ordering::SeqCst) {
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    static SIDECAR_GATE: OnceLock<PathGate> = OnceLock::new();
    static MD_IMAGE_GATE: OnceLock<PathGate> = OnceLock::new();

    fn sidecar() -> &'static PathGate {
        SIDECAR_GATE.get_or_init(PathGate::new)
    }

    fn md_image() -> &'static PathGate {
        MD_IMAGE_GATE.get_or_init(PathGate::new)
    }

    pub fn set_sidecar_hold(hold: bool, target: Option<PathBuf>) {
        sidecar().set(hold, target);
    }

    pub fn release_sidecar_hold() {
        sidecar().release();
    }

    pub fn sidecar_entered() -> usize {
        sidecar().entered()
    }

    pub fn wait_sidecar_if_held(path: &Path) {
        sidecar().wait_if_held(path);
    }

    pub fn set_md_image_hold(hold: bool, target: Option<PathBuf>) {
        md_image().set(hold, target);
    }

    pub fn release_md_image_hold() {
        md_image().release();
    }

    pub fn md_image_entered() -> usize {
        md_image().entered()
    }

    pub fn wait_md_image_if_held(path: &Path) {
        md_image().wait_if_held(path);
    }
}

fn current_mount_timeout() -> Duration {
    #[cfg(feature = "gui-test")]
    {
        test_support::effective_timeout()
    }
    #[cfg(not(feature = "gui-test"))]
    {
        MOUNT_TASK_TIMEOUT
    }
}

/// Active mount probe used by `momiji-app` operations.
/// In normal shipping builds (`native` only), this always delegates directly to `OsMountProbe`
/// and reports `is_os_probe() == true` so `Parent::verify_expected_mount` compares against the
/// real open directory descriptor's `fstatfs(2)` (B-P8-3-R2-01).
/// In `gui-test` builds, it likewise uses the real OS fd path whenever no mock hook is installed.
pub struct AppMountProbe;

impl MountProbe for AppMountProbe {
    fn probe_path(&self, path: &Path) -> io::Result<MountIdentity> {
        #[cfg(feature = "gui-test")]
        if let Some(hook) = test_support::current_probe() {
            return hook(path);
        }
        OsMountProbe.probe_path(path)
    }

    fn is_os_probe(&self) -> bool {
        #[cfg(feature = "gui-test")]
        {
            test_support::current_probe().is_none()
        }
        #[cfg(not(feature = "gui-test"))]
        {
            true
        }
    }
}

/// User-facing mount state for an opened document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MountDocStatus {
    Local,
    NetworkAvailable {
        protocol: NetworkProtocol,
        mount: MountIdentity,
    },
    Checking {
        previous_network: bool,
    },
    Unavailable {
        reason: MountChangeReason,
    },
    TimedOut,
    MountChanged {
        reason: MountChangeReason,
    },
    Unknown,
    SaveUncertain,
}

impl MountDocStatus {
    /// Returns the concise status-bar label for network/unknown/problematic mounts.
    /// Returns `None` for ordinary `Local` files to preserve the existing local UI.
    pub fn label(&self, japanese: bool) -> Option<String> {
        match self {
            Self::Local => None,
            Self::NetworkAvailable { protocol, .. } => Some(if japanese {
                format!("ネットワーク上のファイル ({})", protocol.label(true))
            } else {
                format!("Network file ({})", protocol.label(false))
            }),
            Self::Checking { .. } => Some(if japanese {
                "接続状態を確認中".to_owned()
            } else {
                "Checking network connection".to_owned()
            }),
            Self::Unavailable { .. } => Some(if japanese {
                "ネットワーク共有を利用できません".to_owned()
            } else {
                "Network share unavailable".to_owned()
            }),
            Self::TimedOut => Some(if japanese {
                "応答がありません".to_owned()
            } else {
                "Network not responding".to_owned()
            }),
            Self::MountChanged { .. } => Some(if japanese {
                "保存先のマウント状態が変化しました".to_owned()
            } else {
                "Destination mount changed".to_owned()
            }),
            Self::Unknown => Some(if japanese {
                "ファイルシステム種別不明".to_owned()
            } else {
                "Filesystem type unknown".to_owned()
            }),
            Self::SaveUncertain => Some(if japanese {
                "保存結果を確認できません（ローカルへの別名保存を推奨）".to_owned()
            } else {
                "Save outcome uncertain (Save As to local recommended)".to_owned()
            }),
        }
    }

    pub const fn is_network_or_attention(&self) -> bool {
        !matches!(self, Self::Local)
    }

    fn allocated_bytes(&self) -> usize {
        match self {
            Self::NetworkAvailable { mount, .. } => mount.allocated_bytes(),
            _ => 0,
        }
    }
}

#[derive(Clone, Debug)]
struct TrackedMountDoc {
    path: PathBuf,
    status: MountDocStatus,
    baseline: Option<MountIdentity>,
    last_request_id: u64,
    last_updated: Instant,
}

impl TrackedMountDoc {
    fn allocated_bytes(&self) -> usize {
        allocated_size_path(&self.path)
            .saturating_add(self.status.allocated_bytes())
            .saturating_add(
                self.baseline
                    .as_ref()
                    .map_or(0, MountIdentity::allocated_bytes),
            )
    }
}

/// Payload executed on a background worker (never on the GUI thread).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountProbeTask {
    pub request_id: u64,
    pub generation: u64,
    pub path: PathBuf,
    pub expected_baseline: Option<MountIdentity>,
}

/// Result returned by a background mount probe worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountProbeResult {
    pub path: PathBuf,
    pub outcome: Result<MountIdentity, String>,
}

impl MountProbeResult {
    pub fn execute(task: &MountProbeTask, probe: &dyn MountProbe) -> Self {
        #[cfg(feature = "gui-test")]
        mount_test_wait_if_held();
        let target = task.path.parent().unwrap_or(&task.path);
        let outcome = probe.probe_path(target).map_err(|e| e.to_string());
        Self {
            path: task.path.clone(),
            outcome,
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveMountTask {
    request_id: u64,
    generation: u64,
    path: PathBuf,
    expected_baseline: Option<MountIdentity>,
    charge_bytes: usize,
    deadline: Instant,
    timed_out: bool,
    superseded: bool,
}

#[derive(Clone, Debug)]
struct QueuedMountTask {
    request_id: u64,
    generation: u64,
    path: PathBuf,
    expected_baseline: Option<MountIdentity>,
    charge_bytes: usize,
    deadline: Instant,
    superseded: bool,
}

#[derive(Clone, Debug)]
struct FinishingMountTask {
    request_id: u64,
    charge_bytes: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MountSubmitOutcome {
    Started(MountProbeTask),
    Queued { request_id: u64 },
    Deduplicated,
    RejectedLimit,
    RejectedPathTooLong,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MountApplyOutcome {
    Applied,
    TimedOut,
    Superseded,
    StaleGeneration,
    BudgetRejected,
}

#[derive(Clone, Debug)]
pub struct MountFinishOutcome {
    pub request_id: u64,
    pub apply_outcome: MountApplyOutcome,
    pub new_status: Option<MountDocStatus>,
    pub next_task: Option<MountProbeTask>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MountResourceSnapshot {
    pub active: usize,
    pub queued: usize,
    pub finishing: usize,
    pub tracked_docs: usize,
    pub base_bytes: usize,
    pub request_charge_bytes: usize,
    pub reserved_bytes: usize,
    pub peak_reserved_bytes: usize,
    pub actual_data_bytes: usize,
}

/// Bounded asynchronous mount-status manager with fixed-capacity containers.
pub struct MountRuntime {
    generation: u64,
    next_request_id: u64,
    active: Vec<ActiveMountTask>,
    queue: Vec<QueuedMountTask>,
    finishing: Vec<FinishingMountTask>,
    docs: Vec<TrackedMountDoc>,
    peak_reserved_bytes: usize,
    timeout_events: u64,
    /// Shared byte counter updated by linked sidecar sub-budget so `MountRuntime` + sidecar
    /// combined reservations strictly stay within `MOUNT_MAX_MANAGEMENT_BYTES` (4 MiB, B-03).
    sidecar_reserved_bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Default for MountRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl MountRuntime {
    pub fn new() -> Self {
        let mut rt = Self {
            generation: 1,
            next_request_id: 1,
            active: Vec::with_capacity(MOUNT_MAX_ACTIVE_TASKS),
            queue: Vec::with_capacity(MOUNT_MAX_QUEUED_TASKS),
            finishing: Vec::with_capacity(MOUNT_MAX_FINISHING_TASKS),
            docs: Vec::with_capacity(MOUNT_MAX_TRACKED_DOCS),
            peak_reserved_bytes: 0,
            timeout_events: 0,
            sidecar_reserved_bytes: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        rt.peak_reserved_bytes = rt.reserved_bytes();
        rt
    }

    /// Returns the shared atomic counter for linking `BoundedNetworkIoCoordinator` sidecar
    /// reservations into this `MountRuntime`'s 4 MiB management ceiling (Phase 8-6-2B B-03).
    pub fn sidecar_reserved_counter(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        std::sync::Arc::clone(&self.sidecar_reserved_bytes)
    }

    /// Bytes reserved by `MountRuntime` itself (base containers + docs + probe requests),
    /// excluding the linked sidecar sub-budget counter.
    pub fn probe_and_doc_reserved_bytes(&self) -> usize {
        self.base_bytes()
            .saturating_add(self.request_charge_bytes())
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn take_timeout_events(&mut self) -> u64 {
        let n = self.timeout_events;
        self.timeout_events = 0;
        n
    }

    fn find_doc_index(&self, path: &Path) -> Option<usize> {
        self.docs.iter().position(|d| d.path == path)
    }

    pub fn status_for(&self, path: &Path) -> Option<&MountDocStatus> {
        self.find_doc_index(path).map(|i| &self.docs[i].status)
    }

    pub fn baseline_for(&self, path: &Path) -> Option<&MountIdentity> {
        self.find_doc_index(path)
            .and_then(|i| self.docs[i].baseline.as_ref())
    }

    /// Returns the most specific known network `MountIdentity` tracked by `MountRuntime` whose
    /// verified `mount_point` is an ancestor of `path` (zero extra allocation, B-P8-3-R2-01).
    pub fn known_network_mount_for_path(&self, path: &Path) -> Option<&MountIdentity> {
        let mut best: Option<&MountIdentity> = None;
        for doc in &self.docs {
            let candidates = [
                doc.baseline.as_ref(),
                match &doc.status {
                    MountDocStatus::NetworkAvailable { mount, .. } => Some(mount),
                    _ => None,
                },
            ];
            for candidate in candidates.into_iter().flatten() {
                if candidate.is_network()
                    && !candidate.mount_point.as_os_str().is_empty()
                    && path.starts_with(&candidate.mount_point)
                {
                    let replace = best.is_none_or(|b| {
                        candidate.mount_point.as_os_str().len() > b.mount_point.as_os_str().len()
                    });
                    if replace {
                        best = Some(candidate);
                    }
                }
            }
        }
        best
    }

    pub fn last_request_id_for(&self, path: &Path) -> Option<u64> {
        self.find_doc_index(path)
            .map(|i| self.docs[i].last_request_id)
    }

    /// Returns true if `path` is recently verified as `NetworkAvailable` within `cooldown`.
    pub fn is_recently_verified_network(
        &self,
        path: &Path,
        now: Instant,
        cooldown: Duration,
    ) -> bool {
        self.find_doc_index(path).is_some_and(|i| {
            matches!(self.docs[i].status, MountDocStatus::NetworkAvailable { .. })
                && now.saturating_duration_since(self.docs[i].last_updated) < cooldown
        })
    }

    pub fn container_base_bytes(&self) -> usize {
        self.active
            .capacity()
            .saturating_mul(std::mem::size_of::<ActiveMountTask>())
            .saturating_add(
                self.queue
                    .capacity()
                    .saturating_mul(std::mem::size_of::<QueuedMountTask>()),
            )
            .saturating_add(
                self.finishing
                    .capacity()
                    .saturating_mul(std::mem::size_of::<FinishingMountTask>()),
            )
            .saturating_add(
                self.docs
                    .capacity()
                    .saturating_mul(std::mem::size_of::<TrackedMountDoc>()),
            )
    }

    pub fn base_bytes(&self) -> usize {
        let docs_bytes: usize = self.docs.iter().map(TrackedMountDoc::allocated_bytes).sum();
        self.container_base_bytes().saturating_add(docs_bytes)
    }

    pub fn request_charge_bytes(&self) -> usize {
        let active_sum: usize = self.active.iter().map(|t| t.charge_bytes).sum();
        let queue_sum: usize = self.queue.iter().map(|t| t.charge_bytes).sum();
        let finish_sum: usize = self.finishing.iter().map(|t| t.charge_bytes).sum();
        active_sum
            .saturating_add(queue_sum)
            .saturating_add(finish_sum)
    }

    pub fn reserved_bytes(&self) -> usize {
        self.base_bytes()
            .saturating_add(self.request_charge_bytes())
            .saturating_add(
                self.sidecar_reserved_bytes
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
    }

    pub fn actual_data_bytes(&self) -> usize {
        let active_data: usize = self
            .active
            .iter()
            .map(|t| {
                allocated_size_path(&t.path).saturating_add(
                    t.expected_baseline
                        .as_ref()
                        .map_or(0, MountIdentity::allocated_bytes),
                )
            })
            .sum();
        let queue_data: usize = self
            .queue
            .iter()
            .map(|t| {
                allocated_size_path(&t.path).saturating_add(
                    t.expected_baseline
                        .as_ref()
                        .map_or(0, MountIdentity::allocated_bytes),
                )
            })
            .sum();
        self.base_bytes()
            .saturating_add(active_data)
            .saturating_add(queue_data)
    }

    pub fn resource_snapshot(&self) -> MountResourceSnapshot {
        let base_bytes = self.base_bytes();
        let request_charge_bytes = self.request_charge_bytes();
        let reserved_bytes = base_bytes.saturating_add(request_charge_bytes);
        MountResourceSnapshot {
            active: self.active.len(),
            queued: self.queue.len(),
            finishing: self.finishing.len(),
            tracked_docs: self.docs.len(),
            base_bytes,
            request_charge_bytes,
            reserved_bytes,
            peak_reserved_bytes: self.peak_reserved_bytes.max(reserved_bytes),
            actual_data_bytes: self.actual_data_bytes(),
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let active_min = self
            .active
            .iter()
            .filter(|t| !t.timed_out && !t.superseded)
            .map(|t| t.deadline)
            .min();
        let queue_min = self
            .queue
            .iter()
            .filter(|t| !t.superseded)
            .map(|t| t.deadline)
            .min();
        match (active_min, queue_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn update_peak(&mut self) {
        let r = self.reserved_bytes();
        if r > self.peak_reserved_bytes {
            self.peak_reserved_bytes = r;
        }
    }

    #[allow(clippy::ptr_arg)] // measures the buffer the `PathBuf` holds
    fn estimate_request_charge(path: &PathBuf, expected_baseline: Option<&MountIdentity>) -> usize {
        // Conservative bound covering: runtime entry + worker-owned clone + result + transient copies.
        let path_bytes = allocated_size_path(path);
        let base_bytes = expected_baseline.map_or(0, MountIdentity::allocated_bytes);
        MOUNT_REQUEST_OVERHEAD_BYTES
            .saturating_add(path_bytes.saturating_mul(3))
            .saturating_add(base_bytes.saturating_mul(3))
            .saturating_add(MOUNT_RESULT_UPPER_BOUND_BYTES)
    }

    /// Pre-allocation capacity check purely from references BEFORE cloning any `MountIdentity`,
    /// `MountDocStatus`, or `PathBuf` (B-P8-3-R2-02).
    /// Always counts transient old+new coexistence and NEVER subtracts an entry slated for
    /// eviction before it is dropped.
    fn can_admit_doc_bytes(
        &self,
        path: &Path,
        extra_data_bytes: usize,
        needs_new_path_alloc: bool,
    ) -> bool {
        let path_len = path.as_os_str().len();
        if path_len > MAX_MOUNT_POINT_BYTES {
            return false;
        }
        let path_needed = if needs_new_path_alloc {
            allocation_upper_bound(path_len)
        } else {
            0
        };
        let needed_bytes = path_needed.saturating_add(extra_data_bytes);
        self.reserved_bytes().saturating_add(needed_bytes) <= MOUNT_MAX_MANAGEMENT_BYTES
    }

    /// Common pre-allocation budget-checked upsert for `self.docs` (B-P8-3-R1-02 / B-P8-3-R2-02).
    ///
    /// Computes the required reservation purely from references BEFORE allocating
    /// any new `PathBuf` or `TrackedMountDoc`, and ALWAYS includes transient old+new
    /// coexistence (NEVER subtracts an entry slated for eviction before it is dropped).
    fn try_upsert_doc(
        &mut self,
        path: &Path,
        status: MountDocStatus,
        baseline: Option<MountIdentity>,
        last_request_id: u64,
        now: Instant,
    ) -> bool {
        let status_needed = status.allocated_bytes();
        let baseline_needed = baseline.as_ref().map_or(0, MountIdentity::allocated_bytes);
        let extra_data = status_needed.saturating_add(baseline_needed);
        if !self.can_admit_doc_bytes(path, extra_data, true) {
            return false;
        }

        let current_reserved = self.reserved_bytes();
        let existing_idx = self.find_doc_index(path);
        let normalized_path = alloc_normalized_path(path);
        let candidate = TrackedMountDoc {
            path: normalized_path,
            status,
            baseline,
            last_request_id,
            last_updated: now,
        };
        // Double-check actual allocated bytes after normalization while old entry is still live.
        let actual_new_bytes = candidate.allocated_bytes();
        if current_reserved.saturating_add(actual_new_bytes) > MOUNT_MAX_MANAGEMENT_BYTES {
            drop(candidate);
            return false;
        }
        // Track transient coexistence peak before dropping any replaced/evicted entry.
        let coexistence_peak = current_reserved.saturating_add(actual_new_bytes);
        if coexistence_peak > self.peak_reserved_bytes {
            self.peak_reserved_bytes = coexistence_peak;
        }

        if let Some(idx) = existing_idx {
            let old = std::mem::replace(&mut self.docs[idx], candidate);
            drop(old);
        } else {
            if self.docs.len() >= MOUNT_MAX_TRACKED_DOCS {
                if let Some((evict_idx, _)) = self
                    .docs
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, d)| d.last_updated)
                {
                    let evicted = self.docs.remove(evict_idx);
                    drop(evicted);
                } else {
                    drop(candidate);
                    return false;
                }
            }
            self.docs.push(candidate);
        }
        self.update_peak();
        true
    }

    /// Zero-clone upsert for 0-byte statuses (`MountChanged`, `SaveUncertain`, `Unavailable`,
    /// `TimedOut`) that preserves any existing `baseline` in-place without cloning `baseline`
    /// or `PathBuf` (B-P8-3-R2-02).
    fn try_upsert_zero_byte_status_preserving_baseline(
        &mut self,
        path: &Path,
        status: MountDocStatus,
        last_request_id: u64,
        now: Instant,
    ) -> bool {
        debug_assert_eq!(status.allocated_bytes(), 0);
        if let Some(idx) = self.find_doc_index(path) {
            // In-place update: zero new allocations, zero baseline/path clones, strictly <= prior bytes.
            self.docs[idx].status = status;
            self.docs[idx].last_request_id = last_request_id;
            self.docs[idx].last_updated = now;
            self.update_peak();
            return true;
        }
        self.try_upsert_doc(path, status, None, last_request_id, now)
    }

    /// Fail-closed fallback when a NEW direct observation has occurred but cannot be stored
    /// due to the 4 MiB budget (B-P8-3-R1-03):
    /// 1. Always supersedes older in-flight/queued probes for `path` (without freeing active
    ///    reservations early).
    /// 2. Downgrades any existing tracked entry for `path` in-place to `Unavailable` with
    ///    `baseline = None` (zero additional allocation; actually frees memory) so stale
    ///    `NetworkAvailable` is never trusted after a newer observation failed to store.
    fn fail_closed_on_observation_budget_reject(&mut self, path: &Path, now: Instant) {
        self.supersede_path(path);
        if let Some(idx) = self.find_doc_index(path) {
            self.docs[idx].status = MountDocStatus::Unavailable {
                reason: MountChangeReason::Unavailable,
            };
            self.docs[idx].baseline = None;
            self.docs[idx].last_updated = now;
        }
    }

    fn supersede_path(&mut self, path: &Path) {
        for t in &mut self.active {
            if t.path == path {
                t.superseded = true;
            }
        }
        for t in &mut self.queue {
            if t.path == path {
                t.superseded = true;
            }
        }
    }

    /// Submits an asynchronous mount probe for `path`.
    ///
    /// - When `force_recheck` is false and ANY active (including logically timed-out!) or
    ///   queued probe already exists for `path`, returns `Deduplicated` to prevent unbounded
    ///   retries against a stalled worker (B-P8-3-03).
    /// - When `force_recheck` is true, validates capacity, finishing headroom, and budget
    ///   BEFORE superseding any existing valid request so a rejected submission never
    ///   damages an existing request (B-P8-3-03).
    pub fn submit_probe(
        &mut self,
        path: PathBuf,
        expected_baseline: Option<MountIdentity>,
        force_recheck: bool,
        now: Instant,
    ) -> MountSubmitOutcome {
        if path.as_os_str().len() > MAX_MOUNT_POINT_BYTES {
            return MountSubmitOutcome::RejectedPathTooLong;
        }
        // Check raw incoming capacity against budget before normalization (B-P8-3-04).
        let raw_input_charge = Self::estimate_request_charge(&path, expected_baseline.as_ref());
        if self.reserved_bytes().saturating_add(raw_input_charge) > MOUNT_MAX_MANAGEMENT_BYTES {
            return MountSubmitOutcome::RejectedLimit;
        }

        if !force_recheck {
            // Block duplicate submission even when an active worker has logically timed out
            // because the OS worker has not returned yet (B-P8-3-03).
            let already_pending = self.active.iter().any(|t| !t.superseded && t.path == path)
                || self.queue.iter().any(|t| !t.superseded && t.path == path);
            if already_pending {
                return MountSubmitOutcome::Deduplicated;
            }
        }

        // Guarantee finishing headroom: every active task MUST fit into `finishing` upon
        // completion so reservations can NEVER be dropped (B-P8-3-04).
        let can_start_now = self.active.len() < MOUNT_MAX_ACTIVE_TASKS
            && self.active.len().saturating_add(self.finishing.len()) < MOUNT_MAX_FINISHING_TASKS;
        let can_queue = self.queue.len() < MOUNT_MAX_QUEUED_TASKS
            && self
                .active
                .len()
                .saturating_add(self.queue.len())
                .saturating_add(self.finishing.len())
                < MOUNT_MAX_FINISHING_TASKS.saturating_add(MOUNT_MAX_QUEUED_TASKS);

        if !can_start_now && !can_queue {
            return MountSubmitOutcome::RejectedLimit;
        }

        let normalized_path = normalize_path_owned(path);
        let charge = Self::estimate_request_charge(&normalized_path, expected_baseline.as_ref());
        // Include potential doc entry footprint in pre-acceptance budget verification.
        let doc_extra = allocated_size_path(&normalized_path).saturating_add(
            expected_baseline
                .as_ref()
                .map_or(0, MountIdentity::allocated_bytes),
        );
        if self
            .reserved_bytes()
            .saturating_add(charge)
            .saturating_add(doc_extra)
            > MOUNT_MAX_MANAGEMENT_BYTES
        {
            return MountSubmitOutcome::RejectedLimit;
        }

        // Acceptance is now guaranteed: safe to supersede older requests for this path.
        if force_recheck {
            self.supersede_path(&normalized_path);
        }

        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let generation = self.generation;
        let deadline = now + current_mount_timeout();

        let previous_network = self
            .status_for(&normalized_path)
            .is_some_and(MountDocStatus::is_network_or_attention)
            || expected_baseline
                .as_ref()
                .is_some_and(MountIdentity::is_network);

        if can_start_now {
            let task_baseline = expected_baseline.as_ref().map(clone_mount_identity);
            let doc_baseline = expected_baseline.as_ref().map(clone_mount_identity);
            self.active.push(ActiveMountTask {
                request_id,
                generation,
                path: alloc_normalized_path(&normalized_path),
                expected_baseline,
                charge_bytes: charge,
                deadline,
                timed_out: false,
                superseded: false,
            });
            self.set_doc_checking(
                &normalized_path,
                doc_baseline,
                previous_network,
                request_id,
                now,
            );
            self.update_peak();
            MountSubmitOutcome::Started(MountProbeTask {
                request_id,
                generation,
                path: normalized_path,
                expected_baseline: task_baseline,
            })
        } else {
            let doc_baseline = expected_baseline.as_ref().map(clone_mount_identity);
            let q_path = alloc_normalized_path(&normalized_path);
            self.queue.push(QueuedMountTask {
                request_id,
                generation,
                path: q_path,
                expected_baseline,
                charge_bytes: charge,
                deadline,
                superseded: false,
            });
            self.set_doc_checking(
                &normalized_path,
                doc_baseline,
                previous_network,
                request_id,
                now,
            );
            self.update_peak();
            MountSubmitOutcome::Queued { request_id }
        }
    }

    fn set_doc_checking(
        &mut self,
        path: &Path,
        expected_baseline: Option<MountIdentity>,
        previous_network: bool,
        request_id: u64,
        now: Instant,
    ) {
        if let Some(idx) = self.find_doc_index(path) {
            if let Some(new_base) = expected_baseline {
                let extra = new_base.allocated_bytes();
                if self.can_admit_doc_bytes(path, extra, false) {
                    let coexistence_peak = self.reserved_bytes().saturating_add(extra);
                    if coexistence_peak > self.peak_reserved_bytes {
                        self.peak_reserved_bytes = coexistence_peak;
                    }
                    let old_base = self.docs[idx].baseline.replace(new_base);
                    drop(old_base);
                }
            }
            if previous_network {
                self.docs[idx].status = MountDocStatus::Checking {
                    previous_network: true,
                };
            }
            self.docs[idx].last_request_id = request_id;
            self.docs[idx].last_updated = now;
            self.update_peak();
            return;
        }
        let status = if previous_network {
            MountDocStatus::Checking {
                previous_network: true,
            }
        } else {
            MountDocStatus::Local
        };
        let _ = self.try_upsert_doc(path, status, expected_baseline, request_id, now);
    }

    /// Expires overdue active and queued tasks logically.
    /// Active slots and reservations remain held until actual background completion.
    /// Queued tasks retain their reservation until their timeout state update completes.
    /// Only valid, non-superseded requests increment `timeout_events`.
    pub fn expire_overdue_at(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let current_gen = self.generation;
        for idx in 0..self.active.len() {
            let overdue = !self.active[idx].timed_out && self.active[idx].deadline <= now;
            if !overdue {
                continue;
            }
            self.active[idx].timed_out = true;
            let valid = !self.active[idx].superseded && self.active[idx].generation == current_gen;
            if valid {
                let req_id = self.active[idx].request_id;
                if self.apply_timeout_for_active(idx, req_id, now) {
                    self.timeout_events = self.timeout_events.saturating_add(1);
                    changed = true;
                }
            }
        }

        let mut i = 0;
        while i < self.queue.len() {
            if self.queue[i].deadline <= now {
                // Keep queued item's reservation held while applying timeout status (B-P8-3-04).
                let valid = !self.queue[i].superseded && self.queue[i].generation == current_gen;
                if valid {
                    let req_id = self.queue[i].request_id;
                    if self.apply_timeout_for_queue(i, req_id, now) {
                        self.timeout_events = self.timeout_events.saturating_add(1);
                        changed = true;
                    }
                }
                let removed = self.queue.remove(i);
                drop(removed);
            } else {
                i += 1;
            }
        }
        changed
    }

    fn apply_timeout_for_active(
        &mut self,
        active_idx: usize,
        request_id: u64,
        now: Instant,
    ) -> bool {
        let base_reserved = self.reserved_bytes();
        let path = self.active[active_idx].path.as_path();
        Self::apply_timeout_into_docs(
            &mut self.docs,
            &mut self.peak_reserved_bytes,
            base_reserved,
            path,
            request_id,
            now,
        )
    }

    fn apply_timeout_for_queue(&mut self, queue_idx: usize, request_id: u64, now: Instant) -> bool {
        let base_reserved = self.reserved_bytes();
        let path = self.queue[queue_idx].path.as_path();
        Self::apply_timeout_into_docs(
            &mut self.docs,
            &mut self.peak_reserved_bytes,
            base_reserved,
            path,
            request_id,
            now,
        )
    }

    /// Zero-clone timeout status update using split borrows so `expire_overdue_at` and
    /// `start_next_at` never clone `PathBuf` or `baseline` before checking the 4 MiB budget
    /// (B-P8-3-R2-02).
    fn apply_timeout_into_docs(
        docs: &mut Vec<TrackedMountDoc>,
        peak_reserved_bytes: &mut usize,
        current_reserved: usize,
        path: &Path,
        request_id: u64,
        now: Instant,
    ) -> bool {
        if let Some(idx) = docs.iter().position(|d| d.path == path) {
            docs[idx].status = MountDocStatus::TimedOut;
            docs[idx].last_request_id = request_id;
            docs[idx].last_updated = now;
            return true;
        }
        let path_len = path.as_os_str().len();
        if path_len > MAX_MOUNT_POINT_BYTES {
            return false;
        }
        let path_needed = allocation_upper_bound(path_len);
        if current_reserved.saturating_add(path_needed) > MOUNT_MAX_MANAGEMENT_BYTES {
            return false;
        }
        let candidate = TrackedMountDoc {
            path: alloc_normalized_path(path),
            status: MountDocStatus::TimedOut,
            baseline: None,
            last_request_id: request_id,
            last_updated: now,
        };
        let actual_new = candidate.allocated_bytes();
        if current_reserved.saturating_add(actual_new) > MOUNT_MAX_MANAGEMENT_BYTES {
            drop(candidate);
            return false;
        }
        let coexistence_peak = current_reserved.saturating_add(actual_new);
        if coexistence_peak > *peak_reserved_bytes {
            *peak_reserved_bytes = coexistence_peak;
        }
        if docs.len() >= MOUNT_MAX_TRACKED_DOCS {
            if let Some((evict_idx, _)) =
                docs.iter().enumerate().min_by_key(|(_, d)| d.last_updated)
            {
                let evicted = docs.remove(evict_idx);
                drop(evicted);
            } else {
                drop(candidate);
                return false;
            }
        }
        docs.push(candidate);
        true
    }

    fn apply_timeout_status(&mut self, path: &Path, request_id: u64, now: Instant) -> bool {
        self.try_upsert_zero_byte_status_preserving_baseline(
            path,
            MountDocStatus::TimedOut,
            request_id,
            now,
        )
    }

    /// Records completion of an active background probe and moves its reservation into
    /// `finishing` until the caller drops owned results and calls `release_finished`.
    ///
    /// Enforces deadline expiry even if the GUI timer has not fired yet (`now >= task.deadline`),
    /// preventing delayed completions from restoring normal state (B-P8-3-03).
    pub fn finish_at(
        &mut self,
        request_id: u64,
        result: &MountProbeResult,
        now: Instant,
    ) -> Option<MountFinishOutcome> {
        let pos = self
            .active
            .iter()
            .position(|t| t.request_id == request_id)?;
        let task = self.active.remove(pos);

        // `submit_probe` and `start_next_at` guarantee `finishing.len() < MOUNT_MAX_FINISHING_TASKS`.
        debug_assert!(self.finishing.len() < MOUNT_MAX_FINISHING_TASKS);
        self.finishing.push(FinishingMountTask {
            request_id: task.request_id,
            charge_bytes: task.charge_bytes,
        });

        let (apply_outcome, new_status) = if task.generation != self.generation {
            (MountApplyOutcome::StaleGeneration, None)
        } else if task.superseded || task.timed_out {
            (MountApplyOutcome::Superseded, None)
        } else if now >= task.deadline {
            // Timer did not fire before completion arrived, yet deadline already elapsed (B-P8-3-03).
            if self.apply_timeout_status(&task.path, task.request_id, now) {
                self.timeout_events = self.timeout_events.saturating_add(1);
                (MountApplyOutcome::TimedOut, Some(MountDocStatus::TimedOut))
            } else {
                (MountApplyOutcome::BudgetRejected, None)
            }
        } else {
            match self.apply_probe_result(&task, result, now) {
                Some(status) => (MountApplyOutcome::Applied, Some(status)),
                None => (MountApplyOutcome::BudgetRejected, None),
            }
        };

        let next_task = self.start_next_at(now);
        self.update_peak();

        Some(MountFinishOutcome {
            request_id: task.request_id,
            apply_outcome,
            new_status,
            next_task,
        })
    }

    fn apply_probe_result(
        &mut self,
        task: &ActiveMountTask,
        result: &MountProbeResult,
        now: Instant,
    ) -> Option<MountDocStatus> {
        // Phase 1: Inspect purely by reference (ZERO MountIdentity/PathBuf clones!) to determine
        // required coexistence budget before any allocation (B-P8-3-R2-02).
        enum PlannedStatus<'a> {
            Local,
            NetworkAvailable(NetworkProtocol, &'a MountIdentity),
            Unknown,
            MountChanged(MountChangeReason),
            Unavailable,
        }
        enum PlannedBaseline<'a> {
            UseRef(&'a MountIdentity),
            KeepExistingOrNone,
        }

        let planned_status = match &result.outcome {
            Ok(current) => {
                if !current.is_verified() {
                    PlannedStatus::Unknown
                } else if let Some(expected) = &task.expected_baseline {
                    let change = expected.compare_with(current);
                    if change.is_changed() {
                        PlannedStatus::MountChanged(change)
                    } else {
                        match current.kind {
                            MountKind::Local => PlannedStatus::Local,
                            MountKind::Network(proto) => {
                                PlannedStatus::NetworkAvailable(proto, current)
                            }
                            MountKind::Unknown => PlannedStatus::Unknown,
                        }
                    }
                } else {
                    match current.kind {
                        MountKind::Local => PlannedStatus::Local,
                        MountKind::Network(proto) => {
                            PlannedStatus::NetworkAvailable(proto, current)
                        }
                        MountKind::Unknown => PlannedStatus::Unknown,
                    }
                }
            }
            Err(_) => PlannedStatus::Unavailable,
        };

        let planned_baseline = match &result.outcome {
            Ok(current)
                if current.is_verified()
                    && !matches!(planned_status, PlannedStatus::MountChanged(_)) =>
            {
                PlannedBaseline::UseRef(current)
            }
            _ => match task.expected_baseline.as_ref() {
                Some(exp) => PlannedBaseline::UseRef(exp),
                None => PlannedBaseline::KeepExistingOrNone,
            },
        };

        let existing_idx = self.find_doc_index(&task.path);
        let status_bytes = match planned_status {
            PlannedStatus::NetworkAvailable(_, id) => id.allocated_bytes(),
            _ => 0,
        };
        let baseline_bytes = match planned_baseline {
            PlannedBaseline::UseRef(id) => id.allocated_bytes(),
            PlannedBaseline::KeepExistingOrNone => 0,
        };
        // Account for BOTH the stored status AND the returned `MountFinishOutcome.new_status`
        // clone plus any new baseline/path allocation BEFORE performing a single clone.
        let extra_bytes = status_bytes
            .saturating_mul(2)
            .saturating_add(baseline_bytes);
        if !self.can_admit_doc_bytes(&task.path, extra_bytes, existing_idx.is_none()) {
            return None;
        }

        // Phase 2: Budget verified — now safe to materialize clones and update doc state.
        let status_for_doc = match planned_status {
            PlannedStatus::Local => MountDocStatus::Local,
            PlannedStatus::NetworkAvailable(protocol, id) => MountDocStatus::NetworkAvailable {
                protocol,
                mount: clone_mount_identity(id),
            },
            PlannedStatus::Unknown => MountDocStatus::Unknown,
            PlannedStatus::MountChanged(reason) => MountDocStatus::MountChanged { reason },
            PlannedStatus::Unavailable => MountDocStatus::Unavailable {
                reason: MountChangeReason::Unavailable,
            },
        };
        let status_for_return = match planned_status {
            PlannedStatus::Local => MountDocStatus::Local,
            PlannedStatus::NetworkAvailable(protocol, id) => MountDocStatus::NetworkAvailable {
                protocol,
                mount: clone_mount_identity(id),
            },
            PlannedStatus::Unknown => MountDocStatus::Unknown,
            PlannedStatus::MountChanged(reason) => MountDocStatus::MountChanged { reason },
            PlannedStatus::Unavailable => MountDocStatus::Unavailable {
                reason: MountChangeReason::Unavailable,
            },
        };

        if let Some(idx) = existing_idx {
            let new_base = match planned_baseline {
                PlannedBaseline::UseRef(id) => Some(clone_mount_identity(id)),
                PlannedBaseline::KeepExistingOrNone => None,
            };
            // Include BOTH stored status (`status_for_doc`) AND simultaneously live returned
            // status (`status_for_return`) plus `new_base` in the transient coexistence peak
            // before dropping replaced entries (N-P8-3-R3-01).
            let coexistence_peak = self
                .reserved_bytes()
                .saturating_add(status_for_doc.allocated_bytes())
                .saturating_add(status_for_return.allocated_bytes())
                .saturating_add(new_base.as_ref().map_or(0, MountIdentity::allocated_bytes));
            if coexistence_peak > self.peak_reserved_bytes {
                self.peak_reserved_bytes = coexistence_peak;
            }
            let old_status = std::mem::replace(&mut self.docs[idx].status, status_for_doc);
            drop(old_status);
            if let Some(nb) = new_base {
                let old_base = self.docs[idx].baseline.replace(nb);
                drop(old_base);
            }
            self.docs[idx].last_request_id = task.request_id;
            self.docs[idx].last_updated = now;
            self.update_peak();
            Some(status_for_return)
        } else {
            let baseline = match planned_baseline {
                PlannedBaseline::UseRef(id) => Some(clone_mount_identity(id)),
                PlannedBaseline::KeepExistingOrNone => None,
            };
            let before_reserved = self.reserved_bytes();
            let return_bytes = status_for_return.allocated_bytes();
            if self.try_upsert_doc(&task.path, status_for_doc, baseline, task.request_id, now) {
                if let Some(new_idx) = self.find_doc_index(&task.path) {
                    let coexistence_peak = before_reserved
                        .saturating_add(self.docs[new_idx].allocated_bytes())
                        .saturating_add(return_bytes);
                    if coexistence_peak > self.peak_reserved_bytes {
                        self.peak_reserved_bytes = coexistence_peak;
                    }
                }
                Some(status_for_return)
            } else {
                None
            }
        }
    }

    fn start_next_at(&mut self, now: Instant) -> Option<MountProbeTask> {
        let current_gen = self.generation;
        while self.active.len() < MOUNT_MAX_ACTIVE_TASKS
            && self.active.len().saturating_add(self.finishing.len()) < MOUNT_MAX_FINISHING_TASKS
            && !self.queue.is_empty()
        {
            if self.queue[0].superseded || self.queue[0].generation != current_gen {
                let dropped = self.queue.remove(0);
                drop(dropped);
                continue;
            }
            if self.queue[0].deadline <= now {
                // Keep queued reservation held while applying timeout status (B-P8-3-04).
                let req_id = self.queue[0].request_id;
                if self.apply_timeout_for_queue(0, req_id, now) {
                    self.timeout_events = self.timeout_events.saturating_add(1);
                }
                let expired = self.queue.remove(0);
                drop(expired);
                continue;
            }
            let queued = self.queue.remove(0);
            let out = MountProbeTask {
                request_id: queued.request_id,
                generation: queued.generation,
                path: alloc_normalized_path(&queued.path),
                expected_baseline: queued.expected_baseline.as_ref().map(clone_mount_identity),
            };
            self.active.push(ActiveMountTask {
                request_id: queued.request_id,
                generation: queued.generation,
                path: queued.path,
                expected_baseline: queued.expected_baseline,
                charge_bytes: queued.charge_bytes,
                deadline: queued.deadline,
                timed_out: false,
                superseded: false,
            });
            return Some(out);
        }
        None
    }

    /// Releases the reservation held in `finishing` strictly after the caller has dropped
    /// all owned task results. Safe against unknown or duplicate request IDs.
    pub fn release_finished(&mut self, request_id: u64) -> bool {
        if let Some(pos) = self
            .finishing
            .iter()
            .position(|f| f.request_id == request_id)
        {
            self.finishing.remove(pos);
            true
        } else {
            false
        }
    }

    /// Records a verified baseline mount identity directly (e.g., from `LoadedFile::open`
    /// which already ran off the GUI thread) without adding any GUI-thread I/O.
    /// Pre-checks the 4 MiB budget purely from references BEFORE cloning `identity` or allocating
    /// a `PathBuf` (B-P8-3-R2-02). Supersedes any older in-flight/queued probes for `path` even if
    /// budget prevents storing the new entry, and never leaves a stale `Available` state behind
    /// (B-P8-3-R1-03).
    pub fn record_observed(&mut self, path: &Path, identity: MountIdentity, now: Instant) -> bool {
        let status_needed = status_bytes_for_identity(&identity);
        let baseline_needed = if identity.is_verified() {
            identity.allocated_bytes()
        } else {
            0
        };
        if !self.can_admit_doc_bytes(path, status_needed.saturating_add(baseline_needed), true) {
            self.fail_closed_on_observation_budget_reject(path, now);
            return false;
        }
        let status = status_from_identity(&identity);
        let baseline = if identity.is_verified() {
            Some(identity)
        } else {
            None
        };
        if self.try_upsert_doc(path, status, baseline, 0, now) {
            self.supersede_path(path);
            true
        } else {
            self.fail_closed_on_observation_budget_reject(path, now);
            false
        }
    }

    pub fn mark_mount_changed(
        &mut self,
        path: &Path,
        reason: MountChangeReason,
        now: Instant,
    ) -> bool {
        if self.try_upsert_zero_byte_status_preserving_baseline(
            path,
            MountDocStatus::MountChanged { reason },
            0,
            now,
        ) {
            self.supersede_path(path);
            true
        } else {
            self.fail_closed_on_observation_budget_reject(path, now);
            false
        }
    }

    pub fn mark_save_uncertain(&mut self, path: &Path, now: Instant) -> bool {
        if self.try_upsert_zero_byte_status_preserving_baseline(
            path,
            MountDocStatus::SaveUncertain,
            0,
            now,
        ) {
            self.supersede_path(path);
            true
        } else {
            self.fail_closed_on_observation_budget_reject(path, now);
            false
        }
    }

    pub fn mark_unavailable(&mut self, path: &Path, now: Instant) -> bool {
        if self.try_upsert_zero_byte_status_preserving_baseline(
            path,
            MountDocStatus::Unavailable {
                reason: MountChangeReason::Unavailable,
            },
            0,
            now,
        ) {
            self.supersede_path(path);
            true
        } else {
            self.fail_closed_on_observation_budget_reject(path, now);
            false
        }
    }

    /// Invalidates all in-flight and queued requests (logical cancellation).
    /// Active slots and reservations remain held until actual worker completion.
    pub fn invalidate_all(&mut self) {
        self.generation = self.generation.saturating_add(1);
        for t in &mut self.active {
            t.superseded = true;
        }
        self.queue.clear();
    }

    pub fn remove_doc(&mut self, path: &Path) {
        if let Some(idx) = self.find_doc_index(path) {
            self.docs.remove(idx);
        }
        self.supersede_path(path);
        self.queue.retain(|t| t.path != path);
    }

    pub fn format_notice_for_status(status: &MountDocStatus, japanese: bool) -> Option<String> {
        let _ = allocated_size_str;
        match status {
            MountDocStatus::MountChanged { reason } => Some(if japanese {
                format!("{}。ローカルへの別名保存を推奨します", reason.message(true))
            } else {
                format!(
                    "{}. Save As to a local path is recommended",
                    reason.message(false)
                )
            }),
            MountDocStatus::SaveUncertain => Some(if japanese {
                "保存結果を確認できません。未保存内容と復旧候補を保持しています。ローカルへの別名保存を推奨します".to_owned()
            } else {
                "Save outcome uncertain. Unsaved edits and recovery data are preserved; Save As to a local path is recommended".to_owned()
            }),
            MountDocStatus::Unavailable { .. } => Some(if japanese {
                "ネットワーク共有を利用できません。未保存内容は保持されています".to_owned()
            } else {
                "Network share unavailable. Unsaved edits are preserved".to_owned()
            }),
            MountDocStatus::TimedOut => Some(if japanese {
                "ネットワーク共有から応答がありません（ローカル編集は継続できます）".to_owned()
            } else {
                "Network share is not responding (local editing remains available)".to_owned()
            }),
            _ => None,
        }
    }
}

fn status_from_identity(identity: &MountIdentity) -> MountDocStatus {
    match identity.kind {
        MountKind::Local if identity.is_verified() => MountDocStatus::Local,
        MountKind::Network(protocol) if identity.is_verified() => {
            MountDocStatus::NetworkAvailable {
                protocol,
                mount: clone_mount_identity(identity),
            }
        }
        _ => MountDocStatus::Unknown,
    }
}

// =========================================================================
// Phase 8-6-2B (B-01 / B-03): Sidecar Sub-Budget & Network Save Coordinator
// =========================================================================

/// Dedicated sub-budget carved out of MountRuntime's 4 MiB ceiling for asynchronous outline
/// sidecar saves (2 MiB / active 1 / finishing 4, single sidecar cap 1 MiB) so stalled SMB
/// sidecar saves can NEVER starve mount-probe observations for unrelated tabs (B-03).
pub const MOUNT_SIDECAR_SUB_BUDGET_BYTES: usize = 2 * 1024 * 1024;
pub const MOUNT_SIDECAR_SINGLE_CAP_BYTES: usize = 1024 * 1024;
pub const MOUNT_SIDECAR_MAX_ACTIVE: usize = 1;
pub const MOUNT_SIDECAR_MAX_FINISHING: usize = 4;

/// Bounded execution slots for network body saves (isolated from local APFS saves so local
/// edits/saves ALWAYS proceed even when every network worker is stalled in kernel SMB I/O).
pub const NETWORK_BODY_SAVE_MAX_ACTIVE: usize = 2;
pub const NETWORK_BODY_SAVE_MAX_FINISHING: usize = 8;
/// Phase 8-6-2B-R5 Owner-approved network body-save budget: single-save cap and the
/// process-wide total are both 256 MiB (active 2 / finishing 8 slots unchanged). The earlier
/// provisional 160 MiB total / 128 MiB single figures are removed. This caps the *additional*
/// bytes a save may reserve on top of already-resident document state; it is not a pre-allocation.
pub const NETWORK_BODY_SAVE_SINGLE_CAP_BYTES: usize = 256 * 1024 * 1024;
pub const NETWORK_BODY_SAVE_TOTAL_BUDGET_BYTES: usize = 256 * 1024 * 1024;
/// Fixed admission reservation taken at save start, before the worker computes the exact save
/// length. The exact reservation computed by the worker already includes this 256 KiB fixed
/// component (bounded streaming buffers), so the worker grows by the difference only and the
/// fixed amount is never double-counted.
pub const NETWORK_SAVE_INITIAL_RESERVATION_BYTES: usize = 256 * 1024;
/// Logical timeout for network body/sidecar saves before detaching GUI wait state while
/// keeping destination reservation, memory budget, and finishing slot alive until worker exit.
pub const NETWORK_SAVE_LOGICAL_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(feature = "gui-test")]
static NETWORK_SAVE_TIMEOUT_OVERRIDE_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Effective logical timeout (production: exactly 5 s; gui-test may shorten it deterministically).
/// Phase 8-6-2C-2-R1 (Work R1-F): size-aware bounded logical timeout for network
/// body saves. The window covers preparation (estimate/SHA/backup/journal) plus the
/// network write/sync/verify stages, so the allowance grows with the encoded size at
/// a conservative 4 MiB/s and is capped at 120s; progress stalls are still bounded by
/// the cap, and the GUI detach/CAS semantics are unchanged. The 5s base preserves the
/// previous behaviour for small documents. This governs only when the GUI stops
/// waiting (detach + cancel-before-publish race); it never extends the 5s normal
/// quit contract, worker reservations, or runtime budgets.
pub fn network_save_logical_timeout_for_size(encoded_bytes: u64) -> Duration {
    #[cfg(feature = "gui-test")]
    {
        let ms = NETWORK_SAVE_TIMEOUT_OVERRIDE_MS.load(std::sync::atomic::Ordering::SeqCst);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
        if let Ok(raw) = std::env::var("MOMIJI_SMB_SAVE_TIMEOUT_MS")
            && let Ok(ms) = raw.parse::<u64>()
            && ms > 0
        {
            return Duration::from_millis(ms);
        }
    }
    const BYTES_PER_SECOND: u64 = 4 * 1024 * 1024;
    let allowance_secs = encoded_bytes / BYTES_PER_SECOND;
    let total_secs = 5u64.saturating_add(allowance_secs).min(120);
    Duration::from_secs(total_secs)
}

pub fn network_save_logical_timeout() -> Duration {
    #[cfg(feature = "gui-test")]
    {
        let ms = NETWORK_SAVE_TIMEOUT_OVERRIDE_MS.load(std::sync::atomic::Ordering::SeqCst);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
        // Externally launched gui-test binaries (real-SMB GUI verification) cannot call
        // the in-process setter; allow an env override in test builds only. The
        // production 5s logical timeout is unchanged (see 2C-2 performance doc).
        if let Ok(raw) = std::env::var("MOMIJI_SMB_SAVE_TIMEOUT_MS")
            && let Ok(ms) = raw.parse::<u64>()
            && ms > 0
        {
            return Duration::from_millis(ms);
        }
    }
    NETWORK_SAVE_LOGICAL_TIMEOUT
}

#[cfg(feature = "gui-test")]
pub fn set_network_save_test_timeout(timeout: Option<Duration>) {
    let ms = timeout
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1))
        .unwrap_or(0);
    NETWORK_SAVE_TIMEOUT_OVERRIDE_MS.store(ms, std::sync::atomic::Ordering::SeqCst);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkSlotReject {
    BudgetExceeded,
    ActiveLimitReached,
    FinishingLimitReached,
}

/// Spawns blocking filesystem work on a dedicated OS thread instead of the GPUI background
/// executor, so a stalled network (SMB) syscall can NEVER occupy a thread that GUI-owned
/// background work (local saves, recovery writes, tab switching) depends on (Phase 8-6-2B-R1 B-03).
///
/// Callers MUST already hold a bounded lease (`BoundedIoLease` / `SaveReservationGuard`) so the
/// number of live dedicated threads is bounded by the coordinator's finishing limit. This helper
/// never joins synchronously from the GUI thread and creates no unbounded queue.
pub fn spawn_dedicated_blocking_io<F>(f: F) -> std::io::Result<()>
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .name("momiji-blocking-io".into())
        .spawn(f)
        .map(|_handle| ())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundedIoSnapshot {
    pub active: usize,
    pub finishing: usize,
    pub reserved_bytes: usize,
    pub peak_reserved_bytes: usize,
    pub budget_bytes: usize,
    pub single_cap_bytes: usize,
}

struct BoundedSlotEntry {
    id: u64,
    bytes: usize,
    timed_out: bool,
    cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct BoundedIoState {
    next_id: u64,
    max_active: usize,
    max_finishing: usize,
    max_budget_bytes: usize,
    single_cap_bytes: Option<usize>,
    entries: Vec<BoundedSlotEntry>,
    reserved_bytes: usize,
    peak_reserved_bytes: usize,
    linked_counter: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
}

/// Shared bounded coordinator used both for the MountRuntime sidecar sub-budget
/// (2 MiB / active 1 / finishing 4) and for network body saves (active 2 / finishing 8).
///
/// Safety invariants (Phase 8-6-2B B-01 / B-03):
/// 1. Budget and slot limits are verified BEFORE allocating or copying payload buffers.
/// 2. Logical timeout moves a lease from `active` to `finishing` and sets `cancel_flag = true`,
///    but NEVER releases memory reservation or `finishing` slot early.
/// 3. Memory and slot are released EXACTLY ONCE when [`BoundedIoLease`] is dropped by the
///    actual background worker after exiting kernel I/O.
pub struct BoundedNetworkIoCoordinator {
    inner: std::sync::Arc<std::sync::Mutex<BoundedIoState>>,
}

impl Clone for BoundedNetworkIoCoordinator {
    fn clone(&self) -> Self {
        Self {
            inner: std::sync::Arc::clone(&self.inner),
        }
    }
}

pub struct BoundedIoLease {
    id: u64,
    cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    state: std::sync::Arc<std::sync::Mutex<BoundedIoState>>,
}

impl BoundedIoLease {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn cancel_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.cancel_flag)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Grows this lease's reserved bytes after the real worker has computed the exact bounded
    /// save footprint (Phase 8-6-2B-R4 E-02/E-03). The active/finishing slot was already reserved
    /// before the worker started; this only commits memory, so the GUI thread never has to run the
    /// document-sized length scan itself. Fails closed if the single-save cap, total budget, or a
    /// logical timeout would be exceeded.
    pub fn try_grow(&self, additional: usize) -> Result<(), NetworkSlotReject> {
        if additional == 0 {
            return Ok(());
        }
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(pos) = g.entries.iter().position(|entry| entry.id == self.id) else {
            return Err(NetworkSlotReject::BudgetExceeded);
        };
        if g.entries[pos].timed_out {
            return Err(NetworkSlotReject::BudgetExceeded);
        }
        let new_bytes = g.entries[pos].bytes.saturating_add(additional);
        if let Some(cap) = g.single_cap_bytes
            && new_bytes > cap
        {
            return Err(NetworkSlotReject::BudgetExceeded);
        }
        let next_reserved = g.reserved_bytes.saturating_add(additional);
        if next_reserved > g.max_budget_bytes {
            return Err(NetworkSlotReject::BudgetExceeded);
        }
        g.entries[pos].bytes = new_bytes;
        g.reserved_bytes = next_reserved;
        if let Some(counter) = &g.linked_counter {
            counter.store(g.reserved_bytes, std::sync::atomic::Ordering::SeqCst);
        }
        if g.reserved_bytes > g.peak_reserved_bytes {
            g.peak_reserved_bytes = g.reserved_bytes;
        }
        Ok(())
    }

    /// Current bytes held by this lease (0 if the entry is gone). Used by the save worker to
    /// grow by the exact difference only.
    pub fn reserved_bytes(&self) -> usize {
        let g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        g.entries
            .iter()
            .find(|entry| entry.id == self.id)
            .map_or(0, |entry| entry.bytes)
    }

    /// Grows this lease so its total reservation becomes `total_bytes`, reserving only the
    /// difference. Phase 8-6-2B-R5 R4-01: admission already reserved the fixed 256 KiB initial
    /// amount and the worker's exact reservation includes that same fixed component, so growing
    /// by the full exact amount would double-count it. A `total_bytes` at or below the current
    /// reservation is a no-op (the lease never shrinks mid-save). Fails closed exactly like
    /// [`Self::try_grow`]: single-save cap, total budget, or logical timeout.
    pub fn try_grow_to(&self, total_bytes: usize) -> Result<(), NetworkSlotReject> {
        let current = self.reserved_bytes();
        if total_bytes <= current {
            return Ok(());
        }
        self.try_grow(total_bytes.saturating_sub(current))
    }
}

impl Drop for BoundedIoLease {
    fn drop(&mut self) {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = g.entries.iter().position(|e| e.id == self.id) {
            let removed = g.entries.remove(pos);
            g.reserved_bytes = g.reserved_bytes.saturating_sub(removed.bytes);
            if let Some(counter) = &g.linked_counter {
                counter.store(g.reserved_bytes, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
}

impl BoundedNetworkIoCoordinator {
    pub fn new(
        max_active: usize,
        max_finishing: usize,
        max_budget_bytes: usize,
        single_cap_bytes: Option<usize>,
    ) -> Self {
        Self::new_with_counter(
            max_active,
            max_finishing,
            max_budget_bytes,
            single_cap_bytes,
            None,
        )
    }

    fn new_with_counter(
        max_active: usize,
        max_finishing: usize,
        max_budget_bytes: usize,
        single_cap_bytes: Option<usize>,
        linked_counter: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    ) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(BoundedIoState {
                next_id: 1,
                max_active,
                max_finishing,
                max_budget_bytes,
                single_cap_bytes,
                entries: Vec::new(),
                reserved_bytes: 0,
                peak_reserved_bytes: 0,
                linked_counter,
            })),
        }
    }

    /// MountRuntime sidecar save sub-budget (2 MiB / active 1 / finishing 4, single cap 1 MiB).
    pub fn new_sidecar_sub_budget() -> Self {
        Self::new(
            MOUNT_SIDECAR_MAX_ACTIVE,
            MOUNT_SIDECAR_MAX_FINISHING,
            MOUNT_SIDECAR_SUB_BUDGET_BYTES,
            Some(MOUNT_SIDECAR_SINGLE_CAP_BYTES),
        )
    }

    /// MountRuntime sidecar save sub-budget linked to `MountRuntime::sidecar_reserved_counter()`
    /// so combined `MountRuntime` + sidecar reservations strictly stay within 4 MiB (B-03).
    pub fn new_sidecar_sub_budget_linked(
        linked_counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self::new_with_counter(
            MOUNT_SIDECAR_MAX_ACTIVE,
            MOUNT_SIDECAR_MAX_FINISHING,
            MOUNT_SIDECAR_SUB_BUDGET_BYTES,
            Some(MOUNT_SIDECAR_SINGLE_CAP_BYTES),
            Some(linked_counter),
        )
    }

    /// Network body save coordinator (active 2 / finishing 8, single-save cap and total budget
    /// both 256 MiB per the Phase 8-6-2B-R5 Owner-approved performance/runtime contract).
    pub fn new_network_body_save() -> Self {
        Self::new(
            NETWORK_BODY_SAVE_MAX_ACTIVE,
            NETWORK_BODY_SAVE_MAX_FINISHING,
            NETWORK_BODY_SAVE_TOTAL_BUDGET_BYTES,
            Some(NETWORK_BODY_SAVE_SINGLE_CAP_BYTES),
        )
    }

    pub fn try_acquire(&self, estimated_bytes: usize) -> Result<BoundedIoLease, NetworkSlotReject> {
        self.try_acquire_within_total(estimated_bytes, 0, usize::MAX)
    }

    /// Acquires a bounded I/O lease while also enforcing a combined total ceiling alongside a
    /// sibling runtime's current reservation (e.g., `MountRuntime` probes + sidecar <= 4 MiB).
    pub fn try_acquire_within_total(
        &self,
        estimated_bytes: usize,
        sibling_used_bytes: usize,
        total_ceiling_bytes: usize,
    ) -> Result<BoundedIoLease, NetworkSlotReject> {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cap) = g.single_cap_bytes
            && estimated_bytes > cap
        {
            return Err(NetworkSlotReject::BudgetExceeded);
        }
        let active_count = g.entries.iter().filter(|e| !e.timed_out).count();
        let total_count = g.entries.len();
        if active_count >= g.max_active {
            return Err(NetworkSlotReject::ActiveLimitReached);
        }
        if total_count >= g.max_finishing {
            return Err(NetworkSlotReject::FinishingLimitReached);
        }
        let next_reserved = g.reserved_bytes.saturating_add(estimated_bytes);
        if next_reserved > g.max_budget_bytes
            || sibling_used_bytes.saturating_add(next_reserved) > total_ceiling_bytes
        {
            return Err(NetworkSlotReject::BudgetExceeded);
        }
        let id = g.next_id;
        g.next_id = g.next_id.saturating_add(1);
        let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        g.entries.push(BoundedSlotEntry {
            id,
            bytes: estimated_bytes,
            timed_out: false,
            cancel_flag: std::sync::Arc::clone(&cancel_flag),
        });
        g.reserved_bytes = next_reserved;
        if let Some(counter) = &g.linked_counter {
            counter.store(g.reserved_bytes, std::sync::atomic::Ordering::SeqCst);
        }
        if g.reserved_bytes > g.peak_reserved_bytes {
            g.peak_reserved_bytes = g.reserved_bytes;
        }
        Ok(BoundedIoLease {
            id,
            cancel_flag,
            state: std::sync::Arc::clone(&self.inner),
        })
    }

    /// Marks lease `id` as logically timed out: transitions it from `active` to `finishing` and
    /// sets `cancel_flag = true`, while retaining memory reservation and `finishing` slot until
    /// the real worker drops the lease.
    pub fn mark_logical_timeout(&self, id: u64) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = g.entries.iter_mut().find(|e| e.id == id) {
            entry.timed_out = true;
            entry
                .cancel_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return true;
        }
        false
    }

    /// Signals cancellation to all in-flight leases (e.g. on `request_quit`).
    /// Never releases memory or finishing slots prematurely.
    pub fn cancel_all(&self) {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in &g.entries {
            entry
                .cancel_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn snapshot(&self) -> BoundedIoSnapshot {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let active = g.entries.iter().filter(|e| !e.timed_out).count();
        let finishing = g.entries.iter().filter(|e| e.timed_out).count();
        BoundedIoSnapshot {
            active,
            finishing,
            reserved_bytes: g.reserved_bytes,
            peak_reserved_bytes: g.peak_reserved_bytes,
            budget_bytes: g.max_budget_bytes,
            single_cap_bytes: g.single_cap_bytes.unwrap_or(usize::MAX),
        }
    }
}

#[cfg(test)]
mod r3_budget_tests {
    use super::*;
    use std::sync::Mutex;

    static METRICS_LOCK: Mutex<()> = Mutex::new(());

    fn make_large_smb_id(tag: usize, source_bytes: usize) -> MountIdentity {
        let mut src = String::with_capacity(source_bytes);
        src.push_str("smb://nas.example/");
        let pad = source_bytes.saturating_sub(src.len());
        for _ in 0..pad {
            src.push('x');
        }
        let mut id = MountIdentity::new(
            MountKind::Network(NetworkProtocol::Smb),
            "smbfs",
            PathBuf::from(format!("/Volumes/Share-{tag}")),
            "smb://nas.example/init",
            [90, tag as i32],
            0,
        );
        // Set exact heap-allocated capacity directly for deterministic 4 MiB boundary testing.
        id.mount_source = src;
        id
    }

    #[test]
    fn r1_timeout_scales_with_size_and_is_capped() {
        use std::time::Duration;
        assert_eq!(
            network_save_logical_timeout_for_size(0),
            Duration::from_secs(5)
        );
        assert_eq!(
            network_save_logical_timeout_for_size(1024 * 1024),
            Duration::from_secs(5)
        );
        assert_eq!(
            network_save_logical_timeout_for_size(16 * 1024 * 1024),
            Duration::from_secs(9)
        );
        assert_eq!(
            network_save_logical_timeout_for_size(32 * 1024 * 1024),
            Duration::from_secs(13)
        );
        assert_eq!(
            network_save_logical_timeout_for_size(128 * 1024 * 1024),
            Duration::from_secs(37)
        );
        assert_eq!(
            network_save_logical_timeout_for_size(64 * 1024 * 1024),
            Duration::from_secs(21)
        );
        assert_eq!(
            network_save_logical_timeout_for_size(1024 * 1024 * 1024),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn r3_b02_zero_clone_before_budget_reject_and_all_nine_boundary_cases() {
        let _guard = METRICS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();

        // Fill a MountRuntime close to the 4 MiB ceiling with 63 docs (~60 KiB each * 2 copies ≈ 3.8 MiB).
        let mut rt = MountRuntime::new();
        let entry_src_bytes = 30 * 1024;
        for i in 0..63 {
            let p = PathBuf::from(format!("/Volumes/Share-{i}/doc.txt"));
            let id = make_large_smb_id(i, entry_src_bytes);
            assert!(
                rt.record_observed(&p, id, now + Duration::from_millis(i as u64)),
                "doc {i} should fit"
            );
        }
        assert!(rt.reserved_bytes() <= MOUNT_MAX_MANAGEMENT_BYTES);

        // Case 1: Direct observation (`record_observed`) exceeding remaining 4 MiB budget MUST
        // reject with ZERO MountIdentity clones and ZERO PathBuf allocations.
        let remaining = MOUNT_MAX_MANAGEMENT_BYTES.saturating_sub(rt.reserved_bytes());
        let oversize_id = make_large_smb_id(999, remaining + 8192);
        let p_reject = PathBuf::from("/Volumes/Share-0/doc.txt");
        // Submit an active probe first so we also verify Case 7 (old probe superseded & downgraded).
        let small_id = MountIdentity::new(
            MountKind::Network(NetworkProtocol::Smb),
            "smbfs",
            PathBuf::from("/Volumes/Share-0"),
            "smb://nas.example/s0",
            [90, 0],
            0,
        );
        let active_task = match rt.submit_probe(
            p_reject.clone(),
            Some(small_id.clone()),
            false,
            now + Duration::from_secs(1),
        ) {
            MountSubmitOutcome::Started(t) => t,
            other => panic!("expected Started, got {other:?}"),
        };

        reset_mount_runtime_alloc_metrics();
        let ok = rt.record_observed(&p_reject, oversize_id, now + Duration::from_secs(2));
        assert!(!ok, "oversized record_observed must be rejected");
        assert_eq!(
            mount_runtime_identity_clone_count(),
            0,
            "ZERO MountIdentity clones allowed on budget-rejected record_observed"
        );
        assert_eq!(
            mount_runtime_path_alloc_count(),
            0,
            "ZERO PathBuf allocations allowed on budget-rejected record_observed"
        );
        // Case 7: Stale Available downgraded to Unavailable and old active probe superseded.
        assert!(matches!(
            rt.status_for(&p_reject),
            Some(MountDocStatus::Unavailable { .. })
        ));
        let late_res = MountProbeResult {
            path: p_reject.clone(),
            outcome: Ok(small_id),
        };
        let fin = rt
            .finish_at(
                active_task.request_id,
                &late_res,
                now + Duration::from_secs(3),
            )
            .expect("finish_at");
        assert_eq!(fin.apply_outcome, MountApplyOutcome::Superseded);
        assert!(matches!(
            rt.status_for(&p_reject),
            Some(MountDocStatus::Unavailable { .. })
        ));
        // Case 6: Reservation remains held in finishing until explicit release_finished.
        assert_eq!(rt.resource_snapshot().finishing, 1);
        assert!(rt.resource_snapshot().request_charge_bytes > 0);
        assert!(rt.release_finished(active_task.request_id));
        assert_eq!(rt.resource_snapshot().request_charge_bytes, 0);

        // Case 2: Updating an existing tracked doc with `mark_mount_changed` / `mark_save_uncertain`
        // / `mark_unavailable` preserves baseline IN-PLACE with ZERO clones and ZERO path allocs.
        let existing_p = PathBuf::from("/Volumes/Share-1/doc.txt");
        assert!(rt.baseline_for(&existing_p).is_some());
        reset_mount_runtime_alloc_metrics();
        assert!(rt.mark_mount_changed(
            &existing_p,
            MountChangeReason::ShareReplaced,
            now + Duration::from_secs(4)
        ));
        assert!(rt.mark_save_uncertain(&existing_p, now + Duration::from_secs(5)));
        assert!(rt.mark_unavailable(&existing_p, now + Duration::from_secs(6)));
        assert_eq!(mount_runtime_identity_clone_count(), 0);
        assert_eq!(mount_runtime_path_alloc_count(), 0);
        assert!(
            rt.baseline_for(&existing_p).is_some(),
            "baseline must be preserved without cloning"
        );

        // Case 3: 64 docs full; new entry exceeds 4 MiB during transient old+new coexistence
        // (even though evicting an old entry would have freed enough space). MUST reject BEFORE
        // allocating PathBuf or cloning MountIdentity.
        let mut rt64 = MountRuntime::new();
        for i in 0..MOUNT_MAX_TRACKED_DOCS {
            let p = PathBuf::from(format!("/Volumes/Full-{i}/doc.txt"));
            let id = make_large_smb_id(i, 28 * 1024);
            assert!(rt64.record_observed(&p, id, now + Duration::from_millis(i as u64)));
        }
        assert_eq!(
            rt64.resource_snapshot().tracked_docs,
            MOUNT_MAX_TRACKED_DOCS
        );
        let rem64 = MOUNT_MAX_MANAGEMENT_BYTES.saturating_sub(rt64.reserved_bytes());
        let id_65 = make_large_smb_id(65, (rem64 / 2) + 4096);
        let p_65 = PathBuf::from("/Volumes/Full-65/doc.txt");
        reset_mount_runtime_alloc_metrics();
        assert!(
            !rt64.record_observed(&p_65, id_65, now + Duration::from_secs(10)),
            "65th doc exceeding coexistence budget must be rejected before eviction"
        );
        assert_eq!(mount_runtime_identity_clone_count(), 0);
        assert_eq!(mount_runtime_path_alloc_count(), 0);
        assert!(rt64.resource_snapshot().peak_reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES);

        // Case 5 & 8 & 9: Timeout status update (zero clone/path alloc for existing doc),
        // rejected force_recheck preserves valid active request, and final request charge == 0 B.
        let mut rt_to = MountRuntime::new();
        let p_to = PathBuf::from("/Volumes/NasTO/doc.txt");
        let id_to = make_large_smb_id(1, 1024);
        assert!(rt_to.record_observed(&p_to, id_to.clone(), now));
        let t_valid = match rt_to.submit_probe(p_to.clone(), Some(id_to.clone()), false, now) {
            MountSubmitOutcome::Started(t) => t,
            other => panic!("expected Started, got {other:?}"),
        };
        // Case 8: force_recheck with huge baseline rejected by budget MUST NOT supersede `t_valid`.
        let huge_base = make_large_smb_id(2, MOUNT_MAX_MANAGEMENT_BYTES);
        let rej = rt_to.submit_probe(
            p_to.clone(),
            Some(huge_base),
            true,
            now + Duration::from_millis(10),
        );
        assert_eq!(rej, MountSubmitOutcome::RejectedLimit);

        // Case 5: Expire overdue active task -> zero identity clones, zero path allocs.
        reset_mount_runtime_alloc_metrics();
        assert!(rt_to.expire_overdue_at(now + Duration::from_secs(10)));
        assert_eq!(mount_runtime_identity_clone_count(), 0);
        assert_eq!(mount_runtime_path_alloc_count(), 0);
        assert_eq!(rt_to.status_for(&p_to), Some(&MountDocStatus::TimedOut));
        assert!(rt_to.baseline_for(&p_to).is_some());

        // Case 9: Finish & release -> request_charge_bytes returns strictly to 0 B.
        let res_to = MountProbeResult {
            path: p_to,
            outcome: Ok(id_to),
        };
        let fin_to = rt_to
            .finish_at(t_valid.request_id, &res_to, now + Duration::from_secs(11))
            .expect("finish_at");
        assert_eq!(fin_to.apply_outcome, MountApplyOutcome::Superseded);
        assert!(rt_to.release_finished(t_valid.request_id));
        let snap = rt_to.resource_snapshot();
        assert_eq!(snap.request_charge_bytes, 0);
        assert_eq!(snap.reserved_bytes, snap.base_bytes);
        assert!(snap.peak_reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES);
    }

    #[test]
    fn r3_final_n01_apply_probe_result_coexistence_peak_and_4mib_boundary() {
        let _guard = METRICS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();

        // 1. Existing doc update via `finish_at` -> `apply_probe_result`:
        //    Verify `peak_reserved_bytes` includes BOTH `status_for_doc` AND `status_for_return`
        //    AND `new_base` simultaneously with old entries before drop (N-P8-3-R3-01).
        let mut rt = MountRuntime::new();
        let p = PathBuf::from("/Volumes/PeakTest/doc.txt");
        let id = make_large_smb_id(7, 32 * 1024);
        let cloned_id_bytes = id.clone().allocated_bytes();
        assert!(rt.record_observed(&p, id.clone(), now));
        let task = match rt.submit_probe(p.clone(), Some(id.clone()), false, now) {
            MountSubmitOutcome::Started(t) => t,
            other => panic!("expected Started, got {other:?}"),
        };
        let before_finish_reserved = rt.reserved_bytes();
        let res = MountProbeResult {
            path: p.clone(),
            outcome: Ok(id.clone()),
        };
        let fin = rt
            .finish_at(task.request_id, &res, now + Duration::from_millis(20))
            .expect("finish_at");
        assert_eq!(fin.apply_outcome, MountApplyOutcome::Applied);
        // Transient peak MUST cover: before_finish_reserved + status_for_doc + status_for_return + new_base.
        let expected_min_peak =
            before_finish_reserved.saturating_add(cloned_id_bytes.saturating_mul(3));
        assert!(
            rt.resource_snapshot().peak_reserved_bytes >= expected_min_peak,
            "peak {} must be >= expected coexistence peak {}",
            rt.resource_snapshot().peak_reserved_bytes,
            expected_min_peak
        );
        assert!(rt.resource_snapshot().peak_reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES);
        drop(fin);
        assert!(rt.release_finished(task.request_id));
        assert_eq!(rt.resource_snapshot().request_charge_bytes, 0);

        // 2. 4 MiB boundary rejection inside `apply_probe_result`:
        //    When `status_for_doc + status_for_return + new_base` exceeds remaining 4 MiB budget,
        //    `finish_at` MUST return `BudgetRejected` with ZERO MountIdentity clones and ZERO PathBuf allocs.
        let mut rt_lim = MountRuntime::new();
        for i in 0..60 {
            let dp = PathBuf::from(format!("/Volumes/Lim-{i}/doc.txt"));
            let did = make_large_smb_id(i, 30 * 1024);
            assert!(rt_lim.record_observed(&dp, did, now + Duration::from_millis(i as u64)));
        }
        let target_p = PathBuf::from("/Volumes/Lim-0/doc.txt");
        let t_lim = match rt_lim.submit_probe(
            target_p.clone(),
            None,
            false,
            now + Duration::from_secs(1),
        ) {
            MountSubmitOutcome::Started(t) => t,
            other => panic!("expected Started, got {other:?}"),
        };
        let rem = MOUNT_MAX_MANAGEMENT_BYTES.saturating_sub(rt_lim.reserved_bytes());
        // Make a result whose `3 * id_bytes` exceeds `rem` (even though `1 * id_bytes` alone would fit!).
        let boundary_id = make_large_smb_id(999, (rem / 3) + 4096);
        assert!(boundary_id.allocated_bytes() < rem);
        assert!(boundary_id.allocated_bytes().saturating_mul(3) > rem);
        let res_lim = MountProbeResult {
            path: target_p,
            outcome: Ok(boundary_id),
        };
        reset_mount_runtime_alloc_metrics();
        let fin_lim = rt_lim
            .finish_at(t_lim.request_id, &res_lim, now + Duration::from_secs(2))
            .expect("finish_at");
        assert_eq!(fin_lim.apply_outcome, MountApplyOutcome::BudgetRejected);
        assert_eq!(
            mount_runtime_identity_clone_count(),
            0,
            "ZERO MountIdentity clones allowed on apply_probe_result budget rejection"
        );
        assert_eq!(
            mount_runtime_path_alloc_count(),
            0,
            "ZERO PathBuf allocations allowed on apply_probe_result budget rejection"
        );
        assert!(rt_lim.resource_snapshot().peak_reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES);
        drop(fin_lim);
        assert!(rt_lim.release_finished(t_lim.request_id));
        assert_eq!(rt_lim.resource_snapshot().request_charge_bytes, 0);
    }
}
