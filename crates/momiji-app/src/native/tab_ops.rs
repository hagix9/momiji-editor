// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-3: everyday file and tab operations.
//!
//! - Save All and the bounded sequential save queue (one document at a time, each through the
//!   ordinary `begin_save` pipeline, so conflict / encoding / read-only / network refusals and the
//!   recovery journal behave exactly as for a single save).
//! - Close sets (others / all / right / left) with an explicit Save / Don't Save / Cancel choice.
//!   A tab is closed only after its documents re-check as safe; a stale approval is never reused.
//! - Explicit Reload from Disk through the fingerprint-bound conflict discard-and-reload path.
//! - Tab switching keys, drag reorder by stable tab ID, and duplicate-open detection.
//! - Finder (LaunchServices) open requests and Reveal in Finder.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use gpui::{Context, PromptButton, PromptLevel, SharedString, Window};

use super::Shell;
use super::diff_panel::{CloseProtectionCheck, EndangeredDoc};
use crate::{DocumentId, SaveStatus, ViewId};
use momiji_core::LineIndex;

/// Finder / LaunchServices open requests delivered by `Application::on_open_urls`, which has no
/// access to the GUI state. The shell drains this queue on the GUI thread.
static PENDING_OPEN_PATHS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Converts `file://` URLs to local paths. Any other scheme is ignored (never opened, never run).
pub(crate) fn file_urls_to_paths(urls: &[String]) -> Vec<PathBuf> {
    urls.iter()
        .filter_map(|raw| url::Url::parse(raw).ok())
        .filter(|u| u.scheme() == "file")
        .filter_map(|u| u.to_file_path().ok())
        .collect()
}

/// Called from `on_open_urls` (any thread the platform chooses): only queues paths.
pub(crate) fn queue_open_urls(urls: Vec<String>) {
    queue_open_paths(file_urls_to_paths(&urls));
}

pub(crate) fn queue_open_paths(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    if let Ok(mut q) = PENDING_OPEN_PATHS.lock() {
        q.extend(paths);
    }
}

pub(super) fn pending_open_paths() -> Vec<PathBuf> {
    PENDING_OPEN_PATHS
        .lock()
        .map(|q| q.clone())
        .unwrap_or_default()
}

fn take_pending_open_paths() -> Vec<PathBuf> {
    PENDING_OPEN_PATHS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

/// gui-test only: deterministic answer for the close-set confirmation (`0` = Save and Close,
/// `1` = Don't Save, `2` = Cancel); `-1` shows the real prompt.
#[cfg(feature = "gui-test")]
static CLOSE_PROMPT_ANSWER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(feature = "gui-test")]
pub(crate) fn set_close_prompt_answer(answer: Option<usize>) {
    CLOSE_PROMPT_ANSWER.store(
        answer.map_or(-1, |v| v as i32),
        std::sync::atomic::Ordering::SeqCst,
    );
}

#[cfg(feature = "gui-test")]
fn close_prompt_answer() -> Option<usize> {
    let v = CLOSE_PROMPT_ANSWER.load(std::sync::atomic::Ordering::SeqCst);
    (v >= 0).then_some(v as usize)
}

/// gui-test only: deterministic destination for an untitled document in the save queue
/// (`Some(None)` = the user cancelled the save panel).
#[cfg(feature = "gui-test")]
static QUEUE_SAVE_PATHS: Mutex<Vec<Option<PathBuf>>> = Mutex::new(Vec::new());

#[cfg(feature = "gui-test")]
pub(crate) fn push_queue_save_path_for_test(path: Option<PathBuf>) {
    if let Ok(mut q) = QUEUE_SAVE_PATHS.lock() {
        q.push(path);
    }
}

#[cfg(feature = "gui-test")]
fn take_queue_save_path_for_test() -> Option<Option<PathBuf>> {
    QUEUE_SAVE_PATHS.lock().ok().and_then(|mut q| {
        if q.is_empty() {
            None
        } else {
            Some(q.remove(0))
        }
    })
}

/// gui-test only: deterministic answer for the Reload from Disk confirmation (`0` = reload).
#[cfg(feature = "gui-test")]
static RELOAD_PROMPT_ANSWER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(feature = "gui-test")]
pub(crate) fn set_reload_prompt_answer(answer: Option<usize>) {
    RELOAD_PROMPT_ANSWER.store(
        answer.map_or(-1, |v| v as i32),
        std::sync::atomic::Ordering::SeqCst,
    );
}

#[cfg(feature = "gui-test")]
fn reload_prompt_answer() -> Option<usize> {
    let v = RELOAD_PROMPT_ANSWER.load(std::sync::atomic::Ordering::SeqCst);
    (v >= 0).then_some(v as usize)
}

/// Which tabs a close-set operation targets, relative to an anchor tab.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloseSet {
    All,
    Others,
    Right,
    Left,
}

/// Pure selection of the tab IDs a close-set operation closes (`order` = current tab order).
pub(crate) fn close_set_ids(order: &[u64], anchor: u64, set: CloseSet) -> Vec<u64> {
    let Some(pos) = order.iter().position(|id| *id == anchor) else {
        return Vec::new();
    };
    match set {
        CloseSet::All => order.to_vec(),
        CloseSet::Others => order.iter().copied().filter(|id| *id != anchor).collect(),
        CloseSet::Right => order[pos + 1..].to_vec(),
        CloseSet::Left => order[..pos].to_vec(),
    }
}

/// Pure reorder: moves `moving` so it lands immediately before `before` (or at the end when
/// `before` is `None`). Returns `None` when nothing changes or an ID is unknown.
pub(crate) fn reorder_ids(order: &[u64], moving: u64, before: Option<u64>) -> Option<Vec<u64>> {
    if Some(moving) == before {
        return None;
    }
    let from = order.iter().position(|id| *id == moving)?;
    let mut out = order.to_vec();
    out.remove(from);
    let to = match before {
        Some(b) => out.iter().position(|id| *id == b)?,
        None => out.len(),
    };
    out.insert(to, moving);
    (out != order).then_some(out)
}

/// Index of the next / previous tab with wrap-around.
pub(crate) fn cycle_index(current: usize, len: usize, forward: bool) -> Option<usize> {
    if len < 2 {
        return None;
    }
    Some(if forward {
        (current + 1) % len
    } else {
        (current + len - 1) % len
    })
}

/// One document in the save queue.
#[derive(Clone, Debug)]
pub(super) struct SaveQueueItem {
    pub view: ViewId,
    pub doc: DocumentId,
    pub label: SharedString,
}

#[derive(Clone, Debug, Default)]
pub(super) struct SaveQueueReport {
    pub saved: Vec<SharedString>,
    pub saved_then_edited: Vec<SharedString>,
    pub conflicted: Vec<SharedString>,
    pub failed: Vec<(SharedString, Option<SharedString>)>,
    pub cancelled: Vec<SharedString>,
    pub read_only: Vec<SharedString>,
}

#[derive(Clone, Copy, Debug)]
enum QueueOutcome {
    Saved,
    SavedThenEdited,
    Conflicted,
    Failed,
}

/// What to do once the save queue has finished.
#[derive(Clone, Debug)]
enum QueueFollowUp {
    ReportSaveAll,
    /// Close the tabs whose documents now re-check as safe.
    CloseTabs(Vec<u64>),
}

impl Shell {
    pub(super) fn tab_index_by_id(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// Every editable view a tab owns (a comparison tab owns both panes; folder and large
    /// comparison tabs own no editable document).
    pub(super) fn tab_closing_views(&self, index: usize) -> Vec<(ViewId, SharedString)> {
        let Some(tab) = self.tabs.get(index) else {
            return Vec::new();
        };
        if tab.folder_compare_tab.is_some() {
            return Vec::new();
        }
        if let Some(diff_id) = tab.diff_tab {
            return self
                .diff_tabs
                .get(&diff_id)
                .map(|dt| {
                    dt.owned_views()
                        .into_iter()
                        .map(|(side, v)| {
                            let lbl = match side {
                                super::diff_panel::DiffPaneSide::Left => dt.left_meta.label.clone(),
                                super::diff_panel::DiffPaneSide::Right => {
                                    dt.right_meta.label.clone()
                                }
                            };
                            (v, lbl)
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        vec![(tab.view, tab.label.clone())]
    }

    /// Removes one tab by its stable ID through the ordinary removal paths.
    fn remove_tab_by_id(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index_by_id(id) else {
            return;
        };
        if let Some(folder_id) = self.tabs[index].folder_compare_tab {
            self.close_folder_compare_tab(index, folder_id, window, cx);
        } else {
            self.remove_tab(index, window, cx);
        }
    }

    /// Removes several tabs. A surviving tab (or a fresh untitled tab when every tab closes)
    /// is activated first, so the removals never activate intermediate tabs (which could
    /// materialize lazy large files or start outline parses for tabs about to close).
    fn remove_tabs_by_ids(&mut self, ids: &[u64], window: &mut Window, cx: &mut Context<Self>) {
        let survivor = self
            .tabs
            .get(self.active)
            .map(|t| t.id)
            .filter(|a| !ids.contains(a))
            .or_else(|| self.tabs.iter().map(|t| t.id).find(|id| !ids.contains(id)));
        match survivor {
            Some(id) => {
                if let Some(i) = self.tab_index_by_id(id)
                    && i != self.active
                {
                    self.activate_tab(i, window, cx);
                }
            }
            None => self.new_tab(window, cx),
        }
        for id in ids {
            self.remove_tab_by_id(*id, window, cx);
        }
    }

    fn bulk_guard(&mut self, cx: &mut Context<Self>) -> bool {
        if self.isolated || self.prompting {
            return false;
        }
        if self.bulk_op_running || self.pending_save_as.is_some() || self.compare_dialog.is_some() {
            self.notice = Some(
                self.t(
                    "実行中の保存・一括操作または開いているダイアログがあります。完了してから操作してください",
                    "A save, bulk operation or dialog is in progress; try again when it finishes",
                )
                .into(),
            );
            cx.notify();
            return false;
        }
        if self.any_ime_composing(cx) {
            self.notice = Some(
                self.t(
                    "IME 未確定入力中のため操作できません",
                    "Not available while IME composition is active",
                )
                .into(),
            );
            cx.notify();
            return false;
        }
        true
    }

    // ---------------------------------------------------------------- Save All

    /// Collects every live document that has unsaved changes, one entry per document.
    fn collect_dirty_documents(&self, cx: &gpui::App) -> (Vec<SaveQueueItem>, Vec<SharedString>) {
        let app = &self.editor.read(cx).app;
        let mut items = Vec::new();
        let mut read_only = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for (view, label) in self.all_live_views_with_labels() {
            let Ok(state) = app.view_state(view) else {
                continue;
            };
            if !state.dirty || !seen.insert(state.document) {
                continue;
            }
            if state.read_only {
                read_only.push(label);
                continue;
            }
            items.push(SaveQueueItem {
                view,
                doc: state.document,
                label,
            });
        }
        (items, read_only)
    }

    pub(super) fn save_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.bulk_guard(cx) {
            return;
        }
        let (items, read_only) = self.collect_dirty_documents(cx);
        if items.is_empty() {
            self.notice = Some(if read_only.is_empty() {
                self.t("保存が必要な文書はありません", "No documents need saving")
                    .into()
            } else {
                self.t(
                    "未保存の文書は読み取り専用のため保存しませんでした",
                    "The unsaved documents are read-only and were not saved",
                )
                .into()
            });
            cx.notify();
            return;
        }
        let report = SaveQueueReport {
            read_only,
            ..SaveQueueReport::default()
        };
        self.run_save_queue(items, report, QueueFollowUp::ReportSaveAll, window, cx);
    }

    /// The save target is "settled" when its save is no longer in progress and no Save As
    /// probe, overwrite follow-up or prompt for it is outstanding.
    fn queue_save_settled(&self, view: ViewId, cx: &gpui::App) -> bool {
        if self.prompting
            || self.save_followup_views.contains(&view)
            || self
                .pending_save_as
                .as_ref()
                .is_some_and(|p| p.view == view)
        {
            return false;
        }
        self.editor
            .read(cx)
            .app
            .view_state(view)
            .map_or(true, |st| st.save != SaveStatus::InProgress)
    }

    fn queue_outcome(
        &self,
        item: &SaveQueueItem,
        before_saved: momiji_core::Revision,
        cx: &gpui::App,
    ) -> QueueOutcome {
        let Ok(state) = self.editor.read(cx).app.view_state(item.view) else {
            return QueueOutcome::Failed;
        };
        if state.document != item.doc {
            return QueueOutcome::Failed;
        }
        if state.save == SaveStatus::Saved && state.saved_revision != before_saved {
            return if state.dirty {
                QueueOutcome::SavedThenEdited
            } else {
                QueueOutcome::Saved
            };
        }
        match state.save {
            SaveStatus::Conflicted => QueueOutcome::Conflicted,
            _ => QueueOutcome::Failed,
        }
    }

    fn run_save_queue(
        &mut self,
        items: Vec<SaveQueueItem>,
        report: SaveQueueReport,
        follow_up: QueueFollowUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.bulk_op_running = true;
        self.notice = Some(self.t("一括保存を実行中…", "Saving documents…").into());
        cx.notify();
        cx.spawn_in(window, async move |weak, cx| {
            let mut report = report;
            let mut cancelled = false;
            for mut item in items {
                if cancelled {
                    report.cancelled.push(item.label.clone());
                    continue;
                }
                // Re-read the target: it may have been closed, saved or replaced meanwhile.
                // Source review M2: when the queued view was closed but the document still
                // lives in another view (for example a comparison pane), save it there.
                let prep = weak.update(cx, |s, cx| {
                    let app = &s.editor.read(cx).app;
                    let still_here = app
                        .view_state(item.view)
                        .is_ok_and(|st| st.document == item.doc);
                    let view = if still_here {
                        Some(item.view)
                    } else {
                        s.all_live_views_with_labels()
                            .into_iter()
                            .map(|(v, _)| v)
                            .find(|v| app.view(*v).is_ok_and(|e| e.document == item.doc))
                    };
                    let view = view?;
                    match app.view_state(view) {
                        Ok(st) if st.dirty && !st.read_only => {
                            let path = app.file_info(view).ok().and_then(|i| i.path);
                            Some(Some((view, st.saved_revision, path)))
                        }
                        // Source review cycle 2 L1: still unsaved but read-only now.
                        Ok(st) if st.dirty => Some(None),
                        _ => None,
                    }
                });
                let Ok(prep) = prep else {
                    return;
                };
                // None: the document is gone (its closing asked on its own) or has no unsaved
                // changes any more.
                let Some(prep) = prep else {
                    continue;
                };
                let Some((view, before_saved, path)) = prep else {
                    report.read_only.push(item.label.clone());
                    continue;
                };
                item.view = view;
                // Untitled documents ask for a destination with their own tab in front.
                let dest = if path.is_none() {
                    // Source review cycle 2 M-A: never open the destination dialog over another
                    // prompt; wait until it is answered (the queue cannot take `prompting` over).
                    loop {
                        match weak.update(cx, |s, _| s.prompting) {
                            Ok(false) => break,
                            Ok(true) => {}
                            Err(_) => return,
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(16))
                            .await;
                    }
                    match weak.update(cx, |s, cx| s.any_ime_composing(cx)) {
                        Ok(false) => {}
                        Ok(true) => {
                            cancelled = true;
                            report.cancelled.push(item.label.clone());
                            continue;
                        }
                        Err(_) => return,
                    }
                    let picker = weak.update_in(cx, |s, w, cx| {
                        if let Some(idx) = s.tabs.iter().position(|t| t.view == item.view) {
                            s.activate_tab(idx, w, cx);
                        }
                        s.prompting = true;
                        #[cfg(feature = "gui-test")]
                        if let Some(answer) = take_queue_save_path_for_test() {
                            return futures_ready(answer);
                        }
                        let fut = super::files::pick_save_path(cx, None, s.language);
                        Box::pin(async move { fut.await.ok().flatten() })
                            as std::pin::Pin<Box<dyn std::future::Future<Output = Option<PathBuf>>>>
                    });
                    let Ok(picker) = picker else {
                        return;
                    };
                    let chosen = picker.await;
                    if weak.update(cx, |s, _| s.prompting = false).is_err() {
                        return;
                    }
                    match chosen {
                        Some(p) => Some(p),
                        None => {
                            cancelled = true;
                            report.cancelled.push(item.label.clone());
                            continue;
                        }
                    }
                } else {
                    None
                };
                if weak
                    .update_in(cx, |s, w, cx| {
                        s.notice = None;
                        s.begin_save(item.view, dest, w, cx)
                    })
                    .is_err()
                {
                    return;
                }
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(16))
                        .await;
                    match weak.update(cx, |s, cx| s.queue_save_settled(item.view, cx)) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(_) => return,
                    }
                }
                let outcome = weak.update(cx, |s, cx| {
                    (s.queue_outcome(&item, before_saved, cx), s.notice.clone())
                });
                let Ok((outcome, reason)) = outcome else {
                    return;
                };
                match outcome {
                    QueueOutcome::Saved => report.saved.push(item.label.clone()),
                    QueueOutcome::SavedThenEdited => {
                        report.saved_then_edited.push(item.label.clone());
                    }
                    QueueOutcome::Conflicted => report.conflicted.push(item.label.clone()),
                    QueueOutcome::Failed => report.failed.push((item.label.clone(), reason)),
                }
            }
            let _ = weak.update_in(cx, |s, w, cx| {
                s.bulk_op_running = false;
                s.finish_save_queue(report, follow_up, w, cx);
            });
        })
        .detach();
    }

    fn save_queue_summary(&self, report: &SaveQueueReport) -> String {
        let mut parts = vec![format!(
            "{} {}",
            self.t("保存", "Saved"),
            report.saved.len() + report.saved_then_edited.len()
        )];
        if !report.saved_then_edited.is_empty() {
            parts.push(format!(
                "{} {}",
                self.t("保存後に編集あり", "edited after saving"),
                report.saved_then_edited.len()
            ));
        }
        if !report.failed.is_empty() {
            let (first, reason) = &report.failed[0];
            parts.push(match reason {
                Some(r) => format!(
                    "{} {}（{first}: {r}）",
                    self.t("失敗", "failed"),
                    report.failed.len()
                ),
                None => format!(
                    "{} {}（{first}）",
                    self.t("失敗", "failed"),
                    report.failed.len()
                ),
            });
        }
        if !report.conflicted.is_empty() {
            parts.push(format!(
                "{} {}（{}）",
                self.t("外部変更の競合", "external-change conflict"),
                report.conflicted.len(),
                report.conflicted[0]
            ));
        }
        if !report.cancelled.is_empty() {
            parts.push(format!(
                "{} {}",
                self.t("キャンセル", "cancelled"),
                report.cancelled.len()
            ));
        }
        if !report.read_only.is_empty() {
            parts.push(format!(
                "{} {}",
                self.t("読み取り専用のため未保存", "read-only, not saved"),
                report.read_only.len()
            ));
        }
        parts.join(self.t("、", ", "))
    }

    fn finish_save_queue(
        &mut self,
        report: SaveQueueReport,
        follow_up: QueueFollowUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let summary = self.save_queue_summary(&report);
        match follow_up {
            QueueFollowUp::ReportSaveAll => {
                self.last_save_queue_report = Some(report);
                self.notice = Some(SharedString::from(format!(
                    "{}: {summary}",
                    self.t("すべて保存", "Save All")
                )));
                cx.notify();
            }
            QueueFollowUp::CloseTabs(ids) => {
                let kept = self.close_tabs_if_safe(&ids, window, cx);
                self.last_save_queue_report = Some(report);
                self.notice = Some(SharedString::from(if kept == 0 {
                    format!(
                        "{}: {summary}",
                        self.t("保存して閉じました", "Saved and closed")
                    )
                } else {
                    format!(
                        "{}: {summary}（{} {kept}）",
                        self.t(
                            "保存できなかった文書のタブは閉じていません",
                            "Tabs whose documents were not saved stay open"
                        ),
                        self.t("残したタブ", "tabs kept")
                    )
                }));
                cx.notify();
            }
        }
    }

    /// Closes the listed tabs whose documents now re-check as safe, evaluating the WHOLE
    /// remaining set at once (a document shared by two closing tabs must never count the
    /// other closing tab as its survivor). Tabs holding an endangered document are dropped
    /// from the set and the rest re-checked until the set is safe or empty.
    /// Returns how many listed tabs were kept open.
    pub(super) fn close_tabs_if_safe(
        &mut self,
        ids: &[u64],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let mut remaining: Vec<u64> = ids
            .iter()
            .copied()
            .filter(|id| self.tab_index_by_id(*id).is_some())
            .collect();
        let present = remaining.len();
        loop {
            if remaining.is_empty() {
                break;
            }
            let per_tab: Vec<(u64, Vec<(ViewId, SharedString)>)> = remaining
                .iter()
                .filter_map(|id| {
                    self.tab_index_by_id(*id)
                        .map(|i| (*id, self.tab_closing_views(i)))
                })
                .collect();
            let views: Vec<(ViewId, SharedString)> = per_tab
                .iter()
                .flat_map(|(_, v)| v.iter().cloned())
                .collect();
            match self.check_views_close_protection(&views, cx) {
                CloseProtectionCheck::SafeToProceed => break,
                CloseProtectionCheck::NeedsConfirmation(endangered) => {
                    let app = &self.editor.read(cx).app;
                    let bad: std::collections::BTreeSet<DocumentId> =
                        endangered.iter().map(|d| d.doc_id).collect();
                    let before = remaining.len();
                    remaining.retain(|id| {
                        per_tab.iter().find(|(t, _)| t == id).is_none_or(|(_, vs)| {
                            !vs.iter()
                                .any(|(v, _)| app.view(*v).is_ok_and(|e| bad.contains(&e.document)))
                        })
                    });
                    if remaining.len() == before {
                        remaining.clear();
                    }
                }
                _ => remaining.clear(),
            }
        }
        let closing = remaining.clone();
        self.remove_tabs_by_ids(&closing, window, cx);
        present - closing.len()
    }

    // ---------------------------------------------------------------- Close sets

    pub(super) fn close_tab_set(
        &mut self,
        anchor_id: u64,
        set: CloseSet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let order: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
        let ids = close_set_ids(&order, anchor_id, set);
        if ids.is_empty() {
            return;
        }
        self.close_tabs_protected(ids, window, cx);
    }

    /// Closes the listed tabs with one confirmation for the unsaved documents only they hold.
    pub(super) fn close_tabs_protected(
        &mut self,
        ids: Vec<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.bulk_guard(cx) {
            return;
        }
        let mut views = Vec::new();
        for id in &ids {
            if let Some(index) = self.tab_index_by_id(*id) {
                views.extend(self.tab_closing_views(index));
            }
        }
        match self.check_views_close_protection(&views, cx) {
            CloseProtectionCheck::SafeToProceed => {
                self.remove_tabs_by_ids(&ids, window, cx);
            }
            CloseProtectionCheck::BlockedSaveInProgress => {
                self.report(crate::AppError::SaveInProgress, cx);
            }
            CloseProtectionCheck::BlockedImeComposing => {
                self.notice = Some(
                    self.t(
                        "IME 未確定入力中のためタブを閉じられません",
                        "Cannot close tabs while IME composition is active",
                    )
                    .into(),
                );
                cx.notify();
            }
            CloseProtectionCheck::BlockedInvalidState(msg) => {
                self.notice = Some(SharedString::from(msg));
                cx.notify();
            }
            CloseProtectionCheck::NeedsConfirmation(endangered) => {
                self.confirm_close_with_unsaved(ids, endangered, window, cx);
            }
        }
    }

    pub(super) fn confirm_close_with_unsaved(
        &mut self,
        ids: Vec<u64>,
        endangered: Vec<EndangeredDoc>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const LIST_MAX: usize = 8;
        // Source review M1: a second save queue never runs beside a running one.
        if self.bulk_op_running {
            self.notice = Some(
                self.t(
                    "一括保存の実行中です。完了してから閉じてください",
                    "Saving documents; close when it finishes",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let mut names: Vec<String> = endangered
            .iter()
            .take(LIST_MAX)
            .map(|d| format!("・{}", d.label))
            .collect();
        if endangered.len() > LIST_MAX {
            names.push(format!(
                "{} {}",
                self.t("ほか", "and"),
                endangered.len() - LIST_MAX
            ));
        }
        let detail = format!(
            "{}\n{}",
            self.t(
                "次の文書に未保存の変更があります。",
                "These documents have unsaved changes:"
            ),
            names.join("\n")
        );
        let title = if endangered.len() == 1 {
            self.t("未保存の変更を保存しますか？", "Save the unsaved changes?")
        } else {
            self.t(
                "未保存の文書を保存しますか？",
                "Save the unsaved documents?",
            )
        };
        self.prompting = true;
        #[cfg(feature = "gui-test")]
        if let Some(answer) = close_prompt_answer() {
            self.prompting = false;
            self.finish_close_with_answer(Some(answer), ids, endangered, window, cx);
            return;
        }
        let answers = [
            PromptButton::new(self.t("保存して閉じる", "Save and Close")),
            PromptButton::new(self.t("保存せずに閉じる", "Don't Save")),
            PromptButton::cancel(self.t("キャンセル", "Cancel")),
        ];
        let answer = window.prompt(PromptLevel::Warning, title, Some(&detail), &answers, cx);
        cx.spawn_in(window, async move |weak, cx| {
            let response = answer.await.ok();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                s.finish_close_with_answer(response, ids, endangered, w, cx);
            });
        })
        .detach();
    }

    pub(super) fn finish_close_with_answer(
        &mut self,
        response: Option<usize>,
        ids: Vec<u64>,
        endangered: Vec<EndangeredDoc>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match response {
            Some(0) => {
                // Save first; close afterwards only what then re-checks as safe.
                if self.bulk_op_running {
                    self.notice = Some(
                        self.t(
                            "一括保存の実行中です。完了してから閉じてください",
                            "Saving documents; close when it finishes",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                if let Err(msg) = self.reverify_endangered_docs_unchanged_identity(&endangered, cx)
                {
                    self.notice = Some(SharedString::from(msg));
                    cx.notify();
                    return;
                }
                let items = endangered
                    .iter()
                    .map(|d| SaveQueueItem {
                        view: d.view,
                        doc: d.doc_id,
                        label: d.label.clone(),
                    })
                    .collect();
                self.run_save_queue(
                    items,
                    SaveQueueReport::default(),
                    QueueFollowUp::CloseTabs(ids),
                    window,
                    cx,
                );
            }
            Some(1) => {
                // Discard only what was approved: same documents at the same revisions.
                if let Err(msg) = self.reverify_endangered_docs_unchanged(&endangered, cx) {
                    self.notice = Some(SharedString::from(msg));
                    cx.notify();
                    return;
                }
                let mut views = Vec::new();
                for id in &ids {
                    if let Some(index) = self.tab_index_by_id(*id) {
                        views.extend(self.tab_closing_views(index));
                    }
                }
                let approved = match self.check_views_close_protection(&views, cx) {
                    CloseProtectionCheck::SafeToProceed => true,
                    CloseProtectionCheck::NeedsConfirmation(now) => now.iter().all(|d| {
                        endangered
                            .iter()
                            .any(|a| a.doc_id == d.doc_id && a.revision == d.revision)
                    }),
                    _ => false,
                };
                if !approved {
                    self.notice = Some(
                        self.t(
                            "確認後に文書の状態が変化したため閉じる操作を中止しました（再度操作してください）",
                            "Document state changed after confirmation; close aborted (try again)",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                self.remove_tabs_by_ids(&ids, window, cx);
            }
            _ => {}
        }
    }

    /// Before saving the approved documents, the views must still hold the same documents
    /// (the save itself always writes the then-current content, which is the user's intent).
    fn reverify_endangered_docs_unchanged_identity(
        &self,
        endangered: &[EndangeredDoc],
        cx: &gpui::App,
    ) -> Result<(), &'static str> {
        let app = &self.editor.read(cx).app;
        for d in endangered {
            match app.view(d.view) {
                Ok(entry) if entry.document == d.doc_id => {}
                _ => {
                    return Err(self.t(
                        "対象文書が入れ替わったため操作を中止しました",
                        "Target document changed; aborted for safety",
                    ));
                }
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- Reload from Disk

    pub(super) fn reload_from_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.bulk_guard(cx) {
            return;
        }
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if tab.diff_tab.is_some()
            || tab.folder_compare_tab.is_some()
            || tab.large_file.is_some()
            || tab.lazy_large_file.is_some()
        {
            self.notice = Some(
                self.t(
                    "このタブはディスクから再読み込みできません",
                    "This tab cannot be reloaded from disk",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let view = tab.view;
        let (state, path) = {
            let app = &self.editor.read(cx).app;
            (
                app.view_state(view).ok(),
                app.document_path(view).ok().flatten(),
            )
        };
        let (Some(state), Some(path)) = (state, path) else {
            self.notice = Some(
                self.t(
                    "保存されていない文書は再読み込みできません",
                    "An unsaved new document cannot be reloaded",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        if super::network_guard::is_known_network_path(&path) {
            self.refuse_network_location(cx);
            return;
        }
        if state.save == SaveStatus::InProgress {
            self.report(crate::AppError::SaveInProgress, cx);
            return;
        }
        let doc = state.document;
        let revision = state.revision;
        if !state.dirty {
            self.start_reload_from_disk(view, doc, revision, path, window, cx);
            return;
        }
        self.prompting = true;
        #[cfg(feature = "gui-test")]
        if let Some(answer) = reload_prompt_answer() {
            self.prompting = false;
            if answer == 0 {
                self.start_reload_from_disk(view, doc, revision, path, window, cx);
            }
            return;
        }
        let answers = [
            PromptButton::new(self.t("変更を破棄して再読み込み", "Discard Changes and Reload")),
            PromptButton::cancel(self.t("キャンセル", "Cancel")),
        ];
        let answer = window.prompt(
            PromptLevel::Warning,
            self.t(
                "未保存の変更を破棄してディスクから再読み込みしますか？",
                "Discard unsaved changes and reload from disk?",
            ),
            Some(self.t(
                "この文書の未保存の変更は失われます。",
                "The unsaved changes in this document will be lost.",
            )),
            &answers,
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let response = answer.await.ok();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                if response == Some(0) {
                    s.start_reload_from_disk(view, doc, revision, path, w, cx);
                }
            });
        })
        .detach();
    }

    /// Captures the disk fingerprint off the GUI thread, then hands the reload to the existing
    /// fingerprint-bound conflict discard-and-reload path (which re-verifies the document, its
    /// revision, the shared-view count, link safety and that the loaded bytes match).
    fn start_reload_from_disk(
        &mut self,
        view: ViewId,
        doc: DocumentId,
        revision: momiji_core::Revision,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bg = cx.background_executor().clone();
        let p = path.clone();
        cx.spawn_in(window, async move |weak, cx| {
            let fp = bg
                .spawn(async move {
                    momiji_storage::FileFingerprint::capture(
                        &p,
                        momiji_storage::DEFAULT_HASH_THRESHOLD_BYTES,
                    )
                })
                .await;
            let _ = weak.update_in(cx, |s, w, cx| {
                let current = s.editor.read(cx).app.view_state(view).ok();
                let unchanged = current
                    .as_ref()
                    .is_some_and(|st| st.document == doc && st.revision == revision);
                if !unchanged {
                    s.notice = Some(
                        s.t(
                            "確認後に文書が変更されたため再読み込みを中止しました",
                            "The document changed after confirmation; reload aborted",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                let Ok(fp) = fp else {
                    s.notice = Some(
                        s.t(
                            "ファイルを確認できないため再読み込みを中止しました（編集内容は保持しています）",
                            "Cannot verify the file; reload aborted (edits preserved)",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                };
                // The existing discard-and-reload path refuses these; refuse before showing
                // any banner so no false "external change" banner is left behind.
                if fp.is_symlink || fp.nlink != 1 || fp.sha256.is_none() {
                    s.notice = Some(
                        s.t(
                            "リンク・ハードリンクのファイル、または大きすぎるファイルは再読み込みできません（編集内容は保持しています）",
                            "Symbolic-link, hard-linked or very large files cannot be reloaded (edits preserved)",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                // Never take over another document's conflict banner (there is only one).
                // One of the same document may have been reported from another view of it.
                let document = s.editor.read(cx).app.view(view).map(|v| v.document).ok();
                let existing = s
                    .phase7
                    .external_conflict
                    .as_ref()
                    .map(|c| (c.conflict_id, c.doc_id));
                let conflict_id = match existing {
                    Some((id, d)) if Some(d) == document => Some(id),
                    Some(_) => {
                        s.notice = Some(
                            s.t(
                                "別の文書の外部変更の確認が表示中です。先にそちらを解決してください",
                                "Another document's external-change prompt is open; resolve it first",
                            )
                            .into(),
                        );
                        cx.notify();
                        return;
                    }
                    None => {
                        let id = s.record_external_conflict_banner(
                            view,
                            path,
                            momiji_storage::ExternalChangeKind::ContentModified,
                            Some(fp),
                            Some(w),
                            cx,
                        );
                        // Source review cycle 2 L4: say why nothing happened.
                        if id.is_none() {
                            s.notice = Some(
                                s.t(
                                    "文書の状態を確認できないため再読み込みを中止しました（編集内容は保持しています）",
                                    "Cannot verify the document; reload aborted (edits preserved)",
                                )
                                .into(),
                            );
                            cx.notify();
                        }
                        id
                    }
                };
                let created = existing.is_none();
                if let Some(conflict_id) = conflict_id {
                    s.conflict_action_discard_and_reload(conflict_id, w, cx);
                    // Source review M5: when the existing path refused to start the reload,
                    // a banner this request created would claim an external change that never
                    // happened; take it away again (the refusal notice stays).
                    let started = s.pending_diff_loads.values().any(|t| {
                        matches!(
                            t,
                            super::diff_panel::PendingDiffLoadTarget::ConflictDiscardReload(p)
                                if p.conflict_id == conflict_id
                        )
                    });
                    if created
                        && !started
                        && s
                            .phase7
                            .external_conflict
                            .as_ref()
                            .is_some_and(|c| c.conflict_id == conflict_id)
                    {
                        s.phase7.external_conflict = None;
                        s.sync_live_document_registry(cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    // ---------------------------------------------------------------- Tab switching / reorder

    pub(super) fn activate_next_tab(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.isolated || self.prompting || self.any_ime_composing(cx) {
            return;
        }
        if let Some(i) = cycle_index(self.active, self.tabs.len(), forward) {
            self.tab_context_menu = None;
            self.activate_tab(i, window, cx);
        }
    }

    /// `ordinal` is 1-based; `None` selects the last tab.
    pub(super) fn activate_tab_ordinal(
        &mut self,
        ordinal: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.isolated || self.prompting || self.any_ime_composing(cx) || self.tabs.is_empty() {
            return;
        }
        let index = match ordinal {
            Some(n) if n >= 1 && n <= self.tabs.len() => n - 1,
            Some(_) => return,
            None => self.tabs.len() - 1,
        };
        if index != self.active {
            self.tab_context_menu = None;
            self.activate_tab(index, window, cx);
        }
    }

    /// Moves the tab `moving` before `before` (or to the end). Only the order changes: the
    /// documents, views, undo history, selection, scroll position and the active document stay.
    pub(super) fn reorder_tab(&mut self, moving: u64, before: Option<u64>, cx: &mut Context<Self>) {
        if self.isolated || self.prompting || self.compare_dialog.is_some() {
            return;
        }
        let order: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
        let Some(new_order) = reorder_ids(&order, moving, before) else {
            return;
        };
        let active_id = self.tabs.get(self.active).map(|t| t.id);
        let mut old = std::mem::take(&mut self.tabs);
        for id in new_order {
            if let Some(pos) = old.iter().position(|t| t.id == id) {
                self.tabs.push(old.remove(pos));
            }
        }
        // Defensive: nothing may ever be dropped by a reorder.
        self.tabs.append(&mut old);
        if let Some(aid) = active_id
            && let Some(i) = self.tab_index_by_id(aid)
        {
            self.active = i;
        }
        self.tab_context_menu = None;
        cx.notify();
    }

    // ---------------------------------------------------------------- Duplicate open

    /// Lexical (no I/O) match of `path` against open text documents.
    fn lexical_duplicate_tab(&self, path: &Path, cx: &gpui::App) -> Option<u64> {
        let app = &self.editor.read(cx).app;
        self.tabs.iter().find_map(|t| {
            if t.diff_tab.is_some() || t.folder_compare_tab.is_some() {
                return None;
            }
            let same = t.pending_session_path.as_deref() == Some(path)
                || t.large_file.as_ref().is_some_and(|lf| lf.path == path)
                || t.lazy_large_file
                    .as_ref()
                    .is_some_and(|(p, _, _)| p == path)
                || app
                    .document_path(t.view)
                    .ok()
                    .flatten()
                    .is_some_and(|p| p == path);
            same.then_some(t.id)
        })
    }

    /// Candidates for an identity match: `(tab id, document path, cached (dev, ino))`.
    pub(super) fn identity_candidates(&self, cx: &gpui::App) -> Vec<(u64, PathBuf, (u64, u64))> {
        let app = &self.editor.read(cx).app;
        self.tabs
            .iter()
            .filter(|t| t.diff_tab.is_none() && t.folder_compare_tab.is_none())
            .filter_map(|t| {
                let path = app.document_path(t.view).ok().flatten()?;
                let id = app
                    .document_arbitration_path_and_identity(t.view)
                    .ok()
                    .flatten()
                    .and_then(|(_, id)| id)?;
                Some((t.id, path, id))
            })
            .collect()
    }

    /// Opens `path` unless it is already open, in which case that tab is selected. The network
    /// refusal runs first; the identity probe is one `stat` per path, off the GUI thread.
    pub(super) fn open_path_dedup(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_path_dedup_via(path, false, window, cx);
    }

    /// Phase 8-8-4 A-4: an open that targets a line (Grep result, reference file, header /
    /// source switch). An already open document is selected and its caret moved to `line`
    /// (clamped) in the CURRENT text: unsaved edits are kept, never replaced by the disk
    /// content, so after edits the line number is the line in the edited text. A document that
    /// is not open opens in a new tab at `line`, as before.
    pub(super) fn open_path_dedup_at(
        &mut self,
        path: PathBuf,
        line: LineIndex,
        expected_mod: Option<std::time::SystemTime>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_path_dedup_target(path, false, Some((line, expected_mod)), window, cx);
    }

    /// `via_dialog` selects the Open dialog's load path for a path that is not yet open.
    pub(super) fn open_path_dedup_via(
        &mut self,
        path: PathBuf,
        via_dialog: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_path_dedup_target(path, via_dialog, None, window, cx);
    }

    fn open_path_dedup_target(
        &mut self,
        path: PathBuf,
        via_dialog: bool,
        at: Option<(LineIndex, Option<std::time::SystemTime>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Source review M3: the network check uses the same absolute spelling as the later
        // load paths, so a refusal there can never leave a reservation behind.
        if !via_dialog && self.any_ime_composing(cx) {
            self.notice = Some(
                self.t(
                    "IME 未確定入力中のため開けません",
                    "Cannot open while IME composition is active",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let path = std::path::absolute(&path).unwrap_or(path);
        if super::network_guard::is_known_network_path(&path) {
            self.refuse_network_location(cx);
            return;
        }
        if let Some(id) = self.lexical_duplicate_tab(&path, cx) {
            self.select_existing_tab_at(id, at.map(|a| a.0), window, cx);
            return;
        }
        // A second request for a path still being opened (Finder double delivery, repeated
        // clicks) is dropped instead of racing into a duplicate tab.
        if !self.opening_paths.insert(path.clone()) {
            return;
        }
        let candidates = self.identity_candidates(cx);
        let snapshot = self.identity_snapshot(&candidates);
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let probe_path = path.clone();
            let hit = bg
                .spawn(async move { identity_match(&probe_path, &candidates) })
                .await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.finish_open_path_dedup(path, via_dialog, at, hit, &snapshot, w, cx)
            });
        })
        .detach();
    }

    /// What an identity probe was based on: for each candidate tab, its view, document path and
    /// cached `(dev, ino)` when the probe started (Phase 8-8-4 A-3, 8-8-3 IA-02).
    pub(super) fn identity_snapshot(
        &self,
        candidates: &[(u64, PathBuf, (u64, u64))],
    ) -> Vec<(u64, ViewId, PathBuf, (u64, u64))> {
        candidates
            .iter()
            .filter_map(|(id, path, key)| {
                let view = self.tabs.iter().find(|t| t.id == *id)?.view;
                Some((*id, view, path.clone(), *key))
            })
            .collect()
    }

    /// Applies an identity probe result on the GUI thread. The probe ran in the background, so
    /// the tabs may have changed meanwhile (Save As, close, reorder, another document in the same
    /// tab, a new tab for the same path, IME composition). Only GUI-thread state is rechecked
    /// here (no file I/O):
    /// - IME composing: nothing is opened or switched; the path waits in the open queue.
    /// - A lexical match that appeared meanwhile wins.
    /// - A hit is used only when that tab still shows the same view with the same document path
    ///   and cached identity as when the probe started; otherwise the probe is stale and runs
    ///   again once, after which the file opens in a new tab (never a wrong tab).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_open_path_dedup(
        &mut self,
        path: PathBuf,
        via_dialog: bool,
        at: Option<(LineIndex, Option<std::time::SystemTime>)>,
        hit: Option<u64>,
        snapshot: &[(u64, ViewId, PathBuf, (u64, u64))],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.any_ime_composing(cx) {
            self.opening_paths.remove(&path);
            self.dedup_retried.remove(&path);
            if !via_dialog && at.is_none() {
                // A plain open waits in the queue until the composition ends.
                if !self.open_queue.contains(&path) {
                    self.open_queue.push_front(path);
                }
            } else {
                // The queue keeps paths only; a dialog open or a line target would lose its
                // kind there, so it is not retried automatically (design review M4).
                self.notice = Some(
                    self.t(
                        "日本語入力の変換中のため開きませんでした。確定してからもう一度開いてください",
                        "Not opened while text is being composed; open it again after committing",
                    )
                    .into(),
                );
                cx.notify();
            }
            return;
        }
        if let Some(id) = self.lexical_duplicate_tab(&path, cx) {
            self.opening_paths.remove(&path);
            self.dedup_retried.remove(&path);
            self.select_existing_tab_at(id, at.map(|a| a.0), window, cx);
            return;
        }
        let still_valid = |s: &Self, id: u64| -> bool {
            let Some(&(_, view, ref doc_path, key)) = snapshot.iter().find(|e| e.0 == id) else {
                return false;
            };
            let Some(tab) = s.tabs.iter().find(|t| t.id == id) else {
                return false;
            };
            if tab.view != view || tab.diff_tab.is_some() || tab.folder_compare_tab.is_some() {
                return false;
            }
            s.identity_candidates(cx)
                .iter()
                .any(|(cid, cpath, ckey)| *cid == id && cpath == doc_path && *ckey == key)
        };
        match hit {
            Some(id) if still_valid(self, id) => {
                self.opening_paths.remove(&path);
                self.dedup_retried.remove(&path);
                self.select_existing_tab_at(id, at.map(|a| a.0), window, cx);
            }
            Some(_) if !self.dedup_retried.contains(&path) => {
                // Stale probe: run it again from the current tabs.
                self.opening_paths.remove(&path);
                self.dedup_retried.insert(path.clone());
                self.open_path_dedup_target(path, via_dialog, at, window, cx);
            }
            // Both load paths release the reservation when their load finishes.
            _ => {
                self.dedup_retried.remove(&path);
                if via_dialog {
                    self.open_dialog_chosen_path(path, window, cx);
                } else {
                    let (line, expected_mod) = at.map_or((None, None), |(l, m)| (Some(l), m));
                    self.open_path_in_new_tab(path, line, expected_mod, window, cx);
                }
            }
        }
    }

    /// Selects tab `id` and, with `line`, moves its caret to the start of that line of the
    /// current text (clamped to the last line). Comparison, folder-comparison and large
    /// read-only tabs are only selected (their own navigation is unchanged).
    fn select_existing_tab_at(
        &mut self,
        id: u64,
        line: Option<LineIndex>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(i) = self.tab_index_by_id(id) {
            self.activate_tab(i, window, cx);
            let plain_text = self.tabs.get(i).is_some_and(|t| {
                t.diff_tab.is_none()
                    && t.folder_compare_tab.is_none()
                    && t.large_file.is_none()
                    && t.lazy_large_file.is_none()
                    && t.restore_slot_id.is_none()
                    && t.pending_session_path.is_none()
            });
            // The caret moves only when that tab is now the one shown (activation may be
            // refused), so it never moves in another document (design review M2).
            if let (Some(line), true) = (line, plain_text) {
                let view = self.tabs[i].view;
                if self.active == i && self.editor.read(cx).view == view {
                    let res = self.editor.update(cx, |ed, cx| ed.caret_to_line(line, cx));
                    if let Err(err) = res {
                        self.report(err, cx);
                    }
                }
            }
            self.notice = Some(
                self.t(
                    "既に開いている文書のタブを表示しました",
                    "Showing the tab where this document is already open",
                )
                .into(),
            );
            cx.notify();
        }
    }

    /// Opens Finder requests queued by `on_open_urls`, one by one through `open_path_dedup`.
    pub(super) fn drain_pending_open_paths(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Source review LOW: nothing is opened (and no tab switched) during IME composition;
        // the queue keeps its paths until composition ends.
        let pending = take_pending_open_paths();
        self.hold_input_for_finder(&pending, cx);
        for path in pending {
            if !self.open_queue.contains(&path) {
                self.open_queue.push_back(path);
            }
        }
        // Source review L6: the same conditions as the bulk operations (no open dialog).
        if self.open_queue.is_empty()
            || self.isolated
            || self.prompting
            || self.bulk_op_running
            || self.pending_save_as.is_some()
            || self.compare_dialog.is_some()
            || self.any_ime_composing(cx)
        {
            return;
        }
        // Performance (multi-open): one open in flight at a time. Starting every open at once
        // let several load completions run back to back in one GUI turn (a 160-180 ms stall
        // for 20 documents); one at a time keeps each turn to a single completion.
        if !self.opening_paths.is_empty() {
            return;
        }
        if let Some(path) = self.open_queue.pop_front() {
            self.open_path_dedup(path, window, cx);
        }
    }

    /// Opens several files one at a time through the duplicate check (Finder drop of several
    /// files; see `drain_pending_open_paths`).
    pub(super) fn enqueue_open_paths(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            if !self.open_queue.contains(&path) {
                self.open_queue.push_back(path);
            }
        }
    }

    // ---------------------------------------------------------------- Finder

    pub(super) fn reveal_tab_in_finder(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let path = if let Some(lf) = tab.large_file.as_ref() {
            Some(lf.path.clone())
        } else if let Some((p, _, _)) = tab.lazy_large_file.as_ref() {
            Some(p.clone())
        } else if tab.diff_tab.is_some() || tab.folder_compare_tab.is_some() {
            None
        } else {
            self.editor
                .read(cx)
                .app
                .document_path(tab.view)
                .ok()
                .flatten()
        };
        let Some(path) = path else {
            self.notice = Some(
                self.t(
                    concat!(
                        "保存されていない文書は ",
                        crate::os_words::file_manager!(ja),
                        " で表示できません"
                    ),
                    concat!(
                        "An unsaved new document cannot be shown in ",
                        crate::os_words::file_manager!(en)
                    ),
                )
                .into(),
            );
            cx.notify();
            return;
        };
        if super::network_guard::is_known_network_path(&path) {
            self.refuse_network_location(cx);
            return;
        }
        let bg = cx.background_executor().clone();
        cx.spawn(async move |weak, cx| {
            let p = path.clone();
            let exists = bg
                .spawn(async move { std::fs::symlink_metadata(&p).is_ok() })
                .await;
            let _ = weak.update(cx, |s, cx| {
                if exists {
                    #[cfg(feature = "gui-test")]
                    if let Ok(mut log) = REVEAL_LOG.lock() {
                        log.push(path.clone());
                        return;
                    }
                    cx.reveal_path(&path);
                } else {
                    s.notice = Some(
                        s.t(
                            concat!(
                                "ファイルが見つからないため ",
                                crate::os_words::file_manager!(ja),
                                " で表示できません"
                            ),
                            concat!(
                                "The file was not found and cannot be shown in ",
                                crate::os_words::file_manager!(en)
                            ),
                        )
                        .into(),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // ---------------------------------------------------------------- Context menu helpers

    /// Phase 8-9-2 (R1-IA-05): renames the tabs without a file whose label is the untitled name
    /// of either language to the untitled name of the current one. Other labels (files,
    /// comparisons, names the user gave) are not touched.
    pub(super) fn relabel_untitled_tabs(&mut self, cx: &gpui::App) {
        let untitled = self.t("無題", "Untitled");
        for index in 0..self.tabs.len() {
            let tab = &self.tabs[index];
            let is_untitled_label =
                tab.label.as_ref() == "無題" || tab.label.as_ref() == "Untitled";
            if is_untitled_label
                && tab.diff_tab.is_none()
                && tab.folder_compare_tab.is_none()
                && !self.tab_has_path(index, cx)
            {
                self.tabs[index].label = untitled.into();
            }
        }
    }

    pub(super) fn tab_has_path(&self, index: usize, cx: &gpui::App) -> bool {
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        if tab.large_file.is_some() || tab.lazy_large_file.is_some() {
            return true;
        }
        if tab.diff_tab.is_some() || tab.folder_compare_tab.is_some() {
            return false;
        }
        self.editor
            .read(cx)
            .app
            .document_path(tab.view)
            .ok()
            .flatten()
            .is_some()
    }

    pub(super) fn tab_can_save(&self, index: usize, cx: &gpui::App) -> bool {
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        if tab.diff_tab.is_some() || tab.folder_compare_tab.is_some() || tab.large_file.is_some() {
            return false;
        }
        self.editor
            .read(cx)
            .app
            .view_state(tab.view)
            .is_ok_and(|st| st.dirty && !st.read_only)
    }

    pub(super) fn copy_tab_path(
        &mut self,
        index: usize,
        file_name_only: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let path = if let Some(lf) = tab.large_file.as_ref() {
            Some(lf.path.clone())
        } else if let Some((p, _, _)) = tab.lazy_large_file.as_ref() {
            Some(p.clone())
        } else if tab.diff_tab.is_some() || tab.folder_compare_tab.is_some() {
            None
        } else {
            self.editor
                .read(cx)
                .app
                .document_path(tab.view)
                .ok()
                .flatten()
        };
        let Some(path) = path else {
            return;
        };
        let text = if file_name_only {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            path.to_string_lossy().into_owned()
        };
        crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string(text));
        self.notice = Some(
            if file_name_only {
                self.t("ファイル名をコピーしました", "Copied the file name")
            } else {
                self.t("フルパスをコピーしました", "Copied the full path")
            }
            .into(),
        );
        cx.notify();
    }
}

/// gui-test only: Reveal in Finder requests (the harness never opens Finder windows).
#[cfg(feature = "gui-test")]
pub(crate) static REVEAL_LOG: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(feature = "gui-test")]
fn futures_ready(
    v: Option<PathBuf>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<PathBuf>>>> {
    Box::pin(async move { v })
}

/// Identity match off the GUI thread: the candidate path must be a regular, single-link file
/// (`nlink == 1`) on a local APFS / HFS+ volume, and the open document's own path must still resolve to the same
/// `(dev, ino)` as recorded, so an inode reused after a delete never merges different files.
pub(crate) fn identity_match(
    path: &Path,
    candidates: &[(u64, PathBuf, (u64, u64))],
) -> Option<u64> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let meta = momiji_storage::os_meta::metadata(path).ok()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return None;
    }
    // Inode numbers are only trusted on local APFS / HFS+ / NTFS / ReFS volumes (persistent IDs);
    // anywhere else (exFAT, FAT, unknown) the file opens in a new tab.
    let mount = momiji_storage::probe_mount(path).ok()?;
    // Windows gives the name in capitals.
    if !mount.is_local()
        || !["apfs", "hfs", "ntfs", "refs"]
            .iter()
            .any(|name| mount.fs_type.eq_ignore_ascii_case(name))
    {
        return None;
    }
    let key = (meta.dev(), meta.ino());
    candidates.iter().find_map(|(tab, doc_path, cached)| {
        if *cached != key {
            return None;
        }
        let doc_meta = momiji_storage::os_meta::metadata(doc_path).ok()?;
        (doc_meta.is_file() && doc_meta.nlink() == 1 && (doc_meta.dev(), doc_meta.ino()) == key)
            .then_some(*tab)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_set_selection_follows_current_order() {
        let order = [7, 3, 9, 4];
        assert_eq!(close_set_ids(&order, 9, CloseSet::Right), vec![4]);
        assert_eq!(close_set_ids(&order, 9, CloseSet::Left), vec![7, 3]);
        assert_eq!(close_set_ids(&order, 9, CloseSet::Others), vec![7, 3, 4]);
        assert_eq!(close_set_ids(&order, 9, CloseSet::All), vec![7, 3, 9, 4]);
        assert_eq!(close_set_ids(&order, 4, CloseSet::Right), Vec::<u64>::new());
        assert_eq!(close_set_ids(&order, 7, CloseSet::Left), Vec::<u64>::new());
        assert_eq!(close_set_ids(&order, 99, CloseSet::All), Vec::<u64>::new());
    }

    #[test]
    fn reorder_moves_by_id_and_keeps_every_tab() {
        let order = [1, 2, 3, 4];
        assert_eq!(reorder_ids(&order, 4, Some(1)), Some(vec![4, 1, 2, 3]));
        assert_eq!(reorder_ids(&order, 1, None), Some(vec![2, 3, 4, 1]));
        assert_eq!(reorder_ids(&order, 2, Some(4)), Some(vec![1, 3, 2, 4]));
        // No-ops and unknown IDs change nothing.
        assert_eq!(reorder_ids(&order, 2, Some(2)), None);
        assert_eq!(reorder_ids(&order, 1, Some(2)), None);
        assert_eq!(reorder_ids(&order, 4, None), None);
        assert_eq!(reorder_ids(&order, 9, Some(1)), None);
        assert_eq!(reorder_ids(&order, 1, Some(9)), None);
    }

    #[test]
    fn cycle_wraps_both_ways() {
        assert_eq!(cycle_index(0, 3, true), Some(1));
        assert_eq!(cycle_index(2, 3, true), Some(0));
        assert_eq!(cycle_index(0, 3, false), Some(2));
        assert_eq!(cycle_index(0, 1, true), None);
        assert_eq!(cycle_index(0, 0, false), None);
    }

    #[test]
    fn only_file_urls_become_paths() {
        let root = if cfg!(windows) { "C:/tmp" } else { "/tmp" };
        let slash = if cfg!(windows) { "/" } else { "" };
        let urls = vec![
            format!("file://{slash}{root}/a%20b.txt"),
            format!("file://{slash}{root}/%E6%97%A5%E6%9C%AC%E8%AA%9E.md"),
            "https://example.invalid/x.txt".to_owned(),
            "momiji://open?x".to_owned(),
            "not a url".to_owned(),
        ];
        let paths = file_urls_to_paths(&urls);
        assert_eq!(
            paths,
            vec![
                PathBuf::from(format!("{root}/a b.txt")),
                PathBuf::from(format!("{root}/日本語.md"))
            ]
        );
    }

    // The identity rule accepts the local volumes of macOS and Windows only.
    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn identity_match_follows_symlinks_but_never_hardlinks_or_reused_inodes() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("momiji-p883-ident-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        std::fs::write(&a, "a").unwrap();
        let m = momiji_storage::os_meta::metadata(&a).unwrap();
        let cands = vec![(11_u64, a.clone(), (m.dev(), m.ino()))];
        // The same file through a symbolic link is the same document.
        #[cfg(unix)]
        {
            let link = dir.join("link.txt");
            std::os::unix::fs::symlink(&a, &link).unwrap();
            assert_eq!(identity_match(&link, &cands), Some(11));
        }
        // Windows: so is the same file spelled in other case.
        #[cfg(windows)]
        assert_eq!(identity_match(&dir.join("A.TXT"), &cands), Some(11));
        assert_eq!(identity_match(&a, &cands), Some(11));
        // A different file is never merged.
        let b = dir.join("b.txt");
        std::fs::write(&b, "b").unwrap();
        assert_eq!(identity_match(&b, &cands), None);
        // A hard-linked file (nlink 2) is never merged.
        let hard = dir.join("hard.txt");
        std::fs::hard_link(&a, &hard).unwrap();
        assert_eq!(identity_match(&hard, &cands), None);
        std::fs::remove_file(&hard).unwrap();
        // The open document's path no longer resolving to the cached identity → no merge.
        let stale = vec![(12_u64, b.clone(), (m.dev(), m.ino()))];
        assert_eq!(identity_match(&a, &stale), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
