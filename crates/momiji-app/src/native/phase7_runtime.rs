// SPDX-License-Identifier: Apache-2.0
//! Phase 7 native GUI runtime integration (B-P7-01):
//! Connects `LargeFileView`, `search_large_file`, `LogTailFollower`, `ExternalFileWatcher`,
//! `RecoveryStore` (`InstanceLock`), and `SessionStore` into `Shell`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use momiji_storage::{
    DEFAULT_MAX_EDITABLE_BYTES, Encoding, ExternalChangeKind, ExternalConflictAction,
    ExternalConflictPolicy, ExternalFileWatcher, IndexProgress, InstanceLock, LargeFileLimits,
    LargeFileView, LargeSearchMatch, LargeSearchOptions, LargeSearchResult, LineEnding,
    LogTailFollower, RecoveryCandidate, RecoveryCandidateStatus, RecoveryStore,
    RestoredDiffTabStatus, RestoredSession, RestoredTabStatus, SearchCompleteness, SessionDiffSide,
    SessionDiffTab, SessionState, SessionStore, SessionTab, TailEvent, ViewportSlice, WindowRect,
    search_large_file,
};

use super::Shell;
use crate::settings::Language;

/// Resolves the private data directory for recovery/autosave/session files.
/// Honors `MOMIJI_DATA_DIR` for isolated GUI/crash tests so Owner's personal data is never touched.
pub(super) fn user_data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MOMIJI_DATA_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = std::env::var_os("MOMIJI_CONFIG_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir).join("data"));
    }
    super::user_dirs::data_dir()
}

/// Checks whether `path` is a regular file exceeding `DEFAULT_MAX_EDITABLE_BYTES` (64 MiB),
/// which MUST be opened via `LargeFileView` rather than `LoadedFile::open`.
pub(super) fn is_large_file_path(path: &Path) -> bool {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    // (The ordinary open that follows refuses it with a notice.)
    if super::network_guard::is_known_network_path(path) {
        return false;
    }
    fs::symlink_metadata(path)
        .map(|m| m.is_file() && !m.file_type().is_symlink() && m.len() > DEFAULT_MAX_EDITABLE_BYTES)
        .unwrap_or(false)
}

/// Per-tab runtime state for read-only large-file viewing, streaming search, and log tailing.
#[derive(Clone)]
pub(super) struct LargeFileTabState {
    pub path: PathBuf,
    pub view: Arc<Mutex<LargeFileView>>,
    pub file_size: u64,
    pub encoding: Encoding,
    pub viewport_byte: u64,
    pub viewport: ViewportSlice,
    pub index_progress: IndexProgress,
    pub index_cancel: Arc<AtomicBool>,
    pub search_query: String,
    pub search_is_regex: bool,
    pub search_generation: u64,
    pub search_cancel: Arc<AtomicBool>,
    pub search_worker_active: Arc<AtomicBool>,
    pub search_result: Option<LargeSearchResult>,
    pub search_scanned_bytes: u64,
    pub tail_active: bool,
    pub tail_paused: bool,
    pub tail_user_viewing_history: bool,
    pub tail_follower: Option<Arc<Mutex<LogTailFollower>>>,
    pub tail_status: Option<String>,
    pub first_open_ms: f64,
}

impl LargeFileTabState {
    pub fn open(
        path: PathBuf,
        explicit_encoding: Option<Encoding>,
    ) -> Result<Self, momiji_storage::LargeFileError> {
        let t0 = Instant::now();
        let mut view =
            LargeFileView::open(&path, explicit_encoding, true, LargeFileLimits::default())?;
        let file_size = view.file_size();
        let encoding = view.encoding();
        let viewport = view.read_viewport(0, 60)?;
        let first_open_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let index_progress = IndexProgress {
            indexed_bytes: 0,
            total_bytes: file_size,
            total_lines: 0,
            complete: file_size == 0,
            cancelled: false,
        };
        Ok(Self {
            path,
            view: Arc::new(Mutex::new(view)),
            file_size,
            encoding,
            viewport_byte: 0,
            viewport,
            index_progress,
            index_cancel: Arc::new(AtomicBool::new(false)),
            search_query: String::new(),
            search_is_regex: false,
            search_generation: 0,
            search_cancel: Arc::new(AtomicBool::new(false)),
            search_worker_active: Arc::new(AtomicBool::new(false)),
            search_result: None,
            search_scanned_bytes: 0,
            tail_active: false,
            tail_paused: false,
            tail_user_viewing_history: false,
            tail_follower: None,
            tail_status: None,
            first_open_ms,
        })
    }

    pub fn jump_to_byte(&mut self, target_byte: u64) {
        let clamped = target_byte.min(self.file_size.saturating_sub(1));
        if let Ok(mut guard) = self.view.lock()
            && let Ok(vp) = guard.read_viewport(clamped, 60)
        {
            self.viewport_byte = vp.start_byte;
            self.viewport = vp;
            // Mark user viewing history if jumped away from the tail.
            self.tail_user_viewing_history = clamped + 64 * 1024 < self.file_size;
            if let Some(follower) = &self.tail_follower
                && let Ok(mut f) = follower.lock()
            {
                f.set_user_viewing_history(self.tail_user_viewing_history);
            }
        }
    }

    pub fn scroll_delta_bytes(&mut self, delta: i64) {
        let next = if delta >= 0 {
            self.viewport_byte.saturating_add(delta as u64)
        } else {
            self.viewport_byte.saturating_sub(delta.unsigned_abs())
        };
        self.jump_to_byte(next);
    }

    pub fn visible_text_for_copy(&self) -> String {
        self.viewport
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn cancel_workers_and_clear_cache(&mut self) {
        self.index_cancel.store(true, Ordering::Relaxed);
        self.search_cancel.store(true, Ordering::Relaxed);
        self.tail_active = false;
        self.tail_follower = None;
        if let Ok(mut guard) = self.view.lock() {
            guard.clear_cache();
        }
    }
}

/// Active external-change conflict state tied to `(view, doc_id, doc_revision, path, kind)`
/// Deferred comparison tab waiting for explicit user approval of one or both recovery candidates
/// (B-A4-R1-02: never auto-restores/consumes recovery before approval; connects to the exact
/// recovered `DocumentId` with an independent `ViewId` once approved).
#[derive(Clone, Debug)]
pub(super) struct DeferredRecoveryDiffTab {
    pub slot_id: u64,
    pub tab: SessionDiffTab,
}

/// Active external-change conflict state bound strictly to a unique `conflict_id`,
/// `(view, doc_id, doc_revision, path, kind)`, observed on-disk `FileFingerprint`, and
/// shared-view count so every user choice re-verifies the exact target and disk state (B-A4-01).
#[derive(Clone, Debug)]
pub(super) struct ExternalConflictBannerState {
    pub conflict_id: u64,
    pub view: crate::ViewId,
    pub doc_id: crate::DocumentId,
    pub doc_revision: momiji_core::Revision,
    pub path: PathBuf,
    pub kind: ExternalChangeKind,
    pub disk_fingerprint: Option<momiji_storage::FileFingerprint>,
    pub shared_view_count: usize,
}

/// The document id under which a comparison side may have a recovery candidate.
fn recovery_key(side: &SessionDiffSide) -> Option<&str> {
    side.recovery_doc_id.as_deref().or(side.doc_id.as_deref())
}

/// The order of the session writes: the number of the newest one, and one writer at a time.
#[derive(Default)]
struct SessionOrder {
    newest: AtomicU64,
    writing: Mutex<()>,
}

/// How long the window waits for a periodic write that hangs. A quit then goes on without the
/// session (documents and recovery drafts are already stored) or, with unsaved changes, is
/// refused with a notice; both within the 5 seconds a quit may take.
const SESSION_WRITE_WAIT: Duration = Duration::from_secs(3);

/// One session state to write. A state that is no longer the newest when its turn comes is not
/// written, so a slow periodic write never replaces what a quit has written after it.
struct SessionWrite {
    store: Arc<SessionStore>,
    state: SessionState,
    number: u64,
    order: Arc<SessionOrder>,
}

impl SessionWrite {
    fn new(store: Arc<SessionStore>, state: SessionState, order: &Arc<SessionOrder>) -> Self {
        Self {
            store,
            state,
            number: order.newest.fetch_add(1, Ordering::AcqRel) + 1,
            order: Arc::clone(order),
        }
    }

    /// Writes the state, after a write that is still running. True when this state or a newer
    /// one is the stored one, or a newer one is about to be written.
    #[cfg(test)]
    fn run(self) -> bool {
        let turn = self
            .order
            .writing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.write(turn)
    }

    /// As `run`, but waits only so long for a write that is still running. False when that one
    /// did not end: nothing of this state was written, and the state on the disk is the older one.
    fn run_within(self, limit: Duration) -> bool {
        use std::sync::TryLockError;
        let end = Instant::now() + limit;
        loop {
            match self.order.writing.try_lock() {
                Ok(turn) => return self.write(turn),
                Err(TryLockError::Poisoned(turn)) => return self.write(turn.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() >= end => return false,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    /// The periodic write: on a disk that hangs, no second writer waits behind the first.
    fn run_unless_busy(self) {
        use std::sync::TryLockError;
        match self.order.writing.try_lock() {
            Ok(turn) => _ = self.write(turn),
            Err(TryLockError::Poisoned(turn)) => _ = self.write(turn.into_inner()),
            Err(TryLockError::WouldBlock) => {}
        }
    }

    fn write(&self, _turn: std::sync::MutexGuard<'_, ()>) -> bool {
        if self.order.newest.load(Ordering::Acquire) != self.number {
            return true;
        }
        self.store.save(&self.state).is_ok()
    }
}

/// Application-wide Phase 7 runtime state owned by `Shell`.
pub(super) struct Phase7Runtime {
    pub recovery: Option<Arc<RecoveryStore>>,
    pub session: Option<Arc<SessionStore>>,
    session_order: Arc<SessionOrder>,
    /// Shared with the kept-file ledger (R2-03), which may only be written
    /// while this lock is held.
    pub _instance_lock: Option<Arc<InstanceLock>>,
    /// True ONLY when `InstanceLock` was acquired cleanly (fail-closed: any lock error disables recovery/session writes).
    pub lock_acquired: bool,
    /// Phase 8-11-1: (Japanese, English), shown in the UI language.
    pub lock_error_notice: Option<(String, String)>,
    pub pending_recovery: Vec<RecoveryCandidate>,
    /// Phase 10-3: which of them is shown, and the discard being confirmed.
    pub recovery_choice: super::recovery_banner::RecoveryChoice,
    pub external_conflict: Option<ExternalConflictBannerState>,
    pub conflict_seq: u64,
    pub doc_ids: std::collections::BTreeMap<crate::DocumentId, String>,
    pub doc_id_seq: u64,
    /// Last revision generation durably autosaved for each document to skip redundant unchanged writes.
    /// The whole revision: its number alone starts again when a document is read again.
    pub last_autosaved_revisions:
        std::collections::BTreeMap<crate::DocumentId, momiji_core::Revision>,
    pub restore_slot_seq: u64,
    pub restoring_active_slot: Option<u64>,
    pub user_switched_tab_during_restore: bool,
    /// Maps saved `SessionTab` / `SessionDiffSide` `doc_id` keys to live `DocumentId`s during
    /// session restoration so shared editable Documents reunite cleanly without merging by path (B-A4-02).
    pub restored_doc_map: std::collections::BTreeMap<String, crate::DocumentId>,
    /// Comparison tabs waiting for explicit user approval of referenced recovery candidate(s) (B-A4-R1-02).
    pub pending_recovery_diff_tabs: Vec<DeferredRecoveryDiffTab>,
    /// Reserved normal tab slots waiting for explicit user approval of a recovery candidate (B-A4-R1-02).
    pub pending_recovery_normal_slots:
        std::collections::BTreeMap<String, (u64, super::outline_panel::TabViewMode, f32)>,
    pub autosave_in_flight: Arc<AtomicBool>,
    pub autosave_reschedule: Arc<AtomicBool>,
    pub external_watchers:
        std::collections::BTreeMap<crate::ViewId, Arc<Mutex<ExternalFileWatcher>>>,
    #[cfg(feature = "gui-test")]
    pub last_large_paint: Arc<Mutex<Option<(u64, Instant, bool)>>>,
}

impl Phase7Runtime {
    pub fn init(isolated: bool) -> Self {
        if isolated {
            return Self::disabled();
        }
        let Some(root) = user_data_dir() else {
            return Self::disabled();
        };
        let recovery = match RecoveryStore::open(&root) {
            Ok(store) => Some(Arc::new(store)),
            Err(err) => {
                let mut rt = Self::disabled();
                rt.lock_error_notice = Some((
                    format!(
                        "復旧領域を安全に開けなかったため自動保存・復旧を無効化しました ({err})"
                    ),
                    format!(
                        "The recovery area could not be opened safely; autosave and recovery are off ({err})"
                    ),
                ));
                return rt;
            }
        };
        // Fail-closed: ANY lock acquisition failure (InstanceLocked, symlink, permission, I/O)
        // disables recovery/autosave/session reads & writes so another instance's data is never touched.
        let (instance_lock, lock_acquired, lock_error_notice) = match &recovery {
            Some(store) => match store.acquire_instance_lock() {
                Ok(lock) => (Some(Arc::new(lock)), true, None),
                Err(momiji_storage::RecoveryError::InstanceLocked(_)) => (
                    None,
                    false,
                    Some((
                        "別インスタンスが復旧領域をロック中のため、自動保存・復旧は読み取り専用保護状態です"
                            .to_owned(),
                        "Another instance holds the recovery area; autosave and recovery are protected read-only"
                            .to_owned(),
                    )),
                ),
                Err(err) => (
                    None,
                    false,
                    Some((
                        format!(
                            "復旧ロックの取得に失敗したため自動保存・復旧を安全に停止しました ({err})"
                        ),
                        format!(
                            "The recovery lock could not be taken; autosave and recovery are stopped safely ({err})"
                        ),
                    )),
                ),
            },
            None => (None, false, None),
        };
        let session = if lock_acquired {
            SessionStore::new(&root).ok().map(Arc::new)
        } else {
            None
        };
        let pending_recovery = if lock_acquired {
            recovery
                .as_ref()
                .and_then(|s| {
                    // Phase 10-1: what is proved to be in its file is no candidate.
                    s.settle_saved_records();
                    s.scan_recovery_candidates().ok()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Self {
            session_order: Arc::default(),
            recovery: if lock_acquired { recovery } else { None },
            session,
            _instance_lock: instance_lock,
            lock_acquired,
            lock_error_notice,
            pending_recovery,
            recovery_choice: Default::default(),
            external_conflict: None,
            conflict_seq: 0,
            doc_ids: std::collections::BTreeMap::new(),
            doc_id_seq: 0,
            last_autosaved_revisions: std::collections::BTreeMap::new(),
            restore_slot_seq: 0,
            restoring_active_slot: None,
            user_switched_tab_during_restore: false,
            restored_doc_map: std::collections::BTreeMap::new(),
            pending_recovery_diff_tabs: Vec::new(),
            pending_recovery_normal_slots: std::collections::BTreeMap::new(),
            autosave_in_flight: Arc::new(AtomicBool::new(false)),
            autosave_reschedule: Arc::new(AtomicBool::new(false)),
            external_watchers: std::collections::BTreeMap::new(),
            #[cfg(feature = "gui-test")]
            last_large_paint: Arc::new(Mutex::new(None)),
        }
    }

    pub fn disabled() -> Self {
        Self {
            recovery: None,
            session: None,
            session_order: Arc::default(),
            _instance_lock: None,
            lock_acquired: false,
            lock_error_notice: None,
            pending_recovery: Vec::new(),
            recovery_choice: Default::default(),
            external_conflict: None,
            conflict_seq: 0,
            doc_ids: std::collections::BTreeMap::new(),
            doc_id_seq: 0,
            last_autosaved_revisions: std::collections::BTreeMap::new(),
            restore_slot_seq: 0,
            restoring_active_slot: None,
            user_switched_tab_during_restore: false,
            restored_doc_map: std::collections::BTreeMap::new(),
            pending_recovery_diff_tabs: Vec::new(),
            pending_recovery_normal_slots: std::collections::BTreeMap::new(),
            autosave_in_flight: Arc::new(AtomicBool::new(false)),
            autosave_reschedule: Arc::new(AtomicBool::new(false)),
            external_watchers: std::collections::BTreeMap::new(),
            #[cfg(feature = "gui-test")]
            last_large_paint: Arc::new(Mutex::new(None)),
        }
    }

    pub fn next_restore_slot_id(&mut self) -> u64 {
        self.restore_slot_seq = self.restore_slot_seq.wrapping_add(1);
        self.restore_slot_seq
    }

    pub fn next_conflict_id(&mut self) -> u64 {
        self.conflict_seq = self.conflict_seq.wrapping_add(1);
        if self.conflict_seq == 0 {
            self.conflict_seq = 1;
        }
        self.conflict_seq
    }

    /// Returns a collision-free persistent document ID (`d_<unix_secs>_<pid>_<seq>`) for `doc_id`.
    pub fn persistent_doc_id(&mut self, doc_id: crate::DocumentId) -> String {
        if let Some(existing) = self.doc_ids.get(&doc_id) {
            return existing.clone();
        }
        self.doc_id_seq = self.doc_id_seq.wrapping_add(1);
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let id = format!("d_{secs}_{}_{}", std::process::id(), self.doc_id_seq);
        self.doc_ids.insert(doc_id, id.clone());
        id
    }
}

impl Shell {
    /// Opens a large file (`> 64 MiB` or explicitly requested) in `ReadOnlyLargeView` mode
    /// without ever calling `LoadedFile::open`.
    pub(super) fn open_large_file_tab(
        &mut self,
        path: PathBuf,
        explicit_encoding: Option<Encoding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let background = cx.background_executor().clone();
        let label = super::shell_io::path_label(&path);
        cx.spawn_in(window, async move |weak, cx| {
            let p = path.clone();
            let opened = background
                .spawn(async move { LargeFileTabState::open(p, explicit_encoding) })
                .await;
            super::startup_input::wait_for_composition(&weak, cx).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.opening_paths.remove(&path);
                match opened {
                    Ok(lf_state) => {
                        let view_id = s.editor.update(cx, |editor, _| {
                            let doc = editor
                                .app
                                .create_document("")
                                .expect("placeholder doc for large view");
                            let view = editor
                                .app
                                .add_view(doc, crate::Mode::Text)
                                .expect("placeholder view for large view");
                            // Phase 8-8-4 (Stage C): the empty document behind a large-file
                            // view is never edited.
                            let _ = editor.app.set_view_read_only(view, true);
                            view
                        });
                        let mut tab = super::Tab::new(view_id, label);
                        let lf_view = Arc::clone(&lf_state.view);
                        let idx_cancel = Arc::clone(&lf_state.index_cancel);
                        let size_mib = lf_state.file_size as f64 / (1024.0 * 1024.0);
                        tab.large_file = Some(lf_state);
                        s.tabs.push(tab);
                        let new_idx = s.tabs.len() - 1;
                        s.activate_tab(new_idx, w, cx);
                        s.notice = Some(SharedString::from(format!(
                            "{} ({size_mib:.1} MiB)",
                            s.t(
                                "大容量閲覧モード（読み取り専用）で開きました",
                                "Opened in Read-Only Large File View",
                            )
                        )));
                        // Kick off background sparse index build without blocking GUI thread.
                        let bg2 = cx.background_executor().clone();
                        cx.spawn_in(w, async move |weak2, cx2| {
                            let prog = bg2
                                .spawn(async move {
                                    if let Ok(mut g) = lf_view.lock() {
                                        g.build_sparse_index(&idx_cancel, |_| {}).ok()
                                    } else {
                                        None
                                    }
                                })
                                .await;
                            if let Some(p) = prog {
                                let _ = weak2.update(cx2, |shell, cx| {
                                    if let Some(t) =
                                        shell.tabs.iter_mut().find(|t| t.view == view_id)
                                        && let Some(lf) = t.large_file.as_mut()
                                    {
                                        lf.index_progress = p;
                                        cx.notify();
                                    }
                                });
                            }
                        })
                        .detach();
                    }
                    Err(err) => {
                        s.notice = Some(SharedString::from(format!(
                            "{}: {err}",
                            s.t(
                                "大容量ファイルを開けませんでした",
                                "Failed to open large file",
                            )
                        )));
                        s.startup_failure(Some(&path));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Starts a background cancellable streaming search on the active large-file tab.
    pub(super) fn start_large_file_search(
        &mut self,
        query: String,
        is_regex: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let view_id = tab.view;
        let Some(lf) = tab.large_file.as_mut() else {
            return;
        };
        // Cancel any previous search worker cleanly before starting a new generation.
        lf.search_cancel.store(true, Ordering::Relaxed);
        lf.search_generation = lf.search_generation.wrapping_add(1);
        let generation = lf.search_generation;
        lf.search_query = query.clone();
        lf.search_is_regex = is_regex;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_active = Arc::new(AtomicBool::new(true));
        lf.search_cancel = Arc::clone(&cancel);
        lf.search_worker_active = Arc::clone(&worker_active);
        lf.search_result = None;
        lf.search_scanned_bytes = 0;

        let path = lf.path.clone();
        let encoding = lf.encoding;
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    let opts = LargeSearchOptions {
                        is_regex,
                        ..Default::default()
                    };
                    let out =
                        search_large_file(&path, encoding, &query, &opts, &cancel, |_, _, _| {});
                    worker_active.store(false, Ordering::Release);
                    out
                })
                .await;
            let _ = weak.update(cx, |shell, cx| {
                // Reject stale results if tab closed, switched generation, or re-searched.
                if let Some(t) = shell.tabs.iter_mut().find(|t| t.view == view_id)
                    && let Some(lf) = t.large_file.as_mut()
                    && lf.search_generation == generation
                {
                    match res {
                        Ok(r) => {
                            lf.search_scanned_bytes = r.scanned_bytes;
                            lf.search_result = Some(r);
                        }
                        Err(e) => {
                            shell.notice = Some(SharedString::from(format!(
                                "{}: {e}",
                                shell.t("大容量検索エラー", "Large-file search error")
                            )));
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn cancel_large_file_search(&mut self, cx: &mut Context<Self>) {
        if let Some(lf) = self
            .tabs
            .get_mut(self.active)
            .and_then(|t| t.large_file.as_mut())
        {
            lf.search_cancel.store(true, Ordering::Relaxed);
            self.notice = Some(SharedString::from(self.t(
                "大容量検索の中断を要求しました",
                "Large-file search cancellation requested",
            )));
            cx.notify();
        }
    }

    /// Toggles `LogTailFollower` on the active large-file tab.
    pub(super) fn toggle_large_file_tail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_ja = self.language == Language::Japanese;
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let view_id = tab.view;
        let Some(lf) = tab.large_file.as_mut() else {
            self.notice = Some(SharedString::from(self.t(
                "ログ尾部追従は大容量閲覧タブで利用できます",
                "Log tailing is available on Large File View tabs",
            )));
            cx.notify();
            return;
        };
        if lf.tail_active {
            lf.tail_active = false;
            lf.tail_follower = None;
            lf.tail_status = Some(
                if is_ja {
                    "追従停止"
                } else {
                    "Tail stopped"
                }
                .to_owned(),
            );
            cx.notify();
            return;
        }
        match LogTailFollower::open(&lf.path, lf.encoding) {
            Ok(follower) => {
                let arc = Arc::new(Mutex::new(follower));
                lf.tail_active = true;
                lf.tail_paused = false;
                lf.tail_follower = Some(Arc::clone(&arc));
                lf.tail_status = Some(if is_ja { "追従中" } else { "Tailing" }.to_owned());
                let bg = cx.background_executor().clone();
                cx.spawn_in(window, async move |weak, cx| {
                    loop {
                        bg.timer(std::time::Duration::from_millis(500)).await;
                        let poll_res = bg
                            .spawn({
                                let arc = Arc::clone(&arc);
                                async move { arc.lock().ok().and_then(|mut f| f.poll_next().ok()) }
                            })
                            .await;
                        let keep_going = weak
                            .update(cx, |shell, cx| {
                                let is_ja_now = shell.language == Language::Japanese;
                                let Some(t) = shell.tabs.iter_mut().find(|t| t.view == view_id)
                                else {
                                    return false;
                                };
                                let Some(lf) = t.large_file.as_mut() else {
                                    return false;
                                };
                                if !lf.tail_active {
                                    return false;
                                }
                                if let Some(ev) = poll_res {
                                    match ev {
                                        TailEvent::Appended {
                                            byte_end,
                                            should_auto_scroll,
                                            ..
                                        } => {
                                            lf.file_size = byte_end;
                                            if should_auto_scroll {
                                                let target = byte_end.saturating_sub(4096);
                                                lf.jump_to_byte(target);
                                            }
                                            cx.notify();
                                        }
                                        TailEvent::Truncated { new_size, .. } => {
                                            lf.file_size = new_size;
                                            lf.tail_status = Some(
                                                if is_ja_now {
                                                    "切り詰め検知"
                                                } else {
                                                    "Truncated"
                                                }
                                                .to_owned(),
                                            );
                                            lf.jump_to_byte(0);
                                            cx.notify();
                                        }
                                        TailEvent::Rotated { new_size, .. } => {
                                            lf.file_size = new_size;
                                            lf.tail_status = Some(
                                                if is_ja_now {
                                                    "ローテーション検知"
                                                } else {
                                                    "Rotated"
                                                }
                                                .to_owned(),
                                            );
                                            lf.jump_to_byte(0);
                                            cx.notify();
                                        }
                                        TailEvent::Deleted => {
                                            lf.tail_status = Some(
                                                if is_ja_now {
                                                    "ファイル削除検知"
                                                } else {
                                                    "Deleted"
                                                }
                                                .to_owned(),
                                            );
                                            cx.notify();
                                        }
                                        TailEvent::NoChange => {}
                                    }
                                }
                                true
                            })
                            .unwrap_or(false);
                        if !keep_going {
                            break;
                        }
                    }
                })
                .detach();
                cx.notify();
            }
            Err(e) => {
                self.notice = Some(SharedString::from(format!(
                    "{}: {e}",
                    self.t(
                        "ログ追従を開始できませんでした",
                        "Failed to start log tailing"
                    )
                )));
                cx.notify();
            }
        }
    }

    /// Registers an `ExternalFileWatcher` for external-modification notifications on the background
    /// executor. Baseline SHA-256 is NEVER re-read from disk here; it is authoritatively bound to
    /// the exact bytes loaded into `LoadedFile` (B-P7-R3-01).
    pub(super) fn register_external_watcher(
        &mut self,
        view: crate::ViewId,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(Some(mount)) = self.editor.read(cx).app.document_mount_identity(view) {
            self.mount_runtime
                .record_observed(&path, mount, std::time::Instant::now());
        }
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let watcher = bg
                .spawn(async move {
                    ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly).ok()
                })
                .await;
            if let Some(w) = watcher {
                let _ = weak.update(cx, |shell, _| {
                    shell
                        .phase7
                        .external_watchers
                        .insert(view, Arc::new(Mutex::new(w)));
                });
            }
        })
        .detach();
    }

    /// R6-C: registers the watcher for the destination of a successful Save As
    /// (including an approved overwrite). On an SMB mount the registration
    /// carries the same single-use, content-identical refresh exemption as an
    /// in-place self-save; elsewhere it is the ordinary strict registration.
    /// R7 (IA-05): SHA-256 of the bytes the document's last save wrote
    /// (from the storage layer's verified baseline, not a disk re-read).
    /// R8-D: what the last save published (content, size, the published
    /// object's identity and mtime) for the watcher's exact refresh check.
    fn saved_generation(
        &self,
        view: crate::ViewId,
        cx: &Context<Self>,
    ) -> Option<momiji_storage::SelfSaveExpectation> {
        self.editor
            .read(cx)
            .app
            .document_loaded_file(view)
            .ok()
            .flatten()
            .and_then(|f| f.saved_generation())
    }

    pub(super) fn register_external_watcher_after_save(
        &mut self,
        view: crate::ViewId,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let on_smb = self
            .mount_runtime
            .known_network_mount_for_path(&path)
            .is_some_and(|id| {
                matches!(
                    id.kind,
                    momiji_storage::MountKind::Network(momiji_storage::NetworkProtocol::Smb)
                )
            });
        if let Ok(Some(mount)) = self.editor.read(cx).app.document_mount_identity(view) {
            self.mount_runtime
                .record_observed(&path, mount, std::time::Instant::now());
        }
        // R7 (IA-05): pin the new baseline to the SHA-256 of the bytes this
        // save wrote, so a change made between the save and this capture is
        // reported instead of becoming the baseline.
        let expected = self.saved_generation(view, cx);
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let watcher = bg
                .spawn(async move {
                    let mut w = if on_smb {
                        ExternalFileWatcher::watch_after_network_self_save(
                            &path,
                            ExternalConflictPolicy::NotifyOnly,
                        )
                    } else {
                        ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly)
                    }
                    .ok()?;
                    if let Some(sha) = expected {
                        w.pin_self_save(sha);
                    }
                    Some(w)
                })
                .await;
            if let Some(w) = watcher {
                let _ = weak.update(cx, |shell, _| {
                    shell
                        .phase7
                        .external_watchers
                        .insert(view, Arc::new(Mutex::new(w)));
                });
            }
        })
        .detach();
    }

    /// Records an active external-change conflict bound strictly to a unique `conflict_id`,
    /// `(view, doc_id, revision, path, kind)`, observed on-disk `FileFingerprint`, and
    /// shared-view count so every user choice re-verifies exact target & disk state (B-A4-01).
    #[cfg_attr(feature = "gui-test", track_caller)]
    pub(super) fn record_external_conflict_banner(
        &mut self,
        view: crate::ViewId,
        path: PathBuf,
        kind: ExternalChangeKind,
        disk_fingerprint: Option<momiji_storage::FileFingerprint>,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let (doc_id, doc_revision, shared_view_count, cached_identity) = {
            let ed = self.editor.read(cx);
            let st = ed.app.view_state(view).ok()?;
            let snap = ed.app.snapshot(view).ok()?;
            let count = ed.app.document_view_count(st.document);
            let cid = ed
                .app
                .document_arbitration_path_and_identity(view)
                .ok()
                .flatten()
                .and_then(|(_, id)| id);
            (st.document, snap.revision(), count, cid)
        };
        self.live_doc_registry
            .record_observed_conflict_with_identity(&path, cached_identity);
        // Phase 10-1-R1: two observers look at the file (the periodic look and the check when the
        // window is activated), and both report one change. The second report shows nothing
        // new: the user's decision about it, also a reload that is under way, goes on. The whole
        // fingerprint must be equal; anything else, or anything not known, is a new conflict.
        if disk_fingerprint.is_some()
            && let Some(known) = &mut self.phase7.external_conflict
            && (known.doc_id, known.doc_revision) == (doc_id, doc_revision)
            && known.path == path
            && known.disk_fingerprint == disk_fingerprint
            && shared_view_count <= known.shared_view_count
            && self
                .editor
                .read(cx)
                .app
                .view(known.view)
                .is_ok_and(|v| v.document == doc_id)
        {
            known.kind = kind;
            #[cfg(feature = "gui-test")]
            super::external_sync::reload_trace::note(format!(
                "same change again id={} kind={kind:?} from={}",
                known.conflict_id,
                std::panic::Location::caller().line(),
            ));
            let id = known.conflict_id;
            self.external_banner_shows(doc_id, &path, kind, disk_fingerprint.as_ref());
            cx.notify();
            return Some(id);
        }
        // Not read yet by the caller (a refused save): what the periodic look knows of the file is
        // shown until the capture below has read it, so the user can answer at once. An answer
        // holds for that state only: the reload and the overwrite compare the file with it.
        let unread = disk_fingerprint.is_none() && kind != ExternalChangeKind::Deleted;
        let disk_fingerprint = if unread {
            self.external_known_state(doc_id, &path)
        } else {
            disk_fingerprint
        };
        let conflict_id = self.phase7.next_conflict_id();
        #[cfg(feature = "gui-test")]
        super::external_sync::reload_trace::note(format!(
            "banner id={conflict_id} kind={kind:?} rev={doc_revision:?} {} cancels={} from={}",
            super::external_sync::reload_trace::short(disk_fingerprint.as_ref()),
            self.pending_diff_loads.len(),
            std::panic::Location::caller().line(),
        ));
        self.cancel_pending_conflict_reloads();
        self.external_banner_shows(doc_id, &path, kind, disk_fingerprint.as_ref());
        self.phase7.external_conflict = Some(ExternalConflictBannerState {
            conflict_id,
            view,
            doc_id,
            doc_revision,
            path: path.clone(),
            kind,
            disk_fingerprint: disk_fingerprint.clone(),
            shared_view_count,
        });
        // If caller did not already capture the current disk fingerprint (and file was not deleted),
        // capture it asynchronously off the GUI thread and attach it ONLY if `conflict_id` still matches.
        if unread && let Some(w) = window {
            let bg = cx.background_executor().clone();
            cx.spawn_in(w, async move |weak, cx| {
                let fp = bg
                    .spawn(async move {
                        momiji_storage::FileFingerprint::capture(
                            &path,
                            momiji_storage::DEFAULT_HASH_THRESHOLD_BYTES,
                        )
                        .ok()
                    })
                    .await;
                if let Some(captured) = fp {
                    let _ = weak.update(cx, |shell, cx| {
                        if let Some(c) = shell.phase7.external_conflict.as_mut()
                            && c.conflict_id == conflict_id
                        {
                            if c.disk_fingerprint.as_ref() == Some(&captured) {
                                return;
                            }
                            if c.disk_fingerprint.is_some() {
                                // The file has another state than the one shown: a new conflict.
                                let (view, path, kind) = (c.view, c.path.clone(), c.kind);
                                shell.record_external_conflict_banner(
                                    view,
                                    path,
                                    kind,
                                    Some(captured),
                                    None,
                                    cx,
                                );
                                return;
                            }
                            let kind = c.kind;
                            let path = c.path.clone();
                            c.disk_fingerprint = Some(captured.clone());
                            shell.external_banner_shows(doc_id, &path, kind, Some(&captured));
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
        }
        cx.notify();
        Some(conflict_id)
    }

    /// Runs `ExternalFileWatcher::recheck(is_dirty)` asynchronously on background executor
    /// for the active normal tab OR the active editable pane of a comparison tab (B-A4-01).
    /// `check` is held until the disk has answered ([`super::external_sync::ExternalSync::activation_check`]).
    pub(super) fn check_external_watcher_async(
        &mut self,
        check: Arc<()>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let view = if let Some(diff_id) = self.active_diff_tab_id() {
            let Some(dt) = self.diff_tabs.get(&diff_id) else {
                return;
            };
            let Some(v) = dt.side_view(dt.active_pane) else {
                return;
            };
            v
        } else {
            self.editor.read(cx).view
        };
        let (is_dirty, watched_path, doc_id) = {
            let ed = self.editor.read(cx);
            let st = ed.app.view_state(view).ok();
            (
                st.as_ref().is_some_and(|s| s.dirty),
                ed.app.document_path(view).ok().flatten(),
                st.map(|s| s.document),
            )
        };
        // Look up watcher for `view`, falling back to any surviving sibling view sharing `doc_id`
        // so closing a normal tab while a comparison tab still holds the Document keeps watching (B-A4-01).
        let watcher = self
            .phase7
            .external_watchers
            .get(&view)
            .cloned()
            .or_else(|| {
                let target_doc = doc_id?;
                let ed = self.editor.read(cx);
                self.phase7
                    .external_watchers
                    .iter()
                    .find(|(v, _)| ed.app.view(**v).is_ok_and(|e| e.document == target_doc))
                    .map(|(_, w)| Arc::clone(w))
            });
        let Some(watcher) = watcher else {
            return;
        };
        let origin = doc_id.and_then(|id| self.editor.read(cx).app.external_origin(id));
        let Some((watched_path, origin)) = watched_path.zip(origin) else {
            return;
        };
        let watched_path_then = watched_path.clone();
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg
                .spawn(async move {
                    let _check = check;
                    #[cfg(feature = "gui-test")]
                    super::external_sync::test_gate::pass();
                    let mut w = watcher.lock().ok()?;
                    // After Save As the old file's watcher stays until the new one is ready.
                    if watched_path_then != w.path() {
                        return None;
                    }
                    let (kind, action) = w.recheck(is_dirty).ok()?;
                    // Phase 8-7-2 (B): bind the conflict to the disk state this
                    // recheck observed. The `NotifyOnly` baseline is still the
                    // pre-change state; binding it made every later
                    // discard-reload or approved overwrite fail with
                    // `FileChanged` (A-4-R1 defect).
                    let fp = if kind == ExternalChangeKind::Deleted {
                        None
                    } else {
                        w.last_observed().cloned()
                    };
                    Some((kind, action, fp))
                })
                .await;
            if let Some((kind, action, fp)) = result
                && kind != ExternalChangeKind::Unchanged
            {
                #[cfg(feature = "gui-test")]
                super::external_sync::reload_trace::note(format!(
                    "activation check answers kind={kind:?} {}",
                    super::external_sync::reload_trace::short(fp.as_ref()),
                ));
                let _ = weak.update_in(cx, |shell, w, cx| {
                    shell.external_check_answered(
                        view,
                        watched_path,
                        &origin,
                        (kind, action, fp),
                        w,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// The answer of the check on activation: `found` for the version of the file in `origin`.
    pub(super) fn external_check_answered(
        &mut self,
        view: crate::ViewId,
        path: PathBuf,
        origin: &crate::external_reload::ExternalOrigin,
        found: (
            ExternalChangeKind,
            momiji_storage::ExternalConflictAction,
            Option<momiji_storage::FileFingerprint>,
        ),
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let (kind, action, fp) = found;
        // Found for a version of the file the document no longer has: dropped. The watcher learns
        // of a save a moment later than the document: the content the document saved is no
        // change by another program.
        let own = matches!(
            kind,
            ExternalChangeKind::ContentModified
                | ExternalChangeKind::ContentModifiedSameSize
                | ExternalChangeKind::ReplacedAtomically
        ) && fp.as_ref().is_some_and(|fp| origin.has_content_of(fp));
        if own || !self.editor.read(cx).app.external_origin_holds(origin) {
            return;
        }
        let shown = |shell: &Self| {
            shell
                .phase7
                .external_conflict
                .as_ref()
                .map(|c| c.conflict_id)
        };
        let before = shown(self);
        self.record_external_conflict_banner(view, path, kind, fp, Some(window), cx);
        if before.is_some() && shown(self) == before {
            // Already shown; the user may be reading, or reloading, by now.
            return;
        }
        let msg = match (kind, action) {
            (ExternalChangeKind::ContentModifiedSameSize, _) => self.t(
                "同サイズの外部変更を検知しました（未保存編集は保護されています）",
                "External same-size modification detected (unsaved edits preserved)",
            ),
            (ExternalChangeKind::Deleted, _) => self.t(
                "ファイルが外部で削除または移動されました（編集内容は保持されています）",
                "File was deleted or moved externally (edits preserved)",
            ),
            (ExternalChangeKind::SymlinkOrUnsafeChanged, _) => self.t(
                "シンボリックリンク・ハードリンク等の安全でない変化を検知しました",
                "Unsafe symlink/hardlink change detected on target file",
            ),
            (ExternalChangeKind::PermissionsOrAttributesChanged, _) => self.t(
                "ファイルの権限・所有者が外部で変更されました（内容は変わっていません）",
                "The file's permissions or owner changed externally (content unchanged)",
            ),
            (_, ExternalConflictAction::PreserveBothAndPrompt) => self.t(
                "ファイルが外部で変更されました（双方の内容を保全しています）",
                "File was modified externally (both versions preserved)",
            ),
            _ => self.t(
                "外部変更を検知しました",
                "External file modification detected",
            ),
        };
        self.notice = Some(SharedString::from(msg));
        cx.notify();
    }

    /// Updates `ExternalFileWatcher` after a verified self-save on background executor.
    /// Baseline SHA-256 is already updated atomically inside `LoadedFile::save` / `save_as_new_with_encoding`
    /// from the exact saved bytes (never re-read from disk, eliminating post-save race windows).
    pub(super) fn record_external_watcher_self_save(
        &mut self,
        view: crate::ViewId,
        after_save: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(watcher) = self.phase7.external_watchers.get(&view).cloned() else {
            return;
        };
        // R1 FC-01: after Save As the registered watcher still points at the OLD
        // path (a fresh watcher is registered for the new path by the caller).
        // Capturing a fingerprint of that stale path here would re-open the
        // previous file — which may be on a stopped network mount, where the
        // detached capture blocks in open() and delays process exit. The stale
        // baseline is irrelevant once the document lives at the new path, so
        // skip it; the fresh registration establishes the new baseline.
        // `try_lock`: a capture already in progress must never block the caller.
        let current_path = self.editor.read(cx).app.document_path(view).ok().flatten();
        match watcher.try_lock() {
            Ok(w) if current_path.as_deref() != Some(w.path()) => return,
            Ok(_) => {}
            Err(_) => return,
        }
        // R6-C: the delayed-attribute-refresh exemption applies only after a
        // successful save of a document on an SMB mount (stale smbfs
        // attribute cache); local files and reloads keep the strict baseline.
        let smb_save = after_save
            && current_path.as_deref().is_some_and(|p| {
                self.mount_runtime
                    .known_network_mount_for_path(p)
                    .is_some_and(|id| {
                        matches!(
                            id.kind,
                            momiji_storage::MountKind::Network(
                                momiji_storage::NetworkProtocol::Smb
                            )
                        )
                    })
            });
        // R7 (IA-05): only a completed save pins the baseline to its bytes.
        let expected = if after_save {
            self.saved_generation(view, cx)
        } else {
            None
        };
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |_, _| {
            bg.spawn(async move {
                if let Ok(mut w) = watcher.lock() {
                    let recorded = if smb_save {
                        w.record_self_save_on_network_mount()
                    } else {
                        w.record_self_save()
                    };
                    if recorded.is_ok()
                        && let Some(sha) = expected
                    {
                        w.pin_self_save(sha);
                    }
                }
            })
            .await;
        })
        .detach();
    }

    /// Phase 8-7-2 (B): after an approved discard & reload the watcher baseline
    /// is the exact fingerprint the reload verified (never a fresh capture,
    /// which could absorb a later external change or race a re-check into a
    /// spurious conflict). No I/O: the mutex is taken without blocking the GUI
    /// thread when free, otherwise on the background executor.
    pub(super) fn adopt_reloaded_watcher_baseline(
        &mut self,
        view: crate::ViewId,
        path: &std::path::Path,
        loaded: &momiji_storage::FileFingerprint,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(watcher) = self.phase7.external_watchers.get(&view).cloned() else {
            return;
        };
        match watcher.try_lock() {
            Ok(mut w) => {
                if w.path() == path {
                    w.adopt_reloaded(loaded.clone());
                }
                return;
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return,
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        let path = path.to_path_buf();
        let loaded = loaded.clone();
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |_, _| {
            bg.spawn(async move {
                if let Ok(mut w) = watcher.lock()
                    && w.path() == path
                {
                    w.adopt_reloaded(loaded);
                }
            })
            .await;
        })
        .detach();
    }

    /// Phase 10-1: removes the recovery records that are no longer needed, off the window's
    /// thread. What cannot be removed is tried again at the next call (every 30 seconds) and
    /// at the quit.
    pub(super) fn sweep_recovery_records(&mut self, cx: &mut Context<Self>) {
        if self.isolated || !self.phase7.lock_acquired {
            return;
        }
        if let Some(store) = self.phase7.recovery.clone()
            && store.has_obsolete()
        {
            cx.background_executor()
                .spawn(async move { _ = store.sweep_obsolete() })
                .detach();
        }
    }

    /// Phase 8-11-1: marks the drafts written or being written in this session that are no
    /// longer needed: the document is back to its saved content (an undo to the saved state,
    /// not saving) or no tab holds it any more (closed with "Don't Save"). A dirty document, or
    /// one whose save is in progress or uncertain, keeps its drafts. When the state of any open
    /// document cannot be read, nothing is marked (fail safe: a stale draft only shows an extra
    /// recovery candidate).
    ///
    /// Phase 10-1: the store knows every draft from the moment its text was taken, so also one
    /// that is still being written is found.
    pub(super) fn mark_unneeded_drafts(&mut self, cx: &gpui::App) {
        let Some(store) = self.phase7.recovery.clone() else {
            return;
        };
        let mut with_drafts = store.documents_with_drafts();
        if with_drafts.is_empty() {
            return;
        }
        let mut views: Vec<crate::ViewId> = Vec::new();
        for t in &self.tabs {
            if let Some(diff_id) = t.diff_tab {
                if let Some(dt) = self.diff_tabs.get(&diff_id) {
                    for side in [
                        super::diff_panel::DiffPaneSide::Left,
                        super::diff_panel::DiffPaneSide::Right,
                    ] {
                        if let Some(v) = dt.side_view(side) {
                            views.push(v);
                        }
                    }
                }
            } else {
                views.push(t.view);
            }
        }
        let mut open = std::collections::BTreeSet::new();
        for view in views {
            let Ok(st) = self.editor.read(cx).app.view_state(view) else {
                return;
            };
            let saving = matches!(
                st.save,
                crate::SaveStatus::InProgress | crate::SaveStatus::Uncertain
            );
            if let Some(id) = self.phase7.doc_ids.get(&st.document) {
                open.insert(id.clone());
                if st.dirty || saving {
                    with_drafts.remove(id);
                }
            }
        }
        // Phase 8-11-1-R1: a candidate the recovery banner still lists (also a damaged one) is
        // the user's to restore or discard.
        for candidate in &self.phase7.pending_recovery {
            if let Some(meta) = &candidate.meta {
                with_drafts.remove(&meta.doc_id);
            }
        }
        for id in &with_drafts {
            // Closed without saving: a text restored into it was given up as well.
            store.note_unneeded(id, !open.contains(id));
        }
        let doc_ids = &self.phase7.doc_ids;
        self.phase7
            .last_autosaved_revisions
            .retain(|d, _| doc_ids.get(d).is_none_or(|id| !with_drafts.contains(id)));
    }

    /// Phase 10-1: the text of the document was read again from its file. Its drafts hold what
    /// was there before. `given_up`: the user chose to discard the changes.
    pub(super) fn drafts_replaced_by_the_file(
        &mut self,
        document: crate::DocumentId,
        given_up: bool,
        cx: &mut Context<Self>,
    ) {
        self.phase7.last_autosaved_revisions.remove(&document);
        if let (Some(store), Some(id)) = (
            self.phase7.recovery.as_ref(),
            self.phase7.doc_ids.get(&document),
        ) {
            store.note_unneeded(id, given_up);
        }
        self.sweep_recovery_records(cx);
    }

    /// Writes versioned private autosave working copies for ALL dirty documents across ALL tabs
    /// (active, inactive, and untitled), deduplicated by `DocumentId`, skipping read-only large-file
    /// tabs and unchanged revisions. Captures O(1) Rope `Snapshot`s on GUI thread and performs text
    /// extraction, hashing, and disk I/O off the GUI thread using the load/save baseline fingerprint.
    pub(super) fn trigger_private_autosave(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.isolated || !self.phase7.lock_acquired {
            return;
        }
        let Some(store) = self.phase7.recovery.clone() else {
            return;
        };
        if self
            .phase7
            .autosave_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.phase7
                .autosave_reschedule
                .store(true, Ordering::Release);
            return;
        }

        self.mark_unneeded_drafts(cx);

        struct AutosaveJob {
            internal_doc_id: crate::DocumentId,
            doc_id: String,
            ticket: momiji_storage::DraftTicket,
            rev: momiji_core::Revision,
            path: Option<PathBuf>,
            baseline_sha256: Option<String>,
            encoding: Encoding,
            has_bom: bool,
            le: LineEnding,
            snapshot: momiji_core::Snapshot,
        }

        // Collect all unique dirty non-large-file documents across BOTH normal tabs AND BOTH
        // sides of every comparison tab (`seen_docs` prevents duplicate autosaves for shared
        // Documents; comparison-only dirty Documents are fully protected — A-4 §9).
        let mut seen_docs = std::collections::BTreeSet::new();
        let mut jobs: Vec<AutosaveJob> = Vec::new();
        let mut tab_views: Vec<(crate::ViewId, bool)> = Vec::new();
        for t in &self.tabs {
            if let Some(diff_id) = t.diff_tab {
                if let Some(dt) = self.diff_tabs.get(&diff_id) {
                    if let Some(lv) = dt.side_view(super::diff_panel::DiffPaneSide::Left) {
                        tab_views.push((lv, false));
                    }
                    if let Some(rv) = dt.side_view(super::diff_panel::DiffPaneSide::Right) {
                        tab_views.push((rv, false));
                    }
                }
            } else {
                tab_views.push((
                    t.view,
                    t.large_file.is_some() || t.lazy_large_file.is_some(),
                ));
            }
        }
        for (view, is_large) in tab_views {
            if is_large {
                continue;
            }
            let extracted = {
                let ed = self.editor.read(cx);
                let Ok(st) = ed.app.view_state(view) else {
                    continue;
                };
                if !st.dirty || !seen_docs.insert(st.document) {
                    continue;
                }
                let Ok(snap) = ed.app.snapshot(view) else {
                    continue;
                };
                let rev = snap.revision();
                if self.phase7.last_autosaved_revisions.get(&st.document) == Some(&rev) {
                    continue;
                }
                let info = ed.app.file_info(view).ok();
                let path = info
                    .as_ref()
                    .and_then(|i| i.path.clone().or_else(|| i.recovered_source_path.clone()));
                let baseline_sha256 = info.as_ref().and_then(|i| i.baseline_sha256.clone());
                let encoding = info.as_ref().map(|i| i.encoding).unwrap_or(Encoding::Utf8);
                let has_bom = info
                    .as_ref()
                    .map(|i| i.has_bom)
                    .unwrap_or(encoding == Encoding::Utf8Bom);
                let le = ed
                    .app
                    .line_endings(view)
                    .map(|counts| {
                        if counts.crlf > counts.lf && counts.crlf >= counts.cr {
                            LineEnding::CrLf
                        } else if counts.cr > counts.lf {
                            LineEnding::Cr
                        } else {
                            LineEnding::Lf
                        }
                    })
                    .unwrap_or(LineEnding::Lf);
                (
                    st.document,
                    rev,
                    path,
                    baseline_sha256,
                    encoding,
                    has_bom,
                    le,
                    snap,
                )
            };
            let persistent_id = self.phase7.persistent_doc_id(extracted.0);
            let ticket = match store.issue_draft(&persistent_id, extracted.1.generation()) {
                Ok(ticket) => ticket,
                Err(error) => {
                    self.notice = Some(SharedString::from(format!(
                        "{}: {error}",
                        self.t(
                            "復旧データを保存できませんでした",
                            "Recovery data was not saved"
                        )
                    )));
                    continue;
                }
            };
            jobs.push(AutosaveJob {
                internal_doc_id: extracted.0,
                ticket,
                doc_id: persistent_id,
                rev: extracted.1,
                path: extracted.2,
                baseline_sha256: extracted.3,
                encoding: extracted.4,
                has_bom: extracted.5,
                le: extracted.6,
                snapshot: extracted.7,
            });
        }

        if jobs.is_empty() && !store.has_obsolete() {
            self.phase7
                .autosave_in_flight
                .store(false, Ordering::Release);
            return;
        }

        let in_flight = Arc::clone(&self.phase7.autosave_in_flight);
        let reschedule = Arc::clone(&self.phase7.autosave_reschedule);
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            type Written = (crate::DocumentId, String, u64, momiji_core::Revision);
            let (first_error, written): (Option<String>, Vec<Written>) = bg
                .spawn(async move {
                    let mut err_msg = None;
                    let mut ok_revs = Vec::new();
                    // Phase 8-11-1: drafts no longer needed go first (only `Draft`
                    // generations; a failure here only leaves an extra candidate).
                    let _ = store.sweep_obsolete();
                    for job in jobs {
                        // R6 R5-02: stream the snapshot chunks into the durable writer
                        // (no document-sized Vec). Use the load/last-save baseline SHA-256
                        // (NEVER re-hash disk at autosave time, which would mask external
                        // modifications that occurred after opening).
                        let snapshot_for_write = &job.snapshot;
                        let write_content = |w: &mut dyn std::io::Write| -> std::io::Result<()> {
                            for chunk in snapshot_for_write.chunks() {
                                w.write_all(chunk.as_bytes())?;
                                #[cfg(feature = "gui-test")]
                                super::p10_1_harness::wait_at_draft_gate();
                            }
                            Ok(())
                        };
                        let source = momiji_storage::DraftSource {
                            path: job.path.as_deref(),
                            sha256: job.baseline_sha256.as_deref(),
                            encoding: job.encoding,
                            has_bom: job.has_bom,
                            line_ending: job.le,
                        };
                        match store.write_draft(&job.ticket, &source, &write_content) {
                            Ok(Some(meta)) => ok_revs.push((
                                job.internal_doc_id,
                                job.doc_id,
                                meta.generation,
                                job.rev,
                            )),
                            // Saved or given up in the meantime.
                            Ok(None) => {}
                            Err(e) => {
                                if err_msg.is_none() {
                                    err_msg = Some(e.to_string());
                                }
                            }
                        }
                    }
                    (err_msg, ok_revs)
                })
                .await;
            in_flight.store(false, Ordering::Release);
            let need_rerun = reschedule.swap(false, Ordering::AcqRel);
            let _ = weak.update_in(cx, |shell, w, cx| {
                // Phase 10-1: a draft given up since it was written protects nothing: the same
                // revision may need one again (its file was deleted outside).
                let store = shell.phase7.recovery.clone();
                for (did, id, generation, rev) in written {
                    if store
                        .as_ref()
                        .is_some_and(|s| s.draft_is_current(&id, generation))
                    {
                        shell.phase7.last_autosaved_revisions.insert(did, rev);
                    }
                }
                if let Some(err) = first_error {
                    shell.notice = Some(SharedString::from(format!(
                        "{}: {err}",
                        shell.t(
                            "自動保存に失敗しました（未保存状態は維持されます）",
                            "Autosave failed (unsaved dirty state preserved)",
                        )
                    )));
                    cx.notify();
                }
                if need_rerun {
                    shell.trigger_private_autosave(w, cx);
                }
            });
        })
        .detach();
    }

    /// Saves `SessionState` via `SessionStore` with REAL caret, selection, scroll viewport,
    /// per-tab display mode (including Outline selected node), split ratio, and actual window bounds.
    pub(super) fn persist_phase7_session(
        &mut self,
        clean_exit: bool,
        window: &Window,
        cx: &gpui::App,
    ) -> bool {
        match self.next_session_write(clean_exit, window, cx) {
            Some(write) => write.run_within(SESSION_WRITE_WAIT),
            None => true,
        }
    }

    /// Phase 9-3 (P92R1-IA-01): the periodic snapshot. The state is taken now; the file, which
    /// is flushed to the disk, is written on a background thread. On the window's thread the
    /// write made the window wait for a busy disk (a large save), every 30 seconds.
    pub(super) fn persist_phase7_session_in_background(&mut self, window: &Window, cx: &gpui::App) {
        if let Some(write) = self.next_session_write(false, window, cx) {
            cx.background_executor()
                .spawn(async move { write.run_unless_busy() })
                .detach();
        }
    }

    fn next_session_write(
        &mut self,
        clean_exit: bool,
        window: &Window,
        cx: &gpui::App,
    ) -> Option<SessionWrite> {
        if self.isolated || !self.phase7.lock_acquired {
            return None;
        }
        let store = self.phase7.session.clone()?;
        let bounds = window.bounds();
        let win_rect = WindowRect {
            x: f32::from(bounds.origin.x) as i32,
            y: f32::from(bounds.origin.y) as i32,
            width: f32::from(bounds.size.width).max(470.0) as u32,
            height: f32::from(bounds.size.height).max(320.0) as u32,
        };
        let ed = self.editor.read(cx);
        let mut tabs: Vec<SessionTab> = Vec::with_capacity(self.tabs.len());
        let mut diff_tabs: Vec<SessionDiffTab> = Vec::new();
        for (idx, t) in self.tabs.iter().enumerate() {
            if t.folder_compare_tab.is_some() {
                continue;
            }
            if let Some(diff_id) = t.diff_tab {
                if let Some(large) = self.large_diff_tabs.get(&diff_id) {
                    diff_tabs.push(large.session_metadata(idx));
                    continue;
                }
                // Lightweight comparison tab persistence (A-4 §10):
                // Persists ONLY tab order, side identities/paths/recovery refs, options, pane state;
                // NEVER persists diff results, hunks, visual indices, workers, or clipboard text.
                if let Some(dt) = self.diff_tabs.get(&diff_id) {
                    let mut build_side =
                        |side: super::diff_panel::DiffPaneSide| -> SessionDiffSide {
                            if let Some(v) = dt.side_view(side) {
                                let st = ed.app.view_state(v).ok();
                                let info = ed.app.file_info(v).ok();
                                let path = info.as_ref().and_then(|i| i.path.clone());
                                let doc_id = st
                                    .as_ref()
                                    .map(|s| self.phase7.persistent_doc_id(s.document));
                                let recovery_doc_id = if st.as_ref().is_some_and(|s| s.dirty) {
                                    doc_id.clone()
                                } else {
                                    None
                                };
                                SessionDiffSide {
                                    doc_id,
                                    path,
                                    recovery_doc_id,
                                    read_only: dt.side_read_only(side, &ed.app),
                                }
                            } else {
                                // ReadOnlyText (e.g. Clipboard): never persist clipboard payload!
                                SessionDiffSide {
                                    doc_id: None,
                                    path: None,
                                    recovery_doc_id: None,
                                    read_only: true,
                                }
                            }
                        };
                    let opts = dt.session.options();
                    let options_bits = diff_options_to_bits(opts);
                    diff_tabs.push(SessionDiffTab {
                        tab_index: idx,
                        left: build_side(super::diff_panel::DiffPaneSide::Left),
                        right: build_side(super::diff_panel::DiffPaneSide::Right),
                        options_bits,
                        swapped: dt.swapped,
                        active_pane_right: dt.active_pane == super::diff_panel::DiffPaneSide::Right,
                        sync_scroll: dt.scroll.sync_scroll,
                        split_ratio_pct: (dt.split_ratio * 100.0).round().clamp(20.0, 80.0) as u8,
                        visual_top_row: dt.scroll.visual_top_row,
                    });
                }
                continue;
            }
            let is_large = t.large_file.is_some() || t.lazy_large_file.is_some();
            let path = t
                .large_file
                .as_ref()
                .map(|lf| lf.path.clone())
                .or_else(|| t.lazy_large_file.as_ref().map(|(p, _, _)| p.clone()))
                .or_else(|| t.pending_session_path.clone())
                .or_else(|| ed.app.file_info(t.view).ok().and_then(|i| i.path));
            let state = ed.app.view_state(t.view).ok();
            let doc_id = state
                .as_ref()
                .map(|s| self.phase7.persistent_doc_id(s.document))
                .unwrap_or_else(|| format!("tab_{idx}"));
            let (caret_byte, selection_start, selection_end, scroll_y) =
                if let Some(lf) = t.large_file.as_ref() {
                    (lf.viewport_byte, lf.viewport_byte, lf.viewport_byte, 0u32)
                } else if let Some((_, _, vp_byte)) = t.lazy_large_file.as_ref() {
                    (*vp_byte, *vp_byte, *vp_byte, 0u32)
                } else if let Some(st) = state.as_ref() {
                    let (anchor, head) = st
                        .selections
                        .first()
                        .map(|sel| (sel.anchor.0 as u64, sel.head.0 as u64))
                        .unwrap_or((0, 0));
                    (
                        head,
                        anchor,
                        head,
                        st.viewport.0.min(u32::MAX as usize) as u32,
                    )
                } else {
                    (0, 0, 0, 0)
                };
            let display_mode = match t.outline.view_mode {
                super::outline_panel::TabViewMode::Outline => {
                    if let Some(sel_id) = &t.outline.selected_id {
                        format!("Outline:{sel_id}")
                    } else {
                        "Outline".to_owned()
                    }
                }
                other => format!("{other:?}"),
            };
            let tab_split_pct = (t
                .markdown_split_ratio
                .unwrap_or(self.markdown_cfg.split_ratio)
                * 100.0)
                .round()
                .clamp(20.0, 80.0) as u8;
            tabs.push(SessionTab {
                doc_id: doc_id.clone(),
                path: path.clone(),
                display_mode,
                split_ratio_pct: tab_split_pct,
                caret_byte,
                selection_start,
                selection_end,
                scroll_y,
                recovery_doc_id: if path.is_none() { Some(doc_id) } else { None },
                is_large_file: is_large,
            });
        }
        let folder_compare_tabs = self.collect_session_folder_compare_tabs();
        let state = SessionState {
            clean_exit,
            active_tab: self.active,
            window: win_rect,
            tabs,
            diff_tabs,
            folder_compare_tabs,
        };
        // R5 R4-02: report persistence success so a confirmed quit can refuse to exit
        // (fail-closed) instead of silently losing session/recovery information.
        Some(SessionWrite::new(store, state, &self.phase7.session_order))
    }

    /// Synchronously persists recovery autosaves for every currently dirty document before a
    /// confirmed quit completes (Phase 8-6-2B-R5 R4-02). The periodic autosave is asynchronous;
    /// quitting immediately after confirmation would otherwise race it and could lose the very
    /// edits the user just agreed to preserve as recovery drafts. Runs only on the confirmed-quit
    /// path (never per keystroke/edit), writes only to the private local recovery store, and
    /// returns `Err` on the first failure so the caller can refuse to exit safely.
    pub(super) fn persist_recovery_for_quit(
        &mut self,
        window: &Window,
        cx: &gpui::App,
    ) -> Result<(), String> {
        #[cfg(feature = "gui-test")]
        if super::quit_recovery_fail_for_test() {
            return Err("recovery persistence forced to fail (gui-test hook)".to_owned());
        }
        // R6 R5-01: isolated (fixture) mode has no recovery store by design and is distinct
        // from the production contract (production Shell is never isolated). In production,
        // a missing store/lock is NOT success when recovery is needed: the scan below
        // determines need fail-closed (unreadable state of a candidate document aborts),
        // and the store is required only when at least one document actually needs a
        // quit-time draft. Clean quits with no recovery need still succeed.
        if self.isolated {
            return Ok(());
        }
        let store = if self.phase7.lock_acquired {
            self.phase7.recovery.clone()
        } else {
            None
        };
        let _ = window;
        // Phase 8-11-1: drafts that are no longer needed (a document back to its saved
        // content, or closed with "Don't Save") must not come back as recovery candidates
        // at the next start. Phase 10-1: also one that is still being written; it stops at
        // its next piece of text. The files go at the end, after the drafts still needed.
        if store.is_some() {
            self.mark_unneeded_drafts(cx);
        }
        // Collect dirty documents the same way `trigger_private_autosave` does (all tabs and
        // both diff sides, deduplicated, skipping read-only large-file tabs).
        struct QuitAutosaveJob {
            internal_doc_id: crate::DocumentId,
            doc_id: String,
            ticket: Option<momiji_storage::DraftTicket>,
            rev: momiji_core::Revision,
            path: Option<PathBuf>,
            baseline_sha256: Option<String>,
            encoding: Encoding,
            has_bom: bool,
            le: LineEnding,
            snapshot: momiji_core::Snapshot,
        }
        let mut seen_docs = std::collections::BTreeSet::new();
        let mut jobs: Vec<QuitAutosaveJob> = Vec::new();
        let mut tab_views: Vec<(crate::ViewId, bool)> = Vec::new();
        for t in &self.tabs {
            if let Some(diff_id) = t.diff_tab {
                if let Some(dt) = self.diff_tabs.get(&diff_id) {
                    if let Some(lv) = dt.side_view(super::diff_panel::DiffPaneSide::Left) {
                        tab_views.push((lv, false));
                    }
                    if let Some(rv) = dt.side_view(super::diff_panel::DiffPaneSide::Right) {
                        tab_views.push((rv, false));
                    }
                }
            } else {
                tab_views.push((
                    t.view,
                    t.large_file.is_some() || t.lazy_large_file.is_some(),
                ));
            }
        }
        for (view, is_large) in tab_views {
            if is_large {
                continue;
            }
            let ed = self.editor.read(cx);
            // R6 R5-01: fail closed — never silently skip a document whose state cannot
            // be verified at quit time.
            let st = ed
                .app
                .view_state(view)
                .map_err(|e| format!("cannot verify document state for quit-time recovery: {e}"))?;
            // An Uncertain/InProgress save of a clean-at-save-revision document can still have
            // a snapshot newer than the last autosave; persist dirty docs and any doc whose
            // revision differs from the last autosaved revision.
            let last_saved_rev = self
                .phase7
                .last_autosaved_revisions
                .get(&st.document)
                .copied();
            let snap = ed
                .app
                .snapshot(view)
                .map_err(|e| format!("cannot snapshot document for quit-time recovery: {e}"))?;
            let rev = snap.revision();
            let is_uncertain_or_inflight = matches!(
                st.save,
                crate::SaveStatus::InProgress | crate::SaveStatus::Uncertain
            );
            if !st.dirty && !is_uncertain_or_inflight {
                continue;
            }
            if !seen_docs.insert(st.document) {
                continue;
            }
            // R6-R1 (R6-02): revision equality alone never proves preservation. Skip only
            // for a plain-dirty document whose exact revision has a *verified* draft in the
            // store right now. In-flight/uncertain saves are never skipped (their
            // PendingCommit/draft must be re-preserved at quit), and without a store the
            // document stays in the job list so the fail-closed store check below applies.
            let doc_id_str = self.phase7.persistent_doc_id(st.document);
            let already_preserved = st.dirty
                && !is_uncertain_or_inflight
                && last_saved_rev == Some(rev)
                && store
                    .as_ref()
                    .is_some_and(|s| s.has_valid_draft(&doc_id_str, rev.generation()));
            if already_preserved {
                continue;
            }
            // R6 R5-01: a needed recovery draft must preserve faithful metadata; unreadable
            // file info / line endings fail closed instead of silently degrading to an
            // untitled UTF-8 draft.
            let info = ed
                .app
                .file_info(view)
                .map_err(|e| format!("cannot read file info for quit-time recovery: {e}"))?;
            let path = info
                .path
                .clone()
                .or_else(|| info.recovered_source_path.clone());
            let baseline_sha256 = info.baseline_sha256.clone();
            let encoding = info.encoding;
            let has_bom = info.has_bom;
            let counts = ed
                .app
                .line_endings(view)
                .map_err(|e| format!("cannot read line endings for quit-time recovery: {e}"))?;
            let le = if counts.crlf > counts.lf && counts.crlf >= counts.cr {
                LineEnding::CrLf
            } else if counts.cr > counts.lf {
                LineEnding::Cr
            } else {
                LineEnding::Lf
            };
            jobs.push(QuitAutosaveJob {
                internal_doc_id: st.document,
                ticket: store
                    .as_ref()
                    .map(|s| s.issue_draft(&doc_id_str, rev.generation()))
                    .transpose()
                    .map_err(|e| format!("quit-time recovery autosave failed: {e}"))?,
                doc_id: doc_id_str,
                rev,
                path,
                baseline_sha256,
                encoding,
                has_bom,
                le,
                snapshot: snap,
            });
        }
        // R6 R5-01: the store is required only when a draft is actually needed. When it is
        // unavailable (lock not held / initialization failed), refuse to quit so the user
        // can save locally instead of losing recovery information.
        let Some(store) = store else {
            if jobs.is_empty() {
                return Ok(());
            }
            return Err(
                "recovery store unavailable (instance lock not held or store initialization failed)"
                    .to_owned(),
            );
        };
        let mut saved_revs: Vec<(crate::DocumentId, momiji_core::Revision)> = Vec::new();
        for job in jobs {
            let Some(ticket) = &job.ticket else { continue };
            // R6 R5-02: stream snapshot chunks through the bounded durable writer
            // (no document-sized Vec at quit time, even for 64 MiB documents).
            let write_content = |w: &mut dyn std::io::Write| -> std::io::Result<()> {
                for chunk in job.snapshot.chunks() {
                    w.write_all(chunk.as_bytes())?;
                }
                Ok(())
            };
            let source = momiji_storage::DraftSource {
                path: job.path.as_deref(),
                sha256: job.baseline_sha256.as_deref(),
                encoding: job.encoding,
                has_bom: job.has_bom,
                line_ending: job.le,
            };
            // Only this thread gives drafts up, so `None` cannot happen; it would mean that
            // the text is not kept.
            store
                .write_draft(ticket, &source, &write_content)
                .map_err(|e| format!("quit-time recovery autosave failed: {e}"))?
                .ok_or("quit-time recovery autosave was given up")?;
            store.note_newer_draft(&job.doc_id);
            saved_revs.push((job.internal_doc_id, job.rev));
        }
        // Phase 10-1: a failure here never stops the quit; it only leaves an extra candidate.
        store.wait_for_obsolete_writers(Duration::from_millis(1000));
        let _ = store.sweep_obsolete();
        for (did, rev) in saved_revs {
            self.phase7.last_autosaved_revisions.insert(did, rev);
        }
        Ok(())
    }

    /// Restores saved session on startup using the ACTUAL OS display bounds (no hardcoded 1920x1080),
    /// returning the set of already-restored file paths so CLI args are deduplicated cleanly.
    pub(super) fn restore_phase7_session_on_startup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> std::collections::BTreeSet<PathBuf> {
        let mut restored_paths = std::collections::BTreeSet::new();
        if self.isolated || !self.phase7.lock_acquired {
            return restored_paths;
        }
        let Some(store) = self.phase7.session.clone() else {
            return restored_paths;
        };
        // Query actual display bounds from GPUI window/display instead of hardcoded 1920x1080.
        let display = window
            .display(cx)
            .map(|d| {
                let b = d.bounds();
                WindowRect {
                    x: f32::from(b.origin.x) as i32,
                    y: f32::from(b.origin.y) as i32,
                    width: f32::from(b.size.width).max(640.0) as u32,
                    height: f32::from(b.size.height).max(480.0) as u32,
                }
            })
            .unwrap_or(WindowRect {
                x: 0,
                y: 0,
                width: 1280,
                height: 800,
            });
        // Phase 8-6-2B A-04: Never issue synchronous lstat/open against restored tab paths on the
        // GUI startup thread (which may be on disconnected/stalled SMB shares); background tab
        // materialization workers perform the actual disk probe and readability check.
        let Ok(Some(restored)) =
            store.restore_without_disk_probe(display, DEFAULT_MAX_EDITABLE_BYTES)
        else {
            return restored_paths;
        };
        // Apply clamped window size safely inside current display area.
        window.resize(gpui::size(
            px(restored.window.width as f32),
            px(restored.window.height as f32),
        ));
        for rt in &restored.tabs {
            if let Some(p) = &rt.tab.path {
                restored_paths.insert(p.clone());
            }
        }
        self.apply_restored_session(restored, window, cx);
        restored_paths
    }

    fn has_valid_recovery_for_doc(&self, doc_id: &str) -> bool {
        self.phase7.pending_recovery.iter().any(|c| {
            matches!(
                c.status,
                RecoveryCandidateStatus::Valid
                    | RecoveryCandidateStatus::AmbiguousSourceChanged
                    | RecoveryCandidateStatus::InterruptedNormalSave
            ) && c.recovered_content.is_some()
                && c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some(doc_id)
        })
    }

    pub(super) fn diff_side_needs_recovery(&self, side: &SessionDiffSide) -> bool {
        if side.read_only {
            return false;
        }
        // Phase 10-1: also when the session was stored before the draft was written. Opening
        // the file under the id of a draft the user has not seen would hide the draft.
        let Some(rec_id) = recovery_key(side) else {
            return false;
        };
        !self.phase7.restored_doc_map.contains_key(rec_id)
            && self.has_valid_recovery_for_doc(rec_id)
    }

    fn diff_side_is_restorable(&self, side: &SessionDiffSide) -> bool {
        if side.read_only {
            // Read-only disk snapshot requires a valid path (clipboard/transient payloads are never persisted).
            return side.path.is_some();
        }
        if side.path.is_some() {
            return true;
        }
        if let Some(rec_id) = side.recovery_doc_id.as_deref() {
            return self.phase7.restored_doc_map.contains_key(rec_id)
                || self.has_valid_recovery_for_doc(rec_id);
        }
        if let Some(doc_id) = side.doc_id.as_deref() {
            return self.phase7.restored_doc_map.contains_key(doc_id);
        }
        false
    }

    pub(super) fn apply_restored_session(
        &mut self,
        restored: RestoredSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.phase7.restored_doc_map.clear();
        self.phase7.pending_recovery_diff_tabs.clear();
        self.phase7.pending_recovery_normal_slots.clear();
        let mut missing_count = 0usize;
        let mut diff_restore_failures = 0usize;
        let orig_active = restored.active_tab;

        enum RestoredItem {
            Normal(momiji_storage::RestoredTab),
            Diff(momiji_storage::RestoredDiffTab),
        }

        // 1. Reconstruct exact original mixed tab order (normal tabs + comparison tabs by `tab_index`)
        //    so interleaved order and `active_tab` (including active comparison tabs) are preserved (B-A4-02).
        let total_orig = restored.tabs.len() + restored.diff_tabs.len();
        let mut diffs_by_pos: std::collections::BTreeMap<
            usize,
            Vec<momiji_storage::RestoredDiffTab>,
        > = std::collections::BTreeMap::new();
        for rdt in restored.diff_tabs {
            diffs_by_pos.entry(rdt.tab.tab_index).or_default().push(rdt);
        }
        let mut normal_iter = restored.tabs.into_iter();
        let mut ordered: Vec<(usize, RestoredItem)> = Vec::with_capacity(total_orig);
        let mut orig_pos = 0usize;
        while orig_pos < total_orig || !diffs_by_pos.is_empty() {
            if let Some(list) = diffs_by_pos.remove(&orig_pos) {
                for rdt in list {
                    ordered.push((orig_pos, RestoredItem::Diff(rdt)));
                    orig_pos += 1;
                }
            } else if let Some(rt) = normal_iter.next() {
                ordered.push((orig_pos, RestoredItem::Normal(rt)));
                orig_pos += 1;
            } else if let Some((&next_key, _)) = diffs_by_pos.iter().next() {
                if let Some(list) = diffs_by_pos.remove(&next_key) {
                    for rdt in list {
                        ordered.push((next_key, RestoredItem::Diff(rdt)));
                    }
                }
                orig_pos = next_key.saturating_add(1);
            } else {
                break;
            }
        }
        for rt in normal_iter {
            ordered.push((orig_pos, RestoredItem::Normal(rt)));
            orig_pos += 1;
        }

        // Filter out non-restorable items (never auto-create missing files; never silently swallow failures).
        let mut valid_items: Vec<(usize, RestoredItem)> = Vec::new();
        for (o_idx, item) in ordered {
            match item {
                RestoredItem::Normal(rt) => match rt.status {
                    RestoredTabStatus::MissingOrUnreadable => missing_count += 1,
                    _ => valid_items.push((o_idx, RestoredItem::Normal(rt))),
                },
                RestoredItem::Diff(rdt) => match rdt.status {
                    RestoredDiffTabStatus::Ready
                        if rdt.tab.is_large_byte_comparison()
                            || (self.diff_side_is_restorable(&rdt.tab.left)
                                && self.diff_side_is_restorable(&rdt.tab.right)) =>
                    {
                        valid_items.push((o_idx, RestoredItem::Diff(rdt)));
                    }
                    _ => diff_restore_failures += 1,
                },
            }
        }

        if valid_items.is_empty() {
            let folder_failures =
                self.restore_session_folder_compare_tabs(&restored.folder_compare_tabs, window, cx);
            if missing_count > 0 || diff_restore_failures > 0 || folder_failures > 0 {
                self.notice = Some(SharedString::from(format!(
                    "{} (files={missing_count}, diff_tabs={diff_restore_failures}, folder_tabs={folder_failures})",
                    self.t(
                        "前回のセッションで復元できない項目を安全にスキップしました（未保存文書は独立復旧可能です）",
                        "Safely skipped unrestorable session items (unsaved documents remain independently recoverable)",
                    )
                )));
            }
            return;
        }

        let target_active_idx = valid_items
            .iter()
            .position(|(orig_idx, _)| *orig_idx == orig_active)
            .unwrap_or_else(|| {
                valid_items
                    .iter()
                    .rposition(|(orig_idx, _)| *orig_idx < orig_active)
                    .unwrap_or(0)
            });

        // Replace the single default blank untitled startup tab if untouched so no extra untitled tab appears.
        let replace_initial_blank = self.tabs.len() == 1
            && self.tabs[0].large_file.is_none()
            && self.tabs[0].diff_tab.is_none()
            && self
                .editor
                .read(cx)
                .app
                .view_state(self.tabs[0].view)
                .ok()
                .is_some_and(|st| {
                    !st.dirty
                        && self
                            .editor
                            .read(cx)
                            .app
                            .file_info(self.tabs[0].view)
                            .ok()
                            .and_then(|i| i.path)
                            .is_none()
                        && self
                            .editor
                            .read(cx)
                            .app
                            .snapshot(self.tabs[0].view)
                            .ok()
                            .map(|s| s.byte_len() == 0)
                            .unwrap_or(false)
                });

        if replace_initial_blank {
            self.tabs.clear();
            self.active = 0;
        }

        let base_index = self.tabs.len();
        let final_active_index = base_index + target_active_idx;
        let mut scheduled_slots: Vec<(u64, usize, RestoredItem)> =
            Vec::with_capacity(valid_items.len());

        // 2. Synchronously reserve EVERY tab slot (both normal AND comparison tabs) in exact saved
        //    order before launching ANY async load so completion order can NEVER scramble tabs (B-A4-02).
        for (slot_offset, (_, item)) in valid_items.into_iter().enumerate() {
            let slot_id = self.phase7.next_restore_slot_id();
            let placeholder_view = self.editor.update(cx, |editor, _| {
                let doc = editor
                    .app
                    .create_document("")
                    .expect("create session restore slot doc");
                let view = editor
                    .app
                    .add_view(doc, crate::Mode::Text)
                    .expect("create session restore slot view");
                // Phase 8-8-4 (Stage C): text typed into a slot that is still loading would be
                // dropped when the slot's real document arrives, so the placeholder is read-only.
                let _ = editor.app.set_view_read_only(view, true);
                view
            });
            match &item {
                RestoredItem::Normal(rt) => {
                    let ratio = (rt.tab.split_ratio_pct.clamp(20, 80) as f32) / 100.0;
                    let (mode, outline_node) = parse_session_display_mode(&rt.tab.display_mode);
                    let label = rt
                        .tab
                        .path
                        .as_deref()
                        .map(super::shell_io::path_label)
                        .unwrap_or_else(|| SharedString::from(self.t("無題", "Untitled")));
                    let mut tab = super::Tab::new(placeholder_view, label);
                    tab.markdown_split_ratio = Some(ratio);
                    tab.outline.view_mode = mode;
                    tab.outline.selected_id = outline_node
                        .as_deref()
                        .and_then(|s| u64::from_str_radix(s, 16).ok())
                        .map(momiji_core::outline::OutlineNodeId);
                    tab.restore_slot_id = Some(slot_id);
                    tab.pending_session_path = rt.tab.path.clone();
                    if rt.status == RestoredTabStatus::LazyLargeFile
                        && let Some(path) = rt.tab.path.clone()
                        && base_index + slot_offset != final_active_index
                    {
                        tab.lazy_large_file = Some((path, None, rt.tab.caret_byte));
                    }
                    self.tabs.push(tab);
                }
                RestoredItem::Diff(rdt) => {
                    let l_name = rdt
                        .tab
                        .left
                        .path
                        .as_deref()
                        .map(super::shell_io::path_label)
                        .unwrap_or_else(|| SharedString::from("L"));
                    let r_name = rdt
                        .tab
                        .right
                        .path
                        .as_deref()
                        .map(super::shell_io::path_label)
                        .unwrap_or_else(|| SharedString::from("R"));
                    let label = SharedString::from(format!(
                        "{}: {l_name} ↔ {r_name}",
                        self.t("比較", "Diff")
                    ));
                    let mut tab = super::Tab::new(placeholder_view, label);
                    tab.restore_slot_id = Some(slot_id);
                    self.tabs.push(tab);
                }
            }
            scheduled_slots.push((slot_id, base_index + slot_offset, item));
        }

        let target_slot_id = scheduled_slots
            .get(target_active_idx)
            .map(|(sid, _, _)| *sid);
        self.phase7.restoring_active_slot = target_slot_id;
        self.phase7.user_switched_tab_during_restore = false;

        if final_active_index < self.tabs.len() {
            self.activate_tab_internal(final_active_index, false, window, cx);
        }

        // 3. Populate each reserved slot asynchronously.
        //    Normal tabs populate first, then comparison tabs (respecting WorkerPool cap 2,
        //    64 MiB load budget, queue cap 8, outstanding cap 12; never silently claiming success on cap).
        for (slot_id, abs_idx, item) in scheduled_slots {
            match item {
                RestoredItem::Normal(rt) => {
                    let (mode, outline_node) = parse_session_display_mode(&rt.tab.display_mode);
                    let ratio = (rt.tab.split_ratio_pct.clamp(20, 80) as f32) / 100.0;
                    match rt.status {
                        RestoredTabStatus::LazyLargeFile => {
                            if abs_idx == final_active_index
                                && let Some(path) = rt.tab.path
                            {
                                self.open_large_file_tab_into_slot(
                                    slot_id,
                                    path,
                                    None,
                                    rt.tab.caret_byte,
                                    window,
                                    cx,
                                );
                            }
                        }
                        RestoredTabStatus::Ready => {
                            if !rt.tab.doc_id.is_empty()
                                && self.has_valid_recovery_for_doc(&rt.tab.doc_id)
                            {
                                // Wait for explicit user recovery approval (NEVER auto-restore or
                                // silently overwrite unsaved recovery with disk contents — B-A4-R1-02).
                                self.phase7
                                    .pending_recovery_normal_slots
                                    .insert(rt.tab.doc_id, (slot_id, mode, ratio));
                            } else if let Some(path) = rt.tab.path {
                                self.open_path_into_session_slot(
                                    slot_id,
                                    rt.tab.doc_id,
                                    path,
                                    mode,
                                    outline_node,
                                    ratio,
                                    rt.tab.selection_start as usize,
                                    rt.tab.selection_end as usize,
                                    rt.tab.scroll_y as usize,
                                    window,
                                    cx,
                                );
                            }
                        }
                        RestoredTabStatus::UntitledWithRecovery => {
                            if let Some(rec_id) = rt.tab.recovery_doc_id {
                                if self.has_valid_recovery_for_doc(&rec_id) {
                                    // Reserve slot for explicit user recovery approval (B-A4-R1-02).
                                    self.phase7
                                        .pending_recovery_normal_slots
                                        .insert(rec_id, (slot_id, mode, ratio));
                                } else {
                                    self.remove_reserved_restore_slot(slot_id, cx);
                                    missing_count += 1;
                                }
                            } else {
                                self.remove_reserved_restore_slot(slot_id, cx);
                                missing_count += 1;
                            }
                        }
                        RestoredTabStatus::MissingOrUnreadable => {}
                    }
                }
                RestoredItem::Diff(rdt) => {
                    if self.diff_side_needs_recovery(&rdt.tab.left)
                        || self.diff_side_needs_recovery(&rdt.tab.right)
                    {
                        // Defer comparison tab materialization until the user approves recovery of
                        // the referenced unsaved Document(s) (B-A4-R1-02).
                        self.phase7
                            .pending_recovery_diff_tabs
                            .push(DeferredRecoveryDiffTab {
                                slot_id,
                                tab: rdt.tab,
                            });
                    } else if self
                        .restore_diff_tab_into_slot(rdt.tab, slot_id, window, cx)
                        .is_err()
                    {
                        // Resource cap (QueueFull / MemoryBudgetExceeded) or missing side:
                        // remove placeholder slot cleanly and report explicitly (never silently succeed!).
                        self.remove_reserved_restore_slot(slot_id, cx);
                        diff_restore_failures += 1;
                    }
                }
            }
        }

        let folder_failures =
            self.restore_session_folder_compare_tabs(&restored.folder_compare_tabs, window, cx);
        if missing_count > 0 || diff_restore_failures > 0 || folder_failures > 0 {
            self.notice = Some(SharedString::from(format!(
                "{} (files={missing_count}, diff_tabs={diff_restore_failures}, folder_tabs={folder_failures})",
                self.t(
                    "前回のセッションで復元できない項目を安全にスキップしました（未保存文書は独立復旧可能です）",
                    "Safely skipped unrestorable session items (unsaved documents remain independently recoverable)",
                )
            )));
        }
        if restored.was_crash_recovery && !self.phase7.pending_recovery.is_empty() {
            self.notice = Some(SharedString::from(format!(
                "{} ({})",
                self.t(
                    "異常終了後の復旧候補が見つかりました（バナーから復元・破棄を選択できます）",
                    "Crash recovery candidates found (choose Restore or Discard from the banner)",
                ),
                self.phase7.pending_recovery.len()
            )));
        }
    }

    /// Opens a deferred `lazy_large_file` tab when the user activates it for the first time.
    pub(super) fn materialize_lazy_large_file_tab(
        &mut self,
        tab_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        let Some((path, enc, jump_byte)) = tab.lazy_large_file.take() else {
            return;
        };
        let slot_id = tab
            .restore_slot_id
            .unwrap_or_else(|| self.phase7.next_restore_slot_id());
        tab.restore_slot_id = Some(slot_id);
        self.open_large_file_tab_into_slot(slot_id, path, enc, jump_byte, window, cx);
    }

    fn open_large_file_tab_into_slot(
        &mut self,
        slot_id: u64,
        path: PathBuf,
        explicit_encoding: Option<Encoding>,
        initial_byte: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let background = cx.background_executor().clone();
        let label = super::shell_io::path_label(&path);
        cx.spawn_in(window, async move |weak, cx| {
            let p = path.clone();
            let opened = background
                .spawn(async move {
                    let mut st = LargeFileTabState::open(p, explicit_encoding)?;
                    if initial_byte > 0 {
                        st.jump_to_byte(initial_byte);
                    }
                    Ok::<_, momiji_storage::LargeFileError>(st)
                })
                .await;
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Err(err) = &opened {
                    // Source review L8: the placeholder is read-only; say why and take it away
                    // instead of leaving an empty tab behind.
                    s.notice = Some(SharedString::from(format!(
                        "{} {label}: {err}",
                        s.t(
                            "大容量ファイルを復元できませんでした:",
                            "Could not restore the large file:",
                        )
                    )));
                    s.remove_reserved_restore_slot(slot_id, cx);
                }
                if let Ok(lf_state) = opened
                    && let Some(pos) = s
                        .tabs
                        .iter()
                        .position(|t| t.restore_slot_id == Some(slot_id))
                {
                    s.tabs[pos].large_file = Some(lf_state);
                    s.tabs[pos].lazy_large_file = None;
                    s.tabs[pos].pending_session_path = None;
                    if !s.phase7.user_switched_tab_during_restore
                        && s.phase7.restoring_active_slot == Some(slot_id)
                    {
                        s.activate_tab_internal(pos, false, w, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a large file lazily and jumps to `initial_byte` (for Grep jump / explicit open).
    pub(super) fn open_large_file_tab_at(
        &mut self,
        path: PathBuf,
        explicit_encoding: Option<Encoding>,
        initial_byte: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let background = cx.background_executor().clone();
        let label = super::shell_io::path_label(&path);
        cx.spawn_in(window, async move |weak, cx| {
            let p = path.clone();
            let opened = background
                .spawn(async move {
                    let mut st = LargeFileTabState::open(p, explicit_encoding)?;
                    if initial_byte > 0 {
                        st.jump_to_byte(initial_byte);
                    }
                    Ok::<_, momiji_storage::LargeFileError>(st)
                })
                .await;
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Ok(lf_state) = opened {
                    let view_id = s.editor.update(cx, |editor, _| {
                        let doc = editor
                            .app
                            .create_document("")
                            .expect("placeholder doc for large view");
                        let view = editor
                            .app
                            .add_view(doc, crate::Mode::Text)
                            .expect("placeholder view for large view");
                        // Phase 8-8-4 (Stage C): never edited (see above).
                        let _ = editor.app.set_view_read_only(view, true);
                        view
                    });
                    let mut tab = super::Tab::new(view_id, label);
                    tab.large_file = Some(lf_state);
                    s.tabs.push(tab);
                    let new_idx = s.tabs.len() - 1;
                    s.activate_tab(new_idx, w, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(feature = "gui-test")]
    pub(super) fn fill_restored_slot_for_test(
        &mut self,
        slot: u64,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = super::outline_panel::TabViewMode::Text;
        let doc = String::new();
        self.open_path_into_session_slot(slot, doc, path, mode, None, 0.5, 0, 0, 0, window, cx);
    }

    /// Opens a normal file into its pre-reserved session slot (never reorders tabs or steals focus).
    #[allow(clippy::too_many_arguments)]
    fn open_path_into_session_slot(
        &mut self,
        slot_id: u64,
        saved_doc_id: String,
        path: PathBuf,
        mode: super::outline_panel::TabViewMode,
        outline_node: Option<String>,
        split_ratio: f32,
        sel_anchor: usize,
        sel_head: usize,
        scroll_byte: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let opened = super::files::load(&background, path.clone(), None).await;
            super::startup_input::wait_for_composition(&weak, cx).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                let Some(pos) = s
                    .tabs
                    .iter()
                    .position(|t| t.restore_slot_id == Some(slot_id))
                else {
                    return;
                };
                let doc = match opened {
                    Ok(doc) => Some(doc),
                    Err(error) => {
                        if s.startup_path_failed(&path) {
                            s.report_open_failure(error, path.clone(), w, cx);
                        }
                        None
                    }
                };
                if let Some(doc) = doc {
                    // Reuse an already-restored live Document if another tab with the exact same
                    // saved `doc_id` completed earlier (shared Document restoration — B-A4-02).
                    let existing_doc = if !saved_doc_id.is_empty() {
                        s.phase7.restored_doc_map.get(&saved_doc_id).copied()
                    } else {
                        None
                    };
                    let added = s.editor.update(cx, |editor, _| {
                        let id = match existing_doc {
                            Some(live_id) if editor.app.document_view_count(live_id) > 0 => live_id,
                            _ => editor.app.attach_opened(doc)?,
                        };
                        let view = editor.app.add_view(id, crate::Mode::Text)?;
                        if let Ok(snap) = editor.app.snapshot(view) {
                            let a = clamp_byte_to_char_boundary(&snap, sel_anchor);
                            let h = clamp_byte_to_char_boundary(&snap, sel_head);
                            let _ = editor.app.dispatch(
                                view,
                                crate::CommandId::SetSelection,
                                crate::CommandArgs::Selections(vec![momiji_core::Selection {
                                    anchor: a,
                                    head: h,
                                }]),
                            );
                            let vp = clamp_byte_to_char_boundary(&snap, scroll_byte);
                            let _ = editor.app.set_viewport(view, vp);
                        }
                        Ok::<_, crate::AppError>((id, view))
                    });
                    if let Ok((doc_id, view)) = added {
                        if !saved_doc_id.is_empty() {
                            s.phase7
                                .restored_doc_map
                                .insert(saved_doc_id.clone(), doc_id);
                            s.phase7.doc_ids.insert(doc_id, saved_doc_id);
                        }
                        let tab = &mut s.tabs[pos];
                        tab.view = view;
                        tab.label = super::shell_io::path_label(&path);
                        tab.markdown_split_ratio = Some(split_ratio);
                        tab.outline.view_mode = mode;
                        tab.outline.selected_id = outline_node
                            .and_then(|id_str| u64::from_str_radix(&id_str, 16).ok())
                            .map(momiji_core::outline::OutlineNodeId);
                        tab.pending_session_path = None;
                        // Phase 8-8-6-R1: the slot is filled; the tab is an ordinary editable
                        // tab from now on. A kept slot id made Undo/Redo/Cut/Paste report
                        // "read-only" (the 8-8-4 placeholder gate) after every restart.
                        tab.restore_slot_id = None;
                        s.register_external_watcher(view, path, w, cx);

                        let is_currently_active = s.active == pos
                            || (!s.phase7.user_switched_tab_during_restore
                                && s.phase7.restoring_active_slot == Some(slot_id));
                        if is_currently_active {
                            s.activate_tab_internal(pos, false, w, cx);
                            if mode != super::outline_panel::TabViewMode::Text {
                                s.apply_tab_view_mode(mode, w, cx);
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Restores a recovery candidate into a new dirty (unsaved) tab preserving its original
    /// encoding, BOM (including UTF-16LE/BE), mixed newlines, and source identity without
    /// modifying the original file on disk.
    pub(super) fn restore_recovery_candidate(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_recovery_candidate_into_slot(
            index,
            None,
            super::outline_panel::TabViewMode::Text,
            self.markdown_cfg.split_ratio,
            window,
            cx,
        );
    }

    fn restore_recovery_candidate_into_slot(
        &mut self,
        index: usize,
        slot_id: Option<u64>,
        mode: super::outline_panel::TabViewMode,
        split_ratio: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected) = self.phase7.pending_recovery.get(index).cloned() else {
            return;
        };
        // Phase 10-3: exactly the candidate the user chose (and could compare), not another one
        // of the same document. The list offers the newest first, and a newer one that the
        // chosen text does not contain is kept and offered again at the next start.
        let orig_doc_id = selected.meta.as_ref().map(|m| m.doc_id.clone());
        let cand = selected;
        let Some(bytes) = cand.recovered_content else {
            self.notice = Some(SharedString::from(self.t(
                "破損・不完全な復旧候補のため自動復元できません（手動確認のため保持しています）",
                "Cannot restore corrupt/partial candidate (kept untouched for inspection)",
            )));
            cx.notify();
            return;
        };
        // Strict UTF-8 validation: NEVER silently substitute invalid bytes with U+FFFD.
        let Ok(text) = String::from_utf8(bytes) else {
            self.notice = Some(SharedString::from(self.t(
                "復旧候補に不正なバイト列が含まれるため自動復元を中止しました（原本・候補とも保持しています）",
                "Recovery candidate contains invalid byte sequences; aborted restore to prevent silent corruption",
            )));
            cx.notify();
            return;
        };
        let meta = cand.meta.as_ref();
        let encoding = meta.map(|m| m.encoding).unwrap_or(Encoding::Utf8);
        let has_bom = meta
            .map(|m| m.has_bom)
            .unwrap_or(encoding == Encoding::Utf8Bom);
        let source_path = meta.and_then(|m| m.source_path.clone());
        let baseline_sha = meta.and_then(|m| m.source_sha256.clone());
        let label = source_path
            .as_deref()
            .map(super::shell_io::path_label)
            .unwrap_or_else(|| SharedString::from(self.t("復旧文書", "Recovered")));

        // Check if a normal slot was reserved for this `orig_doc_id` during session restore.
        let reserved_normal = orig_doc_id
            .as_deref()
            .and_then(|did| self.phase7.pending_recovery_normal_slots.get(did).copied());
        let (eff_slot_id, eff_mode, eff_ratio) = if slot_id.is_some() {
            (slot_id, mode, split_ratio)
        } else if let Some((sid, m, r)) = reserved_normal {
            (Some(sid), m, r)
        } else {
            (None, mode, split_ratio)
        };

        // Reuse already-restored live Document if the exact same `orig_doc_id` was already
        // recovered (prevents duplicate Documents; issues an independent ViewId — B-A4-R1-02).
        let existing_doc = orig_doc_id
            .as_deref()
            .and_then(|did| self.phase7.restored_doc_map.get(did).copied());

        let attached = self.editor.update(cx, |editor, _| {
            let live = existing_doc.filter(|d| editor.app.document_view_count(*d) > 0);
            let doc = match live {
                Some(live_id) => live_id,
                None => editor.app.attach_recovered_with_fingerprint(
                    &text,
                    encoding,
                    has_bom,
                    source_path.clone(),
                    baseline_sha.clone(),
                )?,
            };
            let view = editor.app.add_view(doc, crate::Mode::Text)?;
            Ok::<_, crate::AppError>((doc, view, live.is_none()))
        });
        let (doc_id, view_id, text_restored) = match attached {
            Ok(attached) => attached,
            Err(error) => {
                self.notice = Some(SharedString::from(error.to_string()));
                cx.notify();
                return;
            }
        };
        if let Some(did) = &orig_doc_id {
            self.phase7.pending_recovery_normal_slots.remove(did);
        }

        // Register original `doc_id` in BOTH `restored_doc_map` (so deferred comparison tabs
        // connect to this exact Document with an independent ViewId) AND `phase7.doc_ids`
        // (so re-crashing before save continues the same doc_id generation sequence — B-A4-R1-02).
        let mut kept_for_later = 0;
        if let Some(ref orig_id) = orig_doc_id {
            self.phase7.restored_doc_map.insert(orig_id.clone(), doc_id);
            self.phase7.doc_ids.insert(doc_id, orig_id.clone());
            // Phase 10-1: the document now holds this text, so once it is saved these records
            // are not needed. Not the damaged ones, not one that is not proved to be an earlier
            // state of the restored text (it is offered again at the next start), and not when
            // the text went nowhere.
            if text_restored
                && let Some(store) = &self.phase7.recovery
                && let Some(chosen) = meta
            {
                let (restored, others): (Vec<_>, Vec<_>) = self
                    .phase7
                    .pending_recovery
                    .iter()
                    .filter(|c| c.recovered_content.is_some())
                    .filter_map(|c| c.meta.clone())
                    .filter(|m| m.doc_id == *orig_id)
                    .partition(|m| m.is_covered_by_the_restored(chosen));
                store.note_restored(orig_id, &restored);
                kept_for_later = others.len();
            }
            // Remove this doc's entries from the pending banner list (on-disk recovery files stay
            // intact until explicit save or discard so a second crash before save can still recover!).
            self.phase7
                .pending_recovery
                .retain(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) != Some(orig_id.as_str()));
        } else {
            let _ = self.phase7.persistent_doc_id(doc_id);
            if index < self.phase7.pending_recovery.len() {
                self.phase7.pending_recovery.remove(index);
            }
        }

        // Check if this recovered document is ONLY referenced by deferred comparison tab(s)
        // (comparison-only dirty document with no reserved normal slot).
        let referenced_by_deferred_diff = orig_doc_id.as_deref().is_some_and(|did| {
            self.phase7.pending_recovery_diff_tabs.iter().any(|d| {
                recovery_key(&d.tab.left) == Some(did) || recovery_key(&d.tab.right) == Some(did)
            })
        });

        if let Some(sid) = eff_slot_id
            && let Some(pos) = self
                .tabs
                .iter()
                .position(|t| t.restore_slot_id == Some(sid))
        {
            let old_placeholder_view = self.tabs[pos].view;
            self.tabs[pos].view = view_id;
            self.tabs[pos].label = label;
            self.tabs[pos].markdown_split_ratio = Some(eff_ratio);
            self.tabs[pos].outline.view_mode = eff_mode;
            self.tabs[pos].restore_slot_id = None;
            self.tabs[pos].pending_session_path = None;
            if old_placeholder_view != view_id {
                self.editor
                    .update(cx, |ed, _| ed.close_view(old_placeholder_view));
            }
            if !self.phase7.user_switched_tab_during_restore
                && self.phase7.restoring_active_slot == Some(sid)
            {
                self.activate_tab_internal(pos, false, window, cx);
            }
        } else if referenced_by_deferred_diff && eff_slot_id.is_none() {
            // Comparison-only recovered document: attach directly via deferred comparison tab(s)
            // without spawning an unwanted extra normal tab; close temporary view after deferred
            // diff tabs attach their own independent ViewIds (or keep if diff restore fails).
            self.try_materialize_deferred_recovery_diff_tabs(window, cx);
            let still_has_other_views = self.editor.read(cx).app.document_view_count(doc_id) > 1;
            if still_has_other_views {
                self.editor.update(cx, |ed, _| ed.close_view(view_id));
            } else {
                // Diff tab could not be restored yet (e.g., waiting for partner side or failed):
                // keep the recovered document visible as a safe independent tab (N-A1-04).
                let mut tab = super::Tab::new(view_id, label);
                tab.markdown_split_ratio = Some(eff_ratio);
                self.tabs.push(tab);
                if !self.phase7.user_switched_tab_during_restore {
                    let new_idx = self.tabs.len() - 1;
                    self.activate_tab(new_idx, window, cx);
                }
            }
        } else {
            let mut tab = super::Tab::new(view_id, label);
            tab.markdown_split_ratio = Some(eff_ratio);
            self.tabs.push(tab);
            if !self.phase7.user_switched_tab_during_restore {
                let new_idx = self.tabs.len() - 1;
                self.activate_tab(new_idx, window, cx);
            }
        }

        // Materialize any deferred comparison tabs whose recovery dependencies are now satisfied!
        self.try_materialize_deferred_recovery_diff_tabs(window, cx);

        let notice_msg = match cand.status {
            RecoveryCandidateStatus::AmbiguousSourceChanged => self.t(
                "原本ファイルが外部で変更または削除されています。原本は維持したまま復旧内容を未保存タブへ復元しました（別名保存を推奨）",
                "Original file changed or deleted externally. Restored draft into an unsaved tab while preserving the original",
            ),
            RecoveryCandidateStatus::InterruptedNormalSave => self.t(
                // R7: a NAS save interrupted inside the two-stage publish may
                // have left the previous version under `.momiji-prev-*`; the
                // destination is not claimed untouched.
                "通常保存の中断候補を未保存タブへ復元しました（復元では保存先を変更していません。保存先の内容を確認し、同じフォルダに .momiji-prev- で始まるファイルがあれば保存前の版です）",
                "Restored interrupted-save candidate into an unsaved tab (the restore did not change the destination; check it, and a file starting with .momiji-prev- in the same folder is the previous version)",
            ),
            _ => self.t(
                "復旧候補を元の文字コード・改行情報のまま未保存タブへ復元しました（原本は変更されていません）",
                "Restored recovery candidate with original encoding/newlines into an unsaved tab (original untouched)",
            ),
        };
        self.notice = Some(if kept_for_later == 0 {
            SharedString::from(notice_msg)
        } else {
            // Phase 10-1-R1: another text of this document that this one may not contain.
            let kept = self.t(
                "この文書には、復元した内容に含まれると確認できない別の復旧候補が残っています。次の起動でもう一度確認できます",
                "This document has other recovery candidates that the restored text may not contain. They are offered again at the next start",
            );
            SharedString::from(format!("{notice_msg}\n{kept}"))
        });
        cx.notify();
    }

    /// Materializes any deferred comparison tabs whose referenced recovery candidate(s) have
    /// been explicitly approved by the user, connecting them to the exact recovered `DocumentId`
    /// with independent `ViewId`s (B-A4-R1-02).
    fn try_materialize_deferred_recovery_diff_tabs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut remaining = Vec::new();
        let deferred = std::mem::take(&mut self.phase7.pending_recovery_diff_tabs);
        for item in deferred {
            let ready = !self.diff_side_needs_recovery(&item.tab.left)
                && !self.diff_side_needs_recovery(&item.tab.right);
            if ready {
                if self
                    .restore_diff_tab_into_slot(item.tab, item.slot_id, window, cx)
                    .is_err()
                {
                    self.remove_reserved_restore_slot(item.slot_id, cx);
                    self.notice = Some(
                        self.t(
                            "比較タブの復元が資源上限または対象不足で完了できませんでした（復旧文書は保持されています）",
                            "Comparison tab restore could not complete (recovered documents remain intact)",
                        )
                        .into(),
                    );
                }
            } else {
                remaining.push(item);
            }
        }
        self.phase7.pending_recovery_diff_tabs = remaining;
    }

    /// Takes a candidate off the list (its record was discarded, or cannot be read and stays on
    /// disk). Also cleanly cancels any reserved normal/comparison slots that depended solely on
    /// it (never silently replacing with a blank document — B-A4-R1-02).
    pub(super) fn drop_recovery_candidate(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.phase7.pending_recovery.len() {
            return;
        }
        let cand = self.phase7.pending_recovery.remove(index);
        if let Some(meta) = &cand.meta
            && !self.has_valid_recovery_for_doc(&meta.doc_id)
        {
            if let Some((sid, _, _)) = self
                .phase7
                .pending_recovery_normal_slots
                .remove(&meta.doc_id)
            {
                self.remove_reserved_restore_slot(sid, cx);
            }
            let mut kept_diffs = Vec::new();
            let deferred = std::mem::take(&mut self.phase7.pending_recovery_diff_tabs);
            for item in deferred {
                let depended_on_discarded = recovery_key(&item.tab.left)
                    == Some(meta.doc_id.as_str())
                    || recovery_key(&item.tab.right) == Some(meta.doc_id.as_str());
                if depended_on_discarded {
                    self.remove_reserved_restore_slot(item.slot_id, cx);
                } else {
                    kept_diffs.push(item);
                }
            }
            self.phase7.pending_recovery_diff_tabs = kept_diffs;
        }
        cx.notify();
    }

    /// Renders the bounded Read-Only Large File View when the active tab holds a `LargeFileTabState`.
    pub(super) fn render_large_file_view(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let lf = self.tabs.get(self.active)?.large_file.as_ref()?;
        let theme = super::theme::active();
        let is_ja = self.language == Language::Japanese;
        let size_mib = lf.file_size as f64 / (1024.0 * 1024.0);
        let pct = if lf.file_size > 0 {
            (lf.viewport_byte as f64 / lf.file_size as f64) * 100.0
        } else {
            0.0
        };
        let tail_label = if lf.tail_active {
            if is_ja { "追従停止" } else { "Stop Tail" }
        } else if is_ja {
            "ログ追従"
        } else {
            "Tail Log"
        };

        let searching = lf.search_worker_active.load(Ordering::Acquire);
        let search_summary = if searching {
            Some(format!(
                "{} ({} B)",
                if is_ja { "検索中" } else { "Searching" },
                lf.search_scanned_bytes
            ))
        } else {
            lf.search_result.as_ref().map(|r| {
                let status = match &r.completeness {
                    SearchCompleteness::Complete => {
                        if is_ja {
                            "完全"
                        } else {
                            "Complete"
                        }
                    }
                    SearchCompleteness::Cancelled { .. } => {
                        if is_ja {
                            "中断"
                        } else {
                            "Cancelled"
                        }
                    }
                    SearchCompleteness::LimitReached { .. } => {
                        if is_ja {
                            "上限到達"
                        } else {
                            "Limit Reached"
                        }
                    }
                    SearchCompleteness::FileChangedDuringScan { .. } => {
                        if is_ja {
                            "走査中変更"
                        } else {
                            "File Changed"
                        }
                    }
                    SearchCompleteness::PartialLineTooLong { .. } => {
                        if is_ja {
                            "長大行一部未走査"
                        } else {
                            "Long Line Partial"
                        }
                    }
                    SearchCompleteness::UnsupportedUnboundedMultilineRegex { .. } => {
                        if is_ja {
                            "無界複数行正規表現非対応"
                        } else {
                            "Unbounded Multiline Unsupported"
                        }
                    }
                };
                format!(
                    "{} ({status}, q={:?}, re={})",
                    r.matches.len(),
                    lf.search_query,
                    lf.search_is_regex
                )
            })
        };

        let mut rows = div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .px_3()
            .py_2()
            .bg(theme.paper)
            .text_color(theme.text)
            .text_size(px(self.font_size.clamp(10.0, 24.0)));

        for seg in &lf.viewport.lines {
            let suffix = if seg.truncated_suffix {
                " … [長大行省略 / truncated]"
            } else {
                ""
            };
            let prefix = if seg.truncated_prefix { "… " } else { "" };
            rows = rows.child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .w(px(64.0))
                            .text_color(theme.secondary)
                            .child(format!("{}", seg.line_index + 1)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(format!("{prefix}{}{suffix}", seg.text)),
                    ),
            );
        }

        let mut root = div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_1()
                    .bg(theme.info_bg)
                    .text_color(theme.info)
                    .text_size(px(12.0))
                    .child(format!(
                        "{}: {size_mib:.1} MiB ({:.1}ms) | {} | {pct:.1}%{}",
                        if is_ja {
                            "大容量閲覧 (読取専用)"
                        } else {
                            "Large File View (Read-Only)"
                        },
                        lf.first_open_ms,
                        // Phase 8-11-1: the same encoding names as the rest of the app.
                        super::files::encoding_label(lf.encoding),
                        search_summary
                            .as_deref()
                            .map(|s| {
                                if is_ja {
                                    format!(" | 検索: {s}")
                                } else {
                                    format!(" | Find: {s}")
                                }
                            })
                            .unwrap_or_default()
                    ))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("p7-lf-top")
                                    .px_2()
                                    .rounded(px(4.0))
                                    .bg(theme.info_bg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, _, cx| {
                                        if let Some(lf) = s
                                            .tabs
                                            .get_mut(s.active)
                                            .and_then(|t| t.large_file.as_mut())
                                        {
                                            lf.jump_to_byte(0);
                                            cx.notify();
                                        }
                                    }))
                                    .child(if is_ja { "先頭" } else { "Top" }),
                            )
                            .child(
                                div()
                                    .id("p7-lf-mid")
                                    .px_2()
                                    .rounded(px(4.0))
                                    .bg(theme.info_bg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, _, cx| {
                                        if let Some(lf) = s
                                            .tabs
                                            .get_mut(s.active)
                                            .and_then(|t| t.large_file.as_mut())
                                        {
                                            let mid = lf.file_size / 2;
                                            lf.jump_to_byte(mid);
                                            cx.notify();
                                        }
                                    }))
                                    .child(if is_ja { "中間" } else { "Mid" }),
                            )
                            .child(
                                div()
                                    .id("p7-lf-tail")
                                    .px_2()
                                    .rounded(px(4.0))
                                    .bg(theme.info_bg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, _, cx| {
                                        if let Some(lf) = s
                                            .tabs
                                            .get_mut(s.active)
                                            .and_then(|t| t.large_file.as_mut())
                                        {
                                            let tail = lf.file_size.saturating_sub(4096);
                                            lf.jump_to_byte(tail);
                                            cx.notify();
                                        }
                                    }))
                                    .child(if is_ja { "末尾" } else { "Tail" }),
                            )
                            .child(
                                div()
                                    .id("p7-lf-copy")
                                    .px_2()
                                    .rounded(px(4.0))
                                    .bg(theme.info_bg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, _, cx| {
                                        if let Some(lf) =
                                            s.tabs.get(s.active).and_then(|t| t.large_file.as_ref())
                                        {
                                            let visible = lf.visible_text_for_copy();
                                            crate::native::clipboard::write(
                                                cx,
                                                gpui::ClipboardItem::new_string(visible),
                                            );
                                            s.notice = Some(SharedString::from(s.t(
                                                "表示範囲をコピーしました",
                                                "Copied visible viewport lines",
                                            )));
                                            cx.notify();
                                        }
                                    }))
                                    .child(if is_ja {
                                        "表示コピー"
                                    } else {
                                        "Copy View"
                                    }),
                            )
                            .child(
                                div()
                                    .id("p7-lf-pgup")
                                    .px_2()
                                    .rounded(px(4.0))
                                    .bg(theme.info_bg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, _, cx| {
                                        if let Some(lf) = s
                                            .tabs
                                            .get_mut(s.active)
                                            .and_then(|t| t.large_file.as_mut())
                                        {
                                            lf.scroll_delta_bytes(-4096);
                                            cx.notify();
                                        }
                                    }))
                                    .child("▲"),
                            )
                            .child(
                                div()
                                    .id("p7-lf-pgdn")
                                    .px_2()
                                    .rounded(px(4.0))
                                    .bg(theme.info_bg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, _, cx| {
                                        if let Some(lf) = s
                                            .tabs
                                            .get_mut(s.active)
                                            .and_then(|t| t.large_file.as_mut())
                                        {
                                            lf.scroll_delta_bytes(4096);
                                            cx.notify();
                                        }
                                    }))
                                    .child("▼"),
                            )
                            .child(
                                div()
                                    .id("p7-lf-tail-toggle")
                                    .px_2()
                                    .rounded(px(4.0))
                                    .bg(theme.info_bg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, w, cx| {
                                        s.toggle_large_file_tail(w, cx);
                                    }))
                                    .child(tail_label),
                            )
                            .children(searching.then(|| {
                                div()
                                    .id("p7-lf-cancel-search")
                                    .px_2()
                                    .rounded(px(4.0))
                                    .bg(theme.error_bg)
                                    .text_color(theme.error)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, _, cx| {
                                        s.cancel_large_file_search(cx);
                                    }))
                                    .child(if is_ja { "検索中断" } else { "Cancel" })
                            })),
                    ),
            )
            .child(rows);

        // Render clickable jump hits if a search result is present (capped to first 8 visible hits).
        if let Some(res) = &lf.search_result
            && !res.matches.is_empty()
        {
            let mut hits_bar = div()
                .flex()
                .flex_col()
                .px_3()
                .py_1()
                .bg(theme.sidebar)
                .text_size(px(11.0));
            for (i, m) in res.matches.iter().take(5).enumerate() {
                let target_byte = m.byte_offset;
                let line_no = m.line_index + 1;
                let preview = m.preview.clone();
                hits_bar = hits_bar.child(
                    div()
                        .id(("p7-lf-hit", i))
                        .cursor_pointer()
                        .on_click(cx.listener(move |s, _, _, cx| {
                            if let Some(lf) =
                                s.tabs.get_mut(s.active).and_then(|t| t.large_file.as_mut())
                            {
                                lf.jump_to_byte(target_byte);
                                cx.notify();
                            }
                        }))
                        .child(format!("L{line_no} (@{target_byte}): {preview}")),
                );
            }
            root = root.child(hits_bar);
        }

        #[cfg(feature = "gui-test")]
        {
            let paint_slot = Arc::clone(&self.phase7.last_large_paint);
            let has_body_marker = lf
                .viewport
                .lines
                .iter()
                .any(|l| l.text.contains("MOMIJI_HEAD_MARK"));
            root = root.child(
                gpui::canvas(
                    |_, _, _| (),
                    move |_, _, _, _| {
                        if let Ok(mut guard) = paint_slot.lock() {
                            let next_seq = guard.as_ref().map(|(s, _, _)| *s + 1).unwrap_or(1);
                            *guard = Some((next_seq, Instant::now(), has_body_marker));
                        }
                    },
                )
                .w(px(1.0))
                .h(px(1.0)),
            );
        }

        Some(root.into_any_element())
    }

    /// Resolves and verifies that `conflict_id` matches the currently active conflict banner
    /// AND that `(view, doc_id, doc_revision)` still matches live `App` state (B-A4-01).
    /// Returns the exact verified `ExternalConflictBannerState` so verified target == executed target.
    fn verify_bound_conflict(
        &mut self,
        conflict_id: u64,
        require_writable: bool,
        cx: &mut Context<Self>,
    ) -> Result<ExternalConflictBannerState, &'static str> {
        let Some(conflict) = self.phase7.external_conflict.clone() else {
            return Err(self.t(
                "競合通知は既に無効化されています（再確認してください）",
                "Conflict notification is no longer active; please re-check",
            ));
        };
        if conflict.conflict_id != conflict_id {
            return Err(self.t(
                "別の競合イベントへ更新されたため古い承認を中止しました（再確認してください）",
                "Conflict changed to a newer event; stale approval aborted",
            ));
        }
        if self.any_ime_composing(cx) {
            return Err(self.t(
                "IME 未確定入力中は競合操作を実行できません",
                "Cannot execute conflict resolution while IME composition is active",
            ));
        }
        let ed = self.editor.read(cx);
        let Ok(st) = ed.app.view_state(conflict.view) else {
            return Err(self.t(
                "対象文書が既に閉じられているため操作を中止しました",
                "Target document is no longer open; operation aborted",
            ));
        };
        if st.document != conflict.doc_id {
            return Err(self.t(
                "対象文書が切り替わったため操作を中止しました",
                "Target document identity mismatch; operation aborted",
            ));
        }
        let Ok(snap) = ed.app.snapshot(conflict.view) else {
            return Err(self.t(
                "対象文書のスナップショットを取得できません",
                "Cannot read snapshot of target document",
            ));
        };
        if snap.revision() != conflict.doc_revision {
            return Err(self.t(
                "承認後に文書内容が変化したため操作を中止しました（再確認してください）",
                "Document revision changed after conflict detection; operation aborted",
            ));
        }
        if matches!(st.save, crate::SaveStatus::InProgress) {
            return Err(self.t(
                "保存処理が進行中のため操作を中止しました",
                "Save is currently in progress; operation aborted",
            ));
        }
        if require_writable && st.read_only {
            return Err(self.t(
                "対象文書は読み取り専用のため上書きできません",
                "Target document is read-only and cannot be overwritten",
            ));
        }
        Ok(conflict)
    }

    /// Conflict Action A: Keep unsaved edits and dismiss banner (never approves overwrite).
    pub(super) fn conflict_action_keep_edits(&mut self, conflict_id: u64, cx: &mut Context<Self>) {
        if self
            .phase7
            .external_conflict
            .as_ref()
            .is_some_and(|c| c.conflict_id == conflict_id)
        {
            self.cancel_pending_conflict_reloads();
            if let Some(closed) = self.phase7.external_conflict.take() {
                self.external_banner_closed(closed, cx);
            }
            cx.notify();
        }
    }

    /// Cancels any in-flight or queued `ConflictDiscardReload` requests in `diff_loader`
    /// so stale approvals can never complete after cancel / keep-edits / newer conflict (B-A4-R1-01).
    pub(super) fn cancel_pending_conflict_reloads(&mut self) {
        let ids: Vec<u64> = self
            .pending_diff_loads
            .iter()
            .filter_map(|(&req_id, target)| {
                matches!(
                    target,
                    super::diff_panel::PendingDiffLoadTarget::ConflictDiscardReload(_)
                )
                .then_some(req_id)
            })
            .collect();
        for req_id in ids {
            self.diff_loader.cancel_request(req_id);
            self.pending_diff_loads.remove(&req_id);
        }
    }

    /// Conflict Action B: Compare conflict target with read-only disk snapshot (never approves overwrite).
    pub(super) fn conflict_action_compare_disk(
        &mut self,
        conflict_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conflict) = self
            .phase7
            .external_conflict
            .as_ref()
            .filter(|c| c.conflict_id == conflict_id)
            .cloned()
        else {
            self.notice = Some(
                self.t(
                    "別の競合イベントへ更新されたため比較を中止しました",
                    "Conflict state changed; comparison aborted",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        if !self
            .editor
            .read(cx)
            .app
            .view(conflict.view)
            .is_ok_and(|e| e.document == conflict.doc_id)
        {
            self.notice = Some(
                self.t(
                    "対象文書が存在しないため比較を中止しました",
                    "Target document no longer exists; comparison aborted",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.compare_view_with_disk_snapshot(conflict.view, conflict.path, window, cx);
    }

    /// Conflict Action C: Save As bound explicitly to `(conflict_id, view, doc_id, doc_revision)`
    /// (NEVER calls `save_active(true, ...)` so switching tabs/panes cannot save another doc).
    pub(super) fn conflict_action_save_as(
        &mut self,
        conflict_id: u64,
        explicit_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prompting {
            return;
        }
        let conflict = match self.verify_bound_conflict(conflict_id, false, cx) {
            Ok(c) => c,
            Err(msg) => {
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                return;
            }
        };
        if let Some(chosen) = explicit_path {
            self.begin_save_as_bound(
                conflict.view,
                conflict.doc_id,
                conflict.doc_revision,
                chosen,
                window,
                cx,
            );
            return;
        }
        self.prompting = true;
        let picker = super::files::pick_save_path(cx, Some(&conflict.path), self.language);
        cx.spawn_in(window, async move |weak, cx| {
            let chosen = picker.await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                match chosen {
                    Ok(Some(path)) => s.begin_save_as_bound(
                        conflict.view,
                        conflict.doc_id,
                        conflict.doc_revision,
                        path,
                        w,
                        cx,
                    ),
                    Ok(None) => {}
                    Err(_) => s.dialog_failed(cx),
                }
            });
        })
        .detach();
    }

    /// Conflict Action D: Explicit confirmed atomic overwrite bound to
    /// `(conflict_id, view, doc_id, doc_revision, disk_fingerprint)` (B-A4-01).
    /// NEVER uses `SaveTarget::Create`; runs through `begin_approved_conflict_overwrite()` with
    /// mandatory pre-overwrite backup + recovery journal + strict disk fingerprint re-check.
    pub(super) fn conflict_action_confirm_overwrite(
        &mut self,
        conflict_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conflict = match self.verify_bound_conflict(conflict_id, true, cx) {
            Ok(c) => c,
            Err(msg) => {
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                return;
            }
        };
        let Some(approved_fp) = conflict.disk_fingerprint.clone() else {
            self.notice = Some(
                self.t(
                    "外部ファイルの識別情報・フィンガープリントが未確定または削除済みのため上書きを中止しました（別名保存を使用してください）",
                    "Disk file fingerprint is unavailable or deleted; overwrite aborted (use Save As)",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        if approved_fp.is_symlink || approved_fp.nlink != 1 || approved_fp.sha256.is_none() {
            self.notice = Some(
                self.t(
                    "シンボリックリンク・ハードリンクまたはフィンガープリント未検証の対象への上書きを拒否しました",
                    "Refused overwrite on symlink, hardlink, or unverified disk target",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.phase7.external_conflict = None;
        self.begin_approved_conflict_overwrite(
            conflict.view,
            conflict.doc_id,
            conflict.doc_revision,
            approved_fp,
            window,
            cx,
        );
    }

    /// Conflict Action E: Explicit discard & safe reload of the conflict target document (B-A4-01).
    /// NEVER opens a separate tab; loads and validates disk content BEFORE discarding unsaved edits.
    /// On ANY error (load failure, disk re-changed, symlink/hardlink, low-confidence encoding,
    /// save in progress, IME active, or revision drift), preserves all unsaved edits & Undo/Redo.
    pub(super) fn conflict_action_discard_and_reload(
        &mut self,
        conflict_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conflict = match self.verify_bound_conflict(conflict_id, false, cx) {
            Ok(c) => c,
            Err(msg) => {
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                return;
            }
        };
        let Some(expected_fp) = conflict.disk_fingerprint.clone() else {
            self.notice = Some(
                self.t(
                    "外部ファイルが削除済みまたは未検証のため再読み込みを中止しました（未保存編集を保持しています）",
                    "Disk file is deleted or unverified; reload aborted (unsaved edits preserved)",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        if expected_fp.is_symlink || expected_fp.nlink != 1 || expected_fp.sha256.is_none() {
            self.notice = Some(
                self.t(
                    "安全でないリンク状態のため再読み込みを中止しました（未保存編集を保持しています）",
                    "Unsafe symlink/hardlink state; reload aborted (unsaved edits preserved)",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let orig_encoding = self
            .editor
            .read(cx)
            .app
            .file_info(conflict.view)
            .ok()
            .map(|fi| fi.encoding);
        let current_shared_count = self
            .editor
            .read(cx)
            .app
            .document_view_count(conflict.doc_id);
        if current_shared_count > conflict.shared_view_count {
            self.notice = Some(
                self.t(
                    "承認後に共有ビューが増加したため古い承認での破棄再読込を中止しました（再確認してください）",
                    "Shared view scope expanded after conflict detection; discard-reload aborted",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.cancel_pending_conflict_reloads();
        #[cfg(feature = "gui-test")]
        super::external_sync::reload_trace::note(format!(
            "approved id={conflict_id} {}",
            super::external_sync::reload_trace::short(Some(&expected_fp)),
        ));
        match self.diff_loader.schedule_load(
            conflict.path.clone(),
            None,
            crate::diff_session::ComparisonLoadMode::ConflictDiscardReload {
                approved_fingerprint: Box::new(expected_fp.clone()),
                fallback_encoding: orig_encoding,
            },
            crate::diff_session::DEFAULT_MAX_COMPARE_LOAD_BYTES,
        ) {
            Ok(req_id) => {
                self.pending_diff_loads.insert(
                    req_id,
                    super::diff_panel::PendingDiffLoadTarget::ConflictDiscardReload(
                        super::diff_panel::PendingConflictReload {
                            conflict_id: conflict.conflict_id,
                            view: conflict.view,
                            doc_id: conflict.doc_id,
                            doc_revision: conflict.doc_revision,
                            path: conflict.path,
                            approved_fingerprint: expected_fp,
                            shared_view_count: conflict.shared_view_count,
                        },
                    ),
                );
                self.notice = Some(
                    self.t(
                        "承認済みディスク内容を予算管理下で再読み込み中…",
                        "Reloading approved disk snapshot under load resource budget…",
                    )
                    .into(),
                );
                self.ensure_diff_polling(window, cx);
                cx.notify();
            }
            Err(err) => {
                self.notice = Some(SharedString::from(format!(
                    "{} ({err})",
                    self.t(
                        "読み込み資源上限のため再読み込みを開始できません（未保存編集を保持しています）",
                        "Cannot start reload due to load resource limit (unsaved edits preserved)",
                    )
                )));
                cx.notify();
            }
        }
    }

    /// Completes a bounded `ConflictDiscardReload` request returned by `ComparisonLoadManager`.
    /// Holds `LeasedLoadedTarget` (including its `LoadMemoryLease`) across `discard_and_reload_opened`
    /// and re-verifies ALL safety invariants right before mutating the Document (B-A4-R1-01).
    pub(super) fn complete_conflict_discard_reload(
        &mut self,
        pending: super::diff_panel::PendingConflictReload,
        outcome: crate::diff_session::LoadTerminalOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::diff_session::{LoadTerminalOutcome, LoadedComparisonTarget};
        #[cfg(feature = "gui-test")]
        super::external_sync::reload_trace::note(format!(
            "loaded id={} outcome={} banner={:?}",
            pending.conflict_id,
            match &outcome {
                LoadTerminalOutcome::Completed(_) => "completed",
                LoadTerminalOutcome::Failed(_) => "failed",
                LoadTerminalOutcome::WorkerPanicked => "panicked",
                LoadTerminalOutcome::Cancelled => "cancelled",
                LoadTerminalOutcome::Superseded => "superseded",
                LoadTerminalOutcome::SessionClosed => "closed",
            },
            self.phase7
                .external_conflict
                .as_ref()
                .map(|c| c.conflict_id),
        ));
        match outcome {
            LoadTerminalOutcome::Completed(leased) => {
                let crate::diff_session::LeasedLoadedTarget {
                    target,
                    lease: _reload_lease,
                } = leased;
                let LoadedComparisonTarget::Document(opened) = target else {
                    self.notice = Some(
                        self.t(
                            "再読み込み結果の種別が不正なため中止しました（未保存編集を保持しています）",
                            "Unexpected reload payload kind; aborted (unsaved edits preserved)",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                };
                if !opened.matches_approved_fingerprint(&pending.approved_fingerprint) {
                    self.notice = Some(
                        self.t(
                            "読み込んだ内容が承認済みフィンガープリントと一致しないため中止しました（未保存編集を保持しています）",
                            "Loaded content does not match approved fingerprint; aborted (unsaved edits preserved)",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                if let Err(msg) = self.verify_bound_conflict(pending.conflict_id, false, cx) {
                    self.notice = Some(SharedString::from(msg));
                    cx.notify();
                    return;
                }
                let (live_path, live_shared_count) = {
                    let app = &self.editor.read(cx).app;
                    (
                        app.document_path(pending.view).ok().flatten(),
                        app.document_view_count(pending.doc_id),
                    )
                };
                if live_path.as_deref() != Some(pending.path.as_path())
                    || live_shared_count == 0
                    || live_shared_count > pending.shared_view_count
                {
                    self.notice = Some(
                        self.t(
                            "承認後にパスまたは共有ビュー範囲が変化したため破棄再読込を中止しました（未保存編集を保持しています）",
                            "Path or shared view scope changed after approval; discard-reload aborted",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                let res = self.editor.update(cx, |ed, _| {
                    ed.app.discard_and_reload_opened(
                        pending.view,
                        pending.doc_id,
                        pending.doc_revision,
                        opened,
                    )
                });
                match res {
                    Ok(()) => {
                        self.phase7.external_conflict = None;
                        self.drafts_replaced_by_the_file(pending.doc_id, true, cx);
                        let shared_views: Vec<crate::ViewId> = self
                            .all_live_views_with_labels()
                            .into_iter()
                            .filter_map(|(v, _)| {
                                self.editor
                                    .read(cx)
                                    .app
                                    .view(v)
                                    .is_ok_and(|e| e.document == pending.doc_id)
                                    .then_some(v)
                            })
                            .collect();
                        for sv in shared_views {
                            self.adopt_reloaded_watcher_baseline(
                                sv,
                                &pending.path,
                                &pending.approved_fingerprint,
                                window,
                                cx,
                            );
                        }
                        self.notify_diff_tabs_on_editor_change(window, cx);
                        self.notice = Some(
                            self.t(
                                "未保存編集を破棄し、承認済みディスク内容へ安全に再読み込みしました",
                                "Discarded unsaved edits and safely reloaded approved disk snapshot",
                            )
                            .into(),
                        );
                    }
                    Err(err) => {
                        self.report(err, cx);
                    }
                }
                cx.notify();
            }
            LoadTerminalOutcome::Failed(err) => {
                self.notice = Some(SharedString::from(format!(
                    "{} ({err})",
                    self.t(
                        "再読み込みに失敗したため未保存編集を保持しています",
                        "Reload failed; unsaved edits preserved",
                    )
                )));
                cx.notify();
            }
            LoadTerminalOutcome::WorkerPanicked => {
                self.notice = Some(
                    self.t(
                        "再読み込みワーカーが異常終了したため未保存編集を保持しています",
                        "Reload worker panicked; unsaved edits preserved",
                    )
                    .into(),
                );
                cx.notify();
            }
            LoadTerminalOutcome::Cancelled
            | LoadTerminalOutcome::Superseded
            | LoadTerminalOutcome::SessionClosed => {}
        }
    }

    /// Conflict Action F: Cancel conflict banner without mutating document, disk, Undo/Redo, or recovery.
    pub(super) fn conflict_action_cancel(&mut self, conflict_id: u64, cx: &mut Context<Self>) {
        if self
            .phase7
            .external_conflict
            .as_ref()
            .is_some_and(|c| c.conflict_id == conflict_id)
        {
            self.cancel_pending_conflict_reloads();
            if let Some(closed) = self.phase7.external_conflict.take() {
                self.external_banner_closed(closed, cx);
            }
            cx.notify();
        }
    }

    /// Phase 8-8-4 A-5 (8-8-3 IA-05): the banner title says what actually happened, and
    /// whether the document has unsaved edits. A clean document has no unsaved edits to protect,
    /// and a permission / owner change is not a content change. The banner itself stays:
    /// saving over a file whose attributes changed still needs an explicit approval (the save
    /// path compares the full stamp, mode and owner included).
    pub(super) fn external_conflict_title(&self, cx: &gpui::App) -> Option<(&'static str, bool)> {
        let conflict = self.phase7.external_conflict.as_ref()?;
        let dirty = self
            .editor
            .read(cx)
            .app
            .view_state(conflict.view)
            .is_ok_and(|st| st.dirty);
        let title = match (conflict.kind, dirty) {
            (ExternalChangeKind::PermissionsOrAttributesChanged, _) => self.t(
                "ファイルの権限・所有者が外部で変更されました。上書き保存には確認が必要です",
                "The file's permissions or owner changed externally; overwriting needs confirmation",
            ),
            (_, true) => self.t(
                "外部変更競合を検知しました（未保存編集を保護中）",
                "External change conflict detected (unsaved edits preserved)",
            ),
            (_, false) => self.t(
                "ファイルが外部で変更されました",
                "The file was changed externally",
            ),
        };
        Some((title, dirty))
    }

    /// Renders the external-change conflict banner with all 6 safe choices bound to `conflict_id` (B-A4-01).
    pub(super) fn render_external_conflict_banner(
        &self,
        colors: super::Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let conflict = self.phase7.external_conflict.as_ref()?;
        let theme = super::theme::active();
        let lang = self.language;
        let t = |ja: &'static str, en: &'static str| match lang {
            Language::Japanese => ja,
            Language::English => en,
        };
        let fname = conflict
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_owned();
        let conflict_id = conflict.conflict_id;
        let shared_note = if conflict.shared_view_count > 1 {
            match lang {
                Language::Japanese => {
                    format!("・共有文書全体（{}ビュー）対象", conflict.shared_view_count)
                }
                Language::English => {
                    format!(" (affects all {} shared views)", conflict.shared_view_count)
                }
            }
        } else {
            String::new()
        };
        let kind_label = match conflict.kind {
            ExternalChangeKind::ContentModifiedSameSize => {
                t("同サイズ外部更新", "same-size external edit")
            }
            ExternalChangeKind::Deleted => t("外部削除/移動", "deleted or moved externally"),
            ExternalChangeKind::SymlinkOrUnsafeChanged => {
                t("安全でないリンク変化", "unsafe symlink/hardlink change")
            }
            ExternalChangeKind::PermissionsOrAttributesChanged => t(
                "権限・所有者の変更（内容は同じ）",
                "permissions or owner changed (same content)",
            ),
            _ => t("外部更新", "modified externally"),
        };
        let (title, _) = self.external_conflict_title(cx)?;

        // Phase 8-10-1-R1 (P8101-IA-07): the buttons come first and their labels never change, so
        // a text that changes under the pointer cannot put another button there.
        let buttons = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(recorded(
                0,
                super::toolbar_button(
                    t("このまま維持", "Keep As Is"),
                    colors,
                    cx.listener(move |s, _, _, cx| s.conflict_action_keep_edits(conflict_id, cx)),
                ),
            ))
            .child(recorded(
                1,
                super::toolbar_button(
                    t("ディスクと比較", "Compare with Disk"),
                    colors,
                    cx.listener(move |s, _, w, cx| {
                        s.conflict_action_compare_disk(conflict_id, w, cx);
                    }),
                ),
            ))
            .child(recorded(
                2,
                super::toolbar_button(
                    t("別名保存", "Save As"),
                    colors,
                    cx.listener(move |s, _, w, cx| {
                        s.conflict_action_save_as(conflict_id, None, w, cx);
                    }),
                ),
            ))
            .child(recorded(
                3,
                super::toolbar_button(
                    t("確認して上書き", "Confirm Overwrite"),
                    colors,
                    cx.listener(move |s, _, w, cx| {
                        s.conflict_action_confirm_overwrite(conflict_id, w, cx);
                    }),
                ),
            ))
            .child(recorded(
                4,
                super::toolbar_button(
                    t("破棄して再読込", "Discard & Reload"),
                    colors,
                    cx.listener(move |s, _, w, cx| {
                        s.conflict_action_discard_and_reload(conflict_id, w, cx);
                    }),
                ),
            ))
            .child(recorded(
                5,
                super::toolbar_button(
                    t("キャンセル", "Cancel"),
                    colors,
                    cx.listener(move |s, _, _, cx| s.conflict_action_cancel(conflict_id, cx)),
                ),
            ));
        Some(
            div()
                .flex()
                .flex_col()
                .px_3()
                .py_1()
                .bg(theme.error_bg)
                .border_b_1()
                .border_color(colors.border)
                .text_xs()
                .text_color(theme.error)
                .child(buttons)
                .child(
                    div()
                        .w_full()
                        .px_2()
                        .pb_1()
                        .child(format!("{title} ({fname}: {kind_label}{shared_note})")),
                )
                .into_any_element(),
        )
    }
}

/// Phase 8-10-1-R1 (`gui-test` only): where the conflict banner's buttons were painted last.
#[cfg(feature = "gui-test")]
type ButtonBounds = std::sync::Mutex<std::collections::BTreeMap<usize, gpui::Bounds<gpui::Pixels>>>;

#[cfg(feature = "gui-test")]
pub(super) fn conflict_button_bounds() -> &'static ButtonBounds {
    static BOUNDS: ButtonBounds = std::sync::Mutex::new(std::collections::BTreeMap::new());
    &BOUNDS
}

#[cfg(feature = "gui-test")]
fn recorded(index: usize, button: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    button.relative().child(
        gpui::canvas(
            move |bounds, _, _| {
                if let Ok(mut all) = conflict_button_bounds().lock() {
                    all.insert(index, bounds);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0(),
    )
}

#[cfg(not(feature = "gui-test"))]
fn recorded(_: usize, button: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    button
}

pub(super) fn diff_options_to_bits(opts: momiji_core::diff::DiffOptions) -> u16 {
    let mut bits = 0u16;
    if opts.ignore_case {
        bits |= 1 << 0;
    }
    if opts.ignore_trailing_whitespace {
        bits |= 1 << 1;
    }
    if opts.ignore_whitespace_change {
        bits |= 1 << 2;
    }
    if opts.ignore_all_whitespace {
        bits |= 1 << 3;
    }
    if opts.ignore_blank_lines {
        bits |= 1 << 4;
    }
    if opts.ignore_line_endings {
        bits |= 1 << 5;
    }
    if opts.ignore_bom {
        bits |= 1 << 6;
    }
    if opts.ignore_encoding_logical {
        bits |= 1 << 7;
    }
    if opts.require_exact_bytes {
        bits |= 1 << 8;
    }
    bits
}

pub(super) fn diff_options_from_bits(bits: u16) -> momiji_core::diff::DiffOptions {
    momiji_core::diff::DiffOptions {
        ignore_case: (bits & (1 << 0)) != 0,
        ignore_trailing_whitespace: (bits & (1 << 1)) != 0,
        ignore_whitespace_change: (bits & (1 << 2)) != 0,
        ignore_all_whitespace: (bits & (1 << 3)) != 0,
        ignore_blank_lines: (bits & (1 << 4)) != 0,
        ignore_line_endings: (bits & (1 << 5)) != 0,
        ignore_bom: (bits & (1 << 6)) != 0,
        ignore_encoding_logical: (bits & (1 << 7)) != 0,
        require_exact_bytes: (bits & (1 << 8)) != 0,
    }
}

/// Clamps a byte offset to the nearest valid UTF-8 scalar boundary in O(1) without copying full text.
fn clamp_byte_to_char_boundary(
    snap: &momiji_core::Snapshot,
    byte_pos: usize,
) -> momiji_core::BytePos {
    let mut pos = byte_pos.min(snap.byte_len());
    while pos > 0 && snap.byte_to_scalar(momiji_core::BytePos(pos)).is_err() {
        pos -= 1;
    }
    momiji_core::BytePos(pos)
}

/// Helper to parse serialized display mode (`"Outline:<node_id>"` or variant name).
fn parse_session_display_mode(raw: &str) -> (super::outline_panel::TabViewMode, Option<String>) {
    use super::outline_panel::TabViewMode;
    if let Some(node) = raw.strip_prefix("Outline:") {
        return (TabViewMode::Outline, Some(node.to_owned()));
    }
    let mode = match raw {
        "Outline" => TabViewMode::Outline,
        "MarkdownEdit" => TabViewMode::MarkdownEdit,
        "MarkdownSplit" => TabViewMode::MarkdownSplit,
        "MarkdownPreview" => TabViewMode::MarkdownPreview,
        _ => TabViewMode::Text,
    };
    (mode, None)
}

/// Helper to jump a `LargeFileTabState` to a specific search match (used by tests & GUI harness).
#[allow(dead_code)]
pub(super) fn jump_large_tab_to_match(lf: &mut LargeFileTabState, m: &LargeSearchMatch) {
    lf.jump_to_byte(m.byte_offset);
}

#[cfg(test)]
mod session_order_tests {
    use super::*;

    fn state(clean_exit: bool) -> SessionState {
        SessionState {
            clean_exit,
            active_tab: 0,
            window: WindowRect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            tabs: Vec::new(),
            diff_tabs: Vec::new(),
            folder_compare_tabs: Vec::new(),
        }
    }

    /// The quit takes its number after a periodic write that has not run yet: the late periodic
    /// write must leave the "clean exit" of the quit in place.
    #[test]
    fn a_late_periodic_write_never_replaces_the_state_of_the_quit() {
        let root =
            std::env::temp_dir().join(format!("momiji-session-order-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let store = Arc::new(SessionStore::new(root.join("s")).unwrap());
        let order = Arc::new(SessionOrder::default());
        let stored = || fs::read_to_string(root.join("s").join("session.v1")).unwrap();

        let periodic = SessionWrite::new(Arc::clone(&store), state(false), &order);
        let quit = SessionWrite::new(Arc::clone(&store), state(true), &order);
        assert!(quit.run());
        assert!(stored().contains("clean_exit=true"));
        assert!(periodic.run());
        assert!(stored().contains("clean_exit=true"));

        // The usual order, also while the periodic write is running on its own thread.
        for _ in 0..20 {
            let periodic = SessionWrite::new(Arc::clone(&store), state(false), &order);
            let thread = std::thread::spawn(move || periodic.run_unless_busy());
            let quit = SessionWrite::new(Arc::clone(&store), state(true), &order);
            assert!(quit.run());
            thread.join().unwrap();
            assert!(stored().contains("clean_exit=true"));
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// A periodic write hangs (here: its turn is held). Periodic writes do not pile up behind
    /// it, the quit waits a bounded time and says that nothing was written.
    #[test]
    fn a_hanging_periodic_write_holds_up_neither_the_next_ones_nor_the_quit() {
        let root = std::env::temp_dir().join(format!("momiji-session-hang-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let store = Arc::new(SessionStore::new(root.join("s")).unwrap());
        let order = Arc::new(SessionOrder::default());
        let file = root.join("s").join("session.v1");
        let new = |clean| SessionWrite::new(Arc::clone(&store), state(clean), &order);
        assert!(new(false).run());
        let before = fs::read(&file).unwrap();

        let hanging = order.writing.lock().unwrap();
        let (done, ended) = std::sync::mpsc::channel();
        let writes: Vec<_> = (0..5).map(|_| new(false)).collect();
        let quit = new(true);
        std::thread::spawn(move || {
            let start = Instant::now();
            writes.into_iter().for_each(SessionWrite::run_unless_busy);
            let periodic = start.elapsed();
            let stored = quit.run_within(Duration::from_millis(200));
            done.send((periodic, stored, start.elapsed())).unwrap();
        });
        let (periodic, stored, all) = ended.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!stored);
        assert!(periodic < Duration::from_millis(200), "{periodic:?}");
        assert!(all >= Duration::from_millis(200), "{all:?}");
        assert_eq!(fs::read(&file).unwrap(), before);

        // The next attempt after the disk answers again writes the state of the quit.
        drop(hanging);
        assert!(new(true).run_within(SESSION_WRITE_WAIT));
        assert!(
            fs::read_to_string(&file)
                .unwrap()
                .contains("clean_exit=true")
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
