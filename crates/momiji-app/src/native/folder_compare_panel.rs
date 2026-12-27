// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-5 / A-5-R1: Folder comparison GUI panel, file-diff integration,
//! live Document conflict & commit-reservation registry (`B-A5-01`), relative-path search
//! and context menu (`N-A5-01`), and two-phase safe copy confirmation modal.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AppContext, Context, Entity, InteractiveElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, prelude::FluentBuilder, px,
};
use momiji_storage::folder_compare::{
    ComparisonBasis, CopyAction, CopyDirection, CopyDocumentGuard, CopyFailureReason,
    CopyFaultInjector, CopyItemOutcome, CopySkipReason, FolderCompareConfig, FolderCompareEntry,
    FolderCompareMethod, FolderEntryKind, FolderEntryStatus,
};
use momiji_storage::{RecoveryStore, RestoredFolderTabStatus, SessionFolderCompareTab};

use super::text_input::PanelTextInput;
use super::{Palette, Shell, Tab, toolbar_button};
use crate::folder_compare_session::{
    FolderCompareSession, FolderFilter, FolderSessionEvent, FolderSortColumn, LiveDocumentEntry,
    LiveDocumentGuard,
};

const VISIBLE_ROWS_WINDOW: usize = 36;

// ============================================================================
// FolderCompareTabState & Shell integration
// ============================================================================

pub(super) struct FolderCompareTabState {
    pub(super) session: FolderCompareSession,
    pub(super) scroll_top: usize,
    pub(super) copy_modal_open: bool,
    pub(super) status_notice: Option<String>,
    pub(super) source_dirty_warning: bool,
    pub(super) search_input: Entity<PanelTextInput>,
    pub(super) _observe_search: Subscription,
    pub(super) context_menu: Option<(usize, String)>,
}

impl FolderCompareTabState {
    pub(super) fn new(
        folder_id: u64,
        left_root: PathBuf,
        right_root: PathBuf,
        config: FolderCompareConfig,
        cx: &mut Context<Shell>,
    ) -> Self {
        let search_input =
            cx.new(|cx| PanelTextInput::new("相対パス検索… / Filter relative path…", cx));
        let observe = cx.observe(&search_input, move |shell, input, cx| {
            let query = input.read(cx).text();
            if let Some(ft) = shell.folder_compare_tabs.get_mut(&folder_id) {
                ft.session.set_search_query(query);
                ft.scroll_top = 0;
            }
            cx.notify();
        });
        Self {
            session: FolderCompareSession::new(left_root, right_root, config),
            scroll_top: 0,
            copy_modal_open: false,
            status_notice: None,
            source_dirty_warning: false,
            search_input,
            _observe_search: observe,
            context_menu: None,
        }
    }
}

struct NoopFaults;
impl CopyFaultInjector for NoopFaults {}

impl Shell {
    /// Synchronizes `Shell::live_doc_registry` with ALL currently open normal tabs, comparison
    /// tabs, and shared Documents (dirty, saving, IME composition, external conflict) (B-A5-01).
    pub(super) fn sync_live_document_registry(&self, cx: &Context<Self>) {
        let mut entries = Vec::new();
        let ed = self.editor.read(cx);
        let conflict_target = self
            .phase7
            .external_conflict
            .as_ref()
            .map(|c| (c.doc_id, c.path.clone()));

        let mut push_view = |view: crate::ViewId| {
            let Ok(st) = ed.app.view_state(view) else {
                return;
            };
            let Ok(Some((path_ref, identity))) =
                ed.app.document_arbitration_path_and_identity(view)
            else {
                return;
            };
            let path = path_ref.to_path_buf();
            let saving = st.save == crate::SaveStatus::InProgress;
            let ime_composing = ed.app.ime_state(view).ok().and_then(|s| s.marked).is_some();
            let has_conflict = conflict_target
                .as_ref()
                .is_some_and(|(cid, cpath)| *cid == st.document || *cpath == path)
                || self.external.attention(st.document).is_some();
            let abs_path = crate::folder_compare_session::normalize_lexical_path(&path);
            entries.push(LiveDocumentEntry {
                path,
                abs_path,
                identity,
                dirty: st.dirty,
                saving,
                ime_composing,
                has_conflict,
            });
        };

        for tab in &self.tabs {
            if tab.diff_tab.is_none() && tab.folder_compare_tab.is_none() {
                push_view(tab.view);
            }
        }
        for dt in self.diff_tabs.values() {
            if let Some(lv) = dt.side_view(super::diff_panel::DiffPaneSide::Left) {
                push_view(lv);
            }
            if let Some(rv) = dt.side_view(super::diff_panel::DiffPaneSide::Right) {
                push_view(rv);
            }
        }
        self.live_doc_registry.replace_entries(entries);
    }

    /// Returns `true` if `path` is currently under an active short-lived safe-copy commit
    /// reservation (non-blocking O(N_reservations) check).
    #[cfg(feature = "gui-test")]
    pub(super) fn is_path_reserved_by_folder_copy(&self, path: &Path) -> bool {
        self.live_doc_registry.is_path_reserved_for_copy(path)
    }

    pub(super) fn active_folder_compare_tab_id(&self) -> Option<u64> {
        self.tabs
            .get(self.active)
            .and_then(|t| t.folder_compare_tab)
    }

    /// Parses CLI `--diff-folders <left> <right>` (or `--diff <dir1> <dir2>` when both
    /// arguments are existing directories) without disturbing existing file `--diff`.
    pub(super) fn try_open_cli_folder_diff_from_args(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let Some(pos) = args.iter().position(|a| a == "--diff-folders") {
            let (Some(left_s), Some(right_s)) = (args.get(pos + 1), args.get(pos + 2)) else {
                self.notice = Some(
                    self.t(
                        "--diff-folders には左右 2 つのフォルダパスが必要です",
                        "--diff-folders requires left and right folder paths",
                    )
                    .into(),
                );
                cx.notify();
                return true;
            };
            self.open_folder_compare_tab(
                PathBuf::from(left_s),
                PathBuf::from(right_s),
                FolderCompareConfig::default(),
                true,
                window,
                cx,
            );
            return true;
        }
        if let Some(pos) = args.iter().position(|a| a == "--diff")
            && let (Some(left_s), Some(right_s)) = (args.get(pos + 1), args.get(pos + 2))
        {
            let lp = PathBuf::from(left_s);
            let rp = PathBuf::from(right_s);
            // Phase 8-6-NAS-FREEZE: no stat of a path under a known network mount.
            if [&lp, &rp]
                .iter()
                .any(|p| super::network_guard::is_known_network_path(p))
            {
                return false;
            }
            if lp.is_dir() && rp.is_dir() {
                self.open_folder_compare_tab(
                    lp,
                    rp,
                    FolderCompareConfig::default(),
                    true,
                    window,
                    cx,
                );
                return true;
            }
        }
        false
    }

    pub(super) fn open_folder_compare_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prompting {
            return;
        }
        self.prompting = true;
        let opts_left = gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(self.t("左フォルダを選択", "Select Left Folder").into()),
        };
        let rx_left = cx.prompt_for_paths(opts_left);
        cx.spawn_in(window, async move |weak, cx| {
            let left_res = rx_left.await.ok().and_then(|r| r.ok()).flatten();
            let Some(left_dir) = left_res.and_then(|v| v.into_iter().next()) else {
                let _ = weak.update(cx, |s, cx| {
                    s.prompting = false;
                    cx.notify();
                });
                return;
            };
            let rx_right = weak
                .update(cx, |s, cx| {
                    let opts_right = gpui::PathPromptOptions {
                        files: false,
                        directories: true,
                        multiple: false,
                        prompt: Some(s.t("右フォルダを選択", "Select Right Folder").into()),
                    };
                    cx.prompt_for_paths(opts_right)
                })
                .ok();
            let Some(rx_right) = rx_right else {
                return;
            };
            let right_res = rx_right.await.ok().and_then(|r| r.ok()).flatten();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                if let Some(right_dir) = right_res.and_then(|v| v.into_iter().next()) {
                    s.open_folder_compare_tab(
                        left_dir,
                        right_dir,
                        FolderCompareConfig::default(),
                        true,
                        w,
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn open_folder_compare_tab(
        &mut self,
        left_root: PathBuf,
        right_root: PathBuf,
        config: FolderCompareConfig,
        auto_start: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.next_folder_tab_id;
        self.next_folder_tab_id = self.next_folder_tab_id.saturating_add(1);

        // Phase 8-11-1-R1: the tab has an empty read-only view of its own, as a large comparison
        // has. It used to borrow the view of the tab it was opened from; once that document
        // closed, the comparison could not be shown and quitting was refused.
        let own_view = self.editor.update(cx, |ed, _| {
            let document = ed.app.create_document("")?;
            let view = ed.app.add_view(document, crate::Mode::Text)?;
            ed.app.set_view_read_only(view, true)?;
            Ok::<_, crate::AppError>(view)
        });
        let anchor_view = match own_view {
            Ok(view) => view,
            Err(error) => {
                self.report(error, cx);
                return id;
            }
        };
        let left_name = left_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Left");
        let right_name = right_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Right");
        let label = SharedString::from(format!("📁 {left_name} ↔ {right_name}"));

        let mut tab = Tab::new(anchor_view, label);
        tab.folder_compare_tab = Some(id);

        let mut state = FolderCompareTabState::new(id, left_root, right_root, config, cx);
        if auto_start && let Err(err) = state.session.start_compare() {
            state.status_notice = Some(err);
        }
        self.folder_compare_tabs.insert(id, state);
        self.tabs.push(tab);
        // Not as a choice of the user: a session being restored opens its comparisons here too.
        // A notice already up stays (at startup it may say that recovery is not available).
        let notice = self.notice.take();
        self.activate_tab_internal(self.tabs.len() - 1, false, window, cx);
        self.notice = self.notice.take().or(notice);
        if auto_start {
            self.ensure_folder_poll_running(window, cx);
        }
        cx.notify();
        id
    }

    pub(super) fn close_folder_compare_tab(
        &mut self,
        index: usize,
        folder_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mut ft) = self.folder_compare_tabs.remove(&folder_id) {
            ft.session.close_nonblocking();
        }
        // Phase 8-11-1-R1: as every other tab. Setting the shown view directly left the input
        // focus on the old view, so typed text was refused until a tab was chosen again.
        if index < self.tabs.len() {
            self.remove_tab(index, window, cx);
        }
        self.sync_live_document_registry(cx);
        cx.notify();
    }

    pub(super) fn ensure_folder_poll_running(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.folder_poll_running {
            return;
        }
        self.folder_poll_running = true;
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(32))
                    .await;
                let keep_going = weak
                    .update_in(cx, |shell, w, cx| shell.poll_all_folder_compare_tabs(w, cx))
                    .unwrap_or(false);
                if !keep_going {
                    let _ = weak.update(cx, |shell, _| {
                        shell.folder_poll_running = false;
                    });
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn poll_all_folder_compare_tabs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_live_document_registry(cx);
        let mut any_running = false;
        let mut any_changed = false;
        let mut recompare_ids: Vec<u64> = Vec::new();
        let ids: Vec<u64> = self.folder_compare_tabs.keys().copied().collect();

        let is_ja = self.language == crate::settings::Language::Japanese;
        let tr = |ja: &'static str, en: &'static str| if is_ja { ja } else { en };
        for id in ids {
            let Some(ft) = self.folder_compare_tabs.get_mut(&id) else {
                continue;
            };
            if let Some(ev) = ft.session.poll() {
                any_changed = true;
                match ev {
                    FolderSessionEvent::CompareCompleted {
                        cancelled, partial, ..
                    } => {
                        ft.status_notice = if cancelled {
                            Some(
                                tr(
                                    "フォルダ比較をキャンセルしました（未完了項目は Pending）",
                                    "Folder comparison cancelled (unprocessed items marked Pending)",
                                )
                                .to_owned(),
                            )
                        } else if partial {
                            Some(
                                tr(
                                    "上限到達のため部分結果です（未検証項目はコピー対象外）",
                                    "Partial result due to resource limit (unverified items excluded from copy)",
                                )
                                .to_owned(),
                            )
                        } else {
                            None
                        };
                    }
                    FolderSessionEvent::CompareFailed { message, .. } => {
                        ft.status_notice = Some(format!(
                            "{}: {message}",
                            tr("フォルダ比較エラー", "Folder compare error")
                        ));
                    }
                    FolderSessionEvent::EntryRefreshed { .. } => {}
                    FolderSessionEvent::EntryRefreshFailed {
                        relative_path,
                        message,
                        ..
                    } => {
                        ft.status_notice = Some(format!(
                            "{} ({relative_path}): {message}",
                            tr(
                                "単一項目再比較を更新できませんでした（再比較を実行してください）",
                                "Could not refresh single entry (re-compare recommended)"
                            )
                        ));
                    }
                    FolderSessionEvent::CopyPlanReady { .. } => {
                        ft.copy_modal_open = true;
                        ft.status_notice = None;
                    }
                    FolderSessionEvent::CopyPlanFailed { message, .. } => {
                        ft.copy_modal_open = false;
                        ft.status_notice = Some(format!(
                            "{}: {message}",
                            tr("コピープラン生成失敗", "Copy plan failed")
                        ));
                    }
                    FolderSessionEvent::CopyCompleted { report, .. } => {
                        ft.copy_modal_open = false;
                        ft.status_notice = Some(format!(
                            "{}: {}={}, {}={}, {}={}, {}={}, {}={}",
                            tr("コピー完了", "Copy finished"),
                            tr("成功", "ok"),
                            report.succeeded_count,
                            tr("後処理注意", "warn"),
                            report.warning_count,
                            tr("失敗", "failed"),
                            report.failed_pre_commit_count,
                            tr("スキップ", "skipped"),
                            report.skipped_count,
                            tr("取消", "cancelled"),
                            report.cancelled_count,
                        ));
                        // The first file that was not copied, with the reason.
                        if let Some(text) = report
                            .items
                            .iter()
                            .find_map(|item| Some((item, copy_failure_text(&item.outcome, tr)?)))
                            .map(|(item, why)| format!(" — {}: {why}", item.relative_path))
                            && let Some(notice) = ft.status_notice.as_mut()
                        {
                            notice.push_str(&text);
                        }
                        if report.succeeded_count > 0 || report.warning_count > 0 {
                            recompare_ids.push(id);
                        }
                    }
                    FolderSessionEvent::CopyFailed { message, .. } => {
                        ft.copy_modal_open = false;
                        ft.status_notice = Some(format!(
                            "{}: {message}",
                            tr(
                                "安全コピーを開始できませんでした（ディスク未変更）",
                                "Safe copy rejected before disk changes"
                            )
                        ));
                    }
                }
            }
            if ft.session.is_running() {
                any_running = true;
            }
        }

        for id in recompare_ids {
            if let Some(ft) = self.folder_compare_tabs.get_mut(&id) {
                let _ = ft.session.start_compare();
                any_running = true;
            }
        }
        if any_changed {
            let _ = window;
            cx.notify();
        }
        any_running
    }

    pub(super) fn notify_folder_compare_tabs_on_save(
        &mut self,
        saved_path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_live_document_registry(cx);
        let mut started_any = false;
        let saved_abs =
            std::path::absolute(saved_path).unwrap_or_else(|_| saved_path.to_path_buf());
        for ft in self.folder_compare_tabs.values_mut() {
            let left_abs = std::path::absolute(ft.session.left_root())
                .unwrap_or_else(|_| ft.session.left_root().to_path_buf());
            let right_abs = std::path::absolute(ft.session.right_root())
                .unwrap_or_else(|_| ft.session.right_root().to_path_buf());
            let rel = saved_abs
                .strip_prefix(&left_abs)
                .or_else(|_| saved_abs.strip_prefix(&right_abs))
                .ok()
                .and_then(|p| p.to_str())
                .map(|s| s.replace('\\', "/"))
                .map(|rel| listed_spelling(ft.session.entries().unwrap_or_default(), rel));
            if let Some(rel) = rel
                && !rel.is_empty()
                && ft.session.refresh_single_entry(rel)
            {
                started_any = true;
            }
        }
        if started_any {
            self.ensure_folder_poll_running(window, cx);
        }
    }

    pub(super) fn open_folder_entry_in_file_diff(
        &mut self,
        folder_id: u64,
        entry_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ft) = self.folder_compare_tabs.get(&folder_id) else {
            return;
        };
        let Some(entry) = ft.session.entries().and_then(|e| e.get(entry_idx)).cloned() else {
            return;
        };
        let left_root = ft.session.left_root().to_path_buf();
        let right_root = ft.session.right_root().to_path_buf();

        if !entry.can_open_in_file_diff() {
            let msg = match entry.status {
                FolderEntryStatus::TypeMismatch => self.t(
                    "ファイルとディレクトリの種別が異なるためファイル比較で開けません",
                    "Cannot open in file diff: file vs directory type mismatch",
                ),
                FolderEntryStatus::Excluded => self.t(
                    "対象外（シンボリックリンク・特殊ファイル・除外項目）は通常ファイルとして開けません",
                    "Excluded entry (symlink, special file, or ignored) cannot be opened as a regular file",
                ),
                FolderEntryStatus::Unreadable => self.t(
                    "読み取り不能な項目のためファイル比較で開けません",
                    "Cannot open unreadable entry in file diff",
                ),
                _ => self.t(
                    "通常ファイルではないためファイル比較で開けません",
                    "Only regular files can be opened in file diff",
                ),
            };
            if let Some(ft) = self.folder_compare_tabs.get_mut(&folder_id) {
                ft.status_notice = Some(msg.to_owned());
            }
            cx.notify();
            return;
        }

        if entry.is_binary {
            let l_sz = entry.left.map_or(0, |i| i.size);
            let r_sz = entry.right.map_or(0, |i| i.size);
            let bin_label = self.t(
                "バイナリファイル（編集不可）",
                "Binary file (read-only metadata)",
            );
            if let Some(ft) = self.folder_compare_tabs.get_mut(&folder_id) {
                ft.status_notice = Some(format!(
                    "{bin_label}: {} (L={}B, R={}B, {:?})",
                    entry.relative_path, l_sz, r_sz, entry.status
                ));
            }
            cx.notify();
            return;
        }

        let left_path = entry
            .left
            .as_ref()
            .filter(|i| i.kind == FolderEntryKind::File)
            .map(|_| left_root.join(&entry.relative_path));
        let right_path = entry
            .right
            .as_ref()
            .filter(|i| i.kind == FolderEntryKind::File)
            .map(|_| right_root.join(&entry.relative_path));

        match (left_path, right_path) {
            (Some(lp), Some(rp)) => {
                self.open_diff_files(
                    lp,
                    rp,
                    momiji_core::diff::DiffOptions::default(),
                    window,
                    cx,
                );
            }
            (Some(lp), None) => {
                self.open_diff_from_choices(
                    super::diff_panel::CompareSourceChoice::File(Some(lp)),
                    super::diff_panel::CompareSourceChoice::EmptyText,
                    momiji_core::diff::DiffOptions::default(),
                    window,
                    cx,
                );
            }
            (None, Some(rp)) => {
                self.open_diff_from_choices(
                    super::diff_panel::CompareSourceChoice::EmptyText,
                    super::diff_panel::CompareSourceChoice::File(Some(rp)),
                    momiji_core::diff::DiffOptions::default(),
                    window,
                    cx,
                );
            }
            (None, None) => {}
        }
    }

    pub(super) fn request_folder_copy_plan(
        &mut self,
        folder_id: u64,
        direction: CopyDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_live_document_registry(cx);
        let selected: Vec<String> = self
            .folder_compare_tabs
            .get(&folder_id)
            .map(|ft| ft.session.selected_paths().iter().cloned().collect())
            .unwrap_or_default();
        if selected.is_empty() {
            let msg = self
                .t(
                    "コピー対象を選択してください",
                    "Select at least one entry to copy",
                )
                .to_owned();
            if let Some(ft) = self.folder_compare_tabs.get_mut(&folder_id) {
                ft.status_notice = Some(msg);
            }
            cx.notify();
            return;
        }

        let live_guard = LiveDocumentGuard::new(Arc::clone(&self.live_doc_registry));
        let source_root = self
            .folder_compare_tabs
            .get(&folder_id)
            .map(|ft| match direction {
                CopyDirection::LeftToRight => ft.session.left_root().to_path_buf(),
                CopyDirection::RightToLeft => ft.session.right_root().to_path_buf(),
            })
            .unwrap_or_default();
        let src_dirty = selected.iter().any(|rel| {
            live_guard
                .check_destination_writable(&source_root.join(rel))
                .is_err()
        });

        let msg_prep = self
            .t("コピープランを作成中...", "Preparing copy plan...")
            .to_owned();
        let msg_busy = self
            .t(
                "ワーカー上限のため待機中です。少し待ってから再実行してください",
                "Worker pool busy; retry shortly",
            )
            .to_owned();
        if let Some(ft) = self.folder_compare_tabs.get_mut(&folder_id) {
            ft.context_menu = None;
            ft.source_dirty_warning = src_dirty;
            match ft.session.prepare_copy_plan(direction, selected) {
                Ok(true) => {
                    ft.status_notice = Some(msg_prep);
                }
                Ok(false) => {
                    ft.status_notice = Some(msg_busy);
                }
                Err(e) => {
                    ft.status_notice = Some(e);
                }
            }
        }
        self.ensure_folder_poll_running(window, cx);
        cx.notify();
    }

    pub(super) fn execute_folder_copy_plan(
        &mut self,
        folder_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.execute_folder_copy_plan_with_faults(folder_id, Arc::new(NoopFaults), window, cx);
    }

    /// Executes the staged copy plan using the LIVE production `LiveDocumentGuard` backed by
    /// `Shell::live_doc_registry` (B-A5-01).
    pub(super) fn execute_folder_copy_plan_with_faults(
        &mut self,
        folder_id: u64,
        faults: Arc<dyn CopyFaultInjector + Send + Sync>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_live_document_registry(cx);
        let Some(store_root) = self
            .phase7
            .recovery
            .as_ref()
            .map(|r| r.root().to_path_buf())
        else {
            let msg = self
                .t(
                    "バックアップストアが初期化されていないためコピーできません",
                    "Cannot copy: backup store unavailable",
                )
                .to_owned();
            if let Some(ft) = self.folder_compare_tabs.get_mut(&folder_id) {
                ft.status_notice = Some(msg);
            }
            cx.notify();
            return;
        };
        let Ok(store) = RecoveryStore::open(&store_root) else {
            return;
        };
        let guard = Arc::new(LiveDocumentGuard::new(Arc::clone(&self.live_doc_registry)));
        let msg_exec = self
            .t("安全コピーを実行中...", "Executing safe copy...")
            .to_owned();
        let msg_busy = self
            .t("ワーカー上限のため待機中", "Worker pool busy")
            .to_owned();

        if let Some(ft) = self.folder_compare_tabs.get_mut(&folder_id) {
            match ft
                .session
                .execute_staged_copy_plan(Arc::new(store), guard, faults)
            {
                Ok(true) => {
                    ft.copy_modal_open = false;
                    ft.status_notice = Some(msg_exec);
                }
                Ok(false) => {
                    ft.status_notice = Some(msg_busy);
                }
                Err(e) => {
                    ft.status_notice = Some(e);
                }
            }
        }
        self.ensure_folder_poll_running(window, cx);
        cx.notify();
    }

    pub(super) fn collect_session_folder_compare_tabs(&self) -> Vec<SessionFolderCompareTab> {
        let mut out = Vec::new();
        for (tab_index, tab) in self.tabs.iter().enumerate() {
            if let Some(fid) = tab.folder_compare_tab
                && let Some(ft) = self.folder_compare_tabs.get(&fid)
            {
                out.push(SessionFolderCompareTab {
                    tab_index,
                    left_root: ft.session.left_root().to_path_buf(),
                    right_root: ft.session.right_root().to_path_buf(),
                    method: ft.session.config().method.as_str().to_owned(),
                    recursive: ft.session.config().recursive,
                    include_hidden: ft.session.config().exclude.include_hidden,
                    exclude_patterns: ft.session.config().exclude.patterns.clone(),
                    filter: ft.session.filter().as_str().to_owned(),
                    sort_column: ft.session.sort_column().as_str().to_owned(),
                    sort_ascending: ft.session.sort_ascending(),
                });
            }
        }
        out
    }

    pub(super) fn restore_session_folder_compare_tabs(
        &mut self,
        restored: &[momiji_storage::RestoredFolderCompareTab],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let mut failures = 0usize;
        for rft in restored {
            if rft.status != RestoredFolderTabStatus::Ready {
                failures += 1;
                continue;
            }
            let mut cfg = FolderCompareConfig {
                method: FolderCompareMethod::parse(&rft.tab.method),
                recursive: rft.tab.recursive,
                ..Default::default()
            };
            cfg.exclude.include_hidden = rft.tab.include_hidden;
            if !rft.tab.exclude_patterns.is_empty() {
                cfg.exclude.patterns = rft.tab.exclude_patterns.clone();
            }
            let id = self.open_folder_compare_tab(
                rft.tab.left_root.clone(),
                rft.tab.right_root.clone(),
                cfg,
                false,
                window,
                cx,
            );
            if let Some(ft) = self.folder_compare_tabs.get_mut(&id) {
                ft.session.set_filter(FolderFilter::parse(&rft.tab.filter));
                ft.session.set_sort(
                    FolderSortColumn::parse(&rft.tab.sort_column),
                    rft.tab.sort_ascending,
                );
            }
        }
        failures
    }

    pub(super) fn render_folder_compare_tab_view(
        &self,
        colors: Palette,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let folder_id = self.active_folder_compare_tab_id()?;
        let ft = self.folder_compare_tabs.get(&folder_id)?;
        let visible = ft.session.visible_entry_indices();
        let entries = ft.session.entries().unwrap_or(&[]);
        let total_visible = visible.len();
        let start = ft.scroll_top.min(total_visible);
        let end = (start + VISIBLE_ROWS_WINDOW).min(total_visible);
        let is_running = ft.session.is_running();
        let method = ft.session.config().method;
        let recursive = ft.session.config().recursive;
        let filter = ft.session.filter();
        let selected_count = ft.session.selected_paths().len();
        let search_input = ft.search_input.clone();
        let has_query = !ft.session.search_query().is_empty();

        let left_label = ft.session.left_root().display().to_string();
        let right_label = ft.session.right_root().display().to_string();

        let toolbar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .px(px(8.0))
            .py(px(6.0))
            .bg(colors.chrome)
            .border_b_1()
            .border_color(colors.border)
            .child(toolbar_button(
                self.t("比較開始/再比較", "Compare"),
                colors,
                cx.listener(move |s, _, w, cx| {
                    if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                        ft.context_menu = None;
                        let _ = ft.session.start_compare();
                    }
                    s.ensure_folder_poll_running(w, cx);
                    cx.notify();
                }),
            ))
            .child(toolbar_button(
                self.t("左右入替", "Swap"),
                colors,
                cx.listener(move |s, _, w, cx| {
                    if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                        ft.context_menu = None;
                        ft.session.swap_roots();
                        let _ = ft.session.start_compare();
                    }
                    s.ensure_folder_poll_running(w, cx);
                    cx.notify();
                }),
            ))
            .when(is_running, |d| {
                d.child(toolbar_button(
                    self.t("キャンセル", "Cancel"),
                    colors,
                    cx.listener(move |s, _, _, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            ft.session.cancel();
                        }
                        cx.notify();
                    }),
                ))
            })
            .child(toolbar_button(
                match method {
                    FolderCompareMethod::QuickSizeMtime => self.t("方式:簡易", "Mode:Quick"),
                    FolderCompareMethod::ExactBytes => self.t("方式:バイト", "Mode:Bytes"),
                    FolderCompareMethod::Sha256 => self.t("方式:SHA-256", "Mode:SHA-256"),
                    FolderCompareMethod::TextContent => self.t("方式:テキスト", "Mode:Text"),
                },
                colors,
                cx.listener(move |s, _, w, cx| {
                    let next = match method {
                        FolderCompareMethod::QuickSizeMtime => FolderCompareMethod::ExactBytes,
                        FolderCompareMethod::ExactBytes => FolderCompareMethod::Sha256,
                        FolderCompareMethod::Sha256 => FolderCompareMethod::TextContent,
                        FolderCompareMethod::TextContent => FolderCompareMethod::QuickSizeMtime,
                    };
                    if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                        ft.session.set_method(next);
                        let _ = ft.session.start_compare();
                    }
                    s.ensure_folder_poll_running(w, cx);
                    cx.notify();
                }),
            ))
            .child(toolbar_button(
                if recursive {
                    self.t("再帰:ON", "Recursive:ON")
                } else {
                    self.t("再帰:OFF", "Recursive:OFF")
                },
                colors,
                cx.listener(move |s, _, w, cx| {
                    if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                        ft.session.set_recursive(!recursive);
                        let _ = ft.session.start_compare();
                    }
                    s.ensure_folder_poll_running(w, cx);
                    cx.notify();
                }),
            ))
            .child(toolbar_button(
                match filter {
                    FolderFilter::All => self.t("表示:すべて", "Filter:All"),
                    FolderFilter::DifferentOnly => self.t("表示:差分のみ", "Filter:Diff"),
                    FolderFilter::LeftOnly => self.t("表示:左のみ", "Filter:Left"),
                    FolderFilter::RightOnly => self.t("表示:右のみ", "Filter:Right"),
                    FolderFilter::HideIdentical => self.t("表示:同一隠す", "Filter:HideSame"),
                    FolderFilter::ErrorsOnly => self.t("表示:エラー", "Filter:Errors"),
                },
                colors,
                cx.listener(move |s, _, _, cx| {
                    let next = match filter {
                        FolderFilter::All => FolderFilter::DifferentOnly,
                        FolderFilter::DifferentOnly => FolderFilter::LeftOnly,
                        FolderFilter::LeftOnly => FolderFilter::RightOnly,
                        FolderFilter::RightOnly => FolderFilter::HideIdentical,
                        FolderFilter::HideIdentical => FolderFilter::ErrorsOnly,
                        FolderFilter::ErrorsOnly => FolderFilter::All,
                    };
                    if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                        ft.session.set_filter(next);
                        ft.scroll_top = 0;
                    }
                    cx.notify();
                }),
            ))
            // N-A5-01: In-memory relative-path search input (zero filesystem rescan)
            .child(div().w(px(200.0)).child(search_input))
            .when(has_query, |d| {
                d.child(toolbar_button(
                    self.t("検索クリア", "Clear"),
                    colors,
                    cx.listener(move |s, _, _, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            let inp = ft.search_input.clone();
                            ft.session.set_search_query(String::new());
                            ft.scroll_top = 0;
                            inp.update(cx, |ti, cx| ti.set_text("", cx));
                        }
                        cx.notify();
                    }),
                ))
            })
            .child(toolbar_button(
                self.t("左→右コピー", "Copy L→R"),
                colors,
                cx.listener(move |s, _, w, cx| {
                    s.request_folder_copy_plan(folder_id, CopyDirection::LeftToRight, w, cx);
                }),
            ))
            .child(toolbar_button(
                self.t("右→左コピー", "Copy R→L"),
                colors,
                cx.listener(move |s, _, w, cx| {
                    s.request_folder_copy_plan(folder_id, CopyDirection::RightToLeft, w, cx);
                }),
            ));

        let roots_bar = div()
            .flex()
            .gap(px(12.0))
            .px(px(8.0))
            .py(px(4.0))
            .bg(colors.paper)
            .border_b_1()
            .border_color(colors.border)
            .text_xs()
            .text_color(colors.secondary)
            .child(format!("L: {left_label}"))
            .child(format!("R: {right_label}"));

        let header = div()
            .flex()
            .items_center()
            .px(px(8.0))
            .py(px(4.0))
            .bg(colors.chrome)
            .border_b_1()
            .border_color(colors.border)
            .text_xs()
            .text_color(colors.text)
            .child(
                div()
                    .id("fcol-path")
                    .flex_1()
                    .cursor_pointer()
                    .child(self.t("相対パス", "Relative Path"))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            ft.session.toggle_sort(FolderSortColumn::Path);
                        }
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("fcol-status")
                    .w(px(170.0))
                    .cursor_pointer()
                    .child(self.t("状態", "Status"))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            ft.session.toggle_sort(FolderSortColumn::Status);
                        }
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("fcol-lsize")
                    .w(px(90.0))
                    .cursor_pointer()
                    .child(self.t("左サイズ", "Left Size"))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            ft.session.toggle_sort(FolderSortColumn::LeftSize);
                        }
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("fcol-rsize")
                    .w(px(90.0))
                    .cursor_pointer()
                    .child(self.t("右サイズ", "Right Size"))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            ft.session.toggle_sort(FolderSortColumn::RightSize);
                        }
                        cx.notify();
                    })),
            );

        let mut list_box = div().flex().flex_col().flex_1().min_h_0().overflow_hidden();
        for (offset, &entry_idx) in visible[start..end].iter().enumerate() {
            let vis_idx = start + offset;
            let entry = &entries[entry_idx];
            let is_sel = ft.session.selected_paths().contains(&entry.relative_path);
            let (badge, status_text) = format_entry_status(self, entry);
            let l_size = entry
                .left
                .map_or_else(|| "-".to_owned(), |i| format!("{} B", i.size));
            let r_size = entry
                .right
                .map_or_else(|| "-".to_owned(), |i| format!("{} B", i.size));
            let rel_for_click = entry.relative_path.clone();
            let rel_for_ctx = entry.relative_path.clone();
            let visible_clone = visible.clone();

            list_box = list_box.child(
                div()
                    .id(("frow", vis_idx))
                    .flex()
                    .items_center()
                    .px(px(8.0))
                    .py(px(3.0))
                    .bg(if is_sel {
                        colors.selected
                    } else if vis_idx % 2 == 0 {
                        colors.paper
                    } else {
                        colors.chrome
                    })
                    .text_xs()
                    .text_color(colors.text)
                    .cursor_pointer()
                    .child(div().flex_1().child(entry.relative_path.clone()))
                    .child(div().w(px(170.0)).child(format!("{badge} {status_text}")))
                    .child(div().w(px(90.0)).child(l_size))
                    .child(div().w(px(90.0)).child(r_size))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |s, _, _, cx| {
                            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                                if !ft.session.selected_paths().contains(&rel_for_ctx) {
                                    ft.session.select_single(vis_idx, rel_for_ctx.clone());
                                }
                                ft.context_menu = Some((entry_idx, rel_for_ctx.clone()));
                            }
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |s, ev: &gpui::ClickEvent, w, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            ft.context_menu = None;
                        }
                        if ev.click_count() >= 2 {
                            s.open_folder_entry_in_file_diff(folder_id, entry_idx, w, cx);
                            return;
                        }
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            if ev.modifiers().shift {
                                ft.session.select_range(&visible_clone, vis_idx);
                            } else if ev.modifiers().secondary() {
                                ft.session.toggle_select(vis_idx, rel_for_click.clone());
                            } else {
                                ft.session.select_single(vis_idx, rel_for_click.clone());
                            }
                        }
                        cx.notify();
                    })),
            );
        }

        // N-A5-01: Safe context menu bar reusing existing file-diff & CopyPlan modal paths
        let context_menu_bar = ft.context_menu.as_ref().map(|(entry_idx, rel_path)| {
            let idx = *entry_idx;
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(8.0))
                .py(px(5.0))
                .bg(colors.chrome)
                .border_t_1()
                .border_color(colors.accent)
                .text_xs()
                .text_color(colors.text)
                .child(format!("{}: {rel_path}", self.t("選択項目", "Selected")))
                .child(toolbar_button(
                    self.t("ファイル比較で開く", "Open in File Diff"),
                    colors,
                    cx.listener(move |s, _, w, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            ft.context_menu = None;
                        }
                        s.open_folder_entry_in_file_diff(folder_id, idx, w, cx);
                    }),
                ))
                .child(toolbar_button(
                    self.t("左→右へコピー…", "Copy L → R…"),
                    colors,
                    cx.listener(move |s, _, w, cx| {
                        s.request_folder_copy_plan(folder_id, CopyDirection::LeftToRight, w, cx);
                    }),
                ))
                .child(toolbar_button(
                    self.t("右→左へコピー…", "Copy R → L…"),
                    colors,
                    cx.listener(move |s, _, w, cx| {
                        s.request_folder_copy_plan(folder_id, CopyDirection::RightToLeft, w, cx);
                    }),
                ))
                .child(toolbar_button(
                    self.t("閉じる", "Close"),
                    colors,
                    cx.listener(move |s, _, _, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            ft.context_menu = None;
                        }
                        cx.notify();
                    }),
                ))
        });

        let summary_text = if let Some(res) = ft.session.result() {
            let sm = res.summary;
            format!(
                "{}:{}  {}:{}({}:{})  {}:{}  {}:{}  {}:{}  {}:{}  {}:{}",
                self.t("総数", "Total"),
                sm.total,
                self.t("同一", "Same"),
                sm.identical,
                self.t("簡易", "Quick"),
                sm.identical_quick,
                self.t("差分", "Diff"),
                sm.different,
                self.t("左のみ", "L-Only"),
                sm.left_only,
                self.t("右のみ", "R-Only"),
                sm.right_only,
                self.t("エラー", "Err"),
                sm.type_mismatch + sm.unreadable,
                self.t("選択", "Sel"),
                selected_count,
            )
        } else if let Some(prog) = ft.session.progress() {
            format!(
                "{}: {} ({})",
                self.t("比較中", "Comparing"),
                prog.scanned,
                prog.current_path
            )
        } else {
            self.t("比較未実行", "Not compared yet").to_owned()
        };

        let status_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(8.0))
            .py(px(4.0))
            .bg(colors.chrome)
            .border_t_1()
            .border_color(colors.border)
            .text_xs()
            .text_color(colors.secondary)
            .child(summary_text)
            .children(ft.status_notice.clone().map(|n| div().child(n)));

        // Copy confirmation modal (A-5 §6.2)
        let copy_modal = if ft.copy_modal_open {
            ft.session.pending_copy_plan().map(|plan| {
                let dir_label = match plan.direction {
                    CopyDirection::LeftToRight => self.t("左 → 右", "Left → Right"),
                    CopyDirection::RightToLeft => self.t("右 → 左", "Right → Left"),
                };
                let needs_ow_approval = plan.summary.overwrite_count > 0;
                let ow_approved = plan.overwrite_approved;
                let can_execute = !needs_ow_approval || ow_approved;

                let mut modal = div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(12.0))
                    .bg(colors.chrome)
                    .border_t_2()
                    .border_color(colors.accent)
                    .text_xs()
                    .text_color(colors.text)
                    .child(format!(
                        "{} ({dir_label})  {}={} / {}={} / {}={} / {}={} / {}={} B",
                        self.t("安全コピー確認", "Confirm Safe Copy"),
                        self.t("新規", "New"),
                        plan.summary.create_new_count,
                        self.t("上書き", "Overwrite"),
                        plan.summary.overwrite_count,
                        self.t("親作成", "Parents"),
                        plan.summary.create_parent_dir_count,
                        self.t("スキップ", "Skip"),
                        plan.summary.skip_count,
                        self.t("予定サイズ", "Bytes"),
                        plan.summary.total_bytes,
                    ));

                if ft.source_dirty_warning {
                    modal = modal.child(self.t(
                        "注意: コピー元に未保存編集がありますが、ディスク上の保存済み内容のみコピーされます",
                        "Note: Source has unsaved edits; only saved on-disk bytes will be copied",
                    ));
                }

                for item in plan.items.iter().take(12) {
                    let act = match &item.action {
                        CopyAction::CreateNew => self.t("新規作成", "CreateNew").to_owned(),
                        CopyAction::Overwrite => self.t("上書き", "Overwrite").to_owned(),
                        CopyAction::CreateParentDir => self.t("フォルダ作成", "CreateDir").to_owned(),
                        CopyAction::Skip(r) => format!(
                            "{}: {}",
                            self.t("スキップ", "Skip"),
                            copy_skip_text(r, |ja, en| self.t(ja, en))
                        ),
                    };
                    modal = modal.child(format!("  [{act}] {}", item.relative_path));
                }

                let mut btn_row = div().flex().gap(px(8.0)).items_center();
                if needs_ow_approval {
                    btn_row = btn_row.child(toolbar_button(
                        if ow_approved {
                            self.t("☑ 上書きを明示承認済み", "☑ Overwrite Approved")
                        } else {
                            self.t("☐ 上書きを承認する", "☐ Approve Overwrite")
                        },
                        colors,
                        cx.listener(move |s, _, _, cx| {
                            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                                ft.session.set_overwrite_approved(!ow_approved);
                            }
                            cx.notify();
                        }),
                    ));
                }
                if can_execute {
                    btn_row = btn_row.child(toolbar_button(
                        self.t("コピー実行", "Execute Copy"),
                        colors,
                        cx.listener(move |s, _, w, cx| {
                            s.execute_folder_copy_plan(folder_id, w, cx);
                        }),
                    ));
                }
                btn_row = btn_row.child(toolbar_button(
                    self.t("キャンセル", "Cancel"),
                    colors,
                    cx.listener(move |s, _, _, cx| {
                        if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                            ft.copy_modal_open = false;
                            ft.session.discard_copy_plan();
                        }
                        cx.notify();
                    }),
                ));
                modal.child(btn_row)
            })
        } else {
            None
        };

        Some(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(toolbar)
                .child(roots_bar)
                .child(header)
                .child(list_box)
                .children(context_menu_bar)
                .children(copy_modal)
                .child(status_bar),
        )
    }
}

fn format_entry_status(shell: &Shell, entry: &FolderCompareEntry) -> (&'static str, &'static str) {
    match entry.status {
        FolderEntryStatus::Identical => match entry.basis {
            ComparisonBasis::QuickMetadataOnly => ("≈", shell.t("同一(簡易)", "Identical (Quick)")),
            ComparisonBasis::TextLogicalOnly => ("≈", shell.t("論理一致", "Logical Match")),
            ComparisonBasis::BudgetByteFallback => (
                "=",
                shell.t("同一(予算制限バイト)", "Identical (Budget Bytes)"),
            ),
            _ => ("=", shell.t("同一", "Identical")),
        },
        FolderEntryStatus::Different => ("≠", shell.t("内容相違", "Different")),
        FolderEntryStatus::LeftOnly => ("←", shell.t("左のみ", "Left Only")),
        FolderEntryStatus::RightOnly => ("→", shell.t("右のみ", "Right Only")),
        FolderEntryStatus::TypeMismatch => ("⚠", shell.t("種別相違", "Type Mismatch")),
        FolderEntryStatus::Unreadable => ("✕", shell.t("読込不能", "Unreadable")),
        FolderEntryStatus::Pending => ("…", shell.t("未完了", "Pending")),
        FolderEntryStatus::Comparing => ("…", shell.t("比較中", "Comparing")),
        FolderEntryStatus::Excluded => ("⊘", shell.t("対象外", "Excluded")),
    }
}

/// Why a file was not copied, for the user. None for the other outcomes.
fn copy_failure_text(
    outcome: &CopyItemOutcome,
    tr: impl Fn(&'static str, &'static str) -> &'static str,
) -> Option<String> {
    let CopyItemOutcome::FailedPreCommit(reason) = outcome else {
        return None;
    };
    Some(match reason {
        CopyFailureReason::DestReadOnly => tr(
            "コピー先が読み取り専用のため、上書きしませんでした",
            "not overwritten: the existing file is read-only",
        )
        .to_owned(),
        CopyFailureReason::DestAttributesNotKept(what) => format!(
            "{} ({what})",
            tr(
                "コピー先の属性やアクセス権を引き継げないため、上書きしませんでした",
                "not overwritten: attributes or access rights of the existing file cannot be kept",
            )
        ),
        CopyFailureReason::SymlinkOrHardlinkOrSpecial => tr(
            "リンクまたは特殊なファイルのため、コピーしませんでした",
            "not copied: a link or a special file",
        )
        .to_owned(),
        CopyFailureReason::DestChangedExternally => tr(
            "コピー先が途中で変更されたため、上書きしませんでした",
            "not overwritten: the existing file changed in the meantime",
        )
        .to_owned(),
        CopyFailureReason::NameCollision(name) => format!(
            "{} ({name})",
            tr(
                "まぎらわしい名前のファイルがあるため、コピーしませんでした",
                "not copied: a file with a confusable name exists",
            )
        ),
        other => format!("{other:?}"),
    })
}

fn copy_skip_text(
    reason: &CopySkipReason,
    tr: impl Fn(&'static str, &'static str) -> &'static str,
) -> String {
    match reason {
        CopySkipReason::DestReadOnly => {
            tr("コピー先が読み取り専用", "the existing file is read-only").to_owned()
        }
        CopySkipReason::NotCompared => tr(
            "比較していないファイルがある。もう一度比較してください",
            "a file that was not compared is there; compare again",
        )
        .to_owned(),
        CopySkipReason::Hardlink => tr("ハードリンク", "hard link").to_owned(),
        CopySkipReason::Symlink => tr("シンボリックリンクなど", "symbolic link").to_owned(),
        CopySkipReason::NameCollision(name) => format!(
            "{} ({name})",
            tr("まぎらわしい名前がある", "a confusable name exists")
        ),
        other => format!("{other:?}"),
    }
}

/// The spelling under which the list shows `rel`. On Windows a pair whose names differ in case is
/// one row with the left folder's spelling, and the file saved may be the right one.
fn listed_spelling(entries: &[FolderCompareEntry], rel: String) -> String {
    if !cfg!(windows) || entries.iter().any(|e| e.relative_path == rel) {
        return rel;
    }
    let lower = rel.to_lowercase();
    entries
        .iter()
        .find(|e| e.relative_path.to_lowercase() == lower)
        .map_or(rel, |e| e.relative_path.clone())
}
