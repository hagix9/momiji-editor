// SPDX-License-Identifier: Apache-2.0

//! Phase 8-10-1: working on open documents while other programs change their files.
//!
//! One serial background pass looks at the files of the open documents (`lstat` only), and
//! reads a file only when it changed and has been quiet for a moment. An unmodified document
//! follows its file silently; anything else becomes a mark on the tab, a count in the status bar
//! and, on the document's own tab, the existing conflict banner. Nothing here activates the
//! window, switches a tab, moves the focus, opens a dialog or writes a file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, SharedString, WeakEntity, Window};
use momiji_storage::{DiskLook, ExternalChangeKind, FileFingerprint};

use crate::external_reload::{
    ExternalFinding, ExternalInspect, ExternalOrigin, ExternalTarget, PositionMap,
};
use crate::{DocumentId, ViewId};

use super::Shell;

/// How often the open documents' files are looked at.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How often they are looked at while a change is settling.
const SETTLE_EVERY: Duration = Duration::from_millis(250);
/// A changed file is read once it has been quiet this long ...
const QUIET: Duration = Duration::from_millis(250);
/// ... or, when it never is, this long after its first change.
const QUIET_AT_MOST: Duration = Duration::from_secs(5);
/// A missing file counts as deleted only after this long (writers that delete and create,
/// `git checkout`).
const MISSING_FOR: Duration = Duration::from_secs(2);
/// A document is not reloaded more often than this.
const RELOAD_EVERY: Duration = Duration::from_secs(1);

/// A change of a document's file that the user has to decide about.
#[derive(Clone, Debug)]
pub(super) struct Attention {
    pub(super) kind: ExternalChangeKind,
    pub(super) fingerprint: Option<FileFingerprint>,
    path: PathBuf,
    /// The version of the file the document had then: once it has another (saved, saved
    /// elsewhere, reloaded), this says nothing about it any more.
    baseline: DiskLook,
    /// The user closed the banner; further changes of the same sort do not bring it back.
    pub(super) acknowledged: bool,
}

#[derive(Default)]
struct Watched {
    /// The last look and since when it has been the same.
    seen: Option<(DiskLook, Instant)>,
    first_change: Option<Instant>,
    /// The disk state already dealt with, and whether a reload was possible then.
    handled: Option<(DiskLook, bool)>,
    reloaded_at: Option<Instant>,
    attention: Option<Attention>,
    /// Reloaded while its tab was not shown.
    updated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    /// The file is the version the document has.
    Same,
    /// Nothing new.
    Idle,
    /// Changed, but not settled yet.
    Wait,
    /// Changed and settled.
    Inspect,
}

impl Watched {
    fn step(
        &mut self,
        look: DiskLook,
        target: &ExternalTarget,
        reload: bool,
        now: Instant,
    ) -> Step {
        if look == target.baseline {
            (self.seen, self.first_change, self.handled) = (None, None, None);
            return Step::Same;
        }
        if look == DiskLook::Unknown {
            self.seen = None;
            return Step::Idle;
        }
        // A state found undecidable stays so until the disk changes again, or a reload becomes
        // possible (the edits were undone).
        if self
            .handled
            .is_some_and(|(at, reloadable)| at == look && (reloadable || !reload))
        {
            return Step::Idle;
        }
        let since = match self.seen {
            Some((seen, since)) if seen == look => since,
            _ => {
                self.seen = Some((look, now));
                now
            }
        };
        let first = *self.first_change.get_or_insert(now);
        let quiet = now.duration_since(since);
        let settled = if look == DiskLook::Missing {
            quiet >= MISSING_FOR
        } else {
            quiet >= QUIET || now.duration_since(first) >= QUIET_AT_MOST
        };
        let too_soon = self
            .reloaded_at
            .is_some_and(|at| now.duration_since(at) < RELOAD_EVERY);
        if settled && !too_soon {
            Step::Inspect
        } else {
            Step::Wait
        }
    }

    /// The user has to decide about the state `look`; a later change settles anew.
    fn decided(&mut self, look: DiskLook, reload: bool) {
        self.handled = Some((look, reload));
        self.start_waiting_again();
    }

    fn start_waiting_again(&mut self) {
        (self.seen, self.first_change) = (None, None);
    }

    /// The document has `baseline` of `path` now: what was decided about another version of its
    /// file (before it was saved, saved elsewhere or reloaded) is over.
    /// Returns whether there was one.
    fn forget_old_attention(&mut self, path: &Path, baseline: DiskLook) -> bool {
        let old = self
            .attention
            .as_ref()
            .is_some_and(|a| a.path != path || a.baseline != baseline);
        if old {
            self.settled();
        }
        old
    }

    fn settled(&mut self) {
        (self.seen, self.first_change, self.handled, self.attention) = (None, None, None, None);
    }
}

fn content_change(kind: ExternalChangeKind) -> bool {
    matches!(
        kind,
        ExternalChangeKind::ContentModified
            | ExternalChangeKind::ContentModifiedSameSize
            | ExternalChangeKind::ReplacedAtomically
    )
}

#[cfg(feature = "gui-test")]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SyncStats {
    /// Passes running now and the most at once.
    pub(super) running: usize,
    pub(super) max_running: usize,
    pub(super) looks: usize,
    pub(super) inspections: usize,
    pub(super) reloads: usize,
    /// Prepared results that no longer fitted and were dropped.
    pub(super) dropped: usize,
    pub(super) max_commit_micros: u128,
}

/// An examination that has begun: what its result needs to be applied.
struct Begun {
    origin: ExternalOrigin,
    look: DiskLook,
    /// The document could be reloaded by itself then.
    reload: bool,
    /// [`ExternalSync::setting_changes`] then.
    setting: u64,
    /// The state of the file its banner showed then.
    banner: Option<FileFingerprint>,
}

pub(super) struct ExternalSync {
    /// The setting `files.auto_reload_external`; changed by [`Self::set_auto_reload`] only.
    auto_reload: bool,
    /// How often the setting was changed: a result found under another setting is not used.
    setting_changes: u64,
    /// Held by the checks on activation that still run.
    activation: Arc<()>,
    watched: BTreeMap<DocumentId, Watched>,
    running: bool,
    again: bool,
    #[cfg(feature = "gui-test")]
    pub(super) stats: SyncStats,
}

impl ExternalSync {
    pub(super) fn new(auto_reload: bool) -> Self {
        Self {
            auto_reload,
            setting_changes: 0,
            activation: Arc::default(),
            watched: BTreeMap::new(),
            running: false,
            again: false,
            #[cfg(feature = "gui-test")]
            stats: SyncStats::default(),
        }
    }

    pub(super) fn auto_reload(&self) -> bool {
        self.auto_reload
    }

    pub(super) fn set_auto_reload(&mut self, on: bool) {
        if self.auto_reload != on {
            self.auto_reload = on;
            self.setting_changes += 1;
        }
    }

    /// For the checks on activation: `None` while earlier ones still run (a disk that does not
    /// answer), so that they never pile up and take the threads all other work needs.
    pub(super) fn activation_check(&self) -> Option<Arc<()>> {
        (Arc::strong_count(&self.activation) == 1).then(|| Arc::clone(&self.activation))
    }

    pub(super) fn attention(&self, document: DocumentId) -> Option<&Attention> {
        self.watched.get(&document)?.attention.as_ref()
    }

    fn updated(&self, document: DocumentId) -> bool {
        self.watched.get(&document).is_some_and(|w| w.updated)
    }
}

impl Shell {
    /// Starts the periodic look at the open documents' files (once, for the window's life).
    pub(super) fn start_external_sync(&self, window: &Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor().timer(LOOK_EVERY).await;
                let alive = weak.update_in(cx, |shell, window, cx| {
                    shell.external_look_now(window, cx);
                    !shell.quitting
                });
                if !alive.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Starts a pass, or asks the running one to look once more: never two at a time.
    pub(super) fn external_look_now(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.isolated || self.quitting {
            return;
        }
        if self.external.running {
            self.external.again = true;
            return;
        }
        self.external.running = true;
        #[cfg(feature = "gui-test")]
        {
            let stats = &mut self.external.stats;
            stats.running += 1;
            stats.max_running = stats.max_running.max(stats.running);
        }
        cx.spawn_in(window, async move |weak, cx| {
            while external_pass(&weak, cx).await {
                cx.background_executor().timer(SETTLE_EVERY).await;
            }
            let _ = weak.update(cx, |shell, _| {
                shell.external.running = false;
                #[cfg(feature = "gui-test")]
                {
                    shell.external.stats.running -= 1;
                }
            });
        })
        .detach();
    }

    fn external_targets(&self, cx: &Context<Self>) -> Vec<ExternalTarget> {
        let views = self
            .all_live_views_with_labels()
            .into_iter()
            .map(|(view, _)| view);
        self.editor.read(cx).app.external_targets(views)
    }

    /// Something the user is in the middle of, which a change of a document or of the layout
    /// would disturb. The change waits; it is looked at again every second.
    fn external_must_wait(&self, cx: &Context<Self>) -> bool {
        let editor = self.editor.read(cx);
        self.isolated
            || self.quitting
            || self.prompting
            || self.bulk_op_running
            || self.pending_save_as.is_some()
            || self.any_ime_composing(cx)
            || editor.bulk_running()
            || editor.pointer_selecting()
            || self.outline.dragging_id.is_some()
            || self.outline.press.is_some()
            || self.outline.renaming_id.is_some()
            || self.vi_in_progress()
            || self.external_reload_requested()
    }

    /// The user's own "Discard & Reload" is being loaded.
    fn external_reload_requested(&self) -> bool {
        self.pending_diff_loads.values().any(|target| {
            matches!(
                target,
                super::diff_panel::PendingDiffLoadTarget::ConflictDiscardReload(_)
            )
        })
    }

    /// Compares what the disk shows with the open documents; returns the documents whose change
    /// has settled and whether something is still settling.
    fn external_looked(
        &mut self,
        looks: &[(DocumentId, PathBuf, DiskLook)],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> (Vec<(DocumentId, DiskLook)>, bool) {
        if self.external_must_wait(cx) {
            return (Vec::new(), false);
        }
        let now = Instant::now();
        let targets = self.external_targets(cx);
        let open: BTreeSet<DocumentId> = {
            let app = &self.editor.read(cx).app;
            self.all_live_views_with_labels()
                .iter()
                .filter_map(|(view, _)| app.view(*view).ok().map(|view| view.document))
                .collect()
        };
        self.external.watched.retain(|id, _| open.contains(id));
        let (mut ready, mut waiting, mut changed) = (Vec::new(), false, false);
        for target in &targets {
            // The look must be of the file the document has now.
            let Some((_, _, look)) = looks
                .iter()
                .find(|(id, path, _)| *id == target.document && *path == target.path)
            else {
                continue;
            };
            let reload = self.external.auto_reload && target.reloadable;
            let watched = self.external.watched.entry(target.document).or_default();
            // (What it showed must go from the tab, the status bar and the banner too.)
            let mut over = watched.forget_old_attention(&target.path, target.baseline);
            let step = watched.step(*look, target, reload, now);
            if step == Step::Same {
                over |= watched.attention.is_some();
                watched.settled();
            }
            if over {
                changed = true;
                self.external_drop_banner_of(target.document);
            }
            match step {
                Step::Same => {
                    changed |= target.missing;
                    if target.missing {
                        self.external_file_is_back(target.document, cx);
                    }
                }
                Step::Idle => {}
                Step::Wait => waiting = true,
                Step::Inspect => ready.push((target.document, *look)),
            }
        }
        self.external_refresh_banner(window, cx);
        if changed {
            self.sync_live_document_registry(cx);
            cx.notify();
        }
        (ready, waiting)
    }

    fn external_file_is_back(&mut self, document: DocumentId, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            if editor
                .app
                .external_clear_missing(document)
                .is_ok_and(|done| done)
            {
                cx.notify();
            }
        });
    }

    fn external_begin(
        &mut self,
        document: DocumentId,
        look: DiskLook,
        cx: &mut Context<Self>,
    ) -> Option<(ExternalInspect, Begun)> {
        if self.external_must_wait(cx) {
            return None;
        }
        let reload = self.external.auto_reload
            && self
                .external_targets(cx)
                .iter()
                .any(|target| target.document == document && target.reloadable);
        let app = &self.editor.read(cx).app;
        let origin = app.external_origin(document)?;
        let inspect = app
            .external_inspect_begin(document, look, self.external.auto_reload)
            .ok()
            .flatten()?;
        let begun = Begun {
            origin,
            look,
            reload,
            setting: self.external.setting_changes,
            banner: self.external_banner_state(document),
        };
        #[cfg(feature = "gui-test")]
        {
            self.external.stats.inspections += 1;
        }
        Some((inspect, begun))
    }

    /// Applies what a background inspection found, unless something must not be disturbed now,
    /// the setting was changed, or the document no longer has the version of its file that was
    /// examined (saved, saved elsewhere, reloaded or closed meanwhile): then the result is
    /// dropped untouched, whatever it says, and the file is looked at again.
    fn external_finish(
        &mut self,
        begun: Begun,
        finding: ExternalFinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Begun {
            origin,
            look,
            reload,
            setting,
            banner,
        } = begun;
        let document = origin.document();
        if self.external_must_wait(cx)
            || setting != self.external.setting_changes
            || !self.editor.read(cx).app.external_origin_holds(&origin)
        {
            #[cfg(feature = "gui-test")]
            {
                self.external.stats.dropped += 1;
            }
            return;
        }
        let Some((path, baseline)) = self
            .external_targets(cx)
            .into_iter()
            .find(|target| target.document == document)
            .map(|target| (target.path, target.baseline))
        else {
            return;
        };
        match finding {
            ExternalFinding::Unstable => {
                if let Some(watched) = self.external.watched.get_mut(&document) {
                    watched.start_waiting_again();
                }
            }
            ExternalFinding::SameContent(rebind) => {
                let fingerprint = rebind.fingerprint.clone();
                let bound = self
                    .editor
                    .update(cx, |editor, _| editor.app.external_rebind_commit(*rebind));
                if bound.is_ok() {
                    self.external_settled(document, &path, &fingerprint, window, cx);
                }
            }
            ExternalFinding::Reload(prepared) => {
                let fingerprint = prepared.fingerprint.clone();
                let views = self.external_views_of(document, cx);
                let shown = self.external_shown_documents(cx).contains(&document);
                #[cfg(feature = "gui-test")]
                let started = Instant::now();
                let applied = self.editor.update(cx, |editor, cx| {
                    let map = editor.app.external_reload_commit(*prepared)?;
                    editor.external_text_replaced(&views, &map);
                    cx.notify();
                    Ok::<PositionMap, crate::AppError>(map)
                });
                #[cfg(feature = "gui-test")]
                {
                    let stats = &mut self.external.stats;
                    if applied.is_ok() {
                        stats.reloads += 1;
                        stats.max_commit_micros =
                            stats.max_commit_micros.max(started.elapsed().as_micros());
                    } else {
                        stats.dropped += 1;
                    }
                }
                if applied.is_err() {
                    // The attempt may have reserved the document.
                    self.sync_live_document_registry(cx);
                    return;
                }
                self.drafts_replaced_by_the_file(document, false, cx);
                self.external_settled(document, &path, &fingerprint, window, cx);
                let watched = self.external.watched.entry(document).or_default();
                watched.reloaded_at = Some(Instant::now());
                watched.updated = !shown;
                self.notify_diff_tabs_on_editor_change(window, cx);
                if shown {
                    self.external_shown_text_replaced(window, cx);
                }
            }
            ExternalFinding::Attention { fingerprint, .. }
                if self.external_banner_state(document).is_some_and(|now| {
                    Some(&now) != banner.as_ref() && Some(&now) != fingerprint.as_ref()
                }) =>
            {
                // The check on activation showed another state of the file meanwhile; which of
                // the two is the newer one is not known: the file is read again.
                #[cfg(feature = "gui-test")]
                {
                    self.external.stats.dropped += 1;
                }
                if let Some(watched) = self.external.watched.get_mut(&document) {
                    watched.start_waiting_again();
                }
            }
            ExternalFinding::Attention { kind, fingerprint } => {
                if kind == ExternalChangeKind::Deleted {
                    let marked = self.editor.update(cx, |editor, cx| {
                        cx.notify();
                        editor.app.external_mark_missing(document)
                    });
                    if marked.is_ok_and(|marked| marked) {
                        // Its draft may have been removed by a save of this very revision.
                        self.phase7.last_autosaved_revisions.remove(&document);
                    }
                }
                let watched = self.external.watched.entry(document).or_default();
                watched.decided(look, reload);
                // A file that goes on changing after the user closed the banner does not bring
                // it back each time (the mark stays); another kind of change does.
                let acknowledged = watched.attention.as_ref().is_some_and(|a| {
                    a.acknowledged && content_change(a.kind) == content_change(kind)
                });
                watched.attention = Some(Attention {
                    kind,
                    fingerprint,
                    path,
                    baseline,
                    acknowledged,
                });
                self.external_refresh_banner(window, cx);
            }
        }
        self.sync_live_document_registry(cx);
        cx.notify();
    }

    /// The document and its file agree again.
    fn external_settled(
        &mut self,
        document: DocumentId,
        path: &Path,
        fingerprint: &FileFingerprint,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.external.watched.entry(document).or_default().settled();
        for view in self.external_views_of(document, cx) {
            self.adopt_reloaded_watcher_baseline(view, path, fingerprint, window, cx);
        }
        self.external_drop_banner_of(document);
    }

    /// The state of the file that the banner of `document` shows.
    fn external_banner_state(&self, document: DocumentId) -> Option<FileFingerprint> {
        let banner = self.phase7.external_conflict.as_ref()?;
        (banner.doc_id == document).then(|| banner.disk_fingerprint.clone())?
    }

    /// The state of `path` that the periodic look found last, while the user has to decide.
    pub(super) fn external_known_state(
        &self,
        document: DocumentId,
        path: &Path,
    ) -> Option<FileFingerprint> {
        let attention = self.external.attention(document)?;
        (attention.path == path).then(|| attention.fingerprint.clone())?
    }

    fn external_drop_banner_of(&mut self, document: DocumentId) {
        if self
            .phase7
            .external_conflict
            .as_ref()
            .is_some_and(|banner| banner.doc_id == document)
        {
            self.phase7.external_conflict = None;
        }
    }

    /// The shown document's text was replaced: the search marks are computed again and, if the
    /// notice area is free, one line says what happened.
    fn external_shown_text_replaced(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.invalidate_search_after_bulk(window, cx);
        if self.notice.is_none() {
            // (Every reload is one undo step.)
            self.notice = Some(SharedString::from(self.t(
                "外部の変更を反映しました（取り消しで戻せます）",
                "Updated from the changed file (Undo brings the old text back)",
            )));
        }
    }

    fn external_views_of(&self, document: DocumentId, cx: &Context<Self>) -> Vec<ViewId> {
        let app = &self.editor.read(cx).app;
        // Once each: a folder comparison tab repeats the view of the tab it was opened from.
        self.all_live_views_with_labels()
            .into_iter()
            .map(|(view, _)| view)
            .filter(|view| app.view(*view).is_ok_and(|v| v.document == document))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn external_tab_views(&self, index: usize) -> Vec<ViewId> {
        let Some(tab) = self.tabs.get(index) else {
            return Vec::new();
        };
        // It shows no document (its `view` is another tab's).
        if tab.folder_compare_tab.is_some() {
            return Vec::new();
        }
        match tab.diff_tab {
            Some(id) => self.diff_tabs.get(&id).map_or_else(Vec::new, |diff| {
                [
                    super::diff_panel::DiffPaneSide::Left,
                    super::diff_panel::DiffPaneSide::Right,
                ]
                .into_iter()
                .filter_map(|side| diff.side_view(side))
                .collect()
            }),
            None => vec![tab.view],
        }
    }

    fn external_documents_of_tab(&self, index: usize, cx: &gpui::App) -> Vec<DocumentId> {
        let app = &self.editor.read(cx).app;
        self.external_tab_views(index)
            .into_iter()
            .filter_map(|view| app.view(view).ok().map(|view| view.document))
            .collect()
    }

    fn external_shown_documents(&self, cx: &gpui::App) -> Vec<DocumentId> {
        self.external_documents_of_tab(self.active, cx)
    }

    /// A change the user had to decide about is over once the document has another version of its
    /// file (saved, saved elsewhere, reloaded): it must not be shown for the new one.
    fn external_forget_old_attention(&mut self, documents: &[DocumentId], cx: &gpui::App) {
        for document in documents {
            if let Some((path, baseline)) = self.external_disk_version(*document, cx)
                && let Some(watched) = self.external.watched.get_mut(document)
            {
                watched.forget_old_attention(&path, baseline);
            }
        }
    }

    /// The document's file and the version of it the document has.
    fn external_disk_version(
        &self,
        document: DocumentId,
        cx: &gpui::App,
    ) -> Option<(PathBuf, DiskLook)> {
        self.editor.read(cx).app.external_disk_version(document)
    }

    /// Keeps the one conflict banner on the shown tab's own document: shown while that has an
    /// undecided change the user did not close, bound to the document's current revision.
    pub(super) fn external_refresh_banner(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.external_reload_requested() || self.any_ime_composing(cx) || self.prompting {
            return;
        }
        let shown = self.external_shown_documents(cx);
        self.external_forget_old_attention(&shown, cx);
        for document in &shown {
            if let Some(watched) = self.external.watched.get_mut(document)
                && std::mem::take(&mut watched.updated)
            {
                cx.notify();
            }
        }
        let banner = self
            .phase7
            .external_conflict
            .as_ref()
            .map(|b| (b.doc_id, b.doc_revision, b.kind, b.disk_fingerprint.clone()));
        let wanted = shown.iter().copied().find(|id| {
            self.external
                .attention(*id)
                .is_some_and(|attention| !attention.acknowledged)
        });
        let Some(document) = wanted else {
            // A banner of another document waits on that document's tab.
            if let Some((other, ..)) = banner
                && !shown.contains(&other)
                && self.external.attention(other).is_some()
            {
                self.phase7.external_conflict = None;
                cx.notify();
            }
            return;
        };
        let Some(attention) = self.external.attention(document).cloned() else {
            return;
        };
        let Some((view, revision)) =
            self.external_tab_views(self.active)
                .into_iter()
                .find_map(|view| {
                    let state = self.editor.read(cx).app.view_state(view).ok()?;
                    (state.document == document).then_some((view, state.revision))
                })
        else {
            return;
        };
        // (Without a fingerprint of its own the banner captured one itself.)
        if banner.is_some_and(|(id, at, kind, fingerprint)| {
            (id, at, kind) == (document, revision, attention.kind)
                && (attention.fingerprint.is_none() || fingerprint == attention.fingerprint)
        }) {
            return;
        }
        self.record_external_conflict_banner(
            view,
            attention.path,
            attention.kind,
            attention.fingerprint,
            Some(window),
            cx,
        );
    }

    /// The user closed `banner`: it stays closed, also when it came from elsewhere (a refused
    /// save, the check on activation) before the periodic look had seen the change.
    pub(super) fn external_banner_closed(
        &mut self,
        banner: super::phase7_runtime::ExternalConflictBannerState,
        cx: &gpui::App,
    ) {
        let baseline = self
            .external_disk_version(banner.doc_id, cx)
            .map_or(DiskLook::Unknown, |(_, baseline)| baseline);
        let watched = self.external.watched.entry(banner.doc_id).or_default();
        match &mut watched.attention {
            Some(attention) => attention.acknowledged = true,
            none => {
                *none = Some(Attention {
                    kind: banner.kind,
                    fingerprint: banner.disk_fingerprint,
                    path: banner.path,
                    baseline,
                    acknowledged: true,
                });
            }
        }
    }

    /// The banner of `document` now shows this state of the file. What the periodic look
    /// remembers must agree: it settles a change for a moment before it reads the file, so its
    /// memory can be older, and it must not put the banner back to a state the file no longer
    /// has. Which of two different observations is the newer one is not known here, so the
    /// periodic look also reads the file once more and has the last word. What the user closed
    /// before was another banner.
    pub(super) fn external_banner_shows(
        &mut self,
        document: DocumentId,
        path: &Path,
        kind: ExternalChangeKind,
        fingerprint: Option<&FileFingerprint>,
    ) {
        let Some(watched) = self.external.watched.get_mut(&document) else {
            return;
        };
        let Some(attention) = watched.attention.as_mut().filter(|a| a.path == path) else {
            return;
        };
        let same_state = attention.fingerprint.as_ref() == fingerprint
            && (fingerprint.is_some() || attention.kind == kind);
        attention.kind = kind;
        attention.acknowledged = false;
        if !same_state {
            attention.fingerprint = fingerprint.cloned();
            watched.handled = None;
        }
    }

    /// A save of `document` was refused: its banner is called for again.
    pub(super) fn external_save_refused(&mut self, document: DocumentId) {
        if let Some(attention) = self
            .external
            .watched
            .get_mut(&document)
            .and_then(|watched| watched.attention.as_mut())
        {
            attention.acknowledged = false;
        }
    }

    /// A tab is shown: its "updated" mark has done its work, and its banner belongs on screen.
    pub(super) fn external_tab_shown(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.external_refresh_banner(window, cx);
    }

    /// The mark of a tab: "⚠" for a change to decide about, "↻" for one brought in while the
    /// tab was not shown.
    pub(super) fn external_tab_mark(&self, index: usize, cx: &gpui::App) -> Option<&'static str> {
        let documents = self.external_documents_of_tab(index, cx);
        if documents
            .iter()
            .any(|id| self.external.attention(*id).is_some())
        {
            return Some("⚠");
        }
        documents
            .iter()
            .any(|id| self.external.updated(*id))
            .then_some("↻")
    }

    /// The status bar text ("updated n, to check m"), and whether something is to be checked.
    pub(super) fn external_status(&self) -> Option<(SharedString, bool)> {
        let count =
            |f: fn(&Watched) -> bool| self.external.watched.values().filter(|w| f(w)).count();
        let updated = count(|w| w.updated);
        let attention = count(|w| w.attention.is_some());
        if updated + attention == 0 {
            return None;
        }
        let ja = self.language == crate::settings::Language::Japanese;
        let mut parts = Vec::new();
        if updated > 0 {
            parts.push(if ja {
                format!("更新 {updated}")
            } else {
                format!("updated {updated}")
            });
        }
        if attention > 0 {
            parts.push(if ja {
                format!("要確認 {attention}")
            } else {
                format!("to check {attention}")
            });
        }
        let text = if ja {
            format!("外部変更: {}", parts.join("・"))
        } else {
            format!("External: {}", parts.join(", "))
        };
        Some((text.into(), attention > 0))
    }

    /// A click on the status bar text: shows the next document to check (its banner again, if
    /// the user closed it), else the next updated one. Only ever called by the user.
    pub(super) fn external_show_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting || self.any_ime_composing(cx) {
            return;
        }
        let marked = |shell: &Self, mark: &str, cx: &gpui::App| {
            (1..=shell.tabs.len())
                .map(|step| (shell.active + step) % shell.tabs.len())
                .find(|index| shell.external_tab_mark(*index, cx) == Some(mark))
        };
        let Some(index) = marked(self, "⚠", cx).or_else(|| marked(self, "↻", cx)) else {
            return;
        };
        for document in self.external_documents_of_tab(index, cx) {
            if let Some(attention) = self
                .external
                .watched
                .get_mut(&document)
                .and_then(|watched| watched.attention.as_mut())
            {
                attention.acknowledged = false;
            }
        }
        if index == self.active {
            self.external_refresh_banner(window, cx);
        } else {
            self.activate_tab(index, window, cx);
        }
        cx.notify();
    }
}

/// One pass: looks at the files, then examines the settled ones one after the other. Returns
/// whether another pass should follow soon.
async fn external_pass(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> bool {
    let Ok(paths) = weak.update(cx, |shell, cx| {
        shell.external.again = false;
        if shell.external_must_wait(cx) {
            return Vec::new();
        }
        shell
            .external_targets(cx)
            .into_iter()
            .map(|target| (target.document, target.path))
            .collect::<Vec<_>>()
    }) else {
        return false;
    };
    if paths.is_empty() {
        return false;
    }
    let looks = cx
        .background_executor()
        .spawn(async move {
            #[cfg(feature = "gui-test")]
            test_gate::pass();
            paths
                .into_iter()
                .map(|(document, path)| {
                    let look = DiskLook::at(&path);
                    (document, path, look)
                })
                .collect::<Vec<_>>()
        })
        .await;
    let Ok((ready, mut waiting)) = weak.update_in(cx, |shell, window, cx| {
        #[cfg(feature = "gui-test")]
        {
            shell.external.stats.looks += 1;
        }
        shell.external_looked(&looks, window, cx)
    }) else {
        return false;
    };
    for (document, look) in ready {
        let Ok(begun) = weak.update(cx, |shell, cx| shell.external_begin(document, look, cx))
        else {
            return false;
        };
        let Some((inspect, begun)) = begun else {
            continue;
        };
        let finding = cx
            .background_executor()
            .spawn(async move { inspect.run() })
            .await;
        waiting |= matches!(finding, ExternalFinding::Unstable);
        if weak
            .update_in(cx, |shell, window, cx| {
                shell.external_finish(begun, finding, window, cx);
            })
            .is_err()
        {
            return false;
        }
    }
    weak.update(cx, |shell, _| {
        !shell.quitting && (waiting || shell.external.again)
    })
    .unwrap_or(false)
}

/// Phase 10-1-R1 (`gui-test` only): what happened to a conflict and its reload, in order.
/// Numbers, kinds and the first bytes of hashes of the test's own files; no text and no path.
#[cfg(feature = "gui-test")]
pub(super) mod reload_trace {
    use std::sync::Mutex;
    use std::time::Instant;

    static LINES: Mutex<Vec<(Instant, String)>> = Mutex::new(Vec::new());

    pub(in crate::native) fn note(line: String) {
        LINES.lock().expect("trace").push((Instant::now(), line));
    }

    pub(in crate::native) fn short(fp: Option<&momiji_storage::FileFingerprint>) -> String {
        fp.map_or("none".into(), |fp| {
            let sha = fp.sha256.map_or("-".into(), |h| {
                format!("{:02x}{:02x}{:02x}", h[0], h[1], h[2])
            });
            format!("size={} sha={sha} ino={}", fp.size, fp.ino % 1000)
        })
    }

    /// Everything since the last call, with milliseconds since the first line.
    pub(in crate::native) fn take() -> Vec<String> {
        let lines = std::mem::take(&mut *LINES.lock().expect("trace"));
        let Some(start) = lines.first().map(|(at, _)| *at) else {
            return Vec::new();
        };
        lines
            .into_iter()
            .map(|(at, line)| format!("{:>6}ms {line}", at.duration_since(start).as_millis()))
            .collect()
    }
}

/// Phase 8-10-1-R1 (`gui-test` only): a disk that does not answer, as the looks see it.
#[cfg(feature = "gui-test")]
pub(super) mod test_gate {
    use std::sync::{Condvar, Mutex};

    static CLOSED: Mutex<(bool, usize)> = Mutex::new((false, 0));
    static OPENED: Condvar = Condvar::new();

    pub(in crate::native) fn pass() {
        let mut state = CLOSED.lock().expect("gate");
        state.1 += 1;
        while state.0 {
            state = OPENED.wait(state).expect("gate");
        }
        state.1 -= 1;
    }

    pub(in crate::native) fn close() {
        CLOSED.lock().expect("gate").0 = true;
    }

    pub(in crate::native) fn open() {
        CLOSED.lock().expect("gate").0 = false;
        OPENED.notify_all();
    }

    pub(in crate::native) fn waiting() -> usize {
        CLOSED.lock().expect("gate").1
    }
}

/// Phase 8-10-1-R1 (`gui-test` only): one examination, its three parts run by the test.
#[cfg(feature = "gui-test")]
pub(super) struct TestExamination {
    begun: Begun,
    inspect: Option<ExternalInspect>,
    finding: Option<ExternalFinding>,
}

#[cfg(feature = "gui-test")]
impl TestExamination {
    pub(super) fn run(&mut self) {
        self.finding = self.inspect.take().map(|inspect| inspect.run());
    }
}

#[cfg(feature = "gui-test")]
impl ExternalSync {
    pub(super) fn forget_for_test(&mut self) {
        self.watched.clear();
    }
}

#[cfg(feature = "gui-test")]
impl Shell {
    pub(super) fn external_test_begin(
        &mut self,
        document: DocumentId,
        look: DiskLook,
        cx: &mut Context<Self>,
    ) -> Option<TestExamination> {
        let (inspect, begun) = self.external_begin(document, look, cx)?;
        Some(TestExamination {
            begun,
            inspect: Some(inspect),
            finding: None,
        })
    }

    pub(super) fn external_test_finish(
        &mut self,
        examined: TestExamination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(finding) = examined.finding {
            self.external_finish(examined.begun, finding, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use momiji_storage::DiskStamp;

    fn look(n: i64) -> DiskLook {
        DiskLook::Present(DiskStamp {
            dev: 1,
            ino: 1,
            uid: 1,
            gid: 1,
            mode: 0o100644,
            size: 1,
            modified: (0, 0),
            changed: (n, 0),
        })
    }

    fn target() -> ExternalTarget {
        let mut app = crate::App::default();
        let document = app.create_document("x").unwrap();
        let view = app.add_view(document, crate::Mode::Text).unwrap();
        ExternalTarget {
            document,
            view,
            path: PathBuf::from("/x"),
            baseline: look(0),
            reloadable: true,
            revision: app.snapshot(view).unwrap().revision(),
            missing: false,
        }
    }

    #[test]
    fn a_change_is_read_once_quiet_and_a_busy_file_after_five_seconds() {
        let (target, start) = (target(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        let mut w = Watched::default();
        assert_eq!(w.step(look(0), &target, true, at(0)), Step::Same);
        assert_eq!(w.step(look(1), &target, true, at(0)), Step::Wait);
        assert_eq!(w.step(look(2), &target, true, at(200)), Step::Wait);
        assert_eq!(w.step(look(2), &target, true, at(440)), Step::Wait);
        assert_eq!(w.step(look(2), &target, true, at(450)), Step::Inspect);
        let mut w = Watched::default();
        for n in 0..25 {
            assert_eq!(
                w.step(look(1 + n), &target, true, at(200 * n as u64)),
                Step::Wait
            );
        }
        assert_eq!(w.step(look(99), &target, true, at(5_000)), Step::Inspect);
    }

    #[test]
    fn a_second_deletion_after_a_save_is_seen() {
        let (mut target, start) = (target(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        let mut w = Watched::default();
        w.step(DiskLook::Missing, &target, true, at(0));
        assert_eq!(
            w.step(DiskLook::Missing, &target, true, at(2_000)),
            Step::Inspect
        );
        w.decided(DiskLook::Missing, true);
        w.attention = Some(Attention {
            kind: ExternalChangeKind::Deleted,
            fingerprint: None,
            path: target.path.clone(),
            baseline: target.baseline,
            acknowledged: true,
        });
        assert!(!w.forget_old_attention(&target.path, target.baseline));
        assert_eq!(
            w.step(DiskLook::Missing, &target, true, at(3_000)),
            Step::Idle
        );
        // Saved (the document has a new version), and deleted again before any look saw it.
        target.baseline = look(7);
        assert!(w.forget_old_attention(&target.path, target.baseline));
        assert!(w.attention.is_none());
        w.step(DiskLook::Missing, &target, true, at(4_000));
        assert_eq!(
            w.step(DiskLook::Missing, &target, true, at(6_000)),
            Step::Inspect
        );
    }

    #[test]
    fn missing_needs_two_seconds_and_unknown_concludes_nothing() {
        let (target, start) = (target(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        let mut w = Watched::default();
        assert_eq!(w.step(DiskLook::Missing, &target, true, at(0)), Step::Wait);
        assert_eq!(
            w.step(DiskLook::Missing, &target, true, at(1_990)),
            Step::Wait
        );
        assert_eq!(
            w.step(DiskLook::Missing, &target, true, at(2_000)),
            Step::Inspect
        );
        assert_eq!(
            w.step(DiskLook::Unknown, &target, true, at(9_000)),
            Step::Idle
        );
        // Unknown in between starts the wait again.
        assert_eq!(
            w.step(DiskLook::Missing, &target, true, at(9_100)),
            Step::Wait
        );
    }

    #[test]
    fn a_decided_state_is_not_raised_again_until_something_changes() {
        let (target, start) = (target(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        let mut w = Watched {
            handled: Some((look(1), false)),
            ..Watched::default()
        };
        assert_eq!(w.step(look(1), &target, false, at(0)), Step::Idle);
        // The edits were undone: the file can be brought in now.
        assert_eq!(w.step(look(1), &target, true, at(0)), Step::Wait);
        assert_eq!(w.step(look(1), &target, true, at(250)), Step::Inspect);
        // Decided long after the first change: the next change still has to settle.
        let mut w = Watched {
            first_change: Some(at(0)),
            ..Watched::default()
        };
        w.decided(DiskLook::Missing, true);
        assert_eq!(w.step(look(5), &target, true, at(60_000)), Step::Wait);
        assert_eq!(w.step(look(5), &target, true, at(60_250)), Step::Inspect);
        // A change after the decision.
        let mut w = Watched {
            handled: Some((look(1), true)),
            ..Watched::default()
        };
        assert_eq!(w.step(look(1), &target, true, at(0)), Step::Idle);
        assert_eq!(w.step(look(1), &target, false, at(0)), Step::Idle);
        assert_eq!(w.step(look(2), &target, true, at(0)), Step::Wait);
        // Right after a reload the next one waits.
        let mut w = Watched {
            reloaded_at: Some(at(0)),
            ..Watched::default()
        };
        assert_eq!(w.step(look(3), &target, true, at(100)), Step::Wait);
        assert_eq!(w.step(look(3), &target, true, at(900)), Step::Wait);
        assert_eq!(w.step(look(3), &target, true, at(1_000)), Step::Inspect);
    }
}
