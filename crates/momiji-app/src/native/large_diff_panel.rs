// SPDX-License-Identifier: Apache-2.0

use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use gpui::{BackgroundExecutor, Context, ScrollDelta, SharedString, Window, div, prelude::*, px};
use momiji_storage::large_compare::{
    FileObservation, LargeCompareError, LargeComparison, ObservedComparison,
    compare_large_files_observed, observe_file,
};
use momiji_storage::{
    LargeFileLimits, LargeFileView, SessionDiffSide, SessionDiffTab, ViewportSlice,
};

use super::{Palette, Shell, Tab, toolbar_button};
use crate::diff_session::{
    MemoryLease, WorkerKind, WorkerPermit, global_shared_memory_budget, global_worker_pool,
};

const ROWS: usize = 30;
const WINDOW_BYTES: usize = momiji_storage::DEFAULT_VIEWPORT_WINDOW_BYTES;
const CACHE_WINDOWS: usize = 2;
// Per side: owned cache windows, transient sample/window and decoded viewport
// overlap. The decoded strings are bounded by input window bytes (up to four
// UTF-8 bytes per input byte), plus the bounded row descriptors. Keeping
// CACHE_WINDOWS + 2 transient + 8 decode windows covers the old and the new
// viewport being alive at the same time during a scroll hand-off.
const VIEW_BYTES: usize = 2
    * ((CACHE_WINDOWS + 2 + 4 * 2) * WINDOW_BYTES
        + 2 * ROWS * std::mem::size_of::<momiji_storage::LineSegment>());

/// Process-wide bounds for large-comparison I/O requests. Kept consistent with
/// the existing comparison load queue (8) and outstanding-request (12) limits.
const MAX_LARGE_IO_OUTSTANDING: usize = 12;
const MAX_LARGE_IO_PENDING: usize = 8;
const PERMIT_WAIT_STEP_MS: u64 = 8;
const PERMIT_WAIT_DEADLINE_MS: u64 = 5_000;

static LARGE_IO_OUTSTANDING: AtomicUsize = AtomicUsize::new(0);
static LARGE_IO_OUTSTANDING_PEAK: AtomicUsize = AtomicUsize::new(0);
static LARGE_IO_PENDING: AtomicUsize = AtomicUsize::new(0);
static LARGE_IO_PENDING_PEAK: AtomicUsize = AtomicUsize::new(0);
static LARGE_IO_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static LARGE_IO_ACTIVE_PEAK: AtomicUsize = AtomicUsize::new(0);
static LARGE_IO_EXTERNAL_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static LARGE_IO_EXTERNAL_PEAK: AtomicUsize = AtomicUsize::new(0);

fn bump_peak(counter: &AtomicUsize, value: usize) {
    let mut current = counter.load(Ordering::SeqCst);
    while value > current {
        match counter.compare_exchange_weak(current, value, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

/// Typed failure for large-comparison I/O. `Changed` is the only variant that
/// means the observed file is no longer the one the verdict described; callers
/// must never infer it from message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LargeIoFailure {
    Changed,
    Cancelled,
    Budget,
    Busy,
    Limit,
    Io(String),
}

impl LargeIoFailure {
    fn from_compare(err: LargeCompareError) -> Self {
        match err {
            LargeCompareError::Changed => Self::Changed,
            LargeCompareError::Budget => Self::Budget,
            other => Self::Io(other.to_string()),
        }
    }

    fn is_changed(&self) -> bool {
        matches!(self, Self::Changed)
    }
}

impl std::fmt::Display for LargeIoFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed => f.write_str("comparison file changed"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Budget => f.write_str("comparison memory budget exceeded"),
            Self::Busy => f.write_str("file comparison workers are busy"),
            Self::Limit => f.write_str("comparison request limit reached"),
            Self::Io(err) => f.write_str(err),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LargeIoKind {
    Load,
    Scan,
    Scroll,
    External,
}

/// Snapshot used by the A-6-R1/A-6-R2 diagnostics and soak tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) struct LargeIoStats {
    pub outstanding: usize,
    pub outstanding_peak: usize,
    pub pending: usize,
    pub pending_peak: usize,
    pub active: usize,
    pub active_peak: usize,
    pub external_active: usize,
    pub external_active_peak: usize,
}

#[allow(dead_code)]
pub(super) fn large_io_stats() -> LargeIoStats {
    LargeIoStats {
        outstanding: LARGE_IO_OUTSTANDING.load(Ordering::SeqCst),
        outstanding_peak: LARGE_IO_OUTSTANDING_PEAK.load(Ordering::SeqCst),
        pending: LARGE_IO_PENDING.load(Ordering::SeqCst),
        pending_peak: LARGE_IO_PENDING_PEAK.load(Ordering::SeqCst),
        active: LARGE_IO_ACTIVE.load(Ordering::SeqCst),
        active_peak: LARGE_IO_ACTIVE_PEAK.load(Ordering::SeqCst),
        external_active: LARGE_IO_EXTERNAL_ACTIVE.load(Ordering::SeqCst),
        external_active_peak: LARGE_IO_EXTERNAL_PEAK.load(Ordering::SeqCst),
    }
}

#[cfg(feature = "gui-test")]
pub(super) fn reset_large_io_peaks() {
    LARGE_IO_OUTSTANDING_PEAK.store(
        LARGE_IO_OUTSTANDING.load(Ordering::SeqCst),
        Ordering::SeqCst,
    );
    LARGE_IO_PENDING_PEAK.store(LARGE_IO_PENDING.load(Ordering::SeqCst), Ordering::SeqCst);
    LARGE_IO_ACTIVE_PEAK.store(LARGE_IO_ACTIVE.load(Ordering::SeqCst), Ordering::SeqCst);
    LARGE_IO_EXTERNAL_PEAK.store(
        LARGE_IO_EXTERNAL_ACTIVE.load(Ordering::SeqCst),
        Ordering::SeqCst,
    );
}

enum LargeIoState {
    Pending,
    Active,
}

/// RAII slot for one accepted large-comparison I/O request. Counts the request
/// as outstanding from acceptance until the worker has completely finished
/// (including cancel, error, and result hand-off).
struct LargeIoRequest {
    state: LargeIoState,
    kind: LargeIoKind,
}

impl LargeIoRequest {
    fn try_begin(kind: LargeIoKind) -> Option<Self> {
        let previous = LARGE_IO_OUTSTANDING.fetch_add(1, Ordering::SeqCst);
        if previous >= MAX_LARGE_IO_OUTSTANDING {
            LARGE_IO_OUTSTANDING.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        let pending = LARGE_IO_PENDING.fetch_add(1, Ordering::SeqCst);
        if pending >= MAX_LARGE_IO_PENDING {
            LARGE_IO_PENDING.fetch_sub(1, Ordering::SeqCst);
            LARGE_IO_OUTSTANDING.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        bump_peak(&LARGE_IO_OUTSTANDING_PEAK, previous + 1);
        bump_peak(&LARGE_IO_PENDING_PEAK, pending + 1);
        Some(Self {
            state: LargeIoState::Pending,
            kind,
        })
    }

    fn mark_active(&mut self) {
        if matches!(self.state, LargeIoState::Pending) {
            LARGE_IO_PENDING.fetch_sub(1, Ordering::SeqCst);
            let active = LARGE_IO_ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
            bump_peak(&LARGE_IO_ACTIVE_PEAK, active);
            if self.kind == LargeIoKind::External {
                let external = LARGE_IO_EXTERNAL_ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
                bump_peak(&LARGE_IO_EXTERNAL_PEAK, external);
            }
            self.state = LargeIoState::Active;
        }
    }
}

impl Drop for LargeIoRequest {
    fn drop(&mut self) {
        match self.state {
            LargeIoState::Pending => {
                LARGE_IO_PENDING.fetch_sub(1, Ordering::SeqCst);
            }
            LargeIoState::Active => {
                LARGE_IO_ACTIVE.fetch_sub(1, Ordering::SeqCst);
                if self.kind == LargeIoKind::External {
                    LARGE_IO_EXTERNAL_ACTIVE.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
        LARGE_IO_OUTSTANDING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Bounded wait for a shared worker permit. At most one such wait exists per
/// side per tab and the total number of accepted requests is capped by
/// `MAX_LARGE_IO_OUTSTANDING`, so this never creates an unbounded waiter set.
async fn wait_for_worker(
    pool: &Arc<crate::diff_session::WorkerPool>,
    kind: WorkerKind,
    cancel: &AtomicBool,
    executor: &BackgroundExecutor,
    deadline: Instant,
) -> Option<WorkerPermit> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(permit) = pool.try_acquire_typed(kind) {
            return Some(permit);
        }
        if Instant::now() >= deadline {
            return None;
        }
        executor
            .timer(Duration::from_millis(PERMIT_WAIT_STEP_MS))
            .await;
    }
}

struct Side {
    path: PathBuf,
    reader: Arc<Mutex<LargeFileView>>,
    length: u64,
    viewport: ViewportSlice,
    selection: Option<(usize, usize)>,
    observation: FileObservation,
}

impl Side {
    fn open(path: PathBuf) -> Result<Self, LargeIoFailure> {
        let mut view = LargeFileView::open_comparison(
            &path,
            LargeFileLimits {
                max_cached_windows: CACHE_WINDOWS,
                ..LargeFileLimits::default()
            },
        )
        .map_err(LargeIoFailure::from_compare)?;
        let observation = view
            .comparison_observation()
            .ok_or(LargeIoFailure::Changed)?;
        let length = view.file_size();
        let viewport = view
            .read_comparison_viewport(0, ROWS)
            .map_err(LargeIoFailure::from_compare)?;
        Ok(Self {
            path,
            reader: Arc::new(Mutex::new(view)),
            length,
            viewport,
            selection: None,
            observation,
        })
    }
}

pub(super) struct LargeDiffTab {
    paths: [PathBuf; 2],
    sides: Option<[Side; 2]>,
    outcome: Option<Result<LargeComparison, LargeIoFailure>>,
    outcome_observations: Option<[FileObservation; 2]>,
    running: bool,
    loading: bool,
    scroll_active: [bool; 2],
    scroll_pending: [Option<u64>; 2],
    scroll_seq: [u64; 2],
    scroll_error: Option<LargeIoFailure>,
    external_check_active: bool,
    external_check_deferred: bool,
    external_check_seq: u64,
    /// Monotonically increasing generation for preview / scan / scroll. Every
    /// accepted result carries the generation it was produced for.
    generation: u64,
    /// Set when a finished verdict no longer describes the current files.
    stale: bool,
    external_change: bool,
    cancel: Arc<AtomicBool>,
    io_cancel: Arc<AtomicBool>,
    scanned: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    lease: Option<Arc<MemoryLease>>,
}

impl LargeDiffTab {
    pub(super) fn session_metadata(&self, tab_index: usize) -> SessionDiffTab {
        let side = |path: &PathBuf| SessionDiffSide {
            doc_id: None,
            path: Some(path.clone()),
            recovery_doc_id: None,
            read_only: true,
        };
        SessionDiffTab {
            tab_index,
            left: side(&self.paths[0]),
            right: side(&self.paths[1]),
            options_bits: SessionDiffTab::LARGE_BYTE_COMPARISON,
            swapped: false,
            active_pane_right: false,
            sync_scroll: false,
            split_ratio_pct: 50,
            visual_top_row: 0,
        }
    }

    fn new(paths: [PathBuf; 2]) -> Self {
        Self {
            paths,
            sides: None,
            outcome: None,
            outcome_observations: None,
            running: false,
            loading: false,
            scroll_active: [false; 2],
            scroll_pending: [None; 2],
            scroll_seq: [0; 2],
            scroll_error: None,
            external_check_active: false,
            external_check_deferred: false,
            external_check_seq: 0,
            generation: 0,
            stale: false,
            external_change: false,
            cancel: Arc::new(AtomicBool::new(false)),
            io_cancel: Arc::new(AtomicBool::new(false)),
            scanned: Arc::new(AtomicU64::new(0)),
            total: Arc::new(AtomicU64::new(0)),
            lease: None,
        }
    }

    fn cancel_all(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.io_cancel.store(true, Ordering::Relaxed);
    }

    /// Invalidate a finished verdict or an in-flight generation. Bumping the
    /// generation makes every older load/scan/scroll result stale, so a result
    /// that arrives after an external change cannot update the display.
    fn mark_stale(&mut self, external: bool) {
        self.stale = true;
        self.external_change = external;
        self.outcome_observations = None;
        self.scroll_pending = [None; 2];
        self.scroll_error = None;
        self.external_check_active = false;
        self.external_check_deferred = false;
        self.external_check_seq = self.external_check_seq.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
    }

    fn reset_external_check(&mut self) {
        self.external_check_active = false;
        self.external_check_deferred = false;
        self.external_check_seq = self.external_check_seq.wrapping_add(1);
    }
}

#[cfg(feature = "gui-test")]
impl LargeDiffTab {
    pub(super) fn viewports_ready(&self) -> bool {
        self.sides
            .as_ref()
            .is_some_and(|sides| sides.iter().all(|side| !side.viewport.lines.is_empty()))
    }

    pub(super) fn scan_outcome(&self) -> Option<LargeComparison> {
        if self.stale {
            return None;
        }
        self.outcome.as_ref()?.as_ref().ok().copied()
    }

    /// Diagnostic state tuple: (viewports loaded, outcome present, scanning, loading).
    pub(super) fn diag_state(&self) -> (bool, bool, bool, bool) {
        (
            self.viewports_ready(),
            self.outcome.is_some(),
            self.running,
            self.loading,
        )
    }

    pub(super) fn is_stale(&self) -> bool {
        self.stale
    }

    #[allow(dead_code)]
    pub(super) fn external_check_state(&self) -> (bool, bool, u64) {
        (
            self.external_check_active,
            self.external_check_deferred,
            self.external_check_seq,
        )
    }

    #[allow(dead_code)]
    pub(super) fn scroll_error_text(&self) -> Option<String> {
        self.scroll_error.as_ref().map(ToString::to_string)
    }

    pub(super) fn select_lines(&mut self, side: usize, anchor: usize, head: usize) -> bool {
        let Some(sides) = self.sides.as_mut() else {
            return false;
        };
        let count = sides[side].viewport.lines.len();
        if anchor >= count || head >= count {
            return false;
        }
        sides[1 - side].selection = None;
        sides[side].selection = Some((anchor, head));
        true
    }

    pub(super) fn viewport_line_text(&self, side: usize, line: usize) -> Option<String> {
        let sides = self.sides.as_ref()?;
        Some(sides.get(side)?.viewport.lines.get(line)?.text.clone())
    }

    pub(super) fn scroll_activity(&self) -> (bool, bool) {
        (
            self.scroll_active[0] || self.scroll_active[1],
            self.scroll_error.is_some(),
        )
    }

    pub(super) fn viewport_bytes(&self, side: usize) -> Option<(u64, u64, usize)> {
        let sides = self.sides.as_ref()?;
        let viewport = &sides.get(side)?.viewport;
        Some((viewport.start_byte, viewport.end_byte, viewport.lines.len()))
    }

    /// Diagnostic text for a failed viewport load or scan.
    pub(super) fn diag_error(&self) -> String {
        if self.stale {
            return "stale".to_owned();
        }
        match &self.outcome {
            Some(Err(err)) => err.to_string(),
            Some(Ok(LargeComparison::Identical)) => "identical".to_owned(),
            Some(Ok(LargeComparison::Different { first_byte })) => {
                format!("different@{first_byte}")
            }
            Some(Ok(LargeComparison::Cancelled)) => "cancelled".to_owned(),
            None => "none".to_owned(),
        }
    }
}

impl Drop for LargeDiffTab {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

impl Shell {
    pub(super) fn open_large_diff_pair(
        &mut self,
        paths: [PathBuf; 2],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let anchor = self.editor.update(cx, |ed, _| {
            let document = ed.app.create_document("")?;
            ed.app.add_view(document, crate::Mode::Text)
        });
        let Ok(anchor) = anchor else { return };
        let id = self.next_diff_tab_id;
        self.next_diff_tab_id = id.saturating_add(1);
        let mut tab = Tab::new(anchor, self.t("大容量比較", "Large File Comparison").into());
        tab.diff_tab = Some(id);
        self.large_diff_tabs.insert(id, LargeDiffTab::new(paths));
        self.tabs.push(tab);
        self.activate_tab(self.tabs.len() - 1, window, cx);
    }

    pub(super) fn restore_large_diff_pair(
        &mut self,
        slot: u64,
        paths: [PathBuf; 2],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let label = self.t("大容量比較", "Large File Comparison").into();
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.restore_slot_id == Some(slot))
        else {
            return false;
        };
        let id = self.next_diff_tab_id;
        self.next_diff_tab_id = id.saturating_add(1);
        let tab = &mut self.tabs[index];
        tab.diff_tab = Some(id);
        tab.label = label;
        tab.restore_slot_id = None;
        tab.pending_session_path = None;
        self.large_diff_tabs.insert(id, LargeDiffTab::new(paths));
        if self.active == index {
            self.activate_large_diff_if_needed(id, window, cx);
        }
        true
    }

    pub(super) fn activate_large_diff_if_needed(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.large_diff_tabs.contains_key(&id)
            && let Some(view) = self
                .tabs
                .iter()
                .find(|tab| tab.diff_tab == Some(id))
                .map(|tab| tab.view)
        {
            self.editor.update(cx, |ed, _| {
                let _ = ed.app.set_view_read_only(view, true);
            });
        }
        let Some(tab) = self.large_diff_tabs.get_mut(&id) else {
            return;
        };
        if tab.sides.is_none() && tab.outcome.is_none() && !tab.loading {
            tab.loading = true;
            self.load_large_diff_viewports(id, window, cx);
        }
    }

    fn load_large_diff_viewports(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.large_diff_tabs.get_mut(&id) else {
            return;
        };
        let [left, right] = tab.paths.clone();
        tab.loading = true;
        tab.running = false;
        tab.sides = None;
        tab.lease = None;
        tab.outcome = None;
        tab.outcome_observations = None;
        tab.stale = false;
        tab.external_change = false;
        tab.scroll_pending = [None; 2];
        tab.scroll_active = [false; 2];
        tab.scroll_error = None;
        tab.reset_external_check();
        tab.cancel_all();
        tab.cancel = Arc::new(AtomicBool::new(false));
        tab.io_cancel = Arc::new(AtomicBool::new(false));
        tab.generation = tab.generation.wrapping_add(1);
        let generation = tab.generation;
        let cancel = tab.cancel.clone();
        let io_cancel = tab.io_cancel.clone();
        let Some(request) = LargeIoRequest::try_begin(LargeIoKind::Load) else {
            tab.loading = false;
            tab.outcome = Some(Err(LargeIoFailure::Limit));
            cx.notify();
            return;
        };
        let executor = cx.background_executor().clone();
        let worker_executor = executor.clone();
        let worker_cancel = cancel.clone();
        let worker_io_cancel = io_cancel.clone();
        cx.spawn_in(window, async move |weak, cx| {
            let result = executor
                .spawn(async move {
                    let mut request = request;
                    let pool = global_worker_pool();
                    let deadline = Instant::now() + Duration::from_millis(PERMIT_WAIT_DEADLINE_MS);
                    let permit = wait_for_worker(
                        &pool,
                        WorkerKind::LoadSource,
                        &worker_cancel,
                        &worker_executor,
                        deadline,
                    )
                    .await
                    .ok_or(LargeIoFailure::Busy)?;
                    request.mark_active();
                    if worker_cancel.load(Ordering::Relaxed)
                        || worker_io_cancel.load(Ordering::Relaxed)
                    {
                        return Err(LargeIoFailure::Cancelled);
                    }
                    let lease = global_shared_memory_budget()
                        .try_acquire(VIEW_BYTES)
                        .ok_or(LargeIoFailure::Budget)?;
                    let sides = [Side::open(left)?, Side::open(right)?];
                    drop(permit);
                    Ok::<_, LargeIoFailure>((sides, Arc::new(lease)))
                })
                .await;
            let _ = weak.update_in(cx, |shell, window, cx| {
                let Some(tab) = shell.large_diff_tabs.get_mut(&id) else {
                    return;
                };
                if tab.generation != generation {
                    return;
                }
                tab.loading = false;
                let mut loaded = false;
                match result {
                    Ok((sides, lease)) if !io_cancel.load(Ordering::Relaxed) => {
                        tab.sides = Some(sides);
                        tab.lease = Some(lease);
                        loaded = true;
                    }
                    Ok(_) => {
                        tab.outcome = Some(Err(LargeIoFailure::Cancelled));
                    }
                    Err(err) => {
                        if err.is_changed() {
                            tab.mark_stale(false);
                        }
                        tab.outcome = Some(Err(err));
                    }
                }
                cx.notify();
                if loaded {
                    shell.start_large_diff_scan(id, window, cx);
                }
            });
        })
        .detach();
    }

    fn start_large_diff_scan(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.large_diff_tabs.get_mut(&id) else {
            return;
        };
        if tab.loading || tab.running || tab.sides.is_none() {
            return;
        }
        let Some(sides) = &tab.sides else { return };
        let expected = [Some(sides[0].observation), Some(sides[1].observation)];
        let [left, right] = tab.paths.clone();
        tab.running = true;
        tab.outcome = None;
        tab.outcome_observations = None;
        tab.stale = false;
        tab.external_change = false;
        tab.scroll_error = None;
        tab.reset_external_check();
        tab.cancel.store(true, Ordering::Relaxed);
        tab.cancel = Arc::new(AtomicBool::new(false));
        tab.generation = tab.generation.wrapping_add(1);
        let generation = tab.generation;
        tab.scanned.store(0, Ordering::Relaxed);
        tab.total.store(0, Ordering::Relaxed);
        let cancel = tab.cancel.clone();
        let io_cancel = tab.io_cancel.clone();
        let (scanned, total) = (tab.scanned.clone(), tab.total.clone());
        let Some(request) = LargeIoRequest::try_begin(LargeIoKind::Scan) else {
            tab.running = false;
            tab.outcome = Some(Err(LargeIoFailure::Limit));
            cx.notify();
            return;
        };
        let executor = cx.background_executor().clone();
        let worker_executor = executor.clone();
        let worker_cancel = cancel.clone();
        cx.spawn_in(window, async move |weak, cx| {
            let result = executor
                .spawn(async move {
                    let mut request = request;
                    let pool = global_worker_pool();
                    let deadline = Instant::now() + Duration::from_millis(PERMIT_WAIT_DEADLINE_MS);
                    let permit = wait_for_worker(
                        &pool,
                        WorkerKind::Compare,
                        &worker_cancel,
                        &worker_executor,
                        deadline,
                    )
                    .await
                    .ok_or(LargeIoFailure::Busy)?;
                    request.mark_active();
                    let budget = global_shared_memory_budget();
                    let observed = compare_large_files_observed(
                        &left,
                        &right,
                        expected,
                        &budget,
                        &worker_cancel,
                        |done, end| {
                            scanned.store(done, Ordering::Relaxed);
                            total.store(end, Ordering::Relaxed);
                        },
                    )
                    .map_err(LargeIoFailure::from_compare);
                    drop(permit);
                    observed
                })
                .await;
            let _ = weak.update_in(cx, |shell, _window, cx| {
                let Some(tab) = shell.large_diff_tabs.get_mut(&id) else {
                    return;
                };
                if tab.generation != generation {
                    return;
                }
                tab.running = false;
                match result {
                    Ok(observed) if !io_cancel.load(Ordering::Relaxed) => {
                        apply_observed_outcome(tab, &expected, observed);
                    }
                    Ok(_) => {
                        tab.stale = true;
                    }
                    Err(err) => {
                        if err.is_changed() {
                            tab.mark_stale(false);
                        }
                        tab.outcome = Some(Err(err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                if !weak
                    .update_in(cx, |shell, _, cx| {
                        cx.notify();
                        shell
                            .large_diff_tabs
                            .get(&id)
                            .is_some_and(|tab| tab.running)
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub(super) fn move_large_diff_viewport(
        &mut self,
        id: u64,
        side: usize,
        byte: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.large_diff_tabs.get_mut(&id) else {
            return;
        };
        if tab.sides.is_none() || tab.loading || tab.sides.as_ref().is_none() {
            return;
        }
        tab.scroll_pending[side] = Some(byte);
        if tab.scroll_active[side] {
            // Latest request wins; the running worker will pick it up.
            cx.notify();
            return;
        }
        self.pump_large_scroll(id, side, window, cx);
    }

    fn pump_large_scroll(
        &mut self,
        id: u64,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.large_diff_tabs.get_mut(&id) else {
            return;
        };
        if tab.scroll_active[side] {
            return;
        }
        let Some(byte) = tab.scroll_pending[side].take() else {
            return;
        };
        let Some(sides) = &tab.sides else {
            return;
        };
        let Some(lease) = tab.lease.clone() else {
            return;
        };
        let reader = sides[side].reader.clone();
        let length = sides[side].length;
        let offset = byte.min(length.saturating_sub(1));
        let generation = tab.generation;
        let cancel = tab.cancel.clone();
        let io_cancel = tab.io_cancel.clone();
        let Some(request) = LargeIoRequest::try_begin(LargeIoKind::Scroll) else {
            tab.scroll_error = Some(LargeIoFailure::Limit);
            cx.notify();
            return;
        };
        let request_id = tab.scroll_seq[side].wrapping_add(1);
        tab.scroll_seq[side] = request_id;
        tab.scroll_active[side] = true;
        tab.scroll_error = None;
        let executor = cx.background_executor().clone();
        let worker_executor = executor.clone();
        let worker_cancel = cancel.clone();
        let worker_io_cancel = io_cancel.clone();
        cx.spawn_in(window, async move |weak, cx| {
            let result = executor
                .spawn(async move {
                    let mut request = request;
                    let pool = global_worker_pool();
                    let deadline = Instant::now() + Duration::from_millis(PERMIT_WAIT_DEADLINE_MS);
                    let permit = wait_for_worker(
                        &pool,
                        WorkerKind::LoadSource,
                        &worker_io_cancel,
                        &worker_executor,
                        deadline,
                    )
                    .await
                    .ok_or(LargeIoFailure::Busy)?;
                    request.mark_active();
                    if worker_io_cancel.load(Ordering::Relaxed)
                        || worker_cancel.load(Ordering::Relaxed)
                    {
                        return Err(LargeIoFailure::Cancelled);
                    }
                    let slice = {
                        let mut view = reader.lock().unwrap_or_else(|p| p.into_inner());
                        view.read_comparison_viewport(offset, ROWS)
                            .map_err(LargeIoFailure::from_compare)
                    };
                    drop(permit);
                    slice.map(|slice| (slice, lease))
                })
                .await;
            let _ = weak.update_in(cx, |shell, window, cx| {
                let apply = {
                    let Some(tab) = shell.large_diff_tabs.get_mut(&id) else {
                        return;
                    };
                    // An older completion must not clear a newer request's
                    // active state or pending request.
                    if tab.scroll_seq[side] != request_id {
                        return;
                    }
                    tab.scroll_active[side] = false;
                    if tab.generation != generation
                        || io_cancel.load(Ordering::Relaxed)
                        || cancel.load(Ordering::Relaxed)
                    {
                        false
                    } else {
                        let newer_request_pending = tab.scroll_pending[side].is_some();
                        match result {
                            Err(failure) if failure.is_changed() => {
                                // A file change must never be swallowed by a
                                // newer pending request.
                                tab.mark_stale(false);
                                false
                            }
                            Err(failure) => {
                                if !newer_request_pending {
                                    tab.scroll_error = Some(failure);
                                }
                                true
                            }
                            Ok((slice, _lease)) => {
                                if !newer_request_pending && let Some(sides) = &mut tab.sides {
                                    sides[side].viewport = slice;
                                    sides[side].selection = None;
                                }
                                true
                            }
                        }
                    }
                };
                if apply {
                    shell.pump_large_scroll(id, side, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Returns the text of the current large-pane selection without touching
    /// the system clipboard. The copy action and the GUI harness share this.
    pub(super) fn large_diff_selection_text(&self, id: u64) -> Option<String> {
        let tab = self.large_diff_tabs.get(&id)?;
        let sides = tab.sides.as_ref()?;
        let side = sides.iter().find(|side| side.selection.is_some())?;
        let (anchor, head) = side.selection?;
        Some(
            side.viewport.lines[anchor.min(head)..=anchor.max(head)]
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    pub(super) fn copy_large_diff_selection(&self, id: u64, cx: &mut Context<Self>) {
        let Some(text) = self.large_diff_selection_text(id) else {
            return;
        };
        crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string(text));
    }

    #[cfg(feature = "gui-test")]
    pub(super) fn select_large_diff_lines(
        &mut self,
        id: u64,
        side: usize,
        anchor: usize,
        head: usize,
    ) -> bool {
        self.large_diff_tabs
            .get_mut(&id)
            .is_some_and(|tab| tab.select_lines(side, anchor, head))
    }

    #[cfg(feature = "gui-test")]
    pub(super) fn large_diff_viewport_line_text(
        &self,
        id: u64,
        side: usize,
        line: usize,
    ) -> Option<String> {
        self.large_diff_tabs
            .get(&id)?
            .viewport_line_text(side, line)
    }

    pub(super) fn retry_large_diff(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.large_diff_tabs.get_mut(&id) else {
            return;
        };
        if tab.running || tab.loading {
            return;
        }
        tab.cancel_all();
        tab.loading = true;
        tab.sides = None;
        tab.lease = None;
        tab.outcome = None;
        tab.outcome_observations = None;
        tab.stale = false;
        tab.external_change = false;
        tab.scroll_pending = [None; 2];
        tab.scroll_active = [false; 2];
        tab.scroll_seq = [
            tab.scroll_seq[0].wrapping_add(1),
            tab.scroll_seq[1].wrapping_add(1),
        ];
        tab.scroll_error = None;
        self.load_large_diff_viewports(id, window, cx);
        cx.notify();
    }

    /// Re-observe both sources of every finished large comparison on the
    /// existing focus-return external-check path. The request is admitted at
    /// this common boundary (before executor submission) under the same
    /// `LargeIoRequest` and `WorkerPool` limits as preview/scan/scroll.
    pub(super) fn check_large_diff_external(&mut self, window: &Window, cx: &mut Context<Self>) {
        type Candidate = (u64, u64, [PathBuf; 2], [FileObservation; 2], bool);
        let mut candidates: Vec<Candidate> = self
            .large_diff_tabs
            .iter()
            .filter(|(_, tab)| {
                !tab.running
                    && !tab.loading
                    && !tab.stale
                    && !tab.external_check_active
                    && tab.outcome_observations.is_some()
            })
            .filter_map(|(id, tab)| {
                Some((
                    *id,
                    tab.generation,
                    tab.paths.clone(),
                    tab.outcome_observations?,
                    tab.external_check_deferred,
                ))
            })
            .collect();
        // Deferred tabs go first. Without this, the same first two tabs can
        // take both permits on every activation and starve a third tab forever.
        candidates.sort_by_key(|(id, _, _, _, deferred)| (!*deferred, *id));
        if candidates.iter().any(|(_, _, _, _, deferred)| *deferred) {
            // On this activation only retry the requests that previously could
            // not be admitted. Non-deferred tabs were already checked.
            candidates.retain(|(_, _, _, _, deferred)| *deferred);
        }
        for (id, generation, paths, observations, _) in candidates {
            let (permit, request, seq, cancel) = {
                let Some(tab) = self.large_diff_tabs.get_mut(&id) else {
                    continue;
                };
                if tab.generation != generation || tab.external_check_active {
                    continue;
                }
                // Non-blocking permit admission at the GUI boundary: a full
                // pool defers the check without creating a waiting executor
                // task. The check is retried on a later activation.
                let Some(permit) = global_worker_pool().try_acquire_typed(WorkerKind::LoadSource)
                else {
                    tab.external_check_deferred = true;
                    cx.notify();
                    continue;
                };
                let Some(request) = LargeIoRequest::try_begin(LargeIoKind::External) else {
                    drop(permit);
                    tab.external_check_deferred = true;
                    cx.notify();
                    continue;
                };
                let seq = tab.external_check_seq.wrapping_add(1);
                tab.external_check_seq = seq;
                tab.external_check_active = true;
                tab.external_check_deferred = false;
                (permit, request, seq, tab.io_cancel.clone())
            };
            let executor = cx.background_executor().clone();
            let worker_cancel = cancel.clone();
            cx.spawn_in(window, async move |weak, cx| {
                let result = executor
                    .spawn(async move {
                        let mut request = request;
                        request.mark_active();
                        if worker_cancel.load(Ordering::Relaxed) {
                            return Err(LargeIoFailure::Cancelled);
                        }
                        let left = observe_file(&paths[0]).map_err(LargeIoFailure::from_compare)?;
                        let right =
                            observe_file(&paths[1]).map_err(LargeIoFailure::from_compare)?;
                        drop(permit);
                        Ok::<_, LargeIoFailure>([left, right])
                    })
                    .await;
                let _ = weak.update_in(cx, |shell, _, cx| {
                    let Some(tab) = shell.large_diff_tabs.get_mut(&id) else {
                        return;
                    };
                    // An older check must not clear a newer check's active
                    // state or overwrite its result.
                    if tab.external_check_seq != seq {
                        return;
                    }
                    tab.external_check_active = false;
                    if tab.generation != generation || tab.stale || cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    match result {
                        Ok(current) => {
                            if current != observations {
                                tab.mark_stale(true);
                                cx.notify();
                            }
                        }
                        Err(LargeIoFailure::Busy | LargeIoFailure::Cancelled) => {
                            // Not evidence of "unchanged"; retry on a later
                            // activation without creating a new task now.
                            tab.external_check_deferred = true;
                            cx.notify();
                        }
                        Err(_) => {
                            // Changed, missing, symlink, permission or other
                            // observation failure: the old verdict cannot be
                            // confirmed as current.
                            tab.mark_stale(true);
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
        }
    }

    pub(super) fn render_large_diff_panel(
        &self,
        id: u64,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let tab = self.large_diff_tabs.get(&id)?;
        let status = if tab.loading {
            self.t("先頭を読み込み中…", "Loading initial view…")
                .to_owned()
        } else if tab.running {
            format!(
                "{}: {} / {} B",
                self.t("比較中", "Comparing"),
                tab.scanned.load(Ordering::Relaxed),
                tab.total.load(Ordering::Relaxed)
            )
        } else if tab.stale {
            if tab.external_change {
                self.t(
                    "外部変更を検出したため比較結果は無効です",
                    "External change detected; the comparison result is invalid",
                )
                .to_owned()
            } else {
                self.t(
                    "読み込み中にファイルが変更されたため結果は無効です",
                    "The file changed while loading; the result is invalid",
                )
                .to_owned()
            }
        } else if tab.external_check_deferred {
            self.t(
                "外部変更確認を待機中…（前回の比較結果は未確認）",
                "Waiting to verify external changes (previous result unverified)…",
            )
            .to_owned()
        } else {
            match &tab.outcome {
                Some(Ok(LargeComparison::Identical)) => {
                    self.t("全バイト一致", "All bytes equal").to_owned()
                }
                Some(Ok(LargeComparison::Different { first_byte })) => format!(
                    "{}: {first_byte}",
                    self.t("最初の相違バイト", "First differing byte")
                ),
                Some(Ok(LargeComparison::Cancelled)) => {
                    self.t("キャンセル済み", "Cancelled").to_owned()
                }
                Some(Err(err)) => format!("{}: {err}", self.t("比較失敗", "Comparison failed")),
                None => String::new(),
            }
        };
        let mut root = div()
            .id("large-diff")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .px_2()
                    .bg(colors.chrome)
                    .child(self.t(
                        "読取専用・バイト比較（テキスト差分一覧なし）",
                        "Read-only byte comparison (no text hunk list)",
                    ))
                    .child(status)
                    .child(if tab.running {
                        toolbar_button(
                            self.t("取消", "Cancel"),
                            colors,
                            cx.listener(move |s, _, _, _| {
                                if let Some(tab) = s.large_diff_tabs.get(&id) {
                                    tab.cancel.store(true, Ordering::Relaxed);
                                }
                            }),
                        )
                    } else {
                        toolbar_button(
                            self.t("再比較", "Compare Again"),
                            colors,
                            cx.listener(move |s, _, w, cx| s.retry_large_diff(id, w, cx)),
                        )
                    }),
            );
        let mut panes = div().flex().flex_1().min_h_0().overflow_hidden();
        if let Some(sides) = &tab.sides {
            for (side, state) in sides.iter().enumerate() {
                let mut buttons = div().flex().gap_1();
                let viewport_span = state
                    .viewport
                    .end_byte
                    .saturating_sub(state.viewport.start_byte)
                    .max(1);
                let first_diff = match tab.outcome {
                    Some(Ok(LargeComparison::Different { first_byte })) if !tab.stale => {
                        Some(first_byte)
                    }
                    _ => None,
                };
                for (label, offset) in [
                    (self.t("先頭", "Start"), Some(0)),
                    (self.t("中央", "Middle"), Some(state.length / 2)),
                    (
                        self.t("末尾", "End"),
                        Some(state.length.saturating_sub(viewport_span)),
                    ),
                    (self.t("相違位置", "Difference"), first_diff),
                ] {
                    if let Some(offset) = offset {
                        buttons = buttons.child(toolbar_button(
                            label,
                            colors,
                            cx.listener(move |s, _, w, cx| {
                                s.move_large_diff_viewport(id, side, offset, w, cx);
                            }),
                        ));
                    }
                }
                let at = state.viewport.start_byte;
                let before = at.saturating_sub(viewport_span);
                let after = state.viewport.end_byte;
                let mut pane = div()
                    .id(("large-diff-side", side))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .px_2()
                    .border_r_1()
                    .border_color(colors.border)
                    .on_scroll_wheel(cx.listener(move |s, ev: &gpui::ScrollWheelEvent, w, cx| {
                        let scroll = match ev.delta {
                            ScrollDelta::Lines(pos) => pos.y,
                            ScrollDelta::Pixels(pos) => f32::from(pos.y),
                        };
                        if scroll != 0. {
                            s.move_large_diff_viewport(
                                id,
                                side,
                                if scroll > 0. { before } else { after },
                                w,
                                cx,
                            );
                        }
                    }))
                    .child(format!(
                        "{} · {at} / {} B",
                        label_for_path(&state.path),
                        state.length
                    ))
                    .child(buttons.child(toolbar_button(
                        self.t("選択をコピー", "Copy Selection"),
                        colors,
                        cx.listener(move |s, _, _, cx| s.copy_large_diff_selection(id, cx)),
                    )));
                for (line_index, row) in state.viewport.lines.iter().enumerate() {
                    let selected = state.selection.is_some_and(|(anchor, head)| {
                        (anchor.min(head)..=anchor.max(head)).contains(&line_index)
                    });
                    pane = pane.child(
                        div()
                            .bg(if selected {
                                colors.selected
                            } else {
                                colors.paper
                            })
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(move |shell, event: &gpui::MouseDownEvent, _, cx| {
                                    let Some(tab) = shell.large_diff_tabs.get_mut(&id) else {
                                        return;
                                    };
                                    let Some(sides) = &mut tab.sides else { return };
                                    if line_index >= sides[side].viewport.lines.len() {
                                        return;
                                    }
                                    let anchor = if event.modifiers.shift {
                                        sides[side]
                                            .selection
                                            .map_or(line_index, |(anchor, _)| anchor)
                                    } else {
                                        line_index
                                    };
                                    sides[1 - side].selection = None;
                                    sides[side].selection = Some((anchor, line_index));
                                    cx.notify();
                                }),
                            )
                            .h(px(21.))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .font_family(self.font_family())
                            .child(format!("{:>10}  {}", row.byte_start, row.text)),
                    );
                }
                panes = panes.child(pane);
            }
        }
        root = root.child(panes);
        Some(root)
    }
}

fn apply_observed_outcome(
    tab: &mut LargeDiffTab,
    expected: &[Option<FileObservation>; 2],
    observed: ObservedComparison,
) {
    let bound = observed.left == expected[0].unwrap_or(observed.left)
        && observed.right == expected[1].unwrap_or(observed.right);
    if !bound {
        tab.mark_stale(false);
        tab.outcome = Some(Err(LargeIoFailure::Changed));
        return;
    }
    tab.outcome = Some(Ok(observed.outcome));
    tab.outcome_observations = Some([observed.left, observed.right]);
    tab.stale = false;
    tab.external_change = false;
    tab.external_check_deferred = false;
}

fn label_for_path(path: &Path) -> SharedString {
    SharedString::from(
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
    )
}
