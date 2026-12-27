// SPDX-License-Identifier: Apache-2.0

//! Nami2000-style directly editable GPUI outline tree pane (Phase 5 / OUT-01).
//!
//! Operates directly on the shared `momiji_core::Document` via atomic `Transaction`s —
//! never maintains a separate body buffer or independent Undo history.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels,
    Point, PromptLevel, ScrollDelta, ScrollHandle, ScrollWheelEvent, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use momiji_core::outline::{
    LinkResolution, OutlineConfidence, OutlineDropTarget, OutlineError, OutlineExportFormat,
    OutlineLinkTracker, OutlineNodeId, OutlineParseMode, OutlineTree, extract_subtree_text,
    make_node_link, parse_outline_with_control, plan_add_blank_child, plan_add_blank_sibling,
    plan_add_child, plan_add_sibling, plan_delete_node, plan_demote_node, plan_duplicate_node,
    plan_move_down, plan_move_node, plan_move_up, plan_paste_subtree, plan_promote_node,
    plan_rename_node, resolve_node_link_with_trackers, search_outline_titles,
};
use momiji_core::{BytePos, Selection};
use momiji_storage::SaveError;

/// Return status of asynchronous post-body sidecar dispatch so callers never overwrite an error
/// or deferred notice with a generic "saving in background" message (Phase 8-6-2B A-03).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SidecarDispatchOutcome {
    Dispatched,
    NoticeAlreadySet,
    Skipped,
}

/// gui-test-only state-transition log for diagnosing sidecar save generations. Never compiled
/// into a shipping (`native`-only) product.
#[cfg(feature = "gui-test")]
pub(crate) mod sidecar_debug {
    use std::sync::{Mutex, OnceLock};

    fn log() -> &'static Mutex<Vec<String>> {
        static LOG: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
        LOG.get_or_init(|| Mutex::new(Vec::new()))
    }

    pub fn record(event: String) {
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
use momiji_storage::outline_meta::{
    OutlineMetaError, OutlineSidecarHandle, OutlineSidecarLoadResult, OutlineSidecarMeta,
    export_portable_outline, import_portable_outline, refresh_outline_sidecar_handle,
    resolve_sidecar_handle_for_path, save_outline_sidecar_checked, validate_relative_doc_ref,
};

use super::files;
use super::text_input::{PanelInputEvent, PanelTextInput};
use super::{Palette, Shell};
use crate::settings::Language;
use crate::{CommandArgs, CommandId};

const MIN_PANE_WIDTH: f32 = 170.0;
const MAX_PANE_WIDTH: f32 = 520.0;
const DEFAULT_PANE_WIDTH: f32 = 264.0;
/// Rows drawn before the tree area has been measured once (the first frame).
const VISIBLE_ROW_WINDOW: usize = 36;
/// Phase 8-9-2: height of one tree row in logical pixels.
const ROW_H: f32 = 24.0;
/// Phase 8-9-2 (D-2): how far the pointer must move after a press before a drag starts.
const DRAG_START_PX: f32 = 4.0;
/// Phase 8-9-2-R1: how long the pointer rests on a collapsed item during a drag before it opens.
pub(super) const HOVER_EXPAND_DELAY: Duration = Duration::from_millis(500);
/// Phase 8-9-2: the most tree rows drawn at once (about 9,600 px of rows).
const MAX_TREE_ROWS: usize = 400;
/// Height of the "drop here to move to the root end" strip shown while dragging.
const ROOT_DROP_H: f32 = 22.0;

/// Phase 8-9-2 (D-5): what to do once the outline of `revision` is parsed after a structure
/// edit whose tree is parsed in the background: select the item at `byte`, then optionally
/// move the focus to its body or rename it. Dropped for any other revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PendingOutlineSelect {
    pub(super) revision: momiji_core::Revision,
    pub(super) byte: BytePos,
    pub(super) then: AfterSelect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AfterSelect {
    Nothing,
    FocusBody,
    Rename,
}

type OutlineActionCallback = Box<dyn Fn(&mut Shell, &mut Window, &mut Context<Shell>)>;

/// Per-tab display mode (Phase 5: Text & Outline; Phase 6: Native Markdown Edit / Split / Preview).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum TabViewMode {
    #[default]
    Text,
    Outline,
    MarkdownEdit,
    MarkdownSplit,
    MarkdownPreview,
}

/// Visual drop zone relative to a target outline row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DropZone {
    Before,
    IntoChild,
    After,
}

/// Search scope mode in outline mode (integrates with existing Phase 4 search/replace).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum OutlineSearchScope {
    #[default]
    WholeDocument,
    SelectedNodeOnly,
    SelectedSubtree,
}

/// Per-tab independent outline state (B-P5-01 / B-P5-04).
/// Each tab owns its own view mode, parse mode, selection, collapse set, linked docs,
/// and open-time `.outline.toml` baseline handle so state never leaks across tabs.
/// Standard Outline mode behavior is Nami2000-style per-node body editing (`focus_selected_node = true`).
/// Conservative O(N_entries) pre-serialization memory estimate for `OutlineSidecarMeta`
/// so `MountRuntime` sidecar sub-budget is reserved BEFORE serializing or copying (B-03).
fn estimate_sidecar_meta_bytes(meta: &OutlineSidecarMeta) -> usize {
    let mut bytes = 256usize;
    bytes = bytes.saturating_add(meta.parse_mode.len());
    bytes = bytes.saturating_add(meta.view_mode.len());
    if let Some(sel) = &meta.selected_node_id {
        bytes = bytes.saturating_add(sel.len());
    }
    for id in &meta.collapsed_node_ids {
        bytes = bytes.saturating_add(id.len() + 8);
    }
    for rel in &meta.linked_documents {
        bytes = bytes.saturating_add(rel.len() + 8);
    }
    for (k, v) in &meta.node_id_aliases {
        bytes = bytes.saturating_add(k.len() + v.len() + 16);
    }
    for d in &meta.deleted_node_ids {
        bytes = bytes.saturating_add(d.len() + 8);
    }
    bytes.saturating_mul(2)
}

#[derive(Clone)]
pub(super) struct TabOutlineState {
    pub(super) view_mode: TabViewMode,
    pub(super) parse_mode: OutlineParseMode,
    pub(super) selected_id: Option<OutlineNodeId>,
    pub(super) collapsed: HashSet<OutlineNodeId>,
    pub(super) focus_selected_node: bool,
    pub(super) linked_documents: Vec<String>,
    pub(super) sidecar_handle: Option<OutlineSidecarHandle>,
    /// True only if `.outline.toml` already existed on load or the user explicitly saved it.
    /// Switching a regular `.txt`/`.md` to Outline view alone never forces sidecar creation.
    pub(super) sidecar_enabled: bool,
    /// Monotonic per-tab sidecar save/load request token to discard stale async callbacks (B-P5-R1-02 / B-P8-3-R2-03).
    pub(super) sidecar_request_id: u64,
    /// Monotonic per-tab outline settings/view-mode generation bumped whenever the user
    /// explicitly changes view mode, parse mode, or sidecar enablement (B-P8-3-R2-03).
    pub(super) outline_settings_generation: u64,
    /// Verified title-rename ID aliases & deleted-node tombstones persisted in `.outline.toml` (B-R2-01).
    pub(super) link_tracker: OutlineLinkTracker,
    /// True while an async `.outline.toml` save task is in flight for this tab (Phase 8-6-2B A-03).
    pub(super) sidecar_save_in_flight: bool,
    /// Monotonic token bumped every time a sidecar save worker is actually started. A completion
    /// may clear `sidecar_save_in_flight` / consume the coalesce slot ONLY when this token still
    /// matches, so an older completion can never destroy a newer save's state (R1-B04 item 9).
    pub(super) sidecar_save_seq: u64,
    /// Single-slot coalesced latest sidecar save payload waiting for the current in-flight save to succeed.
    pub(super) pending_sidecar_coalesce: Option<(std::path::PathBuf, OutlineSidecarMeta, bool)>,
    /// Phase 8-9-2: the first tree row shown (kept when the tab is switched away and back).
    pub(super) tree_scroll: usize,
}

impl Default for TabOutlineState {
    fn default() -> Self {
        Self {
            view_mode: TabViewMode::Text,
            parse_mode: OutlineParseMode::Auto,
            selected_id: None,
            collapsed: HashSet::new(),
            focus_selected_node: true,
            tree_scroll: 0,
            linked_documents: Vec::new(),
            sidecar_handle: None,
            sidecar_enabled: false,
            sidecar_request_id: 0,
            outline_settings_generation: 0,
            link_tracker: OutlineLinkTracker::default(),
            sidecar_save_in_flight: false,
            sidecar_save_seq: 0,
            pending_sidecar_coalesce: None,
        }
    }
}

impl TabOutlineState {
    pub(super) fn apply_loaded_meta(&mut self, meta: &OutlineSidecarMeta) {
        self.parse_mode = match meta.parse_mode.as_str() {
            "markdown" => OutlineParseMode::MarkdownHeadings,
            "plaintext" => OutlineParseMode::PlainTextHierarchy,
            "disabled" => OutlineParseMode::Disabled,
            _ => OutlineParseMode::Auto,
        };
        self.view_mode = match meta.view_mode.as_str() {
            "outline" => TabViewMode::Outline,
            "markdown_edit" => TabViewMode::MarkdownEdit,
            "markdown_split" => TabViewMode::MarkdownSplit,
            "markdown_preview" => TabViewMode::MarkdownPreview,
            _ => TabViewMode::Text,
        };
        self.selected_id = meta
            .selected_node_id
            .as_deref()
            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
            .map(OutlineNodeId);
        self.collapsed = meta
            .collapsed_node_ids
            .iter()
            .filter_map(|hex| u64::from_str_radix(hex, 16).ok().map(OutlineNodeId))
            .collect();
        self.linked_documents = meta
            .linked_documents
            .iter()
            .filter(|rel| validate_relative_doc_ref(rel).is_ok())
            .cloned()
            .collect();
        // Fail-closed: only load validated acyclic aliases & tombstones; never guess on corruption.
        if let Ok(tracker) =
            OutlineLinkTracker::from_meta_pairs(&meta.node_id_aliases, &meta.deleted_node_ids)
        {
            self.link_tracker = tracker;
        } else {
            self.link_tracker = OutlineLinkTracker::default();
        }
    }
}

pub(super) struct OutlinePaneState {
    pub(super) pane_visible: bool,
    pub(super) pane_width: f32,
    pub(super) resizing: bool,
    pub(super) resize_origin_x: f32,
    pub(super) resize_origin_width: f32,

    pub(super) tree_focus: FocusHandle,
    pub(super) tree: OutlineTree,
    pub(super) parse_request_id: u64,
    pub(super) parse_cancel: Option<Arc<AtomicBool>>,

    pub(super) selected_id: Option<OutlineNodeId>,
    pub(super) collapsed: HashSet<OutlineNodeId>,
    pub(super) scroll_offset: usize,
    pub(super) focus_selected_node: bool,
    pub(super) search_scope: OutlineSearchScope,

    // Inline direct rename using existing PanelTextInput (full OS Japanese IME support).
    pub(super) renaming_id: Option<OutlineNodeId>,
    pub(super) focus_body_after_rename: bool,
    pub(super) rename_input: Entity<PanelTextInput>,
    _rename_sub: Subscription,

    // Left-pane title search input (B-P5-04: connects `search_outline_titles`).
    pub(super) title_search_input: Entity<PanelTextInput>,
    _title_search_sub: Subscription,
    pub(super) title_search_hits: Vec<usize>,
    pub(super) title_search_cursor: usize,
    /// Phase 8-9-2: the hit shown last (for "n / m"), None before stepping.
    pub(super) title_search_shown: Option<usize>,

    // Subtree clipboard for tree-focused Cut/Copy/Paste (isolated from body editor).
    pub(super) clipboard_subtree: Option<(String, u8)>,

    // Drag-and-drop state.
    pub(super) dragging_id: Option<OutlineNodeId>,
    pub(super) drop_target: Option<(OutlineNodeId, DropZone)>,
    pub(super) drop_to_root_end: bool,
    pub(super) hover_expand_id: Option<(OutlineNodeId, Instant)>,
    /// Phase 8-9-2-R1 (P892-IA-01): items this drag opened by hovering, in the order opened.
    /// They close again when the drag is cancelled or refused, and before a drop is applied
    /// (the drop then opens what the moved item needs). Never stored in a tab's state.
    pub(super) drag_expanded: Vec<OutlineNodeId>,

    // Popup context menu overlay (Some(node_id) on a node, None on empty tree/blank space).
    pub(super) context_menu: Option<(Option<OutlineNodeId>, Point<Pixels>)>,
    // Compact "+" add-item popup menu anchored next to the title search bar.
    pub(super) add_menu_open: Option<Point<Pixels>>,
    pub(super) last_click: Option<(OutlineNodeId, Instant)>,

    /// Phase 8-9-2: reads the size of the tree rows area (never scrolled itself: the rows
    /// shown are chosen by `scroll_offset`).
    pub(super) rows_handle: ScrollHandle,
    /// Rows the last frame was drawn for (to draw again when the area's height changed).
    pub(super) rows_used: Rc<Cell<usize>>,
    /// Phase 8-9-2 (D-2): a press on a row that becomes a drag after `DRAG_START_PX`.
    pub(super) press: Option<(OutlineNodeId, Point<Pixels>)>,
    /// Phase 8-9-2: distance from the scrollbar thumb's start to the pointer while dragged.
    pub(super) tree_scrollbar_grab: Option<f32>,
    /// Phase 8-9-2 (D-5): selection waiting for the background parse of an edit.
    pub(super) pending_select: Option<PendingOutlineSelect>,
}

impl OutlinePaneState {
    pub(super) fn new(
        initial_rev: momiji_core::Revision,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) -> Self {
        let rename_input = cx.new(|cx| PanelTextInput::new("ノード名 / Node title...", cx));
        let rename_sub = cx.subscribe_in(
            &rename_input,
            window,
            |shell, _, event: &PanelInputEvent, window, cx| match event {
                PanelInputEvent::Submit => shell.commit_outline_rename(window, cx),
                PanelInputEvent::Cancel => shell.cancel_outline_rename(window, cx),
                PanelInputEvent::Changed | PanelInputEvent::Tab { .. } => {}
            },
        );
        let title_search_input =
            cx.new(|cx| PanelTextInput::new("項目名検索 / Filter titles...", cx));
        let title_search_sub = cx.subscribe_in(
            &title_search_input,
            window,
            |shell, _, event: &PanelInputEvent, window, cx| match event {
                PanelInputEvent::Changed => shell.outline_update_title_search(cx),
                PanelInputEvent::Submit => shell.outline_step_title_search(true, window, cx),
                PanelInputEvent::Cancel => {
                    shell.outline.title_search_input.update(cx, |inp, cx| {
                        inp.set_text("", cx);
                    });
                    shell.outline.title_search_hits.clear();
                    shell.outline.title_search_cursor = 0;
                    shell.outline.title_search_shown = None;
                    shell.outline.tree_focus.focus(window);
                    cx.notify();
                }
                PanelInputEvent::Tab { .. } => {
                    shell.outline.tree_focus.focus(window);
                }
            },
        );
        Self {
            pane_visible: true,
            pane_width: DEFAULT_PANE_WIDTH,
            resizing: false,
            resize_origin_x: 0.0,
            resize_origin_width: DEFAULT_PANE_WIDTH,
            tree_focus: cx.focus_handle(),
            tree: OutlineTree::empty(initial_rev, OutlineConfidence::None),
            parse_request_id: 0,
            parse_cancel: None,
            selected_id: None,
            collapsed: HashSet::new(),
            scroll_offset: 0,
            title_search_shown: None,
            rows_handle: ScrollHandle::new(),
            rows_used: Rc::new(Cell::new(VISIBLE_ROW_WINDOW)),
            press: None,
            tree_scrollbar_grab: None,
            pending_select: None,
            focus_selected_node: true,
            search_scope: OutlineSearchScope::WholeDocument,
            renaming_id: None,
            focus_body_after_rename: false,
            rename_input,
            _rename_sub: rename_sub,
            title_search_input,
            _title_search_sub: title_search_sub,
            title_search_hits: Vec::new(),
            title_search_cursor: 0,
            clipboard_subtree: None,
            dragging_id: None,
            drop_target: None,
            drop_to_root_end: false,
            hover_expand_id: None,
            drag_expanded: Vec::new(),
            context_menu: None,
            add_menu_open: None,
            last_click: None,
        }
    }

    pub(super) fn is_renaming(&self) -> bool {
        self.renaming_id.is_some()
    }

    pub(super) fn focused_rename_input(
        &self,
        window: &Window,
        cx: &gpui::App,
    ) -> Option<Entity<PanelTextInput>> {
        if self.renaming_id.is_some()
            && self
                .rename_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            return Some(self.rename_input.clone());
        }
        if self.pane_visible
            && self
                .title_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            return Some(self.title_search_input.clone());
        }
        None
    }
}

impl Shell {
    pub(super) fn active_view_mode(&self) -> TabViewMode {
        self.tabs
            .get(self.active)
            .map_or(TabViewMode::Text, |t| t.outline.view_mode)
    }

    pub(super) fn active_outline_parse_mode(&self) -> OutlineParseMode {
        self.tabs
            .get(self.active)
            .map_or(OutlineParseMode::Auto, |t| t.outline.parse_mode)
    }

    /// Saves live pane state into the currently active tab's `TabOutlineState`.
    pub(super) fn stash_active_tab_outline_state(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.outline.selected_id = self.outline.selected_id;
            // Phase 8-9-2-R1 (P892-IA-01): what a drag opened for the moment is stored closed.
            let mut collapsed = self.outline.collapsed.clone();
            collapsed.extend(self.outline.drag_expanded.iter().copied());
            tab.outline.collapsed = collapsed;
            tab.outline.focus_selected_node = self.outline.focus_selected_node;
            tab.outline.tree_scroll = self.outline.scroll_offset;
        }
    }

    /// Loads the newly active tab's `TabOutlineState` into the outline pane.
    pub(super) fn restore_active_tab_outline_state(&mut self) {
        if let Some(tab) = self.tabs.get(self.active) {
            self.outline.selected_id = tab.outline.selected_id;
            self.outline.collapsed = tab.outline.collapsed.clone();
            self.outline.focus_selected_node = tab.outline.focus_selected_node;
            // Phase 8-9-2: the tree shows the rows it showed when the tab was left.
            self.outline.scroll_offset = tab.outline.tree_scroll;
            self.outline.pending_select = None;
            self.outline.press = None;
            self.outline.dragging_id = None;
            self.outline.drop_target = None;
            self.outline.drop_to_root_end = false;
            self.outline.hover_expand_id = None;
            self.outline.drag_expanded.clear();
            self.outline.renaming_id = None;
            self.outline.context_menu = None;
            self.outline.title_search_hits.clear();
            self.outline.title_search_cursor = 0;
            self.outline.title_search_shown = None;
        }
    }

    /// Applies a loaded `.outline.toml` sidecar result ONLY when `(ViewId, DocumentId, PathBuf,
    /// sidecar_request_id, outline_settings_generation)` all still match (B-P8-3-R2-03).
    /// Plain body edits do NOT bump `sidecar_request_id` or `outline_settings_generation`, so
    /// safe metadata remains applicable after body edits while Save As, tab close, document
    /// replacement, newer sidecar load/save, view-mode change, or outline-settings change
    /// cleanly discard stale results without mutating body, dirty, Undo/Redo, path, outline
    /// settings, sidecar handle, or notices.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_loaded_sidecar_checked(
        &mut self,
        view: crate::ViewId,
        expected_doc_id: crate::DocumentId,
        expected_path: &std::path::Path,
        expected_request_id: u64,
        expected_settings_gen: u64,
        result: OutlineSidecarLoadResult,
        handle: Option<OutlineSidecarHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab_index) = self.tabs.iter().position(|t| t.view == view) else {
            return false;
        };
        let (current_doc_id, current_path) = {
            let app = &self.editor.read(cx).app;
            (
                app.view_state(view).ok().map(|st| st.document),
                app.document_path(view).ok().flatten(),
            )
        };
        if current_doc_id != Some(expected_doc_id) {
            return false;
        }
        if current_path.as_deref() != Some(expected_path) {
            return false;
        }
        let tab = &self.tabs[tab_index];
        if tab.outline.sidecar_request_id != expected_request_id
            || tab.outline.outline_settings_generation != expected_settings_gen
        {
            return false;
        }
        self.apply_loaded_sidecar_to_tab(tab_index, result, handle, window, cx);
        true
    }

    /// Spawns an asynchronous background `.outline.toml` load bound strictly to the tab's current
    /// `(ViewId, DocumentId, PathBuf, sidecar_request_id, outline_settings_generation)` token
    /// (B-P8-3-R1-05 / B-P8-3-R2-03). Never blocks opening or editing the document body.
    pub(super) fn spawn_async_sidecar_load(
        &mut self,
        view: crate::ViewId,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(expected_doc_id) = self
            .editor
            .read(cx)
            .app
            .view_state(view)
            .ok()
            .map(|st| st.document)
        else {
            return;
        };
        let Some(tab) = self.tabs.iter_mut().find(|t| t.view == view) else {
            return;
        };
        tab.outline.sidecar_request_id = tab.outline.sidecar_request_id.wrapping_add(1);
        let req_id = tab.outline.sidecar_request_id;
        let settings_gen = tab.outline.outline_settings_generation;
        let sc_path = path.clone();
        let sc_bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |sc_weak, sc_cx| {
            let (sc_tx, sc_rx) = std::sync::mpsc::channel();
            let spawn_tx = sc_tx.clone();
            let load_path = sc_path.clone();
            let load_task = move || {
                #[cfg(feature = "gui-test")]
                crate::mount_runtime::io_stall_gates::wait_sidecar_if_held(&load_path);
                let _ = sc_tx.send(
                    momiji_storage::outline_meta::load_outline_sidecar_with_handle(&load_path),
                );
            };
            if crate::mount_runtime::spawn_dedicated_blocking_io(load_task).is_err() {
                let _ = spawn_tx.send((
                    momiji_storage::outline_meta::OutlineSidecarLoadResult::Refused(
                        "sidecar load worker could not start".to_owned(),
                    ),
                    None,
                ));
            }
            let (sc_res, sc_handle) = loop {
                match sc_rx.try_recv() {
                    Ok(v) => break v,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        sc_bg.timer(std::time::Duration::from_millis(15)).await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        break (
                            momiji_storage::outline_meta::OutlineSidecarLoadResult::Refused(
                                "sidecar load worker disconnected".to_owned(),
                            ),
                            None,
                        );
                    }
                }
            };
            let _ = sc_weak.update_in(sc_cx, |shell, win, cx| {
                let _ = shell.apply_loaded_sidecar_checked(
                    view,
                    expected_doc_id,
                    &path,
                    req_id,
                    settings_gen,
                    sc_res,
                    sc_handle,
                    win,
                    cx,
                );
            });
        })
        .detach();
    }

    /// Applies a loaded `.outline.toml` sidecar result and open-time baseline handle to `tab_index`.
    pub(super) fn apply_loaded_sidecar_to_tab(
        &mut self,
        tab_index: usize,
        result: OutlineSidecarLoadResult,
        handle: Option<OutlineSidecarHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        tab.outline.sidecar_handle = handle;
        match result {
            OutlineSidecarLoadResult::Loaded(meta) => {
                tab.outline.apply_loaded_meta(&meta);
                tab.outline.sidecar_enabled = true;
                let is_outline = tab.outline.view_mode == TabViewMode::Outline;
                if tab_index == self.active {
                    self.restore_active_tab_outline_state();
                    if is_outline {
                        self.outline.pane_visible = true;
                        self.schedule_outline_reparse(window, cx);
                    }
                }
            }
            OutlineSidecarLoadResult::Missing => {
                tab.outline.sidecar_enabled = false;
            }
            OutlineSidecarLoadResult::Corrupted(reason) => {
                tab.outline.sidecar_enabled = false;
                let msg = if self.language == Language::Japanese {
                    format!(
                        ".outline.toml が破損しているため無視しました（本文は正常に開いています）: {reason}"
                    )
                } else {
                    format!(
                        "Ignored corrupted .outline.toml (document body opened safely): {reason}"
                    )
                };
                self.notice = Some(msg.into());
            }
            OutlineSidecarLoadResult::Refused(reason) => {
                tab.outline.sidecar_enabled = false;
                let msg = if self.language == Language::Japanese {
                    format!(
                        ".outline.toml の読込を安全のため拒否しました（本文は正常に開いています）: {reason}"
                    )
                } else {
                    format!("Refused unsafe .outline.toml (document body opened safely): {reason}")
                };
                self.notice = Some(msg.into());
            }
        }
        cx.notify();
    }

    /// Switches the active tab's view mode without mutating document content, dirty flag,
    /// Undo/Redo history, encoding, BOM, line endings, or bookmarks.
    /// Phase 8-9-1 D3: a view switch the user asked for (button, menu, key). Refused, with
    /// nothing changed, while text is being composed in any input (the marked text would be
    /// hidden, or dropped with the outline rename field); the user commits or cancels first.
    /// Switches the program makes itself (a file's initial mode, session restore) use
    /// `apply_tab_view_mode`.
    pub(super) fn set_tab_view_mode(
        &mut self,
        mode: TabViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.view_switch_refused(mode, cx) {
            return;
        }
        // Phase 8-9-2-R1 (P892-IA-01): leaving the outline view ends a drag of its tree (the
        // pane's release and move listeners are no longer drawn).
        if mode != TabViewMode::Outline && self.outline.dragging_id.is_some() {
            self.cancel_outline_drag(cx);
        }
        self.apply_tab_view_mode(mode, window, cx);
    }

    /// Phase 8-9-1 D3: whether a user switch to `mode` must be refused now (notice set).
    pub(super) fn view_switch_refused(
        &mut self,
        mode: TabViewMode,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.active_view_mode() == mode || !self.any_ime_composing(cx) {
            return false;
        }
        self.notice = Some(gpui::SharedString::from(self.t(
            "日本語入力の変換中は表示を切り替えられません（変換を確定または取り消してください）",
            "Finish or cancel the IME composition before switching the view",
        )));
        cx.notify();
        true
    }

    pub(super) fn apply_tab_view_mode(
        &mut self,
        mode: TabViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.get(self.active)
            && tab.large_file.is_some()
            && mode != TabViewMode::Text
        {
            self.notice = Some(gpui::SharedString::from(self.t(
                "大容量閲覧モード（読み取り専用）のため、全文展開を伴うアウトライン／Markdown モード切替は制限されています",
                "Outline/Markdown mode switching is restricted in Read-Only Large File View to prevent full-file expansion",
            )));
            cx.notify();
            return;
        }
        if let Some(tab) = self.tabs.get_mut(self.active) {
            if tab.outline.view_mode != TabViewMode::MarkdownPreview
                && mode == TabViewMode::MarkdownPreview
            {
                tab.markdown.last_non_preview_mode = tab.outline.view_mode;
            }
            tab.outline.view_mode = mode;
            tab.outline.outline_settings_generation =
                tab.outline.outline_settings_generation.wrapping_add(1);
            tab.markdown.mode_explicitly_set = true;
        }
        self.outline.context_menu = None;
        if mode == TabViewMode::Outline {
            self.outline.pane_visible = true;
            self.schedule_outline_reparse(window, cx);
            self.sync_editor_focus_range(cx);
        } else {
            self.cancel_outline_rename(window, cx);
            self.outline.search_scope = OutlineSearchScope::WholeDocument;
            self.editor
                .update(cx, |editor, cx| editor.set_focus_range(None, cx));
        }
        if matches!(
            mode,
            TabViewMode::MarkdownSplit | TabViewMode::MarkdownPreview
        ) {
            self.schedule_markdown_parse_immediate(cx);
            self.sync_preview_from_editor(cx);
        } else if let Some(tab) = self.tabs.get_mut(self.active) {
            // Phase 8-9-1: the preview is hidden; a parse still waiting or running for it is
            // dropped (the result could no longer be shown). Showing it again parses anew.
            tab.markdown
                .cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
            tab.markdown.pending_rev = None;
        }
        self.toolbar_overflow_open = false;
        if mode == TabViewMode::MarkdownPreview {
            self.markdown_cfg.preview_focus.focus(window);
        } else if mode != TabViewMode::Outline {
            self.editor.read(cx).focus.focus(window);
        }
        // Phase 8-9-1-R1 (P891-IA-04): bounds the parse results of hidden previews.
        self.update_hidden_previews(cx);
        self.apply_style(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_outline_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = if self.active_view_mode() == TabViewMode::Outline {
            TabViewMode::Text
        } else {
            TabViewMode::Outline
        };
        self.set_tab_view_mode(next, window, cx);
    }

    pub(super) fn toggle_outline_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_view_mode() != TabViewMode::Outline {
            self.set_tab_view_mode(TabViewMode::Outline, window, cx);
            return;
        }
        self.outline.pane_visible = !self.outline.pane_visible;
        if !self.outline.pane_visible {
            // Phase 8-9-2-R1 (P892-IA-01): hiding the pane ends a drag of its tree.
            if self.outline.dragging_id.is_some() || self.outline.press.is_some() {
                self.cancel_outline_drag(cx);
            }
            self.cancel_outline_rename(window, cx);
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    pub(super) fn set_outline_parse_mode(
        &mut self,
        mode: OutlineParseMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.outline.parse_mode = mode;
            tab.outline.outline_settings_generation =
                tab.outline.outline_settings_generation.wrapping_add(1);
        }
        self.schedule_outline_reparse(window, cx);
        cx.notify();
    }

    /// Triggers an asynchronous background outline parse for the active document.
    /// Cancels any previous in-flight parse, discards stale revision results, and
    /// avoids disrupting active IME composition.
    pub(super) fn schedule_outline_reparse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_view_mode() != TabViewMode::Outline {
            return;
        }
        // Do not disturb active IME composition in the body editor.
        let ime_composing = self
            .editor
            .read(cx)
            .app
            .ime_state(self.editor.read(cx).view)
            .is_ok_and(|ime| ime.marked.is_some());
        if ime_composing {
            return;
        }

        if let Some(prev) = self.outline.parse_cancel.take() {
            prev.store(true, Ordering::Release);
        }
        self.outline.parse_request_id = self.outline.parse_request_id.wrapping_add(1);
        let req_id = self.outline.parse_request_id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.outline.parse_cancel = Some(Arc::clone(&cancel));

        let parse_mode = self.active_outline_parse_mode();
        let (snapshot, file_type, view_id) = {
            let ed = self.editor.read(cx);
            let Ok(snap) = ed.app.snapshot(ed.view) else {
                return;
            };
            let ft = ed
                .app
                .file_type(ed.view)
                .unwrap_or(momiji_core::FileType::PlainText);
            (snap, ft, ed.view)
        };
        let expected_rev = snapshot.revision();

        // Fast path for small documents (< 64 KiB) to avoid extra frame lag on direct tree edits.
        if snapshot.byte_len() < 64 * 1024 {
            let tree = parse_outline_with_control(&snapshot, file_type, parse_mode, None)
                .with_implicit_root(&snapshot);
            let follow_up = self.apply_parsed_outline(req_id, view_id, expected_rev, tree, cx);
            self.run_outline_follow_up(follow_up, window, cx);
            return;
        }

        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let tree = background
                .spawn(async move {
                    parse_outline_with_control(&snapshot, file_type, parse_mode, Some(&cancel))
                        .with_implicit_root(&snapshot)
                })
                .await;
            if tree.cancelled {
                return;
            }
            let _ = weak.update_in(cx, |shell, window, cx| {
                let follow_up = shell.apply_parsed_outline(req_id, view_id, expected_rev, tree, cx);
                shell.run_outline_follow_up(follow_up, window, cx);
            });
        })
        .detach();
    }

    fn apply_parsed_outline(
        &mut self,
        req_id: u64,
        view_id: crate::ViewId,
        expected_rev: momiji_core::Revision,
        tree: OutlineTree,
        cx: &mut Context<Self>,
    ) -> Option<(OutlineNodeId, AfterSelect)> {
        if req_id != self.outline.parse_request_id {
            return None;
        }
        let (current_view, current_rev, caret_pos, is_composing) = {
            let ed = self.editor.read(cx);
            let rev = ed.app.snapshot(ed.view).ok().map(|s| s.revision());
            let caret = ed
                .app
                .view_state(ed.view)
                .ok()
                .and_then(|st| st.selections.first().map(|s| s.head));
            (ed.view, rev, caret, ed.composing())
        };
        if current_view != view_id || current_rev != Some(expected_rev) {
            return None;
        }
        // Phase 8-9-2 (D-5): a selection waiting for exactly this revision.
        let pending = self
            .outline
            .pending_select
            .take()
            .filter(|p| p.revision == expected_rev);
        // Phase 8-9-2-R1 (P892-IA-01): a tree that changed under a drag (another revision, items
        // added or gone) ends the drag; what it opened closes again first, on the ids it opened.
        if self.outline.dragging_id.is_some() {
            let same = self.outline.tree.nodes.len() == tree.nodes.len()
                && self
                    .outline
                    .tree
                    .nodes
                    .iter()
                    .zip(&tree.nodes)
                    .all(|(a, b)| a.id == b.id && a.parent == b.parent);
            if !same {
                self.cancel_outline_drag(cx);
            }
        }
        // B-R2-01: Strictly reconcile old_tree -> new_tree BEFORE updating UI selection.
        // Only provable single-node title renames (same node count & identical hierarchy)
        // record verified ID aliases (+ descendants). Deletions are tombstoned and NEVER
        // guessed via caret or first-node fallback.
        let old_tree = self.outline.tree.clone();
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.outline.link_tracker.reconcile_trees(&old_tree, &tree);
        }

        // Preserve UI selection: prefer verified rename alias first, otherwise keep UI cursor
        // on caret/first node WITHOUT recording any alias (strictly decoupled from link identity).
        if let Some(sel) = self.outline.selected_id
            && tree.find_by_id(sel).is_none()
        {
            let verified_renamed_id = self
                .tabs
                .get(self.active)
                .and_then(|t| t.outline.link_tracker.aliases.get(&sel).copied())
                .filter(|id| tree.find_by_id(*id).is_some());
            if let Some(new_id) = verified_renamed_id {
                if self.outline.collapsed.remove(&sel) {
                    self.outline.collapsed.insert(new_id);
                }
                self.outline.selected_id = Some(new_id);
            } else {
                self.outline.selected_id = caret_pos
                    .and_then(|pos| tree.node_at_byte(pos))
                    .and_then(|idx| tree.nodes.get(idx))
                    .map(|n| n.id)
                    .or_else(|| tree.nodes.first().map(|n| n.id));
            }
        } else if self.outline.selected_id.is_none() {
            self.outline.selected_id = tree.nodes.first().map(|n| n.id);
        }
        // Prune collapsed IDs that no longer exist.
        let valid_ids: HashSet<OutlineNodeId> = tree.nodes.iter().map(|n| n.id).collect();
        self.outline.collapsed.retain(|id| valid_ids.contains(id));
        self.outline.tree = tree;
        let follow_up = pending.and_then(|p| {
            let idx = self.outline.tree.node_at_byte(p.byte)?;
            let id = self.outline.tree.nodes[idx].id;
            self.outline.selected_id = Some(id);
            self.reveal_outline_node(idx);
            self.stash_active_tab_outline_state();
            Some((id, p.then))
        });
        // Protect active IME composition: never disturb focus_range/selection while marked text
        // is uncommitted; focus_range dynamically tracks edits in Editor and re-syncs on commit.
        if !is_composing {
            self.sync_editor_focus_range(cx);
        }
        cx.notify();
        follow_up
    }

    /// Phase 8-9-2 (D-5): what a structure edit asked to do once its item is selected.
    fn run_outline_follow_up(
        &mut self,
        follow_up: Option<(OutlineNodeId, AfterSelect)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match follow_up {
            Some((id, AfterSelect::FocusBody)) => self.select_outline_node(id, true, window, cx),
            Some((id, AfterSelect::Rename)) => self.start_outline_rename(id, window, cx),
            _ => {}
        }
    }

    /// Phase 8-9-2: after a structure edit, does `then` with the new item now when the tree was
    /// parsed at once, or when the background parse of this revision arrives.
    fn after_outline_edit(
        &mut self,
        then: AfterSelect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(p) = self.outline.pending_select.as_mut() {
            p.then = then;
        } else if let Some(id) = self.outline.selected_id {
            self.run_outline_follow_up(Some((id, then)), window, cx);
        }
    }

    /// Computes the Nami2000-style per-node editable range on the single shared `Document`:
    /// - Line 0: the selected node's title (`title_range.start..`, hiding structural markers like `# `)
    /// - Line 1+: the selected node's own body (`..body_range.end`)
    /// - Excludes child/descendant nodes and all other nodes.
    ///
    /// Stops right before a single trailing line terminator (`\r\n` / `\n` / `\r`) using
    /// 1-byte-at-a-time UTF-8-safe lookback so adjacent nodes are never rendered or reachable
    /// by Delete/Enter.
    pub(super) fn compute_focus_byte_range(
        &self,
        cx: &gpui::App,
    ) -> Option<std::ops::Range<BytePos>> {
        if self.active_view_mode() != TabViewMode::Outline || !self.outline.focus_selected_node {
            return None;
        }
        let sel_id = self.outline.selected_id?;
        let idx = self.outline.tree.find_by_id(sel_id)?;
        let node = &self.outline.tree.nodes[idx];
        let ed = self.editor.read(cx);
        let snap = ed.app.snapshot(ed.view).ok()?;
        let start = BytePos(node.title_range.start.0.min(snap.byte_len()));
        let mut end = BytePos(node.body_range.end.0.min(snap.byte_len()).max(start.0));
        if end.0 > start.0 {
            let one_back = BytePos(end.0 - 1);
            if let Ok(ch) = snap.text(one_back..end) {
                if ch == "\n" {
                    end = one_back;
                    if end.0 > start.0 {
                        let cr_back = BytePos(end.0 - 1);
                        if snap.text(cr_back..end).is_ok_and(|c| c == "\r") {
                            end = cr_back;
                        }
                    }
                } else if ch == "\r" {
                    end = one_back;
                }
            }
        }
        Some(start..end)
    }

    /// Synchronizes the shared `Editor`'s active focus projection with the current outline state.
    pub(super) fn sync_editor_focus_range(&mut self, cx: &mut Context<Self>) {
        if self.active_view_mode() == TabViewMode::Outline && self.outline.focus_selected_node {
            let range = self.compute_focus_byte_range(cx);
            self.editor
                .update(cx, |editor, cx| editor.set_focus_range(range, cx));
        } else {
            self.editor
                .update(cx, |editor, cx| editor.set_focus_range(None, cx));
        }
    }

    /// Toggles or sets Nami2000-style per-node body view vs. full-document view in Outline mode.
    pub(super) fn set_outline_focus_selected_node(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        self.outline.focus_selected_node = enabled;
        self.stash_active_tab_outline_state();
        self.sync_editor_focus_range(cx);
        cx.notify();
    }

    /// Synchronizes outline tree selection with the current body caret position.
    pub(super) fn sync_outline_to_body_caret(&mut self, cx: &mut Context<Self>) {
        if self.active_view_mode() != TabViewMode::Outline || self.outline.tree.is_empty() {
            return;
        }
        let caret = self
            .editor
            .read(cx)
            .app
            .view_state(self.editor.read(cx).view)
            .ok()
            .and_then(|st| st.selections.first().map(|s| s.head));
        if let Some(pos) = caret
            && let Some(idx) = self.outline.tree.node_at_byte(pos)
        {
            self.outline.selected_id = Some(self.outline.tree.nodes[idx].id);
        }
    }

    /// Selects a node in the outline tree and moves the shared body editor viewport/caret to it.
    pub(super) fn select_outline_node(
        &mut self,
        node_id: OutlineNodeId,
        focus_body: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.outline.tree.find_by_id(node_id) else {
            return;
        };
        let node = &self.outline.tree.nodes[idx];
        let target_pos = if self.outline.focus_selected_node {
            node.title_range.start
        } else {
            node.heading_range.start
        };
        self.outline.selected_id = Some(node_id);
        self.outline.context_menu = None;
        self.outline.add_menu_open = None;
        self.stash_active_tab_outline_state();
        self.sync_editor_focus_range(cx);
        self.editor.update(cx, |editor, cx| {
            let _ = editor.app.dispatch(
                editor.view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![Selection::caret(target_pos)]),
            );
            let _ = editor.app.set_viewport(editor.view, target_pos);
            cx.notify();
        });
        if focus_body {
            self.focus_editor(window, cx);
        } else {
            self.outline.tree_focus.focus(window);
        }
        cx.notify();
    }

    pub(super) fn toggle_outline_collapse(
        &mut self,
        node_id: OutlineNodeId,
        cx: &mut Context<Self>,
    ) {
        if !self.outline.collapsed.remove(&node_id) {
            self.outline.collapsed.insert(node_id);
        }
        // Phase 8-9-2-R1 (P892-IA-01): the user's own choice is kept when a drag ends.
        self.outline.drag_expanded.retain(|id| *id != node_id);
        cx.notify();
    }

    /// Phase 8-10-1 (P892R1-IA-01): of what a drag opened, only the items whose expand state
    /// the user sets here stay as they are when the drag ends; the rest still closes.
    pub(super) fn expand_all_outline(
        &mut self,
        root_id: Option<OutlineNodeId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = root_id {
            if let Some(idx) = self.outline.tree.find_by_id(id) {
                let mut stack = vec![idx];
                while let Some(i) = stack.pop() {
                    let node_id = self.outline.tree.nodes[i].id;
                    self.outline.collapsed.remove(&node_id);
                    self.outline.drag_expanded.retain(|id| *id != node_id);
                    stack.extend_from_slice(&self.outline.tree.nodes[i].children);
                }
            }
        } else {
            self.outline.collapsed.clear();
            self.outline.drag_expanded.clear();
        }
        self.outline.context_menu = None;
        cx.notify();
    }

    pub(super) fn collapse_all_outline(
        &mut self,
        root_id: Option<OutlineNodeId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = root_id {
            if let Some(idx) = self.outline.tree.find_by_id(id) {
                let mut stack = vec![idx];
                while let Some(i) = stack.pop() {
                    let node = &self.outline.tree.nodes[i];
                    let node_id = node.id;
                    if !node.children.is_empty() {
                        self.outline.collapsed.insert(node_id);
                    }
                    self.outline.drag_expanded.retain(|id| *id != node_id);
                    stack.extend_from_slice(&node.children);
                }
            }
        } else {
            for node in &self.outline.tree.nodes {
                if !node.children.is_empty() {
                    self.outline.collapsed.insert(node.id);
                }
            }
            self.outline.drag_expanded.clear();
        }
        self.outline.context_menu = None;
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Inline direct rename (PanelTextInput reuse — full OS Japanese IME)
    // -----------------------------------------------------------------------

    pub(super) fn start_outline_rename(
        &mut self,
        node_id: OutlineNodeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.outline.tree.find_by_id(node_id) else {
            return;
        };
        let current_title = self.outline.tree.nodes[idx].title.clone();
        self.outline.selected_id = Some(node_id);
        self.outline.renaming_id = Some(node_id);
        self.outline.context_menu = None;
        self.outline.rename_input.update(cx, |inp, cx| {
            inp.set_text(&current_title, cx);
            inp.select_all_action(cx);
        });
        self.outline
            .rename_input
            .read(cx)
            .focus_handle(cx)
            .focus(window);
        cx.notify();
    }

    pub(super) fn commit_outline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(node_id) = self.outline.renaming_id.take() else {
            return;
        };
        let focus_body = std::mem::take(&mut self.outline.focus_body_after_rename);
        let new_title = self.outline.rename_input.read(cx).text();
        let Some(idx) = self.outline.tree.find_by_id(node_id) else {
            self.outline.tree_focus.focus(window);
            cx.notify();
            return;
        };
        let res = self.apply_outline_edit(window, cx, |snap, tree| {
            plan_rename_node(snap, tree, idx, &new_title)
        });
        if let Err(err) = res {
            self.report_outline_error(err, cx);
            self.outline.tree_focus.focus(window);
        } else if focus_body {
            // Phase 8-9-2 (D-5): the renamed item (its id changes with its title), once selected.
            if self.outline.pending_select.is_none() && self.outline.selected_id.is_none() {
                self.focus_editor(window, cx);
            } else {
                self.after_outline_edit(AfterSelect::FocusBody, window, cx);
            }
        } else {
            self.outline.tree_focus.focus(window);
        }
        cx.notify();
    }

    pub(super) fn cancel_outline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.outline.focus_body_after_rename = false;
        if self.outline.renaming_id.take().is_some() {
            self.outline.tree_focus.focus(window);
            cx.notify();
        }
    }

    // -----------------------------------------------------------------------
    // Atomic outline structural edits (all applied to the shared Document)
    // -----------------------------------------------------------------------

    fn apply_outline_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        planner: impl FnOnce(
            &momiji_core::Snapshot,
            &OutlineTree,
        ) -> Result<momiji_core::outline::PlannedOutlineEdit, OutlineError>,
    ) -> Result<usize, OutlineError> {
        // Phase 8-9-2-R1 (P892-IA-01): a structure edit made during a drag (by a key) ends the
        // drag first, so what the drag opened closes on the ids it opened. A drop itself has
        // already ended its drag (`finish_outline_drag`).
        if self.outline.dragging_id.is_some() {
            self.cancel_outline_drag(cx);
        }
        let (snap, base_rev) = {
            let ed = self.editor.read(cx);
            let s = ed
                .app
                .snapshot(ed.view)
                .map_err(|e| OutlineError::Internal(e.to_string()))?;
            let r = s.revision();
            (s, r)
        };
        let planned = planner(&snap, &self.outline.tree)?;
        let affected = planned.affected_nodes;
        let byte_hint = planned.target_byte_hint;
        let applied = self.editor.update(cx, |editor, cx| {
            let res =
                editor
                    .app
                    .apply_checked_transaction(editor.view, base_rev, planned.transaction);
            if res.is_ok() {
                cx.notify();
            }
            res
        });
        match applied {
            Ok(_) => {
                // Immediately refresh tree so subsequent operations see up-to-date structure.
                let parse_mode = self.active_outline_parse_mode();
                let (new_snap, file_type, view_id) = {
                    let ed = self.editor.read(cx);
                    (
                        ed.app.snapshot(ed.view).ok(),
                        ed.app
                            .file_type(ed.view)
                            .unwrap_or(momiji_core::FileType::PlainText),
                        ed.view,
                    )
                };
                if let Some(ns) = new_snap {
                    if ns.byte_len() < 64 * 1024 {
                        let req_id = self.outline.parse_request_id.wrapping_add(1);
                        self.outline.parse_request_id = req_id;
                        let tree = parse_outline_with_control(&ns, file_type, parse_mode, None)
                            .with_implicit_root(&ns);
                        // NB-P5-01: Track the operated node via post-edit byte hint so
                        // rename/move/promote/demote/duplicate never mis-select another item.
                        let selected = byte_hint
                            .and_then(|hint| tree.node_at_byte(hint))
                            .map(|idx| tree.nodes[idx].id);
                        if let Some(id) = selected {
                            self.outline.selected_id = Some(id);
                        }
                        self.outline.pending_select = None;
                        let _ = self.apply_parsed_outline(req_id, view_id, ns.revision(), tree, cx);
                        // Phase 8-9-2: the operated item is shown (its new parent expanded).
                        if let Some(idx) = selected.and_then(|id| self.outline.tree.find_by_id(id))
                        {
                            self.reveal_outline_node(idx);
                        }
                        self.stash_active_tab_outline_state();
                    } else {
                        // Phase 8-9-2 (D-5): the tree is parsed in the background; the item is
                        // selected when the result of this revision arrives (any other result
                        // drops it).
                        self.outline.pending_select = byte_hint.map(|byte| PendingOutlineSelect {
                            revision: ns.revision(),
                            byte,
                            then: AfterSelect::Nothing,
                        });
                        self.schedule_outline_reparse(window, cx);
                    }
                }
                Ok(affected)
            }
            Err(err) => Err(OutlineError::Internal(err.to_string())),
        }
    }

    fn report_outline_error(&mut self, err: OutlineError, cx: &mut Context<Self>) {
        let msg = match err {
            OutlineError::CyclicMove => self.t(
                "自身または子孫ノードへの移動は循環構造になるため拒否しました",
                "Refused cyclic move into self or descendant",
            ),
            OutlineError::CannotPromote => self.t(
                "すでに最上位階層のため昇格できません",
                "Node is already at top level",
            ),
            OutlineError::CannotDemote => self.t(
                "最大階層（レベル6）のため降格できません",
                "Node is already at maximum depth (level 6)",
            ),
            OutlineError::LevelOverflow => self.t(
                "子孫を含む階層が最大深さ（レベル6）を超えるため操作を拒否しました（構造と本文は変更されていません）",
                "Operation refused: subtree would exceed maximum depth (level 6); document unchanged",
            ),
            OutlineError::IncompatibleFormat => self.t(
                "互換性のないアウトライン形式のため操作を拒否しました",
                "Operation refused: incompatible outline format",
            ),
            OutlineError::NoAdjacentSibling => self.t(
                "移動可能な隣接兄弟ノードがありません",
                "No adjacent sibling to swap with",
            ),
            OutlineError::StaleRevision => self.t(
                "文書が更新されたため操作を中止しました（再解析後に再実行してください）",
                "Operation cancelled: outline tree was stale",
            ),
            OutlineError::EmptyTitle => self.t(
                "ノードタイトルを空にすることはできません",
                "Node title cannot be empty",
            ),
            _ => self.t("アウトライン操作に失敗しました", "Outline operation failed"),
        };
        self.notice = Some(msg.into());
        cx.notify();
    }

    pub(super) fn outline_add_sibling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.outline.add_menu_open = None;
        let target_idx = self
            .outline
            .selected_id
            .and_then(|id| self.outline.tree.find_by_id(id));
        // Phase 8-9-2 (D-6): the plain-text formats do not read an empty title as an item, so
        // their new item gets a placeholder title that is renamed at once.
        let placeholder = self.outline_placeholder_title();
        let result = self.apply_outline_edit(window, cx, |snap, tree| match &placeholder {
            Some(title) => plan_add_sibling(snap, tree, target_idx, title),
            None => plan_add_blank_sibling(snap, tree, target_idx),
        });
        match result {
            // Nami2000-style: select the newly added item and focus line 0 of the right
            // editor immediately so the user can type the title and press Enter for body
            // (Phase 8-9-2, D-5: once the new item is the selected one).
            Ok(_) => {
                let then = if placeholder.is_some() {
                    AfterSelect::Rename
                } else {
                    AfterSelect::FocusBody
                };
                self.after_outline_edit(then, window, cx);
            }
            Err(e) => self.report_outline_error(e, cx),
        }
    }

    pub(super) fn outline_add_child(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.outline.add_menu_open = None;
        let Some(parent_id) = self.outline.selected_id else {
            self.outline_add_sibling(window, cx);
            return;
        };
        let Some(parent_idx) = self.outline.tree.find_by_id(parent_id) else {
            self.outline_add_sibling(window, cx);
            return;
        };
        // Ensure parent is expanded so the new child is immediately visible.
        self.outline.collapsed.remove(&parent_id);
        let placeholder = self.outline_placeholder_title();
        let result = self.apply_outline_edit(window, cx, |snap, tree| match &placeholder {
            Some(title) => plan_add_child(snap, tree, parent_idx, title),
            None => plan_add_blank_child(snap, tree, parent_idx),
        });
        match result {
            Ok(_) => {
                let then = if placeholder.is_some() {
                    AfterSelect::Rename
                } else {
                    AfterSelect::FocusBody
                };
                self.after_outline_edit(then, window, cx);
            }
            Err(e) => self.report_outline_error(e, cx),
        }
    }

    /// Phase 8-9-2 (D-6): the title of a new item of a plain-text outline (`.`, ■, `1.`), whose
    /// headings need a title; None for Markdown and documents without items (`# ` is read).
    fn outline_placeholder_title(&self) -> Option<String> {
        use momiji_core::outline::OutlineFormat;
        matches!(
            self.outline.tree.format,
            OutlineFormat::PlainTextDot
                | OutlineFormat::PlainTextSymbol
                | OutlineFormat::PlainTextNumbered
        )
        .then(|| self.t("新しい項目", "New item").to_owned())
    }

    pub(super) fn outline_move_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.outline.selected_id else {
            return;
        };
        let Some(idx) = self.outline.tree.find_by_id(id) else {
            return;
        };
        // Phase 8-9-2: the moved item is selected by the plan's position (the id from before the
        // move can name the other sibling when two siblings have the same title).
        if let Err(e) = self.apply_outline_edit(window, cx, |s, t| plan_move_up(s, t, idx)) {
            self.report_outline_error(e, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn outline_move_down(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.outline.selected_id else {
            return;
        };
        let Some(idx) = self.outline.tree.find_by_id(id) else {
            return;
        };
        if let Err(e) = self.apply_outline_edit(window, cx, |s, t| plan_move_down(s, t, idx)) {
            self.report_outline_error(e, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn outline_promote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.outline.selected_id else {
            return;
        };
        let Some(idx) = self.outline.tree.find_by_id(id) else {
            return;
        };
        if let Err(e) = self.apply_outline_edit(window, cx, |s, t| plan_promote_node(s, t, idx)) {
            self.report_outline_error(e, cx);
        }
    }

    pub(super) fn outline_demote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.outline.selected_id else {
            return;
        };
        let Some(idx) = self.outline.tree.find_by_id(id) else {
            return;
        };
        if let Err(e) = self.apply_outline_edit(window, cx, |s, t| plan_demote_node(s, t, idx)) {
            self.report_outline_error(e, cx);
        }
    }

    pub(super) fn outline_delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.outline.selected_id else {
            return;
        };
        let Some(idx) = self.outline.tree.find_by_id(id) else {
            return;
        };
        match self.apply_outline_edit(window, cx, |s, t| plan_delete_node(s, t, idx)) {
            Ok(affected) => {
                let japanese = self.language == Language::Japanese;
                let undo = super::function_keys::undo_hint(japanese, cx);
                let msg = if japanese {
                    format!(
                        "ノード {affected} 件（子孫・本文含む）を削除しました（{undo} で復元可能）"
                    )
                } else {
                    format!(
                        "Deleted {affected} node(s) including descendants/body ({undo} to undo)"
                    )
                };
                self.notice = Some(msg.into());
                cx.notify();
            }
            Err(e) => self.report_outline_error(e, cx),
        }
    }

    pub(super) fn outline_duplicate_selected(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.outline.selected_id else {
            return;
        };
        let Some(idx) = self.outline.tree.find_by_id(id) else {
            return;
        };
        if let Err(e) = self.apply_outline_edit(window, cx, |s, t| plan_duplicate_node(s, t, idx)) {
            self.report_outline_error(e, cx);
        }
    }

    pub(super) fn outline_copy_selected(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.outline.selected_id else {
            return;
        };
        let Some(idx) = self.outline.tree.find_by_id(id) else {
            return;
        };
        let Ok(snap) = self.editor.read(cx).app.snapshot(self.editor.read(cx).view) else {
            return;
        };
        if let Ok((text, level)) = extract_subtree_text(&snap, &self.outline.tree, idx) {
            self.outline.clipboard_subtree = Some((text.clone(), level));
            crate::native::clipboard::write(cx, ClipboardItem::new_string(text));
            self.notice = Some(
                self.t("サブツリーをコピーしました", "Copied outline subtree")
                    .into(),
            );
            cx.notify();
        }
    }

    pub(super) fn outline_cut_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.outline_copy_selected(cx);
        self.outline_delete_selected(window, cx);
    }

    pub(super) fn outline_paste(
        &mut self,
        as_child: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (text, src_level) = if let Some(ref clip) = self.outline.clipboard_subtree {
            clip.clone()
        } else if let Some(sys) = crate::native::clipboard::read(cx).and_then(|c| c.text()) {
            (sys, 1)
        } else {
            return;
        };
        let target_idx = self
            .outline
            .selected_id
            .and_then(|id| self.outline.tree.find_by_id(id));
        if let Err(e) = self.apply_outline_edit(window, cx, |s, t| {
            plan_paste_subtree(s, t, target_idx, as_child, &text, src_level)
        }) {
            self.report_outline_error(e, cx);
        }
    }

    /// Computes a stable document key for node links across open tabs (§5.2).
    /// When multiple tabs share the same file name in different folders (e.g. `dirA/notes.md`
    /// and `dirB/notes.md`), disambiguates them using parent directory components (or view ID
    /// for untitled duplicates) so links target the exact document unambiguously.
    pub(super) fn outline_doc_key_for_tab(&self, tab_idx: usize, cx: &gpui::App) -> String {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return "untitled".to_owned();
        };
        let label = tab.label.to_string();
        let duplicate_label = self
            .tabs
            .iter()
            .filter(|t| t.label.as_ref() == label.as_str())
            .count()
            > 1;
        if !duplicate_label {
            return label;
        }
        let ed = self.editor.read(cx);
        if let Ok(Some(path)) = ed.app.document_path(tab.view) {
            let comps: Vec<String> = path
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect();
            for depth in 2..=comps.len() {
                let candidate = comps[comps.len() - depth..].join("/");
                let collides = self.tabs.iter().enumerate().any(|(i, other)| {
                    if i == tab_idx {
                        return false;
                    }
                    ed.app
                        .document_path(other.view)
                        .ok()
                        .flatten()
                        .is_some_and(|op| {
                            let oc: Vec<String> = op
                                .components()
                                .filter_map(|c| match c {
                                    std::path::Component::Normal(s) => {
                                        Some(s.to_string_lossy().into_owned())
                                    }
                                    _ => None,
                                })
                                .collect();
                            oc.len() >= depth && oc[oc.len() - depth..].join("/") == candidate
                        })
                });
                if !collides {
                    return candidate;
                }
            }
            return path.to_string_lossy().into_owned();
        }
        format!("{label}#v{}", tab.view.0)
    }

    pub(super) fn outline_copy_link(&mut self, node_id: OutlineNodeId, cx: &mut Context<Self>) {
        let Some(idx) = self.outline.tree.find_by_id(node_id) else {
            return;
        };
        let doc_key = self.outline_doc_key_for_tab(self.active, cx);
        let link = make_node_link(&doc_key, &self.outline.tree.nodes[idx]);
        crate::native::clipboard::write(cx, ClipboardItem::new_string(link.clone()));
        let msg = if self.language == Language::Japanese {
            format!("ノードリンクをコピーしました: {link}")
        } else {
            format!("Copied node link: {link}")
        };
        self.notice = Some(msg.into());
        self.outline.context_menu = None;
        cx.notify();
    }

    pub(super) fn outline_export_to_new_tab(
        &mut self,
        format: OutlineExportFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(snap) = self.editor.read(cx).app.snapshot(self.editor.read(cx).view) else {
            return;
        };
        let root_idx = self
            .outline
            .selected_id
            .and_then(|id| self.outline.tree.find_by_id(id));
        match momiji_core::outline::export_outline(&snap, &self.outline.tree, root_idx, format) {
            Ok(exported) => {
                let label = match format {
                    OutlineExportFormat::Markdown => "Outline Export.md",
                    OutlineExportFormat::PlainText => "Outline Export.txt",
                    OutlineExportFormat::IndentedTitles => "Outline Titles.txt",
                };
                self.add_document(label.into(), &exported, window, cx);
            }
            Err(e) => self.report_outline_error(e, cx),
        }
    }

    /// Saves `.outline.toml` using the tab's open-time `OutlineSidecarHandle` baseline (B-P5-02 / B-P5-R1-01 / B-P5-R1-02).
    ///
    /// - Never reuses a sidecar handle belonging to a different document path.
    /// - On external-change conflict, captures the latest disk baseline **before** showing the
    ///   confirmation dialog, and after user approval verifies & saves against that **exact same**
    ///   prepared handle (never refreshing again after confirmation).
    /// - Identifies the async callback target by `(ViewId, DocumentId, PathBuf, sidecar_request_id)`
    ///   rather than mutable `tab_idx`, discarding stale results if the tab closed, moved, changed
    ///   document/path, or issued a newer request.
    pub(super) fn outline_save_sidecar_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (target_view, target_doc_id, path, target_save_path_gen) = {
            let ed = self.editor.read(cx);
            let view = ed.view;
            let doc_id = ed.app.view_state(view).ok().map(|st| st.document);
            let path = ed.app.document_path(view).ok().flatten();
            let spg = ed.app.save_path_generation(view).ok();
            (view, doc_id, path, spg)
        };
        let (Some(target_doc_id), Some(doc_path)) = (target_doc_id, path) else {
            self.notice = Some(
                self.t(
                    "先に文書本体を保存してから .outline.toml を保存してください",
                    "Save the document body first before saving .outline.toml",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        self.stash_active_tab_outline_state();
        let meta = self.build_outline_sidecar_meta(cx);
        let Some(tab_idx) = self.tabs.iter().position(|t| t.view == target_view) else {
            return;
        };
        let handle = match resolve_sidecar_handle_for_path(
            self.tabs[tab_idx].outline.sidecar_handle.as_ref(),
            &doc_path,
        ) {
            Ok(h) => h,
            Err(err) => {
                let msg = if self.language == Language::Japanese {
                    format!(".outline.toml の保存先解決に失敗しました（本文は保全）: {err}")
                } else {
                    format!("Failed to resolve .outline.toml path (body preserved): {err}")
                };
                self.notice = Some(msg.into());
                cx.notify();
                return;
            }
        };
        let sidecar_path = handle.path().to_path_buf();
        let estimated_bytes = estimate_sidecar_meta_bytes(&meta);
        let sidecar_lease = match self.sidecar_io.try_acquire_within_total(
            estimated_bytes,
            self.mount_runtime.probe_and_doc_reserved_bytes(),
            crate::mount_runtime::MOUNT_MAX_MANAGEMENT_BYTES,
        ) {
            Ok(lease) => lease,
            Err(_) => {
                self.notice = Some(
                    self.t(
                        ".outline.toml の保存が進行中または待機上限に達しています（本文は保全）",
                        ".outline.toml save is already in progress or at limit (body preserved)",
                    )
                    .into(),
                );
                cx.notify();
                return;
            }
        };
        let save_guard = match self.live_doc_registry.try_begin_save_with_identities(
            None,
            None,
            &sidecar_path,
            None,
        ) {
            Ok(g) => g,
            Err(_) => {
                self.notice = Some(
                    self.t(
                        "同じ .outline.toml への保存が進行中のため開始できません（本文は保全）",
                        "Another save to the same .outline.toml is still active (body preserved)",
                    )
                    .into(),
                );
                cx.notify();
                return;
            }
        };

        // Increment request generation only AFTER both slot and destination guard are acquired.
        self.tabs[tab_idx].outline.sidecar_request_id = self.tabs[tab_idx]
            .outline
            .sidecar_request_id
            .wrapping_add(1);
        let target_req_id = self.tabs[tab_idx].outline.sidecar_request_id;
        self.tabs[tab_idx].outline.sidecar_save_seq =
            self.tabs[tab_idx].outline.sidecar_save_seq.wrapping_add(1);
        let target_save_seq = self.tabs[tab_idx].outline.sidecar_save_seq;
        self.tabs[tab_idx].outline.sidecar_save_in_flight = true;
        let expected_doc_path = doc_path.clone();
        let sidecar_io = self.sidecar_io.clone();
        let background = cx.background_executor().clone();
        let lease_id = sidecar_lease.id();
        let cancel_flag = sidecar_lease.cancel_flag();
        cx.spawn_in(window, async move |weak, cx| {
            let (tx, rx) = std::sync::mpsc::channel();
            let bg_doc_path = expected_doc_path.clone();
            let bg_meta = meta.clone();
            #[cfg(feature = "gui-test")]
            let bg_sc_path = sidecar_path.clone();
            let spawn_tx = tx.clone();
            let sidecar_task = move || {
                    let _lease = sidecar_lease;
                    let _guard = save_guard;
                    #[cfg(feature = "gui-test")]
                    crate::mount_runtime::io_stall_gates::wait_sidecar_if_held(&bg_sc_path);
                    if cancel_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        let _ = tx.send(Err(OutlineMetaError::Save(SaveError::Uncertain {
                            stage: momiji_storage::SaveStage::OpenParent,
                            recovery: None,
                            error: std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "cancelled before sidecar write",
                            ),
                        })));
                        return;
                    }
                    let mut h = handle;
                    let res = match save_outline_sidecar_checked(&mut h, &bg_meta) {
                        Ok(()) => Ok((h, None)),
                        Err(OutlineMetaError::Save(SaveError::Conflict(conflict))) => {
                            // B-P5-R1-01: Capture pre-prompt baseline OFF the GUI thread.
                            match refresh_outline_sidecar_handle(&bg_doc_path) {
                                Ok(prepared) => Ok((prepared, Some(conflict))),
                                Err(refresh_err) => Err(refresh_err),
                            }
                        }
                        Err(err) => Err(err),
                    };
                    drop(_guard);
                    drop(_lease);
                    let _ = tx.send(res);
            };
            if crate::mount_runtime::spawn_dedicated_blocking_io(sidecar_task).is_err() {
                let _ = spawn_tx.send(Err(OutlineMetaError::Save(SaveError::Failed {
                    stage: momiji_storage::SaveStage::OpenParent,
                    error: std::io::Error::other("failed to start sidecar save worker"),
                })));
            }

            let deadline =
                std::time::Instant::now() + crate::mount_runtime::network_save_logical_timeout();
            let outcome = loop {
                if let Ok(res) = rx.try_recv() {
                    break Some(res);
                }
                if std::time::Instant::now() >= deadline {
                    sidecar_io.mark_logical_timeout(lease_id);
                    break None;
                }
                background.timer(std::time::Duration::from_millis(15)).await;
            };

            let _ = weak.update_in(cx, |shell, w, cx| {
                // A completion from an older generation must NEVER clear the in-flight flag or
                // consume the coalesce slot of a newer sidecar save (R1-B04 item 9).
                if let Some(tab) = shell.tabs.iter_mut().find(|t| t.view == target_view)
                    && tab.outline.sidecar_save_seq == target_save_seq
                {
                    tab.outline.sidecar_save_in_flight = false;
                }
                let still_valid = shell
                    .tabs
                    .iter()
                    .find(|t| t.view == target_view)
                    .is_some_and(|t| t.outline.sidecar_request_id == target_req_id)
                    && {
                        let ed = shell.editor.read(cx);
                        ed.app
                            .view_state(target_view)
                            .ok()
                            .is_some_and(|st| st.document == target_doc_id)
                            && ed.app.save_path_generation(target_view).ok()
                                == target_save_path_gen
                            && ed
                                .app
                                .document_path(target_view)
                                .ok()
                                .flatten()
                                .as_deref()
                                == Some(expected_doc_path.as_path())
                    };
                if !still_valid {
                    return;
                }
                let Some(res) = outcome else {
                    shell.notice = Some(
                        shell
                            .t(
                                ".outline.toml の保存がタイムアウトしました（本文は保全・完了まで同一先への再保存を保留）",
                                ".outline.toml save timed out (body preserved; destination locked until worker finishes)",
                            )
                            .into(),
                    );
                    cx.notify();
                    return;
                };
                match res {
                    Ok((saved_handle, None)) => {
                        if let Some(tab) = shell.tabs.iter_mut().find(|t| t.view == target_view) {
                            tab.outline.sidecar_handle = Some(saved_handle);
                            tab.outline.sidecar_enabled = true;
                        }
                        shell.notice = Some(
                            shell
                                .t(
                                    ".outline.toml メタデータを保存しました",
                                    "Saved .outline.toml metadata",
                                )
                                .into(),
                        );
                    }
                    Ok((prepared_handle, Some(conflict))) => {
                        let detail = format!("{conflict:?}");
                        let answer = w.prompt(
                            PromptLevel::Warning,
                            shell.t(
                                ".outline.toml が外部で変更されています。上書きしますか？",
                                ".outline.toml changed externally. Overwrite it?",
                            ),
                            Some(&detail),
                            &[
                                shell.t("キャンセル（外部原本を保持）", "Cancel (Keep External)"),
                                shell.t(
                                    "確認時点の版を再照合して上書き",
                                    "Re-verify Snapshot and Overwrite",
                                ),
                            ],
                            cx,
                        );
                        let exp_path = expected_doc_path.clone();
                        let meta_for_overwrite = meta.clone();
                        let bg2 = cx.background_executor().clone();
                        cx.spawn_in(w, async move |weak2, cx| {
                            let confirmed = matches!(answer.await, Ok(1));
                            let _ = weak2.update_in(cx, |shell, w, cx| {
                                let valid2 = shell
                                    .tabs
                                    .iter()
                                    .find(|t| t.view == target_view)
                                    .is_some_and(|t| t.outline.sidecar_request_id == target_req_id)
                                    && {
                                        let ed = shell.editor.read(cx);
                                        ed.app
                                            .view_state(target_view)
                                            .ok()
                                            .is_some_and(|st| st.document == target_doc_id)
                                            && ed.app.save_path_generation(target_view).ok()
                                                == target_save_path_gen
                                            && ed
                                                .app
                                                .document_path(target_view)
                                                .ok()
                                                .flatten()
                                                .as_deref()
                                                == Some(exp_path.as_path())
                                    };
                                if !valid2 {
                                    shell.notice = Some(
                                        shell
                                            .t(
                                                "対象タブまたは保存先が変更されたため、古い .outline.toml 上書き要求を破棄しました",
                                                "Discarded stale .outline.toml overwrite request (target tab or path changed)",
                                            )
                                            .into(),
                                    );
                                    cx.notify();
                                    return;
                                }
                                if !confirmed {
                                    shell.notice = Some(
                                        shell
                                            .t(
                                                ".outline.toml の上書きを中止しました（外部原本と編集中メタデータを保持）",
                                                "Cancelled .outline.toml overwrite (external file and in-memory metadata preserved)",
                                            )
                                            .into(),
                                    );
                                    cx.notify();
                                    return;
                                }
                                // Execute approved overwrite asynchronously OFF the GUI thread with full
                                // timeout, in-flight tracking, and generation re-verification (B-01/A-03).
                                let sc_p = prepared_handle.path().to_path_buf();
                                let lease2 = match shell.sidecar_io.try_acquire_within_total(
                                    estimate_sidecar_meta_bytes(&meta_for_overwrite),
                                    shell.mount_runtime.probe_and_doc_reserved_bytes(),
                                    crate::mount_runtime::MOUNT_MAX_MANAGEMENT_BYTES,
                                ) {
                                    Ok(l) => l,
                                    Err(_) => {
                                        shell.notice = Some(
                                            shell
                                                .t(
                                                    ".outline.toml の保存枠が上限のため上書きを開始できません（本文は保全）",
                                                    ".outline.toml save limit reached; overwrite not started (body preserved)",
                                                )
                                                .into(),
                                        );
                                        cx.notify();
                                        return;
                                    }
                                };
                                let guard2 = match shell
                                    .live_doc_registry
                                    .try_begin_save_with_identities(None, None, &sc_p, None)
                                {
                                    Ok(g) => g,
                                    Err(_) => {
                                        shell.notice = Some(
                                            shell
                                                .t(
                                                    "同じ .outline.toml への保存が進行中のため上書きを開始できません（本文は保全）",
                                                    "Another save to the same .outline.toml is still active (body preserved)",
                                                )
                                                .into(),
                                        );
                                        cx.notify();
                                        return;
                                    }
                                };
                                let overwrite_save_seq = shell
                                    .tabs
                                    .iter()
                                    .find(|t| t.view == target_view)
                                    .map(|t| t.outline.sidecar_save_seq.wrapping_add(1))
                                    .unwrap_or(0);
                                if let Some(tab) =
                                    shell.tabs.iter_mut().find(|t| t.view == target_view)
                                {
                                    tab.outline.sidecar_save_seq = overwrite_save_seq;
                                    tab.outline.sidecar_save_in_flight = true;
                                }
                                let sidecar_io2 = shell.sidecar_io.clone();
                                let lid2 = lease2.id();
                                let cf2 = lease2.cancel_flag();
                                let expected_doc_p2 = expected_doc_path.clone();
                                cx.spawn_in(w, async move |weak3, cx| {
                                    let (tx2, rx2) = std::sync::mpsc::channel();
                                    let spawn_tx2 = tx2.clone();
                                    let overwrite_task = move || {
                                        let _l = lease2;
                                        let _g = guard2;
                                        if cf2.load(std::sync::atomic::Ordering::SeqCst) {
                                            let _ = tx2.send(Err(OutlineMetaError::Save(
                                                SaveError::Uncertain {
                                                    stage: momiji_storage::SaveStage::OpenParent,
                                                    recovery: None,
                                                    error: std::io::Error::new(
                                                        std::io::ErrorKind::TimedOut,
                                                        "cancelled before overwrite",
                                                    ),
                                                },
                                            )));
                                            return;
                                        }
                                        let mut ph = prepared_handle;
                                        let r = save_outline_sidecar_checked(
                                            &mut ph,
                                            &meta_for_overwrite,
                                        )
                                        .map(|()| ph);
                                        drop(_g);
                                        drop(_l);
                                        let _ = tx2.send(r);
                                    };
                                    if crate::mount_runtime::spawn_dedicated_blocking_io(overwrite_task)
                                        .is_err()
                                    {
                                        let _ = spawn_tx2.send(Err(OutlineMetaError::Save(
                                            SaveError::Failed {
                                                stage: momiji_storage::SaveStage::OpenParent,
                                                error: std::io::Error::other(
                                                    "failed to start sidecar overwrite worker",
                                                ),
                                            },
                                        )));
                                    }
                                    let deadline2 = std::time::Instant::now()
                                        + crate::mount_runtime::network_save_logical_timeout();
                                    let bg_res = loop {
                                        match rx2.try_recv() {
                                            Ok(r) => break Some(r),
                                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                                break Some(Err(OutlineMetaError::Save(
                                                    SaveError::Uncertain {
                                                        stage:
                                                            momiji_storage::SaveStage::OpenParent,
                                                        recovery: None,
                                                        error: std::io::Error::other(
                                                            "sidecar overwrite worker disconnected",
                                                        ),
                                                    },
                                                )));
                                            }
                                            Err(std::sync::mpsc::TryRecvError::Empty) => {
                                                if std::time::Instant::now() >= deadline2 {
                                                    sidecar_io2.mark_logical_timeout(lid2);
                                                    break None;
                                                }
                                                bg2.timer(std::time::Duration::from_millis(20))
                                                    .await;
                                            }
                                        }
                                    };
                                    let _ = weak3.update_in(cx, |shell, _, cx| {
                                        if let Some(tab) =
                                            shell.tabs.iter_mut().find(|t| t.view == target_view)
                                            && tab.outline.sidecar_save_seq == overwrite_save_seq
                                        {
                                            tab.outline.sidecar_save_in_flight = false;
                                        }
                                        let still_same = {
                                            let ed = shell.editor.read(cx);
                                            ed.app
                                                .view_state(target_view)
                                                .ok()
                                                .map(|st| st.document)
                                                == Some(target_doc_id)
                                                && ed.app.save_path_generation(target_view).ok()
                                                    == target_save_path_gen
                                                && ed
                                                    .app
                                                    .document_path(target_view)
                                                    .ok()
                                                    .flatten()
                                                    .as_deref()
                                                    == Some(expected_doc_p2.as_path())
                                        };
                                        match bg_res {
                                            None => {
                                                shell.notice = Some(
                                                    shell
                                                        .t(
                                                            ".outline.toml の上書き保存が応答待ちのためタイムアウトしました（本文は保全・完了まで同一宛先はロック中）",
                                                            ".outline.toml overwrite timed out (body preserved; destination stays locked until worker exits)",
                                                        )
                                                        .into(),
                                                );
                                            }
                                            Some(Ok(saved_h)) => {
                                                if still_same
                                                    && let Some(tab) = shell
                                                        .tabs
                                                        .iter_mut()
                                                        .find(|t| t.view == target_view)
                                                    && tab.outline.sidecar_request_id
                                                        == target_req_id
                                                {
                                                    tab.outline.sidecar_handle = Some(saved_h);
                                                    tab.outline.sidecar_enabled = true;
                                                }
                                                shell.notice = Some(
                                                    shell
                                                        .t(
                                                            ".outline.toml を確認時点の基準と再照合して上書き保存しました",
                                                            "Re-verified pre-confirmation baseline and saved .outline.toml",
                                                        )
                                                        .into(),
                                                );
                                            }
                                            Some(Err(err)) => {
                                                let msg = if shell.language == Language::Japanese {
                                                    format!(
                                                        ".outline.toml の再照合保存を拒否しました（確認中の外部変更・外部原本と本文は保全）: {err}"
                                                    )
                                                } else {
                                                    format!(
                                                        "Refused .outline.toml overwrite (changed during confirmation; external file and body preserved): {err}"
                                                    )
                                                };
                                                shell.notice = Some(msg.into());
                                            }
                                        }
                                        cx.notify();
                                    });
                                })
                                .detach();
                            });
                        })
                        .detach();
                    }
                    Err(err) => {
                        let msg = if shell.language == Language::Japanese {
                            format!(".outline.toml の保存に失敗しました（本文は保全）: {err}")
                        } else {
                            format!("Failed to save .outline.toml (body preserved): {err}")
                        };
                        shell.notice = Some(msg.into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Stage 2 of two-stage body+sidecar save (B-P5-01 / B-P5-02 / B-P5-R1-02 / Phase 8-6-2B A-03).
    /// Fully asynchronous: schedules `.outline.toml` persistence on a background worker under
    /// `Shell::sidecar_io` (2 MiB / active 1 / finishing 4 sub-budget) and `LiveDocumentRegistry`
    /// destination exclusivity, with single-slot coalescing and generation token verification.
    pub(super) fn spawn_async_sidecar_save_after_body(
        &mut self,
        view: crate::ViewId,
        doc_path: &std::path::Path,
        path_changed: bool,
        later_edits: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SidecarDispatchOutcome {
        let Some(tab_idx) = self.tabs.iter().position(|t| t.view == view) else {
            return SidecarDispatchOutcome::Skipped;
        };
        let has_link_state = !self.tabs[tab_idx].outline.link_tracker.aliases.is_empty()
            || !self.tabs[tab_idx]
                .outline
                .link_tracker
                .deleted_ids
                .is_empty();
        let enabled = self.tabs[tab_idx].outline.sidecar_enabled || has_link_state;
        if !enabled {
            if path_changed {
                self.tabs[tab_idx].outline.sidecar_handle = None;
            }
            return SidecarDispatchOutcome::Skipped;
        }
        if tab_idx == self.active {
            self.stash_active_tab_outline_state();
        }
        let meta = self.build_outline_sidecar_meta_for_tab(tab_idx, cx);
        if self.tabs[tab_idx].outline.sidecar_save_in_flight {
            // Coalesce latest snapshot into single pending slot; executed with updated handle on success.
            self.tabs[tab_idx].outline.pending_sidecar_coalesce =
                Some((doc_path.to_path_buf(), meta, path_changed));
            return SidecarDispatchOutcome::Dispatched;
        }
        self.dispatch_async_sidecar_save(
            view,
            doc_path,
            meta,
            path_changed,
            later_edits,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_async_sidecar_save(
        &mut self,
        view: crate::ViewId,
        doc_path: &std::path::Path,
        meta: OutlineSidecarMeta,
        path_changed: bool,
        later_edits: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SidecarDispatchOutcome {
        let Some(tab_idx) = self.tabs.iter().position(|t| t.view == view) else {
            return SidecarDispatchOutcome::Skipped;
        };
        let existing_handle = if path_changed {
            None
        } else {
            self.tabs[tab_idx].outline.sidecar_handle.as_ref()
        };
        let handle = match resolve_sidecar_handle_for_path(existing_handle, doc_path) {
            Ok(h) => h,
            Err(err) => {
                let msg = if self.language == Language::Japanese {
                    format!(
                        "本文は保存しましたが、.outline.toml の保存先解決に失敗しました（再試行可能）: {err}"
                    )
                } else {
                    format!(
                        "Document body saved, but .outline.toml path resolution failed (retry available): {err}"
                    )
                };
                self.notice = Some(msg.into());
                cx.notify();
                return SidecarDispatchOutcome::NoticeAlreadySet;
            }
        };
        if path_changed {
            // Immediately detach old document's sidecar handle so future retries target only the new path.
            self.tabs[tab_idx].outline.sidecar_handle = Some(handle.clone());
        }
        let sidecar_path = handle.path().to_path_buf();
        let estimated_bytes = estimate_sidecar_meta_bytes(&meta);
        let sidecar_lease = match self.sidecar_io.try_acquire_within_total(
            estimated_bytes,
            self.mount_runtime.probe_and_doc_reserved_bytes(),
            crate::mount_runtime::MOUNT_MAX_MANAGEMENT_BYTES,
        ) {
            Ok(lease) => lease,
            Err(_) => {
                self.notice = Some(
                    self.t(
                        "本文は保存しましたが、.outline.toml の保存枠が上限のため保留しました（再試行可能）",
                        "Document body saved, but .outline.toml save deferred due to I/O limit (retry available)",
                    )
                    .into(),
                );
                cx.notify();
                return SidecarDispatchOutcome::NoticeAlreadySet;
            }
        };
        let save_guard = match self.live_doc_registry.try_begin_save_with_identities(
            None,
            None,
            &sidecar_path,
            None,
        ) {
            Ok(g) => g,
            Err(_) => {
                #[cfg(feature = "gui-test")]
                let active = self.live_doc_registry.debug_active_save_targets();
                self.notice = Some(
                    {
                        #[cfg(feature = "gui-test")]
                        {
                            format!(
                                ".outline.toml の保存が進行中または待機上限に達しています（本文は保全） [target={} active={:?}]",
                                sidecar_path.display(),
                                active
                            )
                        }
                        #[cfg(not(feature = "gui-test"))]
                        {
                            self.t(
                                "本文は保存しましたが、同一 .outline.toml への保存が進行中のため保留しました",
                                "Document body saved, but another save to the same .outline.toml is still active",
                            )
                            .to_owned()
                        }
                    }
                    .into(),
                );
                cx.notify();
                return SidecarDispatchOutcome::NoticeAlreadySet;
            }
        };

        let (target_doc_id, target_save_path_gen) = {
            let ed = self.editor.read(cx);
            (
                ed.app.view_state(view).ok().map(|st| st.document),
                ed.app.save_path_generation(view).ok(),
            )
        };
        let target_req_id = self.tabs[tab_idx].outline.sidecar_request_id;
        self.tabs[tab_idx].outline.sidecar_save_seq =
            self.tabs[tab_idx].outline.sidecar_save_seq.wrapping_add(1);
        let target_save_seq = self.tabs[tab_idx].outline.sidecar_save_seq;
        let expected_doc_path = doc_path.to_path_buf();
        // A fresh dispatch supersedes any retained coalesced payload: its meta is the newest.
        self.tabs[tab_idx].outline.pending_sidecar_coalesce = None;
        self.tabs[tab_idx].outline.sidecar_save_in_flight = true;
        #[cfg(feature = "gui-test")]
        sidecar_debug::record(format!(
            "dispatch seq={} req={} hint={} path={}",
            target_save_seq,
            target_req_id,
            meta.source_revision_hint,
            sidecar_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));

        let sidecar_io = self.sidecar_io.clone();
        let lease_id = sidecar_lease.id();
        let cancel_flag = sidecar_lease.cancel_flag();
        let background = cx.background_executor().clone();

        cx.spawn_in(window, async move |weak, cx| {
            let (tx, rx) = std::sync::mpsc::channel();
            #[cfg(feature = "gui-test")]
            let bg_sc_path = sidecar_path.clone();
            let spawn_tx = tx.clone();
            let sidecar_task = move || {
                    let _lease = sidecar_lease;
                    let _guard = save_guard;
                    #[cfg(feature = "gui-test")]
                    crate::mount_runtime::io_stall_gates::wait_sidecar_if_held(&bg_sc_path);
                    if cancel_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        let _ = tx.send(Err(OutlineMetaError::Save(SaveError::Uncertain {
                            stage: momiji_storage::SaveStage::OpenParent,
                            recovery: None,
                            error: std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "cancelled before sidecar write",
                            ),
                        })));
                        return;
                    }
                    let mut h = handle;
                    let res = save_outline_sidecar_checked(&mut h, &meta).map(|()| h);
                    drop(_guard);
                    drop(_lease);
                    let _ = tx.send(res);
            };
            if crate::mount_runtime::spawn_dedicated_blocking_io(sidecar_task).is_err() {
                let _ = spawn_tx.send(Err(OutlineMetaError::Save(SaveError::Failed {
                    stage: momiji_storage::SaveStage::OpenParent,
                    error: std::io::Error::other("failed to start sidecar save worker"),
                })));
            }

            let deadline =
                std::time::Instant::now() + crate::mount_runtime::network_save_logical_timeout();
            let outcome = loop {
                if let Ok(res) = rx.try_recv() {
                    break Some(res);
                }
                if std::time::Instant::now() >= deadline {
                    sidecar_io.mark_logical_timeout(lease_id);
                    break None;
                }
                background.timer(std::time::Duration::from_millis(15)).await;
            };

            let _ = weak.update_in(cx, |shell, w, cx| {
                // A completion may clear in-flight state / consume the coalesced slot ONLY when
                // it belongs to the newest sidecar save (R1-B04 item 9).
                let (coalesced, is_newest) =
                    if let Some(tab) = shell.tabs.iter_mut().find(|t| t.view == view) {
                        if tab.outline.sidecar_save_seq == target_save_seq {
                            tab.outline.sidecar_save_in_flight = false;
                            (tab.outline.pending_sidecar_coalesce.take(), true)
                        } else {
                            (None, false)
                        }
                    } else {
                        (None, false)
                    };
                #[cfg(feature = "gui-test")]
                sidecar_debug::record(format!(
                    "complete seq={} newest={} ok={} coalesced={}",
                    target_save_seq,
                    is_newest,
                    matches!(outcome, Some(Ok(_))),
                    coalesced.is_some()
                ));
                let path_valid = target_doc_id.is_some() && {
                    let ed = shell.editor.read(cx);
                    ed.app.view_state(view).ok().map(|st| st.document) == target_doc_id
                        && ed.app.save_path_generation(view).ok() == target_save_path_gen
                        && ed.app.document_path(view).ok().flatten().as_deref()
                            == Some(expected_doc_path.as_path())
                };
                let request_valid = shell
                    .tabs
                    .iter()
                    .find(|t| t.view == view)
                    .is_some_and(|t| t.outline.sidecar_request_id == target_req_id);
                let still_valid = is_newest && request_valid && path_valid;

                // Apply a successful handle whenever the document path is unchanged, even if a
                // newer body save has since bumped the request token.
                if path_valid
                    && let Some(Ok(saved_handle)) = &outcome
                    && let Some(tab) = shell.tabs.iter_mut().find(|t| t.view == view)
                {
                    tab.outline.sidecar_handle = Some(saved_handle.clone());
                    tab.outline.sidecar_enabled = true;
                }

                // The coalesced latest payload must never be lost: when the newest worker
                // completes successfully (or times out), dispatch it if the path is current.
                if is_newest
                    && let Some((next_doc_path, next_meta, next_changed)) = coalesced
                {
                    if matches!(outcome, Some(Err(_))) {
                        // Keep the latest request instead of silently losing it. It is not
                        // auto-retried (uncertain saves are never retried automatically); the
                        // next save starts from a freshly built meta and supersedes it.
                        if let Some(tab) = shell.tabs.iter_mut().find(|t| t.view == view) {
                            tab.outline.pending_sidecar_coalesce =
                                Some((next_doc_path, next_meta, next_changed));
                        }
                        cx.notify();
                        return;
                    }
                    if path_valid {
                        let cur_dirty = shell
                            .editor
                            .read(cx)
                            .app
                            .view_state(view)
                            .is_ok_and(|st| st.dirty);
                        shell.dispatch_async_sidecar_save(
                            view,
                            &next_doc_path,
                            next_meta,
                            next_changed,
                            cur_dirty,
                            w,
                            cx,
                        );
                    }
                    cx.notify();
                    return;
                }
                if !still_valid {
                    return;
                }
                match outcome {
                    Some(Ok(_)) => {
                        let cur_dirty = later_edits
                            || shell
                                .editor
                                .read(cx)
                                .app
                                .view_state(view)
                                .is_ok_and(|st| st.dirty);
                        shell.notice = Some(
                            if cur_dirty {
                                shell.t(
                                    "保存しました（.outline.toml 更新済み・保存後の変更は未保存）",
                                    "Saved (.outline.toml updated; later edits are unsaved)",
                                )
                            } else {
                                shell.t(
                                    "本文と .outline.toml を保存しました",
                                    "Saved document and .outline.toml",
                                )
                            }
                            .into(),
                        );
                    }
                    Some(Err(meta_err)) => {
                        let msg = if shell.language == Language::Japanese {
                            format!(
                                "本文は保存しましたが、.outline.toml の保存に失敗しました（外部変更または競合・再試行可能）: {meta_err}"
                            )
                        } else {
                            format!(
                                "Document body saved, but .outline.toml save failed (retry available): {meta_err}"
                            )
                        };
                        shell.notice = Some(msg.into());
                    }
                    None => {
                        shell.notice = Some(
                            shell
                                .t(
                                    "本文は保存しましたが、.outline.toml の保存がタイムアウトしました（再試行可能）",
                                    "Document body saved, but .outline.toml save timed out (retry available)",
                                )
                                .into(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        SidecarDispatchOutcome::Dispatched
    }

    pub(super) fn outline_export_portable_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(snap) = self.editor.read(cx).app.snapshot(self.editor.read(cx).view) else {
            return;
        };
        let Ok(body) = snap.text(BytePos(0)..BytePos(snap.byte_len())) else {
            return;
        };
        self.stash_active_tab_outline_state();
        let meta = self.build_outline_sidecar_meta(cx);
        match export_portable_outline(&body, &meta) {
            Ok(bundle) => {
                self.add_document("Portable Outline.md".into(), &bundle, window, cx);
            }
            Err(err) => {
                let msg = if self.language == Language::Japanese {
                    format!("携帯用アウトラインの出力に失敗しました: {err}")
                } else {
                    format!("Portable export failed: {err}")
                };
                self.notice = Some(msg.into());
                cx.notify();
            }
        }
    }

    /// Imports a portable single-file outline bundle via file dialog (B-P5-01 / B-P5-02).
    /// Restores exact body bytes and embedded metadata; never silently truncates corrupted files.
    pub(super) fn outline_import_portable_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.isolated {
            return;
        }
        let receiver = files::pick_open_path(cx, self.language);
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(Some(path)) = receiver.await else {
                return;
            };
            let loaded = background
                .spawn(async move {
                    let file = momiji_storage::LoadedFile::open(&path, None)?;
                    Ok::<_, momiji_storage::FileError>((path, file))
                })
                .await;
            let _ = weak.update_in(cx, |shell, w, cx| match loaded {
                Ok((path, file)) => {
                    let raw = file.decoded().text().into_owned();
                    let label: SharedString = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "Portable Outline.md".into())
                        .into();
                    match import_portable_outline(&raw) {
                        Ok((body, Some(meta))) => {
                            shell.add_document(label, &body, w, cx);
                            let idx = shell.active;
                            if let Some(tab) = shell.tabs.get_mut(idx) {
                                tab.outline.apply_loaded_meta(&meta);
                            }
                            shell.restore_active_tab_outline_state();
                            if shell.active_view_mode() == TabViewMode::Outline {
                                shell.outline.pane_visible = true;
                                shell.schedule_outline_reparse(w, cx);
                            }
                            shell.notice = Some(
                                shell
                                    .t(
                                        "持ち運びアウトラインファイルを復元しました",
                                        "Imported portable outline file",
                                    )
                                    .into(),
                            );
                        }
                        Ok((body, None)) => {
                            shell.add_document(label, &body, w, cx);
                            shell.notice = Some(
                                shell
                                    .t(
                                        "メタデータなしの通常テキストとして開きました",
                                        "Opened as plain document (no embedded outline metadata)",
                                    )
                                    .into(),
                            );
                        }
                        Err(err) => {
                            // Never silently drop content: open raw text safely and warn user.
                            shell.add_document(label, &raw, w, cx);
                            let msg = if shell.language == Language::Japanese {
                                format!(
                                    "持ち運びメタデータが破損しているため原文のまま開きました: {err}"
                                )
                            } else {
                                format!(
                                    "Corrupted portable metadata; opened raw text intact: {err}"
                                )
                            };
                            shell.notice = Some(msg.into());
                        }
                    }
                    cx.notify();
                }
                Err(err) => {
                    let msg = if shell.language == Language::Japanese {
                        format!("ファイルの読込に失敗しました: {err}")
                    } else {
                        format!("Failed to open file: {err}")
                    };
                    shell.notice = Some(msg.into());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // B-P5-04: Title Search & Cross-Document Node Link Resolution
    // -----------------------------------------------------------------------

    pub(super) fn outline_update_title_search(&mut self, cx: &mut Context<Self>) {
        let q = self.outline.title_search_input.read(cx).text();
        self.outline.title_search_hits = search_outline_titles(&self.outline.tree, &q, false);
        self.outline.title_search_cursor = 0;
        self.outline.title_search_shown = None;
        cx.notify();
    }

    pub(super) fn outline_step_title_search(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let q = self.outline.title_search_input.read(cx).text();
        self.outline.title_search_hits = search_outline_titles(&self.outline.tree, &q, false);
        let len = self.outline.title_search_hits.len();
        if len == 0 {
            if !q.is_empty() {
                self.notice = Some(
                    self.t(
                        "一致するアウトライン項目がありません",
                        "No matching outline titles",
                    )
                    .into(),
                );
                cx.notify();
            }
            return;
        }
        if forward {
            self.outline.title_search_cursor %= len;
        } else {
            self.outline.title_search_cursor = (self.outline.title_search_cursor + len - 1) % len;
        }
        let target_idx = self.outline.title_search_hits[self.outline.title_search_cursor];
        if forward {
            self.outline.title_search_cursor = (self.outline.title_search_cursor + 1) % len;
        }
        if let Some(node) = self.outline.tree.nodes.get(target_idx) {
            let target_id = node.id;
            // Expand all ancestors so the matched node is visible in the tree.
            self.reveal_outline_node(target_idx);
            self.outline.title_search_shown = Some(
                self.outline
                    .title_search_hits
                    .iter()
                    .position(|&i| i == target_idx)
                    .unwrap_or(0),
            );
            self.select_outline_node(target_id, false, window, cx);
        }
    }

    /// Phase 8-9-2: rows of the tree area as of the last layout (the fixed window before the
    /// first one).
    pub(super) fn outline_tree_rows(&self) -> usize {
        let h = f32::from(self.outline.rows_handle.bounds().size.height);
        if h > 0.0 {
            ((h / ROW_H).floor() as usize).clamp(1, MAX_TREE_ROWS)
        } else {
            VISIBLE_ROW_WINDOW
        }
    }

    /// Phase 8-9-2: the largest first row for `total` visible rows.
    fn outline_max_scroll(&self, total: usize) -> usize {
        total.saturating_sub(self.outline_tree_rows())
    }

    /// Phase 8-9-2: scrolls the tree so that visible row `pos` (of `total`) is shown.
    fn outline_scroll_row_into_view(&mut self, pos: usize, total: usize) {
        let rows = self.outline_tree_rows();
        if pos < self.outline.scroll_offset {
            self.outline.scroll_offset = pos;
        } else if pos >= self.outline.scroll_offset + rows {
            self.outline.scroll_offset = pos + 1 - rows;
        }
        self.outline.scroll_offset = self
            .outline
            .scroll_offset
            .min(self.outline_max_scroll(total));
    }

    /// Phase 8-9-2: expands the ancestors of node `idx` and scrolls the tree to it. Changes
    /// only what is shown, never the document.
    pub(super) fn reveal_outline_node(&mut self, idx: usize) {
        let Some(node) = self.outline.tree.nodes.get(idx) else {
            return;
        };
        let mut anc = node.parent;
        while let Some(p) = anc {
            self.outline
                .collapsed
                .remove(&self.outline.tree.nodes[p].id);
            anc = self.outline.tree.nodes[p].parent;
        }
        let visible = self.outline.tree.visible_indices(&self.outline.collapsed);
        if let Some(vpos) = visible.iter().position(|&i| i == idx) {
            self.outline_scroll_row_into_view(vpos, visible.len());
        }
    }

    /// Phase 8-9-2: scrolls the tree to `offset` (first row shown), clamped.
    pub(super) fn outline_scroll_to(&mut self, offset: f64, cx: &mut Context<Self>) {
        let total = self
            .outline
            .tree
            .visible_indices(&self.outline.collapsed)
            .len();
        let max = self.outline_max_scroll(total);
        self.outline.scroll_offset = (offset.max(0.0).round() as usize).min(max);
        cx.notify();
    }

    /// Phase 8-9-2: the tree's scroll position in rows, for the scrollbar.
    pub(super) fn outline_scroll_metrics(&self, total: usize) -> super::editor::scrollbar::Metrics {
        let rows = self.outline_tree_rows();
        super::editor::scrollbar::Metrics::new(
            self.outline
                .scroll_offset
                .min(self.outline_max_scroll(total)) as f64,
            self.outline_max_scroll(total) as f64,
            rows as f64,
        )
    }

    /// Phase 8-9-2: a press on the tree scrollbar at window `y`.
    pub(super) fn outline_scrollbar_press(&mut self, y: f32, cx: &mut Context<Self>) {
        let total = self
            .outline
            .tree
            .visible_indices(&self.outline.collapsed)
            .len();
        let bounds = self.outline.rows_handle.bounds();
        let track = f32::from(bounds.size.height);
        let m = self.outline_scroll_metrics(total);
        match m.hit(track, y - f32::from(bounds.origin.y)) {
            Some(super::editor::scrollbar::Hit::Thumb { grab }) => {
                self.outline.tree_scrollbar_grab = Some(grab);
            }
            Some(super::editor::scrollbar::Hit::Before) => {
                self.outline_scroll_to(m.offset - (m.visible - 1.0).max(1.0), cx);
            }
            Some(super::editor::scrollbar::Hit::After) => {
                self.outline_scroll_to(m.offset + (m.visible - 1.0).max(1.0), cx);
            }
            None => {}
        }
        cx.notify();
    }

    /// Phase 8-9-2: the pointer moved to window `y` while the tree scrollbar thumb is dragged.
    pub(super) fn outline_scrollbar_drag(&mut self, y: f32, cx: &mut Context<Self>) {
        let Some(grab) = self.outline.tree_scrollbar_grab else {
            return;
        };
        let total = self
            .outline
            .tree
            .visible_indices(&self.outline.collapsed)
            .len();
        let bounds = self.outline.rows_handle.bounds();
        let track = f32::from(bounds.size.height);
        let m = self.outline_scroll_metrics(total);
        let start = y - f32::from(bounds.origin.y) - grab;
        self.outline_scroll_to(m.offset_for_thumb_start(track, start), cx);
    }

    /// Phase 8-9-2: moves the keyboard focus between the tree and the body of the outline view.
    /// Returns false outside the outline view (the key then goes on to the focused element).
    pub(super) fn outline_toggle_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.active_view_mode() != TabViewMode::Outline {
            return false;
        }
        if self.outline.tree_focus.is_focused(window) {
            self.focus_editor(window, cx);
        } else {
            if !self.outline.pane_visible {
                self.outline.pane_visible = true;
            }
            if let Some(idx) = self
                .outline
                .selected_id
                .and_then(|id| self.outline.tree.find_by_id(id))
            {
                self.reveal_outline_node(idx);
            }
            self.outline.tree_focus.focus(window);
        }
        cx.notify();
        true
    }

    /// Phase 8-9-2: selects the item of the body's caret in the tree, expanding its ancestors
    /// and scrolling the tree to it (the body and its caret do not move). Returns false outside
    /// the outline view.
    pub(super) fn outline_reveal_current(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.active_view_mode() != TabViewMode::Outline {
            return false;
        }
        self.outline.pane_visible = true;
        self.sync_outline_to_body_caret(cx);
        if let Some(idx) = self
            .outline
            .selected_id
            .and_then(|id| self.outline.tree.find_by_id(id))
        {
            self.reveal_outline_node(idx);
        }
        self.stash_active_tab_outline_state();
        cx.notify();
        true
    }

    /// Resolves a `momiji-node://...` link from the clipboard across all open tabs (B-P5-04).
    pub(super) fn outline_jump_to_link_from_clipboard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(raw_link) = crate::native::clipboard::read(cx).and_then(|c| c.text()) else {
            self.notice = Some(
                self.t(
                    "クリップボードにノードリンクがありません",
                    "No node link found in clipboard",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        self.outline_resolve_and_jump_link(&raw_link, window, cx);
    }

    /// Strictly verifies that a node-link jump landed on the exact target tab, ViewId/Document,
    /// latest tree revision, selected node ID, and exact expected focus byte range (B-R1-03).
    pub(super) fn verify_outline_link_jump(
        &self,
        tab_idx: usize,
        expected_view: crate::ViewId,
        node_id: OutlineNodeId,
        cx: &gpui::App,
    ) -> bool {
        if self.active != tab_idx {
            return false;
        }
        let Some(tab) = self.tabs.get(tab_idx) else {
            return false;
        };
        if tab.view != expected_view {
            return false;
        }
        let ed = self.editor.read(cx);
        if ed.view != expected_view {
            return false;
        }
        let current_rev = ed.app.snapshot(expected_view).ok().map(|s| s.revision());
        if current_rev != Some(self.outline.tree.revision) {
            return false;
        }
        if self.outline.selected_id != Some(node_id)
            || self.outline.tree.find_by_id(node_id).is_none()
        {
            return false;
        }
        if self.outline.focus_selected_node {
            let expected_range = self.compute_focus_byte_range(cx);
            if expected_range.is_none() || ed.focus_range() != expected_range {
                return false;
            }
        }
        true
    }

    pub(super) fn outline_resolve_and_jump_link(
        &mut self,
        link: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Parse all open tabs' snapshots on demand for cross-document resolution.
        let mut owned_trees: Vec<(usize, String, OutlineTree)> =
            Vec::with_capacity(self.tabs.len());
        let doc_keys: Vec<String> = (0..self.tabs.len())
            .map(|i| self.outline_doc_key_for_tab(i, cx))
            .collect();
        {
            let ed = self.editor.read(cx);
            for (i, tab) in self.tabs.iter().enumerate() {
                if let Ok(snap) = ed.app.snapshot(tab.view) {
                    let ft = ed
                        .app
                        .file_type(tab.view)
                        .unwrap_or(momiji_core::FileType::PlainText);
                    let tree = parse_outline_with_control(&snap, ft, tab.outline.parse_mode, None)
                        .with_implicit_root(&snap);
                    owned_trees.push((i, doc_keys[i].clone(), tree));
                }
            }
        }
        let refs: Vec<(String, &OutlineTree, &OutlineLinkTracker)> = owned_trees
            .iter()
            .filter_map(|(tab_idx, key, tree)| {
                let tab = self.tabs.get(*tab_idx)?;
                Some((key.clone(), tree, &tab.outline.link_tracker))
            })
            .collect();

        let resolution = resolve_node_link_with_trackers(&refs, link);

        match resolution {
            LinkResolution::Resolved {
                doc_key, node_id, ..
            } => {
                let target_idx = owned_trees.iter().position(|(_, k, _)| k == &doc_key);
                if let Some(pos) = target_idx {
                    let (tab_idx, _, resolved_tree) = owned_trees.swap_remove(pos);
                    let Some(expected_view) = self.tabs.get(tab_idx).map(|t| t.view) else {
                        self.notice = Some(
                            self.t(
                                "リンク先タブが見つかりませんでした",
                                "Target tab for node link not found",
                            )
                            .into(),
                        );
                        cx.notify();
                        return;
                    };
                    if tab_idx != self.active {
                        self.activate_tab(tab_idx, window, cx);
                    }
                    if self.active != tab_idx {
                        self.notice = Some(
                            self.t(
                                "対象タブへの切替に失敗したためノードリンク移動を中止しました",
                                "Failed to activate target tab for node link",
                            )
                            .into(),
                        );
                        cx.notify();
                        return;
                    }
                    if self.active_view_mode() != TabViewMode::Outline {
                        self.apply_tab_view_mode(TabViewMode::Outline, window, cx);
                    }
                    // B-FINAL-04 / B-R1-03: Synchronously install the verified parsed tree for
                    // the target tab and supersede any in-flight async parse so selection & focus
                    // cannot be overwritten by stale async results.
                    if let Some(cancel) = self.outline.parse_cancel.take() {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    self.outline.parse_request_id = self.outline.parse_request_id.wrapping_add(1);
                    self.outline.pending_select = None;
                    // Phase 8-9-2-R1 (P892-IA-01): a drag of the old tree ends first.
                    if self.outline.dragging_id.is_some() {
                        self.cancel_outline_drag(cx);
                    }
                    self.outline.tree = resolved_tree;
                    self.select_outline_node(node_id, false, window, cx);
                    // Strictly verify active tab, Document/ViewId, latest tree revision,
                    // selected node ID, and exact focus byte range match (B-R1-03).
                    if self.verify_outline_link_jump(tab_idx, expected_view, node_id, cx) {
                        let msg = if self.language == Language::Japanese {
                            format!("ノードリンク先へ移動しました: {doc_key}")
                        } else {
                            format!("Jumped to node link in {doc_key}")
                        };
                        self.notice = Some(msg.into());
                    } else {
                        let msg = if self.language == Language::Japanese {
                            format!("ノードリンク先の表示範囲確認に失敗しました: {doc_key}")
                        } else {
                            format!("Failed to verify node link target range in {doc_key}")
                        };
                        self.notice = Some(msg.into());
                    }
                } else {
                    self.notice = Some(
                        self.t(
                            "リンク先タブが見つかりませんでした",
                            "Target tab for node link not found",
                        )
                        .into(),
                    );
                }
            }
            LinkResolution::Ambiguous { candidates } => {
                let msg = if self.language == Language::Japanese {
                    format!(
                        "リンク先が曖昧です（候補 {} 件）。対象文書を明示したリンクを使用してください",
                        candidates.len()
                    )
                } else {
                    format!(
                        "Ambiguous node link ({} candidates); use a document-qualified link",
                        candidates.len()
                    )
                };
                self.notice = Some(msg.into());
            }
            LinkResolution::Broken { reason } => {
                let msg = if self.language == Language::Japanese {
                    format!("リンク先が見つかりません: {reason}")
                } else {
                    format!("Broken node link: {reason}")
                };
                self.notice = Some(msg.into());
            }
        }
        cx.notify();
    }

    pub(super) fn build_outline_sidecar_meta(&self, cx: &gpui::App) -> OutlineSidecarMeta {
        self.build_outline_sidecar_meta_for_tab(self.active, cx)
    }

    fn build_outline_sidecar_meta_for_tab(
        &self,
        tab_idx: usize,
        cx: &gpui::App,
    ) -> OutlineSidecarMeta {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return OutlineSidecarMeta::default();
        };
        let parse_mode = match tab.outline.parse_mode {
            OutlineParseMode::Auto => "auto",
            OutlineParseMode::MarkdownHeadings => "markdown",
            OutlineParseMode::PlainTextHierarchy => "plaintext",
            OutlineParseMode::Disabled => "disabled",
        }
        .to_owned();
        let view_mode = match tab.outline.view_mode {
            TabViewMode::Outline => "outline",
            TabViewMode::MarkdownEdit => "markdown_edit",
            TabViewMode::MarkdownSplit => "markdown_split",
            TabViewMode::MarkdownPreview => "markdown_preview",
            TabViewMode::Text => "text",
        }
        .to_owned();
        let ed = self.editor.read(cx);
        let rev = ed
            .app
            .snapshot(tab.view)
            .ok()
            .map_or(0, |s| s.revision().generation());

        // Collect safe relative sibling document references in the same folder (B-P5-04).
        let mut linked = tab.outline.linked_documents.clone();
        if let Ok(Some(cur_path)) = ed.app.document_path(tab.view)
            && let Some(cur_dir) = cur_path.parent()
        {
            for (i, other) in self.tabs.iter().enumerate() {
                if i == tab_idx {
                    continue;
                }
                if let Ok(Some(op)) = ed.app.document_path(other.view)
                    && let Ok(rel) = op.strip_prefix(cur_dir)
                    && let Some(rel_str) = rel.to_str()
                    && validate_relative_doc_ref(rel_str).is_ok()
                    && !linked.iter().any(|existing| existing == rel_str)
                {
                    linked.push(rel_str.to_owned());
                }
            }
        }

        let (selected, collapsed) = if tab_idx == self.active {
            (&self.outline.selected_id, &self.outline.collapsed)
        } else {
            (&tab.outline.selected_id, &tab.outline.collapsed)
        };

        let (node_id_aliases, deleted_node_ids) = tab.outline.link_tracker.to_meta_pairs();

        OutlineSidecarMeta {
            version: momiji_storage::outline_meta::OUTLINE_META_VERSION,
            parse_mode,
            view_mode,
            selected_node_id: selected.map(|id| id.to_string()),
            collapsed_node_ids: collapsed.iter().map(|id| id.to_string()).collect(),
            linked_documents: linked,
            source_revision_hint: rev,
            node_id_aliases,
            deleted_node_ids,
        }
    }

    // -----------------------------------------------------------------------
    // Drag-and-drop & Keyboard handling on the outline tree
    // -----------------------------------------------------------------------

    /// Phase 8-9-2: a left press on the title of the row of `node_id` (the listener's body):
    /// a second press within 400 ms renames; otherwise the item is selected and a drag may
    /// start once the pointer moves `DRAG_START_PX` (D-2).
    pub(super) fn outline_row_pressed(
        &mut self,
        node_id: OutlineNodeId,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = Instant::now();
        let is_double = self.outline.last_click.is_some_and(|(prev_id, t)| {
            prev_id == node_id && now.duration_since(t) < Duration::from_millis(400)
        });
        self.outline.last_click = Some((node_id, now));
        // Phase 8-9-2-R1 (P892-IA-01): nothing of an earlier drag stays open.
        self.restore_drag_expansions();
        // Self-review M-2: the user chose an item; a selection still waiting for a background
        // parse must not take it back.
        self.outline.pending_select = None;
        if is_double {
            self.outline.dragging_id = None;
            self.outline.press = None;
            self.outline.focus_body_after_rename = false;
            self.start_outline_rename(node_id, window, cx);
        } else {
            self.select_outline_node(node_id, false, window, cx);
            self.outline.press = Some((node_id, position));
            self.outline.dragging_id = None;
            self.outline.drop_target = None;
            self.outline.drop_to_root_end = false;
        }
    }

    /// Phase 8-9-2: the pointer is over the row of node `node_idx`, drawn in `slot` (0 = the
    /// first row shown), during a drag (the listener's body). The drop position is taken
    /// inside that row (D-1); a collapsed item opens after 500 ms; the first or last row shown
    /// scrolls the tree by one row.
    pub(super) fn outline_row_hovered(
        &mut self,
        node_idx: usize,
        slot: usize,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.outline_row_hovered_at(node_idx, slot, position, Instant::now(), cx);
    }

    /// Phase 8-9-2-R1 (P892-IA-01): `outline_row_hovered` at the time `now` (the tests give the
    /// time, so that the 500 ms are not waited for). Only an item the dragged one may move
    /// into opens (not the dragged item's own descendants); what opens is recorded in
    /// `drag_expanded`.
    pub(super) fn outline_row_hovered_at(
        &mut self,
        node_idx: usize,
        slot: usize,
        position: Point<Pixels>,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        let Some(drag_id) = self.outline.dragging_id else {
            return;
        };
        let Some(node) = self.outline.tree.nodes.get(node_idx) else {
            return;
        };
        let node_id = node.id;
        if drag_id == node_id {
            // Phase 8-9-2-R1: on its own row the wait for another item restarts.
            self.outline.hover_expand_id = None;
            return;
        }
        let has_children = !node.children.is_empty();
        let row_top = f32::from(self.outline.rows_handle.bounds().origin.y) + slot as f32 * ROW_H;
        let y_in = f32::from(position.y) - row_top;
        let zone = if y_in < 6.0 {
            DropZone::Before
        } else if y_in > ROW_H - 6.0 {
            DropZone::After
        } else {
            DropZone::IntoChild
        };
        self.outline.drop_target = Some((node_id, zone));
        self.outline.drop_to_root_end = false;
        // The dragged item's own descendants never open (looked up only for a collapsed item).
        let may_open = has_children
            && self.outline.collapsed.contains(&node_id)
            && !self
                .outline
                .tree
                .find_by_id(drag_id)
                .is_some_and(|src| self.outline.tree.is_same_or_descendant(src, node_idx));
        if may_open {
            match self.outline.hover_expand_id {
                Some((hid, since)) if hid == node_id => {
                    if now.saturating_duration_since(since) >= HOVER_EXPAND_DELAY {
                        self.outline.collapsed.remove(&node_id);
                        self.outline.drag_expanded.push(node_id);
                        self.outline.hover_expand_id = None;
                    }
                }
                _ => {
                    self.outline.hover_expand_id = Some((node_id, now));
                }
            }
        } else {
            // Another row restarts the wait (before, coming back to an item later could open
            // it at once).
            self.outline.hover_expand_id = None;
        }
        let visible = self.outline.tree.visible_indices(&self.outline.collapsed);
        let max_scroll = self.outline_max_scroll(visible.len());
        let start = self.outline.scroll_offset.min(max_scroll);
        let rows = self.outline_tree_rows();
        let first_visible = visible.get(start).copied();
        let last_visible = visible
            .get((start + rows).min(visible.len()).saturating_sub(1))
            .copied();
        if first_visible == Some(node_idx) && start > 0 {
            self.outline.scroll_offset = start - 1;
        } else if last_visible == Some(node_idx) && start < max_scroll {
            self.outline.scroll_offset = start + 1;
        }
        cx.notify();
    }

    /// Phase 8-9-2: the pointer is over the "move to the root end" strip during a drag.
    pub(super) fn outline_root_strip_hovered(&mut self, cx: &mut Context<Self>) {
        if self.outline.dragging_id.is_some() {
            self.outline.hover_expand_id = None;
            self.outline.drop_target = None;
            self.outline.drop_to_root_end = true;
            cx.notify();
        }
    }

    /// Phase 8-9-2-R1 (P892-IA-01): every move in the window (the shell's root listener; the
    /// pane's own listener sees only moves over the pane): away from the rows the wait to open
    /// an item restarts, so coming back to it later does not open it at once.
    pub(super) fn outline_root_pointer_moved(&mut self, position: Point<Pixels>) {
        if self.outline.dragging_id.is_some()
            && !self.outline.rows_handle.bounds().contains(&position)
        {
            self.outline.hover_expand_id = None;
        }
    }

    /// Phase 8-9-2: the button was released over a row or the root strip.
    pub(super) fn outline_drop_released(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.outline.dragging_id.is_some() {
            self.finish_outline_drag(window, cx);
        }
    }

    /// Phase 8-9-2 (real GUI): the pane width follows the pointer while the resize handle is
    /// held, wherever the pointer is in the window (the root listener calls this too), so a
    /// fast drag into the body still widens the pane.
    ///
    /// Phase 8-9-2-R1 (P892-IA-02): a move with no button held ends the resize, in case the
    /// release was not seen (released outside the window, for example).
    pub(super) fn outline_resize_to(&mut self, x: f32, held: bool, cx: &mut Context<Self>) {
        if self.outline.resizing && !held {
            self.outline_resize_end(cx);
            return;
        }
        if self.outline.resizing {
            let dx = x - self.outline.resize_origin_x;
            let width =
                (self.outline.resize_origin_width + dx).clamp(MIN_PANE_WIDTH, MAX_PANE_WIDTH);
            if width != self.outline.pane_width {
                self.outline.pane_width = width;
                cx.notify();
            }
        }
    }

    /// Phase 8-9-2 (real GUI): a release anywhere ends the resize. Before, a release outside
    /// the pane left it on, and the pane then followed the pointer with no button held.
    pub(super) fn outline_resize_end(&mut self, cx: &mut Context<Self>) {
        if self.outline.resizing {
            self.outline.resizing = false;
            cx.notify();
        }
    }

    /// Phase 8-9-2: the button was released anywhere over the outline pane (after any row).
    pub(super) fn outline_pane_released(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.outline_resize_end(cx);
        self.outline.press = None;
        self.outline.tree_scrollbar_grab = None;
        if self.outline.dragging_id.is_some() {
            self.finish_outline_drag(window, cx);
        }
    }

    /// Phase 8-9-2 (D-2): the button was released outside the pane: nothing is dropped.
    pub(super) fn outline_released_outside(&mut self, cx: &mut Context<Self>) {
        self.outline_resize_end(cx);
        self.outline.press = None;
        self.outline.tree_scrollbar_grab = None;
        if self.outline.dragging_id.is_some() {
            self.cancel_outline_drag(cx);
        }
    }

    /// Phase 8-9-2: the wheel over the tree: two rows a step.
    pub(super) fn outline_tree_wheel(&mut self, delta: ScrollDelta, cx: &mut Context<Self>) {
        let dy = match delta {
            ScrollDelta::Lines(p) => -p.y,
            ScrollDelta::Pixels(p) => -f32::from(p.y) / ROW_H,
        };
        let total = self
            .outline
            .tree
            .visible_indices(&self.outline.collapsed)
            .len();
        let max_scroll = self.outline_max_scroll(total);
        // Self-review M-1: the stored position can be above the largest one (after a collapse,
        // a delete, a taller pane or another tab's position); move from where the tree is shown.
        let shown = self.outline.scroll_offset.min(max_scroll);
        if dy > 0.0 {
            self.outline.scroll_offset = (shown + 2).min(max_scroll);
        } else if dy < 0.0 {
            self.outline.scroll_offset = shown.saturating_sub(2);
        }
        cx.notify();
    }

    /// Phase 8-9-2: ends a drag without moving anything (Escape, released outside the pane or
    /// with no button held any more).
    pub(super) fn cancel_outline_drag(&mut self, cx: &mut Context<Self>) {
        self.restore_drag_expansions();
        self.outline.dragging_id = None;
        self.outline.drop_target = None;
        self.outline.drop_to_root_end = false;
        self.outline.hover_expand_id = None;
        self.outline.press = None;
        cx.notify();
    }

    /// Phase 8-9-2: the pointer moved over the outline pane: starts a drag once a pressed row
    /// was dragged `DRAG_START_PX` (D-2), ends a drag whose button is no longer held, clears
    /// the drop target outside the rows (no stale drop), and drags the scrollbar thumb.
    pub(super) fn outline_pointer_moved(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let held = ev.pressed_button == Some(MouseButton::Left);
        if self.outline.tree_scrollbar_grab.is_some() {
            if held {
                self.outline_scrollbar_drag(f32::from(ev.position.y), cx);
            } else {
                self.outline.tree_scrollbar_grab = None;
            }
        }
        if let Some((id, origin)) = self.outline.press {
            if !held {
                self.outline.press = None;
            } else {
                let dx = f32::from(ev.position.x) - f32::from(origin.x);
                let dy = f32::from(ev.position.y) - f32::from(origin.y);
                if dx.hypot(dy) >= DRAG_START_PX {
                    self.outline.press = None;
                    self.outline.dragging_id = Some(id);
                    self.outline.drop_target = None;
                    self.outline.drop_to_root_end = false;
                    cx.notify();
                }
            }
        }
        if self.outline.dragging_id.is_some() {
            if !held {
                self.cancel_outline_drag(cx);
                return;
            }
            // Outside the rows there is no row target; the root-end strip lies right below the
            // rows area (`ROOT_DROP_H` high, rows plus scrollbar wide).
            let b = self.outline.rows_handle.bounds();
            let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
            let bottom = f32::from(b.origin.y + b.size.height);
            let left = f32::from(b.origin.x);
            let right = left + f32::from(b.size.width) + super::editor::scrollbar::THICKNESS;
            let in_root_strip = y >= bottom && y < bottom + ROOT_DROP_H && x >= left && x <= right;
            let mut changed = false;
            if !b.contains(&ev.position) {
                // Phase 8-9-2-R1: away from the rows the wait to open an item restarts.
                self.outline.hover_expand_id = None;
                if self.outline.drop_target.is_some() {
                    self.outline.drop_target = None;
                    changed = true;
                }
            }
            if !in_root_strip && self.outline.drop_to_root_end {
                self.outline.drop_to_root_end = false;
                changed = true;
            }
            if changed {
                cx.notify();
            }
        }
    }

    /// Phase 8-9-2-R1 (P892-IA-01): closes again what the drag opened by hovering, except
    /// items the user opened or closed since (`toggle_outline_collapse`, the tree keys, expand
    /// or collapse all take them off the list). Items gone from the tree are skipped.
    fn restore_drag_expansions(&mut self) {
        for id in std::mem::take(&mut self.outline.drag_expanded) {
            if self.outline.tree.find_by_id(id).is_some() {
                self.outline.collapsed.insert(id);
            }
        }
    }

    fn finish_outline_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(src_id) = self.outline.dragging_id.take() else {
            return;
        };
        let drop_target = self.outline.drop_target.take();
        let to_root_end = self.outline.drop_to_root_end;
        self.outline.drop_to_root_end = false;
        self.outline.hover_expand_id = None;
        // Phase 8-9-2-R1 (P892-IA-01): before the drop is checked, what the drag opened closes
        // again: a refused or failed drop leaves the tree as it was before the drag, and a drop
        // that is applied opens the moved item's parents when it is revealed.
        self.restore_drag_expansions();

        let Some(src_idx) = self.outline.tree.find_by_id(src_id) else {
            cx.notify();
            return;
        };
        let target = if to_root_end {
            OutlineDropTarget::ToRootEnd
        } else if let Some((dst_id, zone)) = drop_target {
            if dst_id == src_id {
                cx.notify();
                return;
            }
            let Some(dst_idx) = self.outline.tree.find_by_id(dst_id) else {
                cx.notify();
                return;
            };
            match zone {
                DropZone::Before => OutlineDropTarget::Before(dst_idx),
                DropZone::After => OutlineDropTarget::After(dst_idx),
                // Phase 8-9-2 (D-3): the target is expanded only after the move was applied
                // (by revealing the moved item), not before it is validated.
                DropZone::IntoChild => OutlineDropTarget::IntoChild(dst_idx),
            }
        } else {
            cx.notify();
            return;
        };

        // Phase 8-9-2 (D-4): after the move the moved item is selected at the position the plan
        // returns (`apply_outline_edit`); its id changes when its parent does, so the id from
        // before the move is not restored.
        if let Err(err) =
            self.apply_outline_edit(window, cx, |s, t| plan_move_node(s, t, src_idx, target))
        {
            self.report_outline_error(err, cx);
        }
        cx.notify();
    }

    fn outline_tree_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.outline.is_renaming() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let visible = self.outline.tree.visible_indices(&self.outline.collapsed);

        match key {
            "up" if mods.alt => {
                self.outline_move_up(window, cx);
                cx.stop_propagation();
            }
            "down" if mods.alt => {
                self.outline_move_down(window, cx);
                cx.stop_propagation();
            }
            // Phase 8-9-2: ⌥← / ⌥→ collapse / expand the item with its descendants. They are
            // tree keys like ⌥↑ / ⌥↓ (not key-table defaults), so no Option+arrow binding
            // reaches the tree (P8-8-1 K2); the commands can still be given another key.
            "left" if mods.alt => {
                if let Some(sel) = self.outline.selected_id {
                    self.collapse_all_outline(Some(sel), cx);
                }
                cx.stop_propagation();
            }
            "right" if mods.alt => {
                if let Some(sel) = self.outline.selected_id {
                    self.expand_all_outline(Some(sel), cx);
                }
                cx.stop_propagation();
            }
            // Phase 8-9-2: ↑↓ one row, Home/End the first/last row, PageUp/PageDown one
            // screen of rows; the selected row is kept in view with the tree's real height.
            "up" | "down" | "home" | "end" | "pageup" | "pagedown" if !visible.is_empty() => {
                self.outline.pending_select = None;
                let cur = self.outline.selected_id.and_then(|sel| {
                    visible
                        .iter()
                        .position(|&i| self.outline.tree.nodes[i].id == sel)
                });
                let last = visible.len() - 1;
                let page = self.outline_tree_rows().saturating_sub(1).max(1);
                let target = match (key, cur) {
                    ("home", _) | ("up" | "pageup", None) => 0,
                    (_, None) => last,
                    ("up", Some(p)) => p.saturating_sub(1),
                    ("down", Some(p)) => (p + 1).min(last),
                    ("pageup", Some(p)) => p.saturating_sub(page),
                    ("end", Some(_)) => last,
                    (_, Some(p)) => (p + page).min(last),
                };
                if cur != Some(target) {
                    let id = self.outline.tree.nodes[visible[target]].id;
                    self.outline_scroll_row_into_view(target, visible.len());
                    self.select_outline_node(id, false, window, cx);
                }
                cx.stop_propagation();
            }
            "left" => {
                if let Some(sel) = self.outline.selected_id
                    && let Some(idx) = self.outline.tree.find_by_id(sel)
                {
                    let node = &self.outline.tree.nodes[idx];
                    if !node.children.is_empty() && !self.outline.collapsed.contains(&sel) {
                        self.outline.collapsed.insert(sel);
                        self.outline.drag_expanded.retain(|id| *id != sel);
                        cx.notify();
                    } else if let Some(p) = node.parent {
                        let pid = self.outline.tree.nodes[p].id;
                        self.select_outline_node(pid, false, window, cx);
                    }
                }
                cx.stop_propagation();
            }
            "right" => {
                if let Some(sel) = self.outline.selected_id
                    && let Some(idx) = self.outline.tree.find_by_id(sel)
                {
                    let node = &self.outline.tree.nodes[idx];
                    if self.outline.collapsed.remove(&sel) {
                        self.outline.drag_expanded.retain(|id| *id != sel);
                        cx.notify();
                    } else if let Some(&first_child) = node.children.first() {
                        let cid = self.outline.tree.nodes[first_child].id;
                        self.select_outline_node(cid, false, window, cx);
                    }
                }
                cx.stop_propagation();
            }
            "f2" => {
                if let Some(sel) = self.outline.selected_id {
                    self.start_outline_rename(sel, window, cx);
                }
                cx.stop_propagation();
            }
            "enter" | "return" => {
                if let Some(sel) = self.outline.selected_id {
                    self.select_outline_node(sel, true, window, cx);
                }
                cx.stop_propagation();
            }
            "tab" if mods.shift => {
                self.outline_promote(window, cx);
                cx.stop_propagation();
            }
            "tab" => {
                self.outline_demote(window, cx);
                cx.stop_propagation();
            }
            "backspace" | "delete" => {
                self.outline_delete_selected(window, cx);
                cx.stop_propagation();
            }
            "escape" => {
                self.outline.context_menu = None;
                self.cancel_outline_drag(cx);
                cx.stop_propagation();
                cx.notify();
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // GPUI Rendering (Toolbar + Virtualized Tree + D&D + Context Menu + Resize)
    // -----------------------------------------------------------------------

    /// Renders the simplified Nami2000-style left outline pane:
    /// ONLY title search bar and outline tree (no permanent toolbar, no duplicate doc switcher,
    /// no permanent status/help banners). All actions are accessible via popup context menu
    /// (on nodes or blank/empty space), drag-and-drop, keyboard shortcuts, and top menubar.
    pub(super) fn render_outline_pane(
        &self,
        colors: Palette,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if self.active_view_mode() != TabViewMode::Outline || !self.outline.pane_visible {
            return None;
        }

        let visible_indices = self.outline.tree.visible_indices(&self.outline.collapsed);
        let total_visible = visible_indices.len();
        // Phase 8-9-2: as many rows as the tree area holds (as of the last layout), plus the
        // partly shown row at its bottom; no element is built for the other rows.
        let rows = self.outline_tree_rows();
        self.outline.rows_used.set(rows);
        let max_scroll = total_visible.saturating_sub(rows);
        let start = self.outline.scroll_offset.min(max_scroll);
        let end = (start + rows + 1).min(total_visible);
        let window_slice = &visible_indices[start..end];

        // 1. Compact title search bar (connects `search_outline_titles`)
        let hit_count = self.outline.title_search_hits.len();
        let title_search_bar = div()
            .flex()
            .items_center()
            .gap(px(3.))
            .px_2()
            .py(px(4.))
            .bg(colors.chrome)
            .border_b_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.outline.title_search_input.clone()),
            )
            // Phase 8-9-2-R1 (P892-IA-05): the count sits left of the buttons, so ▲ ▼ ＋ keep
            // their place at the right edge whatever its width ("9 / 9", "10 / 12", none);
            // only the field gives the count its width.
            .child(
                div()
                    .id("ol-title-count")
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_size(px(10.))
                    .text_color(colors.secondary)
                    .child(title_search_count_label(
                        self.outline.title_search_shown,
                        hit_count,
                    )),
            )
            .child(
                div()
                    .id("ol-title-prev")
                    .px(px(4.))
                    .py(px(2.))
                    .rounded(px(3.))
                    .cursor_pointer()
                    .text_size(px(10.))
                    .bg(colors.paper)
                    .border_1()
                    .border_color(colors.border)
                    .hover(|s| s.bg(colors.selected))
                    .on_click(cx.listener(|s, _, w, cx| s.outline_step_title_search(false, w, cx)))
                    .child("▲"),
            )
            .child(
                div()
                    .id("ol-title-next")
                    .px(px(4.))
                    .py(px(2.))
                    .rounded(px(3.))
                    .cursor_pointer()
                    .text_size(px(10.))
                    .bg(colors.paper)
                    .border_1()
                    .border_color(colors.border)
                    .hover(|s| s.bg(colors.selected))
                    .on_click(cx.listener(|s, _, w, cx| s.outline_step_title_search(true, w, cx)))
                    .child("▼"),
            )
            .child(
                div()
                    .id("ol-add-btn")
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(3.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .bg(colors.paper)
                    .border_1()
                    .border_color(colors.border)
                    .hover(|s| s.bg(colors.selected))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|s, ev: &MouseDownEvent, _, cx| {
                            s.outline.context_menu = None;
                            if s.outline.add_menu_open.is_some() {
                                s.outline.add_menu_open = None;
                            } else {
                                s.outline.add_menu_open = Some(ev.position);
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .child("＋"),
            );

        // 2. Virtualized outline tree rows (supports right-click on empty/blank space to add items)
        // Phase 8-9-2: the rows area tracks a scroll handle only to know its size; when that
        // size holds another number of rows than this frame was built for, draw once more.
        let rows_listener = {
            let handle = self.outline.rows_handle.clone();
            let used = self.outline.rows_used.clone();
            let weak = cx.weak_entity();
            move |_: Vec<gpui::Bounds<Pixels>>, _: &mut Window, cx: &mut gpui::App| {
                let h = f32::from(handle.bounds().size.height);
                if h <= 0.0 {
                    return;
                }
                // Self-review L-1: bounded, so a layout whose height followed its rows could
                // not grow by one row per frame without end.
                let r = ((h / ROW_H).floor() as usize).clamp(1, MAX_TREE_ROWS);
                if r != used.get() {
                    used.set(r);
                    let weak = weak.clone();
                    cx.spawn(async move |cx| {
                        let _ = weak.update(cx, |_, cx| cx.notify());
                    })
                    .detach();
                }
            }
        };
        let mut rows_col = div()
            .on_children_prepainted(rows_listener)
            .id("ol-tree-rows")
            .track_scroll(&self.outline.rows_handle)
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|s, _, w, cx| {
                    s.outline.context_menu = None;
                    s.outline.tree_focus.focus(w);
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|s, ev: &MouseDownEvent, w, cx| {
                    s.outline.tree_focus.focus(w);
                    s.outline.context_menu = Some((None, ev.position));
                    cx.stop_propagation();
                    cx.notify();
                }),
            );

        if !self.outline.tree.is_empty() {
            let dragging_src_idx = self
                .outline
                .dragging_id
                .and_then(|id| self.outline.tree.find_by_id(id));

            for (slot, &node_idx) in window_slice.iter().enumerate() {
                let node = &self.outline.tree.nodes[node_idx];
                let node_id = node.id;
                let has_children = !node.children.is_empty();
                let is_collapsed = self.outline.collapsed.contains(&node_id);
                let is_selected = self.outline.selected_id == Some(node_id);
                let is_renaming = self.outline.renaming_id == Some(node_id);
                let indent_px = f32::from(node.level.saturating_sub(1)) * 14.0 + 6.0;

                let drop_zone = self
                    .outline
                    .drop_target
                    .and_then(|(tid, z)| (tid == node_id).then_some(z));
                let is_forbidden = match (dragging_src_idx, drop_zone) {
                    (Some(src), Some(zone)) => {
                        let target = match zone {
                            DropZone::Before => OutlineDropTarget::Before(node_idx),
                            DropZone::After => OutlineDropTarget::After(node_idx),
                            DropZone::IntoChild => OutlineDropTarget::IntoChild(node_idx),
                        };
                        self.outline.tree.validate_move_target(src, target).is_err()
                    }
                    _ => false,
                };

                let mut row = div()
                    .id(("ol-row", node_idx))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .h(px(ROW_H))
                    .flex_shrink_0()
                    .pl(px(indent_px))
                    .pr_2()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .bg(if is_selected {
                        colors.selected
                    } else {
                        colors.gutter
                    })
                    .hover(|s| s.bg(colors.selected));

                if let Some(zone) = drop_zone {
                    let guide_color = if is_forbidden {
                        super::theme::active().error
                    } else {
                        colors.accent
                    };
                    row = match zone {
                        DropZone::Before => row.border_t_2().border_color(guide_color),
                        DropZone::After => row.border_b_2().border_color(guide_color),
                        DropZone::IntoChild => row.border_1().border_color(guide_color),
                    };
                }

                let chevron = if has_children {
                    if is_collapsed { "▸" } else { "▾" }
                } else {
                    "·"
                };
                row = row.child(
                    div()
                        .id(("ol-tog", node_idx))
                        .w(px(14.))
                        .text_color(colors.secondary)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |s, _, _, cx| {
                                if has_children {
                                    s.toggle_outline_collapse(node_id, cx);
                                    cx.stop_propagation();
                                }
                            }),
                        )
                        .child(chevron),
                );

                if is_renaming {
                    row = row.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.outline.rename_input.clone()),
                    );
                } else {
                    row = row
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |s, ev: &MouseDownEvent, w, cx| {
                                s.outline_row_pressed(node_id, ev.position, w, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |s, ev: &MouseDownEvent, w, cx| {
                                s.select_outline_node(node_id, false, w, cx);
                                s.outline.context_menu = Some((Some(node_id), ev.position));
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_mouse_move(cx.listener(move |s, ev: &MouseMoveEvent, _, cx| {
                            s.outline_row_hovered(node_idx, slot, ev.position, cx);
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|s, _: &MouseUpEvent, w, cx| {
                                s.outline_drop_released(w, cx);
                            }),
                        )
                        .child(
                            // Phase 8-9-2: a long title ends with an ellipsis.
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(if node.title.is_empty() {
                                    colors.secondary
                                } else {
                                    colors.text
                                })
                                .child(if node.title.is_empty() {
                                    self.t("無題", "Untitled").to_owned()
                                } else {
                                    node.title.clone()
                                }),
                        );
                }

                rows_col = rows_col.child(row);
            }
        }

        // Root-level drop zone (only active/visible while dragging). Phase 8-9-2: below the rows
        // area, so that a full tree never pushes it out of view.
        let mut root_drop_zone = None;
        if self.outline.dragging_id.is_some() {
            let zone = div()
                .id("ol-root-drop")
                .flex_shrink_0()
                .h(px(ROOT_DROP_H))
                .px_2()
                .text_size(px(10.))
                .text_color(colors.secondary)
                .border_t_1()
                .border_color(if self.outline.drop_to_root_end {
                    colors.accent
                } else {
                    colors.border
                })
                .on_mouse_move(cx.listener(|s, _, _, cx| {
                    s.outline_root_strip_hovered(cx);
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|s, _, w, cx| {
                        s.outline_drop_released(w, cx);
                    }),
                )
                .child(self.t(
                    "ここにドロップでルート末尾へ移動",
                    "Drop here to move to root end",
                ));
            root_drop_zone = Some(zone);
        }

        // Phase 8-9-2: a vertical scrollbar beside the rows (rows are its unit; no scroll state
        // of its own).
        let tree_track = f32::from(self.outline.rows_handle.bounds().size.height);
        let thumb = self.outline_scroll_metrics(total_visible).thumb(tree_track);
        let thickness = super::editor::scrollbar::THICKNESS;
        let tree_scrollbar = div()
            .id("ol-tree-scrollbar")
            .relative()
            .flex_shrink_0()
            .w(px(thickness))
            .h_full()
            .bg(colors.chrome)
            .border_l_1()
            .border_color(colors.border)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|s, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    s.outline_scrollbar_press(f32::from(ev.position.y), cx);
                }),
            )
            .children(thumb.map(|(top, length)| {
                div()
                    .absolute()
                    .top(px(top))
                    .left(px(2.0))
                    .w(px(thickness - 4.0))
                    .h(px(length))
                    .rounded(px(4.0))
                    .bg(colors.secondary)
            }));
        let rows_area = div()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(rows_col)
            .child(tree_scrollbar);

        // 3. Resize handle on right border of outline pane
        let resize_handle = div()
            .id("ol-resize-handle")
            .w(px(4.))
            .h_full()
            .cursor_col_resize()
            .bg(colors.border)
            .hover(|s| s.bg(colors.accent))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|s, ev: &MouseDownEvent, _, cx| {
                    s.outline.resizing = true;
                    s.outline.resize_origin_x = f32::from(ev.position.x);
                    s.outline.resize_origin_width = s.outline.pane_width;
                    cx.stop_propagation();
                }),
            );

        let left_switcher = if self.file_tree.visible {
            Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(6.))
                    .py(px(4.))
                    .border_b_1()
                    .border_color(colors.border)
                    .bg(colors.chrome)
                    .text_size(px(11.))
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(3.))
                            .bg(colors.paper)
                            .text_color(colors.text)
                            .child(self.t("アウトライン", "Outline")),
                    )
                    .child(
                        div()
                            .id("left-pane-to-files")
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .text_color(colors.secondary)
                            .hover(|s| s.bg(colors.paper))
                            .on_click(cx.listener(|s, _, w, cx| {
                                s.file_tree.prefer_over_outline = true;
                                s.file_tree.focus.focus(w);
                                cx.notify();
                            }))
                            .child(self.t("ファイル", "Files")),
                    ),
            )
        } else {
            None
        };

        let pane_body = div()
            .id("outline-tree-pane")
            .track_focus(&self.outline.tree_focus)
            .key_context(super::OUTLINE_TREE_CONTEXT)
            .on_key_down(cx.listener(Self::outline_tree_key_down))
            .on_scroll_wheel(cx.listener(move |s, ev: &ScrollWheelEvent, _, cx| {
                s.outline_tree_wheel(ev.delta, cx);
            }))
            .flex()
            .flex_col()
            .w(px(self.outline.pane_width))
            .h_full()
            .bg(colors.gutter)
            .overflow_hidden()
            .children(left_switcher)
            .child(title_search_bar)
            .child(rows_area)
            .children(root_drop_zone);

        Some(
            div()
                .flex()
                .h_full()
                .on_mouse_move(cx.listener(|s, ev: &MouseMoveEvent, _, cx| {
                    s.outline_resize_to(
                        f32::from(ev.position.x),
                        ev.pressed_button == Some(MouseButton::Left),
                        cx,
                    );
                    s.outline_pointer_moved(ev, cx);
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|s, _, w, cx| {
                        s.outline_pane_released(w, cx);
                    }),
                )
                // Phase 8-9-2 (D-2): released outside the pane: no drop, the document is not
                // changed.
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|s, _, _, cx| {
                        s.outline_released_outside(cx);
                    }),
                )
                .child(pane_body)
                .child(resize_handle),
        )
    }

    /// Renders the outline context menu as a true floating popup overlay above the shell so it
    /// NEVER pushes down the outline tree or body layout, clamps within window edges, and closes
    /// on outside click, item selection, or Escape.
    pub(super) fn render_outline_context_menu_overlay(
        &self,
        colors: Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        if let Some(raw_pos) = self.outline.add_menu_open {
            let vp = window.viewport_size();
            let menu_w = 196.0f32;
            let menu_h = 68.0f32;
            let left =
                f32::from(raw_pos.x).clamp(8.0, (f32::from(vp.width) - menu_w - 8.0).max(8.0));
            let top = (f32::from(raw_pos.y) + 12.0)
                .clamp(8.0, (f32::from(vp.height) - menu_h - 8.0).max(8.0));
            let add_item = |id: &'static str, label: &'static str, is_child: bool| {
                div()
                    .id(id)
                    .px_3()
                    .py(px(5.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(colors.text)
                    .hover(|s| s.bg(colors.selected))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |s, _, w, cx| {
                            s.outline.add_menu_open = None;
                            cx.stop_propagation();
                            if is_child {
                                s.outline_add_child(w, cx);
                            } else {
                                s.outline_add_sibling(w, cx);
                            }
                        }),
                    )
                    .child(label)
            };
            let menu = div()
                .id("ol-add-popup-menu")
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(menu_w))
                .py(px(4.))
                .rounded(px(6.))
                .bg(colors.paper)
                .border_1()
                .border_color(colors.border)
                .shadow_md()
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(add_item(
                    "ol-add-sibling-item",
                    self.t("同階層に追加（兄弟）", "Add Sibling Item"),
                    false,
                ))
                .child(add_item(
                    "ol-add-child-item",
                    self.t("子階層に追加（子）", "Add Child Item"),
                    true,
                ));
            return Some(
                div()
                    .id("ol-add-popup-backdrop")
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|s, _, _, cx| {
                            s.outline.add_menu_open = None;
                            cx.notify();
                        }),
                    )
                    .child(menu),
            );
        }

        let (target_opt, raw_pos) = self.outline.context_menu?;
        let vp = window.viewport_size();
        let menu_w = 228.0f32;
        let menu_h = if target_opt.is_some() {
            392.0f32
        } else {
            286.0f32
        };
        let max_x = (f32::from(vp.width) - menu_w - 8.0).max(8.0);
        let max_y = (f32::from(vp.height) - menu_h - 8.0).max(8.0);
        let left = f32::from(raw_pos.x).clamp(8.0, max_x);
        let top = f32::from(raw_pos.y).clamp(8.0, max_y);

        let ctx_item = |id: &'static str, label: &'static str, action: OutlineActionCallback| {
            div()
                .id(id)
                .px_3()
                .py(px(4.))
                .cursor_pointer()
                .text_size(px(12.))
                .text_color(colors.text)
                .hover(|s| s.bg(colors.selected))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |s, _, w, cx| {
                        if let Some(tid) = target_opt {
                            s.outline.selected_id = Some(tid);
                        }
                        s.outline.context_menu = None;
                        cx.stop_propagation();
                        action(s, w, cx);
                    }),
                )
                .child(label)
        };
        let sep = || div().h(px(1.)).my(px(2.)).bg(colors.border);

        let mut menu = div()
            .id("ol-popup-menu")
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(menu_w))
            .py(px(4.))
            .rounded(px(6.))
            .bg(colors.paper)
            .border_1()
            .border_color(colors.border)
            .shadow_md()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());

        if let Some(target_id) = target_opt {
            menu = menu
                .child(ctx_item(
                    "ctx-add-sib",
                    self.t("項目を追加", "Add Item"),
                    Box::new(|s, w, cx| s.outline_add_sibling(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-add-child",
                    self.t("子項目を追加", "Add Child Item"),
                    Box::new(|s, w, cx| s.outline_add_child(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-rename",
                    self.t("名前を変更 (F2)", "Rename (F2)"),
                    Box::new(move |s, w, cx| {
                        s.outline.focus_body_after_rename = false;
                        s.start_outline_rename(target_id, w, cx);
                    }),
                ))
                .child(sep())
                .child(ctx_item(
                    "ctx-up",
                    self.t("上へ移動", "Move Up"),
                    Box::new(|s, w, cx| s.outline_move_up(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-down",
                    self.t("下へ移動", "Move Down"),
                    Box::new(|s, w, cx| s.outline_move_down(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-prom",
                    self.t("階層を上げる", "Promote Level"),
                    Box::new(|s, w, cx| s.outline_promote(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-dem",
                    self.t("階層を下げる", "Demote Level"),
                    Box::new(|s, w, cx| s.outline_demote(w, cx)),
                ))
                .child(sep())
                .child(ctx_item(
                    "ctx-cut",
                    self.t("切り取り", "Cut"),
                    Box::new(|s, w, cx| s.outline_cut_selected(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-copy",
                    self.t("コピー", "Copy"),
                    Box::new(|s, _, cx| s.outline_copy_selected(cx)),
                ))
                .child(ctx_item(
                    "ctx-paste",
                    self.t("貼り付け", "Paste"),
                    Box::new(|s, w, cx| s.outline_paste(false, w, cx)),
                ))
                .child(ctx_item(
                    "ctx-paste-child",
                    self.t("子として貼り付け", "Paste as Child"),
                    Box::new(|s, w, cx| s.outline_paste(true, w, cx)),
                ))
                .child(ctx_item(
                    "ctx-dup",
                    self.t("複製", "Duplicate"),
                    Box::new(|s, w, cx| s.outline_duplicate_selected(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-del",
                    self.t("削除（子項目含む）", "Delete (with Children)"),
                    Box::new(|s, w, cx| s.outline_delete_selected(w, cx)),
                ))
                .child(sep())
                // Phase 8-9-2: the item and all its descendants.
                .child(ctx_item(
                    "ctx-exp-sub",
                    self.t("子孫を含めて展開", "Expand with Descendants"),
                    Box::new(|s, _, cx| {
                        let id = s.outline.selected_id;
                        if id.is_some() {
                            s.expand_all_outline(id, cx);
                        }
                    }),
                ))
                .child(ctx_item(
                    "ctx-col-sub",
                    self.t("子孫を含めて折りたたむ", "Collapse with Descendants"),
                    Box::new(|s, _, cx| {
                        let id = s.outline.selected_id;
                        if id.is_some() {
                            s.collapse_all_outline(id, cx);
                        }
                    }),
                ))
                .child(ctx_item(
                    "ctx-exp-all",
                    self.t("すべて展開", "Expand All"),
                    Box::new(|s, _, cx| s.expand_all_outline(None, cx)),
                ))
                .child(ctx_item(
                    "ctx-col-all",
                    self.t("すべて折り畳み", "Collapse All"),
                    Box::new(|s, _, cx| s.collapse_all_outline(None, cx)),
                ))
                .child(ctx_item(
                    "ctx-link",
                    self.t("ノードリンクをコピー", "Copy Node Link"),
                    Box::new(move |s, _, cx| s.outline_copy_link(target_id, cx)),
                ))
                .child(ctx_item(
                    "ctx-toggle-full",
                    if self.outline.focus_selected_node {
                        self.t("全文を表示（補助）", "Show Full Document")
                    } else {
                        self.t("選択項目の本文のみ表示", "Show Selected Node Body Only")
                    },
                    Box::new(|s, _, cx| {
                        let next = !s.outline.focus_selected_node;
                        s.set_outline_focus_selected_node(next, cx);
                    }),
                ));
        } else {
            menu = menu
                .child(ctx_item(
                    "ctx-blank-add",
                    self.t("項目を追加", "Add Item"),
                    Box::new(|s, w, cx| s.outline_add_sibling(w, cx)),
                ))
                .child(sep())
                .child(ctx_item(
                    "ctx-blank-exp-all",
                    self.t("すべて展開", "Expand All"),
                    Box::new(|s, _, cx| s.expand_all_outline(None, cx)),
                ))
                .child(ctx_item(
                    "ctx-blank-col-all",
                    self.t("すべて折り畳み", "Collapse All"),
                    Box::new(|s, _, cx| s.collapse_all_outline(None, cx)),
                ))
                .child(sep())
                .child(ctx_item(
                    "ctx-blank-mode-auto",
                    self.t("解析: 自動認識", "Parse: Auto"),
                    Box::new(|s, w, cx| s.set_outline_parse_mode(OutlineParseMode::Auto, w, cx)),
                ))
                .child(ctx_item(
                    "ctx-blank-mode-md",
                    self.t("解析: Markdown 見出し", "Parse: Markdown Headings"),
                    Box::new(|s, w, cx| {
                        s.set_outline_parse_mode(OutlineParseMode::MarkdownHeadings, w, cx)
                    }),
                ))
                .child(ctx_item(
                    "ctx-blank-mode-txt",
                    self.t("解析: TXT 階層構造", "Parse: PlainText Hierarchy"),
                    Box::new(|s, w, cx| {
                        s.set_outline_parse_mode(OutlineParseMode::PlainTextHierarchy, w, cx)
                    }),
                ))
                .child(sep())
                .child(ctx_item(
                    "ctx-blank-save-meta",
                    self.t(
                        ".outline.toml メタデータを保存",
                        "Save .outline.toml Metadata",
                    ),
                    Box::new(|s, w, cx| s.outline_save_sidecar_now(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-blank-jump-link",
                    self.t("クリップボードのリンクへ移動", "Jump to Clipboard Link"),
                    Box::new(|s, w, cx| s.outline_jump_to_link_from_clipboard(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-blank-import-portable",
                    self.t("持ち運びファイルを開く…", "Import Portable Outline…"),
                    Box::new(|s, w, cx| s.outline_import_portable_dialog(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-blank-export-portable",
                    self.t("持ち運びファイルを作成", "Export Portable Single File"),
                    Box::new(|s, w, cx| s.outline_export_portable_tab(w, cx)),
                ))
                .child(ctx_item(
                    "ctx-blank-toggle-full",
                    if self.outline.focus_selected_node {
                        self.t("全文を表示（補助）", "Show Full Document")
                    } else {
                        self.t("選択項目の本文のみ表示", "Show Selected Node Body Only")
                    },
                    Box::new(|s, _, cx| {
                        let next = !s.outline.focus_selected_node;
                        s.set_outline_focus_selected_node(next, cx);
                    }),
                ));
        }

        Some(
            div()
                .id("ol-popup-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|s, _, _, cx| {
                        s.outline.context_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|s, _, _, cx| {
                        s.outline.context_menu = None;
                        cx.notify();
                    }),
                )
                .child(menu),
        )
    }
}

/// Phase 8-9-2-R1 (P892-IA-05): the title search count: "n / m" once a hit is shown, "m" before,
/// nothing without hits.
pub(super) fn title_search_count_label(shown: Option<usize>, hit_count: usize) -> String {
    match shown {
        Some(n) if n < hit_count => format!("{} / {hit_count}", n + 1),
        _ if hit_count > 0 => format!("{hit_count}"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::title_search_count_label;

    /// Phase 8-9-2-R1 (P892-IA-05): the count's text (its place is left of the buttons).
    #[test]
    fn title_search_count_label_forms() {
        assert_eq!(title_search_count_label(None, 0), "");
        assert_eq!(title_search_count_label(Some(0), 0), "");
        assert_eq!(title_search_count_label(None, 1), "1");
        assert_eq!(title_search_count_label(Some(0), 1), "1 / 1");
        assert_eq!(title_search_count_label(Some(8), 12), "9 / 12");
        assert_eq!(title_search_count_label(Some(9), 12), "10 / 12");
        assert_eq!(title_search_count_label(Some(12), 12), "12");
    }
}
