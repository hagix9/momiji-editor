// SPDX-License-Identifier: Apache-2.0

//! Phase 4 UI panels (remediated in Phase 4-R1 & Phase 4-R2, extended in Phase 4-EXT):
//! - B-R1-01: Strict encoding for Simple Grep save (no silent UTF-8 fallback, explicit encoding selector)
//! - B-R1-02: Background `do_find` / `do_replace_one` for large documents with request/revision checks
//! - B-R1-03: Full GUI wiring for S03, S23, S47, S49, S64
//! - B-R1-04: Fail-closed selection-scoped search/replace/extract (never falls back to whole document)
//! - B-R1-05: Async Replace-All cancel button & request/revision coordinator
//! - NB-R1-01/02/03: Paginated Simple Grep results, Unicode-safe match highlighting, explicit cancel state

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    ClipboardItem, Context, Entity, Focusable, KeyDownEvent, PromptLevel, SharedString,
    Subscription, Window, div, px,
};
use momiji_core::phase4_extras::{
    DiffSummary, OutlineItem, ReferenceError, ReferenceTarget, keyword_help,
};
use momiji_core::search::{
    DEFAULT_DISPLAY_MAX_MATCHES, DEFAULT_EXTRACT_MAX_BYTES, DEFAULT_EXTRACT_MAX_LINES,
};
use momiji_core::{
    BytePos, Edit, ExtractMode, FileType, LineExtractResult, LineIndex, Revision, SearchError,
    SearchOptions, SearchQuery, Selection, Transaction,
};
use momiji_storage::Encoding;

use super::text_input::{PanelInputEvent, PanelTextInput};
use super::{Palette, Shell, Tab, files};
use crate::extras::LocalDictionary;
use crate::grep::{GrepControl, GrepMatch, GrepRequest, GrepSummary, run_grep};
use crate::search_session::{
    ASYNC_SEARCH_THRESHOLD_BYTES, ExtractLineEndingMode, LockedSelectionScope,
    ReplaceAllCoordinator, ScopeError, ScopeResolution, SearchConditionSnapshot,
    commit_prepared_extract_save, encode_extract_strict, format_extract_output,
    prepare_extract_save_target, resolve_search_scope,
};
use crate::settings::Language;
use crate::{CommandArgs, CommandId, CopyFormat, DocumentId, Mode, ViewId};

const SIMPLE_GREP_PAGE_SIZE: usize = 200;

/// Supported save encoding + BOM presets matching existing `momiji-storage` codecs (B-R2-03).
const SAVE_ENCODING_PRESETS: [(Encoding, bool, &str); 7] = [
    (Encoding::Utf8, false, "UTF-8"),
    (Encoding::Utf8, true, "UTF-8 BOM"),
    (Encoding::Utf16Le, true, "UTF-16LE"),
    (Encoding::Utf16Be, true, "UTF-16BE"),
    (Encoding::ShiftJis, false, "Shift_JIS"),
    (Encoding::Cp932, false, "CP932"),
    (Encoding::EucJp, false, "EUC-JP"),
];

pub(super) fn panel_btn(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    colors: Palette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .px(px(7.))
        .py(px(2.))
        .rounded(px(4.))
        .border_1()
        .border_color(colors.border)
        .bg(colors.paper)
        .hover(|s| s.bg(colors.gutter))
        .cursor_pointer()
        .text_size(px(11.5))
        .on_click(on_click)
        .child(label.into())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SearchScanStatus {
    Idle,
    Searching,
    Cancelled,
    Error(String),
    Done { count: usize, truncated: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BottomPanelTab {
    FolderGrep,
    SimpleGrep,
    Outline,
    Bookmarks,
    Diff,
    RecentFavorites,
    ControlChars,
}

#[derive(Clone, Debug)]
pub(super) struct SimpleGrepState {
    pub(super) source_view: ViewId,
    pub(super) source_doc: DocumentId,
    pub(super) source_revision: Revision,
    pub(super) pattern: String,
    pub(super) mode: ExtractMode,
    pub(super) options: SearchOptions,
    pub(super) running: bool,
    pub(super) cancelled: bool,
    pub(super) result: Option<LineExtractResult>,
    pub(super) error: Option<String>,
    pub(super) page: usize,
    pub(super) save_encoding: Encoding,
    pub(super) save_bom: bool,
    pub(super) eol_mode: ExtractLineEndingMode,
    pub(super) include_line_numbers: bool,
}

#[derive(Clone, Debug)]
pub(super) struct CompletionPopup {
    pub(super) view: ViewId,
    pub(super) doc: DocumentId,
    pub(super) revision: Revision,
    pub(super) caret: BytePos,
    pub(super) file_type: FileType,
    pub(super) prefix: String,
    pub(super) candidates: Vec<String>,
    pub(super) selected: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct DisplayFlags {
    pub(super) show_ruler: bool,
    pub(super) show_line_numbers: bool,
    pub(super) show_whitespace: bool,
    pub(super) show_spaces: bool,
    pub(super) show_fullwidth_spaces: bool,
    pub(super) show_tabs: bool,
    pub(super) show_newlines: bool,
    pub(super) show_eof: bool,
    pub(super) highlight_current_line: bool,
}

impl DisplayFlags {
    pub(super) const fn text_defaults() -> Self {
        Self {
            show_ruler: true,
            show_line_numbers: true,
            show_whitespace: true,
            show_spaces: true,
            show_fullwidth_spaces: true,
            show_tabs: true,
            show_newlines: true,
            show_eof: true,
            highlight_current_line: true,
        }
    }

    pub(super) const fn outline_defaults() -> Self {
        Self {
            show_ruler: false,
            show_line_numbers: true,
            show_whitespace: false,
            show_spaces: false,
            show_fullwidth_spaces: false,
            show_tabs: false,
            show_newlines: false,
            show_eof: false,
            highlight_current_line: true,
        }
    }
}

pub(super) struct Phase4Panels {
    pub(super) show_find: bool,
    pub(super) show_grep: bool,
    pub(super) show_settings: bool,
    pub(super) show_goto: bool,
    pub(super) show_function_keys: bool,
    pub(super) bottom_tab: Option<BottomPanelTab>,

    // NV-01: Native IME-capable single-line inputs
    pub(super) find_input: Entity<PanelTextInput>,
    pub(super) replace_input: Entity<PanelTextInput>,
    pub(super) grep_query_input: Entity<PanelTextInput>,
    pub(super) grep_glob_input: Entity<PanelTextInput>,
    pub(super) goto_input: Entity<PanelTextInput>,
    pub(super) sync_name_input: Entity<PanelTextInput>,
    pub(super) sync_name_target: Option<u64>,
    _input_subs: Vec<Subscription>,

    // B-03 / B-R1-02 / B-R1-04 / B-R1-05 / NB-01
    pub(super) search_options: SearchOptions,
    pub(super) search_status: SearchScanStatus,
    pub(super) search_request_id: u64,
    pub(super) search_cancel: Option<Arc<AtomicBool>>,
    pub(super) find_request_id: u64,
    pub(super) find_cancel: Option<Arc<AtomicBool>>,
    pub(super) replace_coord: ReplaceAllCoordinator,
    pub(super) locked_selection_scope: Option<LockedSelectionScope>,

    // Phase 4-EXT: Simple in-document Grep
    pub(super) simple_grep: Option<SimpleGrepState>,
    pub(super) simple_grep_request_id: u64,
    pub(super) simple_grep_cancel: Option<Arc<AtomicBool>>,

    // S34: Folder Grep
    pub(super) grep_root: Option<PathBuf>,
    pub(super) grep_running: bool,
    pub(super) grep_control: Option<GrepControl>,
    pub(super) grep_summary: Option<GrepSummary>,

    // B-06 / B-R1-03 / B-R2-02: Cached panels & S47 completion + local dictionary
    pub(super) outline_items: Vec<OutlineItem>,
    pub(super) bookmark_items: Vec<(LineIndex, String)>,
    pub(super) diff_summary: Option<(SharedString, SharedString, DiffSummary)>,
    pub(super) completion: Option<CompletionPopup>,
    pub(super) user_dict: LocalDictionary,

    // Settings & independent mode display flags (B-FINAL-01)
    pub(super) text_display: DisplayFlags,
    pub(super) outline_display: DisplayFlags,
    pub(super) match_brackets: bool,
    /// Phase 8-8-4 B-1 / B-2 / F settings.
    pub(super) auto_indent: bool,
    pub(super) indent_with_spaces: bool,
    pub(super) drop_two_files_compare: bool,
    pub(super) syntax_highlight: bool,
}

impl Phase4Panels {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Shell>) -> Self {
        let find_input = cx.new(|cx| PanelTextInput::new("検索語 / Find…", cx));
        let replace_input = cx.new(|cx| PanelTextInput::new("置換後 / Replace…", cx));
        let grep_query_input = cx.new(|cx| PanelTextInput::new("Grep 語句 / Pattern…", cx));
        let grep_glob_input = cx.new(|cx| PanelTextInput::new("対象 / Files (*.rs,*.txt)", cx));
        let goto_input = cx.new(|cx| PanelTextInput::new("行番号 / Line #", cx));
        let sync_name_input = cx.new(|cx| PanelTextInput::new("同期ルート名 / Sync root name", cx));

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(
            &sync_name_input,
            window,
            |shell, _, ev: &PanelInputEvent, _, cx| match ev {
                PanelInputEvent::Submit => {
                    if let Some(id) = shell.panels.sync_name_target {
                        let name = shell.panels.sync_name_input.read(cx).text();
                        shell.rename_sync_root(id, name, cx);
                    }
                }
                PanelInputEvent::Cancel => {
                    shell.panels.sync_name_target = None;
                    cx.notify();
                }
                PanelInputEvent::Changed | PanelInputEvent::Tab { .. } => {}
            },
        ));
        subs.push(cx.subscribe_in(
            &find_input,
            window,
            |shell, _, ev: &PanelInputEvent, window, cx| match ev {
                PanelInputEvent::Changed => shell.on_search_criteria_changed(window, cx),
                PanelInputEvent::Submit => shell.do_find(true, window, cx),
                PanelInputEvent::Cancel => shell.close_find_panel(window, cx),
                PanelInputEvent::Tab { .. } => {
                    shell
                        .panels
                        .replace_input
                        .read(cx)
                        .focus_handle(cx)
                        .focus(window);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &replace_input,
            window,
            |shell, _, ev: &PanelInputEvent, window, cx| match ev {
                PanelInputEvent::Changed => shell.on_replace_text_changed(cx),
                PanelInputEvent::Submit => shell.do_replace_one(window, cx),
                PanelInputEvent::Cancel => shell.close_find_panel(window, cx),
                PanelInputEvent::Tab { .. } => {
                    shell
                        .panels
                        .find_input
                        .read(cx)
                        .focus_handle(cx)
                        .focus(window);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &grep_query_input,
            window,
            |shell, _, ev: &PanelInputEvent, window, cx| match ev {
                PanelInputEvent::Changed => {}
                PanelInputEvent::Submit => shell.start_grep(window, cx),
                PanelInputEvent::Cancel => {
                    shell.panels.show_grep = false;
                    shell.focus_editor(window, cx);
                    cx.notify();
                }
                PanelInputEvent::Tab { .. } => {
                    shell
                        .panels
                        .grep_glob_input
                        .read(cx)
                        .focus_handle(cx)
                        .focus(window);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &grep_glob_input,
            window,
            |shell, _, ev: &PanelInputEvent, window, cx| match ev {
                PanelInputEvent::Changed => {}
                PanelInputEvent::Submit => shell.start_grep(window, cx),
                PanelInputEvent::Cancel => {
                    shell.panels.show_grep = false;
                    shell.focus_editor(window, cx);
                    cx.notify();
                }
                PanelInputEvent::Tab { .. } => {
                    shell
                        .panels
                        .grep_query_input
                        .read(cx)
                        .focus_handle(cx)
                        .focus(window);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &goto_input,
            window,
            |shell, _, ev: &PanelInputEvent, window, cx| match ev {
                PanelInputEvent::Changed => {}
                PanelInputEvent::Submit => shell.do_goto_line(window, cx),
                PanelInputEvent::Cancel => {
                    shell.panels.show_goto = false;
                    shell.focus_editor(window, cx);
                    cx.notify();
                }
                PanelInputEvent::Tab { .. } => {}
            },
        ));

        Self {
            show_find: false,
            show_grep: false,
            show_settings: false,
            show_goto: false,
            show_function_keys: false,
            bottom_tab: None,
            find_input,
            replace_input,
            sync_name_input,
            sync_name_target: None,
            grep_query_input,
            grep_glob_input,
            goto_input,
            _input_subs: subs,
            search_options: SearchOptions {
                wrap_around: true,
                ..Default::default()
            },
            search_status: SearchScanStatus::Idle,
            search_request_id: 0,
            search_cancel: None,
            find_request_id: 0,
            find_cancel: None,
            replace_coord: ReplaceAllCoordinator::default(),
            locked_selection_scope: None,
            simple_grep: None,
            simple_grep_request_id: 0,
            simple_grep_cancel: None,
            grep_root: None,
            grep_running: false,
            grep_control: None,
            grep_summary: None,
            outline_items: Vec::new(),
            bookmark_items: Vec::new(),
            diff_summary: None,
            completion: None,
            user_dict: LocalDictionary::default(),
            text_display: DisplayFlags::text_defaults(),
            outline_display: DisplayFlags::outline_defaults(),
            match_brackets: true,
            auto_indent: true,
            indent_with_spaces: false,
            drop_two_files_compare: false,
            syntax_highlight: true,
        }
    }

    /// Returns the currently focused visible `PanelTextInput`, if any, so global
    /// edit actions (`Cmd+A/C/X/V/Z`) route to the active panel field rather than
    /// leaking into the main document editor.
    pub(super) fn focused_input(
        &self,
        window: &Window,
        cx: &gpui::App,
    ) -> Option<Entity<PanelTextInput>> {
        if self.show_find {
            if self.find_input.read(cx).focus_handle(cx).is_focused(window) {
                return Some(self.find_input.clone());
            }
            if self
                .replace_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            {
                return Some(self.replace_input.clone());
            }
        }
        if self.show_grep {
            if self
                .grep_query_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            {
                return Some(self.grep_query_input.clone());
            }
            if self
                .grep_glob_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            {
                return Some(self.grep_glob_input.clone());
            }
        }
        if self.show_goto && self.goto_input.read(cx).focus_handle(cx).is_focused(window) {
            return Some(self.goto_input.clone());
        }
        None
    }
}

fn recent_store_path() -> Option<PathBuf> {
    super::user_dirs::config_dir().map(|dir| dir.join("recent.tsv"))
}

impl Shell {
    pub(super) fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.read(cx).focus_handle(cx).focus(window);
        self.focus_drawn_surface(window, cx);
    }

    pub(super) fn load_recent_from_disk(&mut self, cx: &mut Context<Self>) {
        if self.isolated {
            return;
        }
        if let Some(path) = recent_store_path()
            && let Ok(loaded) = crate::extras::RecentAndFavorites::load_from_file(&path)
        {
            self.editor.update(cx, |ed, _| {
                *ed.app.recent_and_favorites_mut() = loaded;
            });
        }
        self.refresh_recent_menu(cx);
    }

    /// Phase 8-8-3: rebuilds File > Open Recent when the recent list changed.
    pub(super) fn refresh_recent_menu(&self, cx: &Context<Self>) {
        let recent: Vec<PathBuf> = self
            .editor
            .read(cx)
            .app
            .recent_and_favorites()
            .recent()
            .iter()
            .take(super::RECENT_MENU_MAX)
            .cloned()
            .collect();
        let changed = super::RECENT_MENU_PATHS.lock().is_ok_and(|mut m| {
            if *m == recent {
                false
            } else {
                *m = recent;
                true
            }
        });
        if changed {
            super::install_menus_with_ai(cx, self.language, self.ai.settings.enabled);
        }
    }

    /// Phase 8-8-3: removes one entry from the recent list (no file access).
    pub(super) fn remove_recent_file(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        let removed = self.editor.update(cx, |ed, _| {
            ed.app.recent_and_favorites_mut().remove_recent(path)
        });
        if removed {
            self.save_recent_to_disk(cx);
        }
        cx.notify();
    }

    pub(super) fn clear_recent_files(&mut self, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |ed, _| ed.app.recent_and_favorites_mut().clear_recent());
        self.save_recent_to_disk(cx);
        cx.notify();
    }

    pub(super) fn save_recent_to_disk(&self, cx: &Context<Self>) {
        self.refresh_recent_menu(cx);
        if self.isolated {
            return;
        }
        if let Some(path) = recent_store_path() {
            let _ = self
                .editor
                .read(cx)
                .app
                .recent_and_favorites()
                .save_to_file(&path);
        }
    }

    pub(super) fn cancel_background_search(&mut self) {
        if let Some(flag) = self.panels.search_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.panels.search_request_id = self.panels.search_request_id.wrapping_add(1);
    }

    pub(super) fn cancel_background_find(&mut self) {
        if let Some(flag) = self.panels.find_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.panels.find_request_id = self.panels.find_request_id.wrapping_add(1);
    }

    pub(super) fn cancel_simple_grep(&mut self) {
        if let Some(flag) = self.panels.simple_grep_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.panels.simple_grep_request_id = self.panels.simple_grep_request_id.wrapping_add(1);
        if let Some(sg) = self.panels.simple_grep.as_mut()
            && sg.running
        {
            sg.running = false;
            sg.cancelled = true;
        }
    }

    pub(super) fn current_search_condition(&self, cx: &Context<Self>) -> SearchConditionSnapshot {
        SearchConditionSnapshot {
            pattern: self.panels.find_input.read(cx).text(),
            replacement: self.panels.replace_input.read(cx).text(),
            options: self.panels.search_options,
            scope: self.resolve_active_scope(cx).ok().flatten(),
        }
    }

    /// B-R2-01: Invalidates ALL affected in-flight async operations whenever search
    /// criteria change (pattern, regex, case, whole-word, in-selection, locked scope).
    /// Completed Simple Grep results are preserved as independent snapshots (clearly badged).
    pub(super) fn on_search_criteria_changed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_background_search();
        self.cancel_background_find();
        self.panels.replace_coord.invalidate();
        if self
            .panels
            .simple_grep
            .as_ref()
            .is_some_and(|sg| sg.running)
        {
            self.cancel_simple_grep();
        }
        self.schedule_search_highlights(window, cx);
    }

    /// B-R2-01: Invalidates in-flight async single-replace and replace-all whenever
    /// the replacement text changes (even if document revision is unchanged).
    pub(super) fn on_replace_text_changed(&mut self, cx: &mut Context<Self>) {
        self.cancel_background_find();
        self.panels.replace_coord.invalidate();
        cx.notify();
    }

    pub(super) fn cancel_replace_all(&mut self, cx: &mut Context<Self>) {
        if self.panels.replace_coord.cancel_user() {
            self.notice = Some(
                self.t(
                    "一括置換をキャンセルしました（文書は変更されていません）",
                    "Replace All cancelled (document unchanged)",
                )
                .into(),
            );
            cx.notify();
        }
    }

    pub(super) fn invalidate_for_tab_or_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_background_search();
        self.cancel_background_find();
        self.panels.replace_coord.invalidate();
        self.panels.completion = None;
        if self.panels.show_find {
            self.schedule_search_highlights(window, cx);
        } else {
            self.panels.search_status = SearchScanStatus::Idle;
            self.editor
                .update(cx, |ed, cx| ed.set_search_matches(Vec::new(), cx));
        }
    }

    pub(super) fn run_phase4_command(
        &mut self,
        command: CommandId,
        args: CommandArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_phase4_command_ok(command, args, window, cx);
    }

    fn run_phase4_command_ok(
        &mut self,
        command: CommandId,
        args: CommandArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let res = self
            .editor
            .update(cx, |editor, cx| editor.dispatch_command(command, args, cx));
        let ok = res.is_ok();
        if let Err(err) = res {
            self.report(err, cx);
        } else {
            self.panels.replace_coord.invalidate();
            self.panels.completion = None;
            if self.panels.show_find {
                self.schedule_search_highlights(window, cx);
            }
        }
        cx.notify();
        ok
    }

    /// Phase 8-8-4 §0.3: why an editing command must not run now, checked BEFORE anything
    /// changes. `Some(None)`: the keystroke belongs to a text field or the outline tree (ignore
    /// silently); `Some(Some(reason))`: refuse with a notice; `None`: allowed.
    pub(super) fn edit_refusal(
        &self,
        window: &Window,
        cx: &gpui::App,
    ) -> Option<Option<&'static str>> {
        if super::text_field_has_focus(window) || self.outline.tree_focus.is_focused(window) {
            return Some(None);
        }
        self.document_edit_refusal(cx)
    }

    /// The part of `edit_refusal` that does not depend on the keyboard focus: used by inserts
    /// started from a button or a dialog (timestamp, file, snippet), where the focus is not
    /// the editor's.
    pub(super) fn document_edit_refusal(&self, cx: &gpui::App) -> Option<Option<&'static str>> {
        if self.any_ime_composing(cx) {
            return Some(Some(self.t(
                "日本語入力の変換中は実行できません（確定または取り消してから実行してください）",
                "Not available while text is being composed (commit or cancel it first)",
            )));
        }
        let read_only = self.t(
            "この表示は読み取り専用のため編集できません",
            "This view is read-only and cannot be edited",
        );
        if let Some(tab) = self.tabs.get(self.active)
            && (tab.large_file.is_some()
                || tab.lazy_large_file.is_some()
                || tab.folder_compare_tab.is_some()
                || tab.restore_slot_id.is_some())
        {
            return Some(Some(read_only));
        }
        if self.active_view_mode() == super::outline_panel::TabViewMode::MarkdownPreview {
            return Some(Some(self.t(
                "プレビュー表示中は編集できません（編集表示に切り替えてください）",
                "Switch to an editing view to edit (the preview cannot be edited)",
            )));
        }
        let editor = self.editor.read(cx);
        if editor.held_input.is_some() {
            return Some(Some(
                self.t(super::startup_input::WAIT_JA, super::startup_input::WAIT_EN),
            ));
        }
        if let Some(diff_id) = self.active_diff_tab_id() {
            let blocked = self.diff_tabs.get(&diff_id).is_none_or(|dt| {
                dt.side_view(dt.active_pane).is_none()
                    || dt.side_read_only(dt.active_pane, &editor.app)
            }) || self.large_diff_tabs.contains_key(&diff_id);
            if blocked {
                return Some(Some(read_only));
            }
        }
        if editor
            .app
            .view_state(editor.view)
            .is_ok_and(|st| st.read_only)
        {
            return Some(Some(read_only));
        }
        None
    }

    /// Phase 8-8-4 (source review M3): inserts text into the active document through the
    /// same checks as the editing commands (IME composition, read-only, placeholder), without
    /// the keyboard-focus check. The composing text is never committed by the insert. Returns
    /// true when the text was inserted.
    pub(super) fn insert_text_checked(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.clear_chord_cmd_k();
        if let Some(reason) = self.document_edit_refusal(cx) {
            if let Some(reason) = reason {
                self.notice = Some(reason.into());
            }
            cx.notify();
            return false;
        }
        self.run_phase4_command_ok(
            CommandId::ReplaceSelection,
            CommandArgs::Text(text),
            window,
            cx,
        )
    }

    /// Phase 8-8-5 Stage C: the insert target of an asynchronous file insert, taken when it
    /// starts. `None` (with a notice) when the active view cannot be edited.
    pub(super) fn file_insert_target(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<FileInsertTarget> {
        if let Some(reason) = self.document_edit_refusal(cx) {
            if let Some(reason) = reason {
                self.notice = Some(reason.into());
            }
            cx.notify();
            return None;
        }
        let editor = self.editor.read(cx);
        let view = editor.view;
        let state = editor.app.view_state(view).ok()?;
        let revision = editor.app.snapshot(view).ok()?.revision();
        self.file_insert_generation = self.file_insert_generation.wrapping_add(1);
        Some(FileInsertTarget {
            generation: self.file_insert_generation,
            view,
            document: state.document,
            revision,
            selections: state.selections,
        })
    }

    /// Phase 8-8-5 Stage C (IA-04): inserts `text` into the target fixed when the insert
    /// started, never into another document. Refused with a notice (nothing changes) when a
    /// newer insert started, the target tab is no longer the shown one (switched, closed,
    /// another session), the document changed since, or it cannot be edited now (read-only,
    /// composing, preview). The focus is not moved. Returns true when the text was inserted.
    pub(super) fn insert_file_text(
        &mut self,
        target: &FileInsertTarget,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let refusal: Option<&'static str> = if target.generation != self.file_insert_generation {
            Some(self.t(
                "新しいファイル挿入を開始したため、前の挿入結果は使いませんでした",
                "A newer file insert was started; the earlier result was not used",
            ))
        } else if self.editor.read(cx).view != target.view
            || self
                .editor
                .read(cx)
                .app
                .view_state(target.view)
                .map_or(true, |st| st.document != target.document)
        {
            Some(self.t(
                "挿入を開始したタブが表示されていないため、ファイルを挿入しませんでした",
                "Not inserted: the tab where the insert started is no longer shown",
            ))
        } else if let Some(reason) = self.document_edit_refusal(cx) {
            Some(reason.unwrap_or(self.t(
                "この表示は編集できないため、ファイルを挿入しませんでした",
                "Not inserted: this view cannot be edited",
            )))
        } else if self
            .editor
            .read(cx)
            .app
            .snapshot(target.view)
            .map_or(true, |snap| snap.revision() != target.revision)
        {
            Some(self.t(
                "挿入を開始した後に文書が変更されたため、ファイルを挿入しませんでした",
                "Not inserted: the document changed after the insert started",
            ))
        } else if self
            .editor
            .read(cx)
            .app
            .view_state(target.view)
            .map_or(true, |st| st.selections != target.selections)
        {
            // Phase 8-8-5 (design review L3): moving the caret does not change the revision;
            // the text is inserted only where the user still has it.
            Some(self.t(
                "挿入を開始した後にカーソルや選択範囲が変わったため、ファイルを挿入しませんでした",
                "Not inserted: the caret or selection changed after the insert started",
            ))
        } else {
            None
        };
        if let Some(reason) = refusal {
            self.notice = Some(reason.into());
            cx.notify();
            return false;
        }
        let result = self.editor.update(cx, |ed, cx| {
            let result = ed.app.replace_selections_at(
                target.view,
                target.revision,
                &target.selections,
                text,
            );
            cx.notify();
            result
        });
        match result {
            Ok(()) => {
                self.panels.replace_coord.invalidate();
                self.panels.completion = None;
                if self.panels.show_find {
                    self.schedule_search_highlights(window, cx);
                }
                cx.notify();
                true
            }
            Err(crate::AppError::Edit(momiji_core::EditError::StaleRevision)) => {
                self.notice = Some(
                    self.t(
                        "挿入を開始した後に文書が変更されたため、ファイルを挿入しませんでした",
                        "Not inserted: the document changed after the insert started",
                    )
                    .into(),
                );
                cx.notify();
                false
            }
            Err(err) => {
                self.report(err, cx);
                false
            }
        }
    }

    /// Applies `edit_refusal`; true when the command must not run.
    pub(super) fn edit_blocked(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        match self.edit_refusal(window, cx) {
            None => false,
            Some(None) => true,
            Some(Some(reason)) => {
                self.notice = Some(reason.into());
                cx.notify();
                true
            }
        }
    }

    /// Phase 8-8-4: every editing command from a menu or shortcut runs through here (one
    /// transaction, refused before any change; see `edit_refusal`).
    pub(super) fn run_edit_command(
        &mut self,
        command: CommandId,
        args: CommandArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_chord_cmd_k();
        if self.edit_blocked(window, cx) {
            return;
        }
        self.run_phase4_command(command, args, window, cx);
    }

    /// Phase 8-8-4 B-7/B-8: the whitespace, sort and duplicate commands. They work on the
    /// selected lines, or on the whole document when nothing is selected; the notice says which.
    pub(super) fn run_scoped_edit_command(
        &mut self,
        command: CommandId,
        args: CommandArgs,
        (ja, en): (&'static str, &'static str),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_chord_cmd_k();
        if self.edit_blocked(window, cx) {
            return;
        }
        let (whole, single_line) = {
            let ed = self.editor.read(cx);
            let selections = ed
                .app
                .view_state(ed.view)
                .map(|st| st.selections)
                .unwrap_or_default();
            let whole = selections.iter().all(|s| s.range().is_empty());
            // Any line span (as the command takes it) of the non-empty selections that covers
            // one line only: the core would take the whole document for it, so sort / dedup is
            // refused (source review M1 / cycle 2 MED-1: the same span rule as the core, CRLF
            // and multi-byte line ends included).
            let picked: Vec<momiji_core::Selection> = selections
                .iter()
                .copied()
                .filter(|s| !s.range().is_empty())
                .collect();
            let single_line = !whole
                && ed.app.snapshot(ed.view).ok().is_none_or(|snap| {
                    momiji_core::ops::line_spans(&snap, &picked)
                        .map_or(true, |spans| spans.iter().any(|sp| sp.end - sp.start <= 1))
                });
            (whole, single_line)
        };
        let sorts = matches!(
            command,
            CommandId::SortLinesAscending
                | CommandId::SortLinesDescending
                | CommandId::DeduplicateLines
                | CommandId::DeduplicateLinesIgnoreCase
        );
        if sorts && single_line {
            self.notice = Some(
                self.t(
                    "並べ替え・重複削除は 2 行以上を選択して実行してください（選択なしで文書全体）",
                    "Select two or more lines to sort or remove duplicates (no selection: whole document)",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let revision = |s: &Self, cx: &gpui::App| {
            let ed = s.editor.read(cx);
            ed.app.view_state(ed.view).map(|st| st.revision).ok()
        };
        let before = revision(self, cx);
        if self.run_phase4_command_ok(command, args, window, cx)
            // Phase 8-8-6: a background bulk edit says how it ended when it ends.
            && !self.editor.read(cx).bulk_running()
        {
            let scope = if whole {
                self.t("文書全体", "whole document")
            } else {
                self.t("選択範囲の行", "selected lines")
            };
            // Source review L6: say so when nothing had to change.
            self.notice = Some(if revision(self, cx) == before {
                format!(
                    "{}（{scope}）",
                    self.t("変更する箇所はありませんでした", "Nothing to change")
                )
                .into()
            } else {
                format!("{}（{scope}）", self.t(ja, en)).into()
            });
            cx.notify();
        }
    }

    /// Phase 8-8-4 B-4: the line comment prefix of the active document, or the reason there
    /// is none (JSON, Markdown, plain text).
    pub(super) fn line_comment_prefix(&self, cx: &gpui::App) -> Result<&'static str, &'static str> {
        use momiji_core::syntax::FileType;
        let ed = self.editor.read(cx);
        let ext = ed.app.document_path(ed.view).ok().flatten().and_then(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
        });
        match ed.app.file_type(ed.view).unwrap_or_default() {
            FileType::Rust | FileType::CStyle => Ok("//"),
            FileType::Python | FileType::Shell => Ok("#"),
            FileType::Json => Err(self.t(
                "JSON にはコメントがないため実行できません",
                "JSON has no comments",
            )),
            FileType::Markdown | FileType::PlainText => match ext.as_deref() {
                Some("toml" | "yaml" | "yml") => Ok("#"),
                Some("jsx" | "tsx" | "mjs" | "cjs") => Ok("//"),
                _ => Err(self.t(
                    "この文書の形式では行コメントを使用できません",
                    "Line comments are not available for this file type",
                )),
            },
        }
    }

    pub(super) fn toggle_line_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_chord_cmd_k();
        if self.edit_blocked(window, cx) {
            return;
        }
        match self.line_comment_prefix(cx) {
            Ok(prefix) => self.run_phase4_command(
                CommandId::ToggleLineComment,
                CommandArgs::Text(prefix.to_owned()),
                window,
                cx,
            ),
            Err(reason) => {
                self.notice = Some(reason.into());
                cx.notify();
            }
        }
    }

    /// Phase 8-8-4 B-7: trailing whitespace; in Markdown a hard break (two spaces) is kept.
    pub(super) fn trim_trailing_command(&self, cx: &gpui::App) -> CommandId {
        let ed = self.editor.read(cx);
        if ed.app.file_type(ed.view).ok() == Some(momiji_core::syntax::FileType::Markdown) {
            CommandId::TrimTrailingKeepHardBreaks
        } else {
            CommandId::TrimTrailing
        }
    }

    pub(super) fn indent_args(&self) -> CommandArgs {
        CommandArgs::Indent {
            tab_width: self.tab_width,
            use_spaces: self.panels.indent_with_spaces,
        }
    }

    pub(super) fn close_find_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panels.show_find = false;
        self.cancel_background_search();
        self.cancel_background_find();
        self.panels.replace_coord.invalidate();
        self.panels.search_status = SearchScanStatus::Idle;
        self.panels.locked_selection_scope = None;
        self.editor
            .update(cx, |ed, cx| ed.set_search_matches(Vec::new(), cx));
        self.focus_editor(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panels.show_find {
            self.close_find_panel(window, cx);
            return;
        }
        self.panels.show_find = true;
        let selected = {
            let ed = self.editor.read(cx);
            ed.app
                .view_state(ed.view)
                .ok()
                .and_then(|st| st.selections.first().copied())
                .filter(|s| !s.range().is_empty())
                .and_then(|s| {
                    ed.app
                        .snapshot(ed.view)
                        .ok()
                        .and_then(|snap| snap.text(s.range()).ok())
                })
                .filter(|s| !s.contains('\n') && s.len() <= 128)
        };
        if let Some(sel) = selected {
            self.panels
                .find_input
                .update(cx, |inp, cx| inp.set_text(&sel, cx));
        }
        if self.panels.search_options.in_selection {
            self.capture_selection_scope(cx);
        }
        self.panels
            .find_input
            .read(cx)
            .focus_handle(cx)
            .focus(window);
        self.schedule_search_highlights(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_grep(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panels.show_grep = !self.panels.show_grep;
        if self.panels.show_grep {
            self.panels.bottom_tab = Some(BottomPanelTab::FolderGrep);
            if self.panels.grep_root.is_none() {
                self.panels.grep_root = self
                    .editor
                    .read(cx)
                    .app
                    .document_path(self.editor.read(cx).view)
                    .ok()
                    .flatten()
                    .and_then(|p| p.parent().map(PathBuf::from))
                    .or_else(|| std::env::current_dir().ok());
            }
            self.panels
                .grep_query_input
                .read(cx)
                .focus_handle(cx)
                .focus(window);
        } else {
            if self.panels.bottom_tab == Some(BottomPanelTab::FolderGrep) {
                self.panels.bottom_tab = None;
            }
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    pub(super) fn toggle_goto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panels.show_goto = !self.panels.show_goto;
        if self.panels.show_goto {
            self.panels
                .goto_input
                .update(cx, |inp, cx| inp.set_text("", cx));
            self.panels
                .goto_input
                .read(cx)
                .focus_handle(cx)
                .focus(window);
        } else {
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    /// Captures and locks the current editor selection as the search/replace/simple-grep scope (B-R1-04).
    pub(super) fn capture_selection_scope(&mut self, cx: &mut Context<Self>) -> bool {
        let ed = self.editor.read(cx);
        let view = ed.view;
        let locked = ed.app.view_state(view).ok().and_then(|st| {
            let r = st.selections.first()?.range();
            (!r.is_empty()).then_some(LockedSelectionScope {
                view,
                doc: st.document,
                revision: st.revision,
                range: r,
            })
        });
        let ok = locked.is_some();
        self.panels.locked_selection_scope = locked;
        ok
    }

    fn describe_scope_error(&self, err: ScopeError) -> &'static str {
        match err {
            ScopeError::NotLocked | ScopeError::EmptySelection => self.t(
                "選択範囲検索が有効ですが有効な選択範囲がありません（範囲を選択して「選択範囲」を再指定してください）",
                "In-Selection search is ON but no valid selection is locked; select text and re-lock",
            ),
            ScopeError::TabChanged | ScopeError::DocumentChanged => self.t(
                "タブまたは文書が切り替わったため選択範囲が無効です（「選択範囲」を再指定してください）",
                "Selection scope invalidated after tab/document switch; re-lock selection",
            ),
            ScopeError::RevisionChanged => self.t(
                "文書が編集されたため固定選択範囲が無効になりました（「選択範囲」を再指定してください）",
                "Locked selection scope invalidated after edit; re-lock selection",
            ),
        }
    }

    /// B-R1-04 + Phase 5 §12: Fail-closed scope resolution. Never falls back to whole document
    /// when `in_selection` or an outline node/subtree scope is active.
    pub(super) fn resolve_active_scope(
        &self,
        cx: &Context<Self>,
    ) -> Result<Option<Range<BytePos>>, ScopeError> {
        let ed = self.editor.read(cx);
        let Ok(st) = ed.app.view_state(ed.view) else {
            return Err(ScopeError::NotLocked);
        };
        if self.active_view_mode() == super::outline_panel::TabViewMode::Outline
            && (self.outline.focus_selected_node
                || self.outline.search_scope
                    != super::outline_panel::OutlineSearchScope::WholeDocument)
        {
            if self.outline.tree.revision != st.revision {
                return Err(ScopeError::RevisionChanged);
            }
            let Some(sel_id) = self.outline.selected_id else {
                return Err(ScopeError::NotLocked);
            };
            // When only one outline node is shown for editing, fail-closed restrict search/replace/simple-grep
            // to the focused node's own range unless explicitly widened? No: focus mode hides
            // outside nodes, so always constrain to the focused node's own range (B-P5-R1-03).
            if self.outline.focus_selected_node {
                return self
                    .compute_focus_byte_range(cx)
                    .map(Some)
                    .ok_or(ScopeError::NotLocked);
            }
            let include_subtree = self.outline.search_scope
                == super::outline_panel::OutlineSearchScope::SelectedSubtree;
            return self
                .outline
                .tree
                .search_scope_for_node(sel_id, include_subtree)
                .map(Some)
                .ok_or(ScopeError::NotLocked);
        }
        match resolve_search_scope(
            self.panels.search_options.in_selection,
            self.panels.locked_selection_scope.as_ref(),
            ed.view,
            st.document,
            st.revision,
        ) {
            ScopeResolution::WholeDocument => Ok(None),
            ScopeResolution::Locked(r) => Ok(Some(r)),
            ScopeResolution::Invalid(e) => Err(e),
        }
    }

    /// B-03 / B-R1-04 / NB-01: Debounced background search scan with fail-closed scope and revision checks.
    pub(super) fn schedule_search_highlights(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_background_search();
        let query_text = self.panels.find_input.read(cx).text();
        if !self.panels.show_find || query_text.is_empty() {
            self.panels.search_status = SearchScanStatus::Idle;
            self.editor
                .update(cx, |ed, cx| ed.set_search_matches(Vec::new(), cx));
            cx.notify();
            return;
        }
        let scope = match self.resolve_active_scope(cx) {
            Ok(s) => s,
            Err(err) => {
                let msg = self.describe_scope_error(err);
                self.panels.search_status = SearchScanStatus::Error(msg.to_owned());
                self.notice = Some(msg.into());
                self.editor
                    .update(cx, |ed, cx| ed.set_search_matches(Vec::new(), cx));
                cx.notify();
                return;
            }
        };
        let opts = self.panels.search_options;
        let compiled = match SearchQuery::compile(&query_text, opts) {
            Ok(q) => q,
            Err(err) => {
                self.panels.search_status = SearchScanStatus::Error(err.to_string());
                self.editor
                    .update(cx, |ed, cx| ed.set_search_matches(Vec::new(), cx));
                cx.notify();
                return;
            }
        };

        let (view, doc_id, rev, snap) = {
            let ed = self.editor.read(cx);
            let Ok(st) = ed.app.view_state(ed.view) else {
                return;
            };
            let Ok(snap) = ed.app.snapshot(ed.view) else {
                return;
            };
            (ed.view, st.document, st.revision, snap)
        };
        let req_id = self.panels.search_request_id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.panels.search_cancel = Some(cancel.clone());
        self.panels.search_status = SearchScanStatus::Searching;
        cx.notify();

        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            background.timer(Duration::from_millis(60)).await;
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let cancel_bg = cancel.clone();
            let scan = background
                .spawn(async move {
                    compiled.find_all_with_control(
                        &snap,
                        scope,
                        DEFAULT_DISPLAY_MAX_MATCHES,
                        Some(&cancel_bg),
                    )
                })
                .await;

            let _ = weak.update_in(cx, |shell, _, cx| {
                if shell.panels.search_request_id != req_id {
                    return;
                }
                let still_matches = {
                    let ed = shell.editor.read(cx);
                    ed.view == view
                        && ed
                            .app
                            .view_state(ed.view)
                            .is_ok_and(|st| st.document == doc_id && st.revision == rev)
                };
                if !still_matches {
                    return;
                }
                match scan {
                    Ok(res) if res.cancelled => {
                        shell.panels.search_status = SearchScanStatus::Cancelled;
                    }
                    Ok(res) => {
                        let ranges: Vec<_> = res.matches.into_iter().map(|m| m.range).collect();
                        shell.panels.search_status = SearchScanStatus::Done {
                            count: res.total_count,
                            truncated: res.truncated,
                        };
                        shell
                            .editor
                            .update(cx, |ed, cx| ed.set_search_matches(ranges, cx));
                    }
                    Err(err) => {
                        shell.panels.search_status = SearchScanStatus::Error(err.to_string());
                        shell
                            .editor
                            .update(cx, |ed, cx| ed.set_search_matches(Vec::new(), cx));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// B-R1-02 / B-R1-04: Finds next/previous match, offloading large documents (>256 KiB)
    /// to the background executor with request_id, ViewId, DocumentId, and Revision checks.
    pub(super) fn do_find(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let pattern = self.panels.find_input.read(cx).text();
        if pattern.is_empty() {
            return;
        }
        if self
            .tabs
            .get(self.active)
            .is_some_and(|t| t.large_file.is_some())
        {
            let is_regex = self.panels.search_options.regex;
            self.start_large_file_search(pattern, is_regex, window, cx);
            return;
        }
        let scope = match self.resolve_active_scope(cx) {
            Ok(s) => s,
            Err(err) => {
                self.notice = Some(self.describe_scope_error(err).into());
                cx.notify();
                return;
            }
        };
        let opts = self.panels.search_options;
        let query = match SearchQuery::compile(&pattern, opts) {
            Ok(q) => q,
            Err(err) => {
                self.notice = Some(err.to_string().into());
                cx.notify();
                return;
            }
        };
        self.cancel_background_find();
        let (view, doc_id, rev, snap, cur) = {
            let ed = self.editor.read(cx);
            let Ok(st) = ed.app.view_state(ed.view) else {
                return;
            };
            let Ok(snap) = ed.app.snapshot(ed.view) else {
                return;
            };
            let cur = st
                .selections
                .first()
                .copied()
                .unwrap_or(Selection::caret(BytePos(0)));
            (ed.view, st.document, st.revision, snap, cur)
        };
        self.editor
            .update(cx, |ed, _| ed.app.record_search(&pattern));

        let from = if forward {
            if let Some(ref sc) = scope {
                if cur.range().end > sc.start && cur.range().end < sc.end {
                    cur.range().end
                } else {
                    sc.start
                }
            } else {
                cur.range().end
            }
        } else if let Some(ref sc) = scope {
            if cur.range().start > sc.start && cur.range().start <= sc.end {
                cur.range().start
            } else {
                sc.end
            }
        } else {
            cur.range().start
        };

        if snap.byte_len() <= ASYNC_SEARCH_THRESHOLD_BYTES {
            let found = if forward {
                query.find_next(&snap, from, scope)
            } else {
                query.find_previous(&snap, from, scope)
            };
            match found {
                Ok(Some(m)) => {
                    let _ = self.editor.update(cx, |ed, cx| {
                        ed.dispatch_command(
                            CommandId::SetSelection,
                            CommandArgs::Selections(vec![Selection {
                                anchor: m.range.start,
                                head: m.range.end,
                            }]),
                            cx,
                        )
                    });
                    self.notice = None;
                }
                Ok(None) => {
                    self.notice = Some(
                        self.t("一致する箇所がありません", "No matches found")
                            .into(),
                    );
                }
                Err(err) => self.report(err.into(), cx),
            }
            cx.notify();
            return;
        }

        // Large document (>256 KiB): run off the GUI thread.
        let req_id = self.panels.find_request_id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.panels.find_cancel = Some(cancel.clone());
        self.notice = Some(self.t("検索中…", "Searching…").into());
        cx.notify();

        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let found = background
                .spawn(async move {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(SearchError::Cancelled);
                    }
                    if forward {
                        query.find_next(&snap, from, scope)
                    } else {
                        query.find_previous(&snap, from, scope)
                    }
                })
                .await;

            let _ = weak.update_in(cx, |shell, _, cx| {
                if shell.panels.find_request_id != req_id {
                    return;
                }
                shell.panels.find_cancel = None;
                let still_valid = {
                    let ed = shell.editor.read(cx);
                    ed.view == view
                        && ed
                            .app
                            .view_state(ed.view)
                            .is_ok_and(|st| st.document == doc_id && st.revision == rev)
                };
                if !still_valid {
                    return;
                }
                match found {
                    Ok(Some(m)) => {
                        let _ = shell.editor.update(cx, |ed, cx| {
                            ed.dispatch_command(
                                CommandId::SetSelection,
                                CommandArgs::Selections(vec![Selection {
                                    anchor: m.range.start,
                                    head: m.range.end,
                                }]),
                                cx,
                            )
                        });
                        shell.notice = None;
                    }
                    Ok(None) => {
                        shell.notice = Some(
                            shell
                                .t("一致する箇所がありません", "No matches found")
                                .into(),
                        );
                    }
                    Err(SearchError::Cancelled) => {
                        shell.notice = Some(
                            shell
                                .t("検索をキャンセルしました", "Search cancelled")
                                .into(),
                        );
                    }
                    Err(err) => shell.report(err.into(), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// B-R1-02 / B-R1-04: Single replacement with fail-closed scope and background preparation on large docs.
    pub(super) fn do_replace_one(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pattern = self.panels.find_input.read(cx).text();
        if pattern.is_empty() {
            return;
        }
        let scope = match self.resolve_active_scope(cx) {
            Ok(s) => s,
            Err(err) => {
                self.notice = Some(self.describe_scope_error(err).into());
                cx.notify();
                return;
            }
        };
        let replacement = self.panels.replace_input.read(cx).text();
        let opts = self.panels.search_options;
        let query = match SearchQuery::compile(&pattern, opts) {
            Ok(q) => q,
            Err(err) => {
                self.notice = Some(err.to_string().into());
                cx.notify();
                return;
            }
        };
        let (view, doc_id, rev, snap, sel, read_only) = {
            let ed = self.editor.read(cx);
            let Ok(st) = ed.app.view_state(ed.view) else {
                return;
            };
            let Ok(snap) = ed.app.snapshot(ed.view) else {
                return;
            };
            let sel = st
                .selections
                .first()
                .copied()
                .unwrap_or(Selection::caret(BytePos(0)));
            (ed.view, st.document, st.revision, snap, sel, st.read_only)
        };
        if read_only {
            self.notice = Some(
                self.t(
                    "読み取り専用のため置換できません",
                    "Cannot replace in read-only document",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.editor.update(cx, |ed, _| {
            ed.app.record_search(&pattern);
            ed.app.record_replace(&replacement);
        });

        if snap.byte_len() <= ASYNC_SEARCH_THRESHOLD_BYTES {
            match query.replace_one_in_scope(&snap, sel.range(), scope, &replacement) {
                Ok(Some(tx)) => {
                    let applied = self.editor.update(cx, |ed, cx| {
                        ed.app.apply_checked_transaction(ed.view, rev, tx)?;
                        cx.notify();
                        Ok::<(), crate::AppError>(())
                    });
                    match applied {
                        Ok(()) => {
                            self.notice = None;
                            self.do_find(true, window, cx);
                        }
                        Err(err) => self.report(err, cx),
                    }
                }
                Ok(None) => self.do_find(true, window, cx),
                Err(err) => self.report(err.into(), cx),
            }
            cx.notify();
            return;
        }

        // B-R2-01: Single replace and Replace All are mutually exclusive.
        self.panels.replace_coord.invalidate();
        // Large document: prepare single replacement off the GUI thread.
        self.cancel_background_find();
        let req_id = self.panels.find_request_id;
        let expected_cond = self.current_search_condition(cx);
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let prep = background
                .spawn(async move {
                    query.replace_one_in_scope(&snap, sel.range(), scope, &replacement)
                })
                .await;
            let _ = weak.update_in(cx, |shell, w, cx| {
                if shell.panels.find_request_id != req_id {
                    return;
                }
                let still_valid = {
                    let ed = shell.editor.read(cx);
                    ed.view == view
                        && ed
                            .app
                            .view_state(ed.view)
                            .is_ok_and(|st| st.document == doc_id && st.revision == rev)
                } && shell.current_search_condition(cx) == expected_cond;
                if !still_valid {
                    return;
                }
                match prep {
                    Ok(Some(tx)) => {
                        let applied = shell.editor.update(cx, |ed, cx| {
                            ed.app.apply_checked_transaction(ed.view, rev, tx)?;
                            cx.notify();
                            Ok::<(), crate::AppError>(())
                        });
                        match applied {
                            Ok(()) => {
                                shell.notice = None;
                                shell.do_find(true, w, cx);
                            }
                            Err(err) => shell.report(err, cx),
                        }
                    }
                    Ok(None) => shell.do_find(true, w, cx),
                    Err(err) => shell.report(err.into(), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// B-01 / B-02 / B-R1-04 / B-R1-05: Async Replace-All with coordinator, cancel button,
    /// fail-closed selection scope, and full request/revision validation.
    pub(super) fn do_replace_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pattern = self.panels.find_input.read(cx).text();
        if pattern.is_empty() {
            return;
        }
        let scope = match self.resolve_active_scope(cx) {
            Ok(s) => s,
            Err(err) => {
                self.notice = Some(self.describe_scope_error(err).into());
                cx.notify();
                return;
            }
        };
        let replacement = self.panels.replace_input.read(cx).text();
        let opts = self.panels.search_options;
        let query = match SearchQuery::compile(&pattern, opts) {
            Ok(q) => q,
            Err(err) => {
                self.notice = Some(err.to_string().into());
                cx.notify();
                return;
            }
        };
        let (view, doc_id, rev, read_only) = {
            let ed = self.editor.read(cx);
            let Ok(st) = ed.app.view_state(ed.view) else {
                return;
            };
            (ed.view, st.document, st.revision, st.read_only)
        };
        if read_only {
            self.notice = Some(
                self.t(
                    "読み取り専用のため置換できません",
                    "Cannot replace in read-only document",
                )
                .into(),
            );
            cx.notify();
            return;
        }

        // Phase 8-8-6-R1: one large background edit at a time in the whole application. A
        // running bulk edit, undo or redo, or a Replace All still finishing its cancellation,
        // is never cancelled by this start: the start is refused instead.
        let permit = match crate::bulk_gate::BulkGate::global()
            .try_acquire(crate::bulk_gate::BulkKind::ReplaceAll)
        {
            Ok(permit) => permit,
            Err(_) => {
                self.report(crate::AppError::BulkEditBusy, cx);
                return;
            }
        };

        // B-R2-01: Cancel any in-flight async find / single-replace before starting Replace All.
        self.cancel_background_find();
        let condition = SearchConditionSnapshot {
            pattern,
            replacement: replacement.clone(),
            options: opts,
            scope: scope.clone(),
        };
        let ticket = self
            .panels
            .replace_coord
            .begin(view, doc_id, rev, condition);
        self.notice = Some(
            self.t(
                "一括置換を準備中…（「置換中止」でキャンセル可能）",
                "Preparing Replace All… (click Cancel Replace to abort)",
            )
            .into(),
        );
        cx.notify();

        // Phase 8-8-6 (Stage E): the plan, the new text and the undo entry are prepared in the
        // background; the GUI only checks the target and swaps the prepared state in, so a
        // large Replace All no longer stops the window while it is applied.
        let input = self.editor.update(cx, |ed, _| {
            ed.app
                .bulk_replace_all_begin(view, query, scope, replacement, ticket.cancel.clone())
        });
        let input = match input {
            Ok(input) => input,
            Err(err) => {
                self.panels
                    .replace_coord
                    .finish_error(ticket.request_id, false);
                self.report(err, cx);
                return;
            }
        };
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            // Held until the prepared result below has been committed or dropped.
            let _permit = permit;
            let res = background.spawn(async move { input.run() }).await;

            let _ = weak.update_in(cx, |shell, w, cx| match res {
                Ok(prepared) => {
                    let cur = {
                        let ed = shell.editor.read(cx);
                        ed.app
                            .view_state(ed.view)
                            .ok()
                            .map(|st| (ed.view, st.document, st.revision))
                    };
                    let Some((cur_v, cur_d, cur_r)) = cur else {
                        return;
                    };
                    let cur_cond = shell.current_search_condition(cx);
                    if shell
                        .panels
                        .replace_coord
                        .finish_and_validate(&ticket, cur_v, cur_d, cur_r, &cur_cond)
                        .is_err()
                    {
                        return;
                    }
                    let applied = shell.editor.update(cx, |ed, cx| {
                        let count = ed.app.bulk_edit_commit(prepared)?;
                        cx.notify();
                        Ok::<usize, crate::AppError>(count.unwrap_or(0))
                    });
                    match applied {
                        Ok(0) => {
                            shell.notice = Some(
                                shell
                                    .t("置換対象が見つかりません", "No occurrences to replace")
                                    .into(),
                            );
                        }
                        Ok(count) => {
                            let msg = if shell.language == Language::Japanese {
                                format!("{count} 件を一括置換しました")
                            } else {
                                format!("Replaced {count} occurrences")
                            };
                            shell.notice = Some(msg.into());
                            shell.schedule_search_highlights(w, cx);
                        }
                        Err(err) => shell.report(err, cx),
                    }
                    cx.notify();
                }
                Err(err) => {
                    let was_cancelled = matches!(
                        err,
                        crate::AppError::Edit(momiji_core::EditError::Cancelled)
                            | crate::AppError::Search(SearchError::Cancelled)
                    );
                    if shell
                        .panels
                        .replace_coord
                        .finish_error(ticket.request_id, was_cancelled)
                    {
                        if was_cancelled {
                            shell.notice = Some(
                                shell
                                    .t(
                                        "一括置換をキャンセルしました（文書は変更されていません）",
                                        "Replace All cancelled (document unchanged)",
                                    )
                                    .into(),
                            );
                        } else if let crate::AppError::Search(search) = &err {
                            shell.notice = Some(search.to_string().into());
                        } else {
                            // e.g. too large to undo: the same notice as before Phase 8-8-6.
                            shell.report(err, cx);
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn do_goto_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.panels.goto_input.read(cx).text();
        let trimmed = raw.trim();
        if let Ok(line) = trimmed.parse::<usize>()
            && line >= 1
        {
            self.run_phase4_command(CommandId::GotoLine, CommandArgs::Line(line), window, cx);
            self.panels.show_goto = false;
            self.focus_editor(window, cx);
        } else {
            self.notice = Some(
                self.t(
                    "1 以上の行番号を入力してください",
                    "Enter a line number >= 1",
                )
                .into(),
            );
        }
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Phase 4-EXT: Simple in-document Grep (B-R1-01 / B-R1-04 / NB-R1-01..03)
    // -----------------------------------------------------------------------

    pub(super) fn start_simple_grep(
        &mut self,
        mode: ExtractMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_simple_grep();
        let scope = match self.resolve_active_scope(cx) {
            Ok(s) => s,
            Err(err) => {
                self.notice = Some(self.describe_scope_error(err).into());
                cx.notify();
                return;
            }
        };
        let pattern = self.panels.find_input.read(cx).text();
        let opts = self.panels.search_options;
        let query = match SearchQuery::compile(&pattern, opts) {
            Ok(q) => q,
            Err(err) => {
                self.notice = Some(err.to_string().into());
                cx.notify();
                return;
            }
        };

        let (view, doc_id, rev, snap, src_enc, src_bom) = {
            let ed = self.editor.read(cx);
            let Ok(st) = ed.app.view_state(ed.view) else {
                return;
            };
            let Ok(snap) = ed.app.snapshot(ed.view) else {
                return;
            };
            let (enc, bom) = ed
                .app
                .file_info(ed.view)
                .map(|i| (i.encoding, false))
                .unwrap_or((Encoding::Utf8, false));
            (ed.view, st.document, st.revision, snap, enc, bom)
        };
        let req_id = self.panels.simple_grep_request_id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.panels.simple_grep_cancel = Some(cancel.clone());
        self.panels.bottom_tab = Some(BottomPanelTab::SimpleGrep);
        self.panels.simple_grep = Some(SimpleGrepState {
            source_view: view,
            source_doc: doc_id,
            source_revision: rev,
            pattern: pattern.clone(),
            mode,
            options: opts,
            running: true,
            cancelled: false,
            result: None,
            error: None,
            page: 0,
            save_encoding: src_enc,
            save_bom: src_bom,
            eol_mode: ExtractLineEndingMode::PreserveOriginal,
            include_line_numbers: false,
        });
        cx.notify();

        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = background
                .spawn(async move {
                    query.extract_lines(
                        &snap,
                        scope,
                        mode,
                        DEFAULT_EXTRACT_MAX_LINES,
                        DEFAULT_EXTRACT_MAX_BYTES,
                        Some(&cancel),
                    )
                })
                .await;

            let _ = weak.update_in(cx, |shell, _, cx| {
                if shell.panels.simple_grep_request_id != req_id {
                    return;
                }
                shell.panels.simple_grep_cancel = None;
                if let Some(sg) = shell.panels.simple_grep.as_mut() {
                    sg.running = false;
                    match res {
                        Ok(extracted) => {
                            sg.cancelled = extracted.cancelled;
                            sg.result = Some(extracted);
                            sg.error = None;
                            sg.page = 0;
                        }
                        Err(err) => {
                            sg.error = Some(err.to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn simple_grep_cycle_encoding(&mut self, cx: &mut Context<Self>) {
        if let Some(sg) = self.panels.simple_grep.as_mut() {
            let idx = SAVE_ENCODING_PRESETS
                .iter()
                .position(|&(e, b, _)| e == sg.save_encoding && b == sg.save_bom)
                .map_or(0, |i| (i + 1) % SAVE_ENCODING_PRESETS.len());
            let (enc, bom, _) = SAVE_ENCODING_PRESETS[idx];
            sg.save_encoding = enc;
            sg.save_bom = bom;
            cx.notify();
        }
    }

    pub(super) fn simple_grep_cycle_eol(&mut self, cx: &mut Context<Self>) {
        if let Some(sg) = self.panels.simple_grep.as_mut() {
            sg.eol_mode = sg.eol_mode.next();
            cx.notify();
        }
    }

    pub(super) fn simple_grep_toggle_line_numbers(&mut self, cx: &mut Context<Self>) {
        if let Some(sg) = self.panels.simple_grep.as_mut() {
            sg.include_line_numbers = !sg.include_line_numbers;
            cx.notify();
        }
    }

    pub(super) fn simple_grep_open_in_new_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sg) = self.panels.simple_grep.as_ref() else {
            return;
        };
        let Some(res) = sg.result.as_ref() else {
            return;
        };
        if res.truncated {
            self.notice = Some(
                self.t(
                    "抽出結果が上限で打ち切られています（不完全な結果のため全件ではありません）",
                    "Extraction reached resource cap (partial output)",
                )
                .into(),
            );
        }
        let text = format_extract_output(res, sg.eol_mode, sg.include_line_numbers);
        let label = match (self.language, sg.mode) {
            (Language::Japanese, ExtractMode::MatchingLines) => format!("一致行：{}", sg.pattern),
            (Language::Japanese, ExtractMode::NonMatchingLines) => {
                format!("非一致行：{}", sg.pattern)
            }
            (Language::English, ExtractMode::MatchingLines) => format!("Matched: {}", sg.pattern),
            (Language::English, ExtractMode::NonMatchingLines) => {
                format!("Unmatched: {}", sg.pattern)
            }
        };
        self.open_text_in_new_tab(&text, label, window, cx);
    }

    pub(super) fn simple_grep_copy(&mut self, cx: &mut Context<Self>) {
        let Some(sg) = self.panels.simple_grep.as_ref() else {
            return;
        };
        let Some(res) = sg.result.as_ref() else {
            return;
        };
        let text = format_extract_output(res, sg.eol_mode, sg.include_line_numbers);
        crate::native::clipboard::write(cx, ClipboardItem::new_string(text));
        let msg = if self.language == Language::Japanese {
            format!("抽出結果 {} 行をコピーしました", res.total_matched_lines)
        } else {
            format!("Copied {} extracted lines", res.total_matched_lines)
        };
        self.notice = Some(msg.into());
        cx.notify();
    }

    /// B-R1-01 / B-R2-03: Strict encoding, explicit line-ending mode, explicit overwrite confirmation,
    /// same-source rejection, and reuse of `momiji-storage` safe save substrate.
    pub(super) fn simple_grep_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sg) = self.panels.simple_grep.as_ref() else {
            return;
        };
        let Some(res) = sg.result.as_ref() else {
            return;
        };
        if res.truncated || res.cancelled || sg.cancelled {
            self.notice = Some(
                self.t(
                    "不完全またはキャンセル済みの抽出結果は直接保存できません（新規タブで確認してください）",
                    "Refusing to save truncated or cancelled extraction directly",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let encoding = sg.save_encoding;
        let bom = sg.save_bom;
        let eol_mode = sg.eol_mode;
        let include_line_numbers = sg.include_line_numbers;
        let formatted = format_extract_output(res, eol_mode, include_line_numbers);

        // Strict pre-check before opening save dialog: never silently fall back to UTF-8.
        if let Err(err) = encode_extract_strict(&formatted, encoding, bom) {
            let msg = if self.language == Language::Japanese {
                format!(
                    "文字コード {} で表現できない文字があるため保存を中止しました（抽出結果は保持されています）。別の文字コードを選択してください: {err}",
                    files::encoding_label(encoding)
                )
            } else {
                format!(
                    "Save stopped: characters unrepresentable in {} (results preserved). Choose another encoding: {err}",
                    files::encoding_label(encoding)
                )
            };
            self.notice = Some(msg.into());
            cx.notify();
            return;
        }

        let res_clone = res.clone();
        let source_path = self
            .editor
            .read(cx)
            .app
            .document_path(sg.source_view)
            .ok()
            .flatten();

        let receiver = files::pick_save_path(cx, None, self.language);
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(Some(path)) = receiver.await else {
                return;
            };
            let target_for_prepare = path.clone();
            let src_for_prepare = source_path.clone();
            let prepared = background
                .spawn(async move {
                    prepare_extract_save_target(src_for_prepare.as_deref(), &target_for_prepare)
                })
                .await;
            let prepared = match prepared {
                Ok(p) => p,
                Err(crate::search_session::ExtractSaveError::SameAsSource) => {
                    let _ = weak.update_in(cx, |shell, _, cx| {
                        shell.notice = Some(
                            shell
                                .t(
                                    "元文書と同じ保存先への上書きは拒否されました。別のファイル名を指定してください。",
                                    "Refused to overwrite the source document. Choose a different path.",
                                )
                                .into(),
                        );
                        cx.notify();
                    });
                    return;
                }
                Err(err) => {
                    let _ = weak.update_in(cx, |shell, _, cx| {
                        let msg = if shell.language == Language::Japanese {
                            format!("保存先の確認に失敗しました（結果は保持されています）: {err}")
                        } else {
                            format!("Failed to inspect destination (results preserved): {err}")
                        };
                        shell.notice = Some(msg.into());
                        cx.notify();
                    });
                    return;
                }
            };
            if prepared.requires_overwrite_confirmation() {
                let confirm = weak.update_in(cx, |shell, w, cx| {
                    w.prompt(
                        PromptLevel::Warning,
                        shell.t(
                            "既存のファイルを上書きしますか？",
                            "Overwrite existing file?",
                        ),
                        Some(&path.display().to_string()),
                        &[
                            shell.t("上書き保存", "Overwrite"),
                            shell.t("キャンセル", "Cancel"),
                        ],
                        cx,
                    )
                });
                let confirmed = match confirm {
                    Ok(rx) => matches!(rx.await, Ok(0)),
                    Err(_) => false,
                };
                if !confirmed {
                    let _ = weak.update_in(cx, |shell, _, cx| {
                        shell.notice = Some(
                            shell
                                .t(
                                    "上書き保存をキャンセルしました（抽出結果は保持されています）",
                                    "Overwrite cancelled (extracted results preserved)",
                                )
                                .into(),
                        );
                        cx.notify();
                    });
                    return;
                }
            }
            let saved = background
                .spawn(async move {
                    commit_prepared_extract_save(
                        prepared,
                        &res_clone,
                        encoding,
                        bom,
                        eol_mode,
                        include_line_numbers,
                    )
                })
                .await;
            let _ = weak.update_in(cx, |shell, _, cx| {
                match saved {
                    Ok(()) => {
                        let msg = if shell.language == Language::Japanese {
                            format!(
                                "抽出結果を保存しました ({}): {}",
                                files::encoding_label(encoding),
                                path.display()
                            )
                        } else {
                            format!(
                                "Saved extracted lines ({}): {}",
                                files::encoding_label(encoding),
                                path.display()
                            )
                        };
                        shell.notice = Some(msg.into());
                    }
                    Err(err) => {
                        let msg = if shell.language == Language::Japanese {
                            format!("抽出結果の保存に失敗しました（結果は保持されています）: {err}")
                        } else {
                            format!("Failed to save extracted lines (results preserved): {err}")
                        };
                        shell.notice = Some(msg.into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn simple_grep_jump_to_line(
        &mut self,
        line: LineIndex,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sg) = self.panels.simple_grep.as_ref() else {
            return;
        };
        let (src_view, src_doc, src_rev) = (sg.source_view, sg.source_doc, sg.source_revision);
        let tab_idx = self.tabs.iter().position(|t| t.view == src_view);
        let Some(idx) = tab_idx else {
            self.notice = Some(
                self.t(
                    "元文書のタブは閉じられています",
                    "Source document tab was closed",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        if idx != self.active && self.refuse_while_composing(cx) {
            return;
        }
        self.activate_tab(idx, window, cx);
        let current = self.editor.read(cx).app.view_state(src_view).ok();
        let Some(st) = current else {
            return;
        };
        if st.document != src_doc || st.revision != src_rev {
            self.notice = Some(
                self.t(
                    "元文書が変更されたため移動を中止しました（再抽出してください）",
                    "Source document changed since extraction; re-run Simple Grep",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.editor.update(cx, |ed, cx| {
            if let Ok(snap) = ed.app.snapshot(src_view)
                && let Ok(lr) = snap.line_range(line, false)
            {
                let _ = ed.dispatch_command(
                    CommandId::SetSelection,
                    CommandArgs::Selections(vec![Selection::caret(lr.start)]),
                    cx,
                );
            }
        });
        self.focus_editor(window, cx);
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // S34: Folder Grep
    // -----------------------------------------------------------------------

    pub(super) fn pick_grep_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = files::pick_directory(cx, self.language);
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Some(dir)) = receiver.await {
                let _ = weak.update_in(cx, |shell, _, cx| {
                    shell.panels.grep_root = Some(dir);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn start_grep(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.panels.grep_query_input.read(cx).text();
        if query.is_empty() {
            return;
        }
        let Some(root) = self.panels.grep_root.clone() else {
            self.notice = Some(
                self.t("検索フォルダを選択してください", "Select a folder to Grep")
                    .into(),
            );
            cx.notify();
            return;
        };
        if let Some(ctrl) = &self.panels.grep_control {
            ctrl.cancel();
        }
        let mut req = GrepRequest::new(root, query, self.panels.search_options);
        req.stream_large_files = true;
        req.file_pattern = self.panels.grep_glob_input.read(cx).text();
        let control = GrepControl::new();
        self.panels.grep_control = Some(control.clone());
        self.panels.grep_running = true;
        self.panels.grep_summary = None;
        self.panels.bottom_tab = Some(BottomPanelTab::FolderGrep);
        cx.notify();

        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let result = background
                .spawn(async move { run_grep(&req, &control) })
                .await;
            let _ = weak.update_in(cx, |shell, _, cx| {
                shell.panels.grep_running = false;
                shell.panels.grep_control = None;
                match result {
                    Ok(summary) => {
                        shell.panels.grep_summary = Some(summary);
                        shell.notice = None;
                    }
                    Err(err) => {
                        shell.notice = Some(err.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn cancel_grep(&mut self, cx: &mut Context<Self>) {
        if let Some(ctrl) = &self.panels.grep_control {
            ctrl.cancel();
        }
        self.panels.grep_running = false;
        cx.notify();
    }

    pub(super) fn open_path_in_new_tab(
        &mut self,
        path: PathBuf,
        target_line: Option<LineIndex>,
        expected_mod: Option<std::time::SystemTime>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
        if super::network_guard::is_known_network_path(&path) {
            // Phase 8-8-3 (source review M3): an open reserved by the duplicate check must not
            // stay reserved when it is refused here.
            self.opening_paths.remove(&path);
            self.refuse_network_location(cx);
            return;
        }
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            // Phase 8-6-2B A-04: Run large-file lstat check OFF the GUI thread.
            let p_chk = path.clone();
            let is_large = background
                .spawn(async move { super::phase7_runtime::is_large_file_path(&p_chk) })
                .await;
            if is_large {
                super::startup_input::wait_for_composition(&weak, cx).await;
                // Phase 10-4: it stays reserved until its tab is there.
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.open_large_file_tab(path, None, w, cx);
                });
                return;
            }
            let opened = files::load(&background, path.clone(), None).await;
            let current_mod = if expected_mod.is_some() {
                let meta_path = path.clone();
                background
                    .spawn(async move {
                        std::fs::metadata(&meta_path)
                            .ok()
                            .and_then(|m| m.modified().ok())
                    })
                    .await
            } else {
                None
            };
            let changed = expected_mod.is_some() && current_mod != expected_mod;
            super::startup_input::wait_for_composition(&weak, cx).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.opening_paths.remove(&path);
                s.finish_open_path_in_new_tab(path, target_line, changed, opened, w, cx);
            });
        })
        .detach();
    }

    fn finish_open_path_in_new_tab(
        &mut self,
        path: PathBuf,
        target_line: Option<LineIndex>,
        changed: bool,
        opened: Result<crate::OpenDocument, crate::AppError>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let s = self;
        {
            match opened {
                Ok(doc) => {
                    let added = s.editor.update(cx, |editor, _| {
                        let id = editor.app.attach_opened(doc)?;
                        editor.app.add_view(id, Mode::Text)
                    });
                    if let Ok(view) = added {
                        s.save_recent_to_disk(cx);
                        let label: SharedString = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                            .into();
                        s.tabs.push(Tab::new(view, label));
                        let new_idx = s.tabs.len() - 1;
                        s.register_external_watcher(view, path.clone(), w, cx);
                        s.activate_tab(new_idx, w, cx);
                        // Load outline sidecar asynchronously AFTER opening the body tab so a
                        // stalled network sidecar never blocks editing the document body, and
                        // bind completion strictly to (view, doc_id, path, req_id, settings_gen)
                        // (B-P8-3-R1-05 / B-P8-3-R2-03).
                        s.spawn_async_sidecar_load(view, path.clone(), w, cx);
                        if let Some(line) = target_line {
                            s.editor.update(cx, |ed, cx| {
                                let pos = ed
                                    .app
                                    .snapshot(view)
                                    .ok()
                                    .and_then(|snap| {
                                        let clamped = LineIndex(
                                            line.0.min(snap.line_count().saturating_sub(1)),
                                        );
                                        snap.line_range(clamped, false).ok().map(|r| r.start)
                                    })
                                    .unwrap_or(BytePos(0));
                                let _ = ed.dispatch_command(
                                    CommandId::SetSelection,
                                    CommandArgs::Selections(vec![Selection::caret(pos)]),
                                    cx,
                                );
                            });
                        }
                        // Phase 8-9-1-R1 (P891-IA-02): the same initial view as the open dialog
                        // (after the caret moved, so a preview shows the target line).
                        s.apply_initial_view_mode(view, &path, w, cx);
                        s.look_for_leftover_saves(&path, w, cx);
                        if changed {
                            s.notice = Some(
                                s.t(
                                    "Grep 後に対象ファイルが変更されています（最新内容を開きました）",
                                    "File changed since Grep; opened latest version",
                                )
                                .into(),
                            );
                        }
                    }
                }
                Err(err) => s.report_open_failure(err, path, w, cx),
            }
        }
    }

    pub(super) fn open_grep_match(
        &mut self,
        hit: GrepMatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let p_chk = hit.path.clone();
            let (is_large, current_mod) = background
                .spawn(async move {
                    let large = super::phase7_runtime::is_large_file_path(&p_chk);
                    let mtime = if large {
                        std::fs::metadata(&p_chk)
                            .ok()
                            .and_then(|m| m.modified().ok())
                    } else {
                        None
                    };
                    (large, mtime)
                })
                .await;
            let _ = weak.update_in(cx, |s, w, cx| {
                if is_large {
                    if hit.modified.is_some() && current_mod != hit.modified {
                        s.notice = Some(
                            s.t(
                                "Grep 後に対象ファイルが変更されています（最新内容を開きました）",
                                "File changed since Grep; opened latest version",
                            )
                            .into(),
                        );
                    }
                    s.open_large_file_tab_at(
                        hit.path,
                        Some(hit.encoding),
                        hit.byte_offset as u64,
                        w,
                        cx,
                    );
                } else {
                    // Phase 8-8-4 A-4: an already open document is reused (caret to the line).
                    s.open_path_dedup_at(hit.path, hit.line, hit.modified, w, cx);
                }
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // B-R1-03: S03 / S23 / S47 / S49 / S64 & B-06 GUI commands
    // -----------------------------------------------------------------------

    pub(super) fn open_text_in_new_tab(
        &mut self,
        text: &str,
        label: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let added = self.editor.update(cx, |ed, _| {
            let doc = ed.app.create_document(text)?;
            ed.app.add_view(doc, Mode::Text)
        });
        match added {
            Ok(view) => {
                self.tabs.push(Tab::new(view, label.into()));
                self.activate_tab(self.tabs.len() - 1, window, cx);
            }
            Err(err) => self.report(err, cx),
        }
        cx.notify();
    }

    /// S03: Toggle favorite for current file and persist.
    pub(super) fn toggle_current_favorite(&mut self, cx: &mut Context<Self>) {
        let path = self
            .editor
            .read(cx)
            .app
            .document_path(self.editor.read(cx).view)
            .ok()
            .flatten();
        let Some(p) = path else {
            self.notice = Some(
                self.t(
                    "保存済みファイルのみお気に入り登録できます",
                    "Only saved files can be favorited",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        let added = self.editor.update(cx, |ed, _| {
            ed.app.recent_and_favorites_mut().toggle_favorite(p)
        });
        self.save_recent_to_disk(cx);
        self.notice = Some(
            if added {
                self.t("お気に入りに登録しました", "Added to Favorites")
            } else {
                self.t("お気に入りから解除しました", "Removed from Favorites")
            }
            .into(),
        );
        cx.notify();
    }

    /// S03: Copy current file's full path, display name, or parent directory path.
    pub(super) fn copy_current_path(&mut self, mode: u8, cx: &mut Context<Self>) {
        let path = self
            .editor
            .read(cx)
            .app
            .document_path(self.editor.read(cx).view)
            .ok()
            .flatten();
        let Some(p) = path else {
            self.notice = Some(
                self.t(
                    "未保存文書のためパスがありません",
                    "Unsaved document has no path",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        let text = match mode {
            0 => crate::extras::RecentAndFavorites::full_path(&p),
            1 => crate::extras::RecentAndFavorites::display_path(&p),
            _ => crate::extras::RecentAndFavorites::parent_dir_path(&p),
        };
        crate::native::clipboard::write(cx, ClipboardItem::new_string(text));
        self.notice = Some(self.t("パスをコピーしました", "Copied path").into());
        cx.notify();
    }

    pub(super) fn open_recent_favorites_panel(&mut self, cx: &mut Context<Self>) {
        self.panels.bottom_tab = Some(BottomPanelTab::RecentFavorites);
        cx.notify();
    }

    /// S23: Open control-character picker bottom bar.
    pub(super) fn open_control_chars_panel(&mut self, cx: &mut Context<Self>) {
        self.panels.bottom_tab = Some(BottomPanelTab::ControlChars);
        cx.notify();
    }

    /// S23: Insert contents of an external file chosen via native file dialog (encoding-safe, single Undo).
    pub(super) fn insert_file_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting {
            return;
        }
        let read_only = self
            .editor
            .read(cx)
            .app
            .view_state(self.editor.read(cx).view)
            .is_ok_and(|st| st.read_only);
        if read_only {
            self.notice = Some(
                self.t(
                    "読み取り専用文書にはファイルを挿入できません",
                    "Cannot insert file into a read-only document",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        // Phase 8-8-5 Stage C (IA-04): the target is fixed now (view, document, revision,
        // selections) and checked again when the file has been read.
        let Some(target) = self.file_insert_target(cx) else {
            return;
        };
        self.prompting = true;
        let picker = files::pick_open_path(cx, self.language);
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let picked = picker.await;
            let loaded = match picked {
                Ok(Some(path)) => {
                    // The text is all that is needed: decoded once, off the window's thread.
                    let read = background.spawn(async move {
                        crate::storage::OpenDocument::load(path, None).map(|open| {
                            (!open.is_read_only_invalid()).then(|| open.text().into_owned())
                        })
                    });
                    Some(read.await)
                }
                _ => None,
            };
            let _ = weak.update_in(cx, |shell, w, cx| {
                shell.prompting = false;
                if let Some(res) = loaded {
                    match res {
                        Ok(text) => {
                            let Some(text) = text else {
                                shell.notice = Some(
                                    shell
                                        .t(
                                            "文字コードのデコードに失敗したためファイル挿入を中止しました",
                                            "Stopped file insertion: encoding decode failed",
                                        )
                                        .into(),
                                );
                                cx.notify();
                                return;
                            };
                            // Cycle 2 MED-2: success only when it was inserted.
                            if shell.insert_file_text(&target, &text, w, cx) {
                                shell.notice = Some(
                                    shell
                                        .t("ファイル内容を挿入しました", "Inserted file contents")
                                        .into(),
                                );
                            }
                        }
                        Err(err) => shell.report(err, cx),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Phase 8-8-5 Stage C: where an asynchronous file insert goes, fixed when it starts.
#[derive(Debug, Clone)]
pub(super) struct FileInsertTarget {
    pub(super) generation: u64,
    pub(super) view: ViewId,
    pub(super) document: DocumentId,
    pub(super) revision: momiji_core::Revision,
    pub(super) selections: Vec<momiji_core::Selection>,
}

fn dict_config_path() -> Option<PathBuf> {
    super::user_dirs::config_dir().map(|dir| dir.join("dictionary.path"))
}

fn default_dict_file_path() -> Option<PathBuf> {
    super::user_dirs::config_dir().map(|dir| dir.join("dictionary.txt"))
}

impl Shell {
    /// S47: Loads persisted or default local user dictionary at startup (offline only).
    pub(super) fn load_dictionary_from_disk(&mut self) {
        if self.isolated {
            return;
        }
        let target = dict_config_path()
            .and_then(|cfg| std::fs::read_to_string(cfg).ok())
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(default_dict_file_path);
        if let Some(path) = target
            // Phase 8-6-NAS-FREEZE: never touch a dictionary on a known network mount
            // (this runs on the GUI thread at start-up).
            && !super::network_guard::is_known_network_path(&path)
            && path.is_file()
            && let Ok(dict) = LocalDictionary::load_from_file(&path)
        {
            self.panels.user_dict = dict;
        }
    }

    /// S47: Opens a native file dialog to load a local user completion dictionary and persists its path.
    pub(super) fn load_dictionary_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting {
            return;
        }
        self.prompting = true;
        let picker = files::pick_open_path(cx, self.language);
        cx.spawn_in(window, async move |weak, cx| {
            let picked = picker.await;
            let _ = weak.update_in(cx, |shell, _, cx| {
                shell.prompting = false;
                if let Ok(Some(path)) = picked {
                    if super::network_guard::is_known_network_path(&path) {
                        shell.refuse_network_location(cx);
                        return;
                    }
                    match LocalDictionary::load_from_file(&path) {
                        Ok(dict) => {
                            let count = dict.words().len();
                            shell.panels.user_dict = dict;
                            if let Some(cfg) = dict_config_path() {
                                if let Some(parent) = cfg.parent() {
                                    let _ = std::fs::create_dir_all(parent);
                                }
                                let _ = std::fs::write(cfg, path.to_string_lossy().as_bytes());
                            }
                            let msg = if shell.language == Language::Japanese {
                                format!("追加辞書を読み込みました（{count} 語）")
                            } else {
                                format!("Loaded local dictionary ({count} words)")
                            };
                            shell.notice = Some(msg.into());
                        }
                        Err(err) => {
                            let msg = if shell.language == Language::Japanese {
                                format!("追加辞書の読み込みに失敗しました: {err}")
                            } else {
                                format!("Failed to load dictionary: {err}")
                            };
                            shell.notice = Some(msg.into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// S47: Trigger local completion popup using document vocabulary, language keywords,
    /// and local user dictionary without interfering with IME composition.
    pub(super) fn trigger_completion(&mut self, cx: &mut Context<Self>) {
        if self.editor.read(cx).composing() {
            return;
        }
        let meta = {
            let ed = self.editor.read(cx);
            let Ok(st) = ed.app.view_state(ed.view) else {
                return;
            };
            if st.read_only {
                self.notice = Some(
                    self.t(
                        "読み取り専用文書では補完を適用できません",
                        "Cannot complete in read-only document",
                    )
                    .into(),
                );
                cx.notify();
                return;
            }
            let caret = st.selections.first().map_or(BytePos(0), |s| s.head);
            let file_type = ed.app.file_type(ed.view).unwrap_or(FileType::PlainText);
            let res = ed
                .app
                .complete_at_caret(ed.view, self.panels.user_dict.words());
            (ed.view, st.document, st.revision, caret, file_type, res)
        };
        let (view, doc, revision, caret, file_type, res) = meta;
        match res {
            Ok((prefix, candidates)) if !candidates.is_empty() => {
                self.panels.completion = Some(CompletionPopup {
                    view,
                    doc,
                    revision,
                    caret,
                    file_type,
                    prefix,
                    candidates,
                    selected: 0,
                });
                self.notice = None;
            }
            Ok(_) => {
                self.panels.completion = None;
                self.notice = Some(
                    self.t("補完候補がありません", "No completion candidates")
                        .into(),
                );
            }
            Err(err) => {
                self.panels.completion = None;
                self.report(err, cx);
            }
        }
        cx.notify();
    }

    /// S47: Handles Up/Down/Enter/Tab/Escape when completion popup is active and IME is idle.
    pub(super) fn handle_completion_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.panels.completion.is_none() || self.editor.read(cx).composing() {
            return false;
        }
        let mods = event.keystroke.modifiers;
        if mods.platform || mods.control || mods.alt {
            return false;
        }
        match event.keystroke.key.as_str() {
            "down" => {
                if let Some(p) = self.panels.completion.as_mut()
                    && !p.candidates.is_empty()
                {
                    p.selected = (p.selected + 1) % p.candidates.len();
                    cx.notify();
                }
                true
            }
            "up" => {
                if let Some(p) = self.panels.completion.as_mut()
                    && !p.candidates.is_empty()
                {
                    p.selected = if p.selected == 0 {
                        p.candidates.len() - 1
                    } else {
                        p.selected - 1
                    };
                    cx.notify();
                }
                true
            }
            "enter" | "return" | "tab" => {
                if let Some(idx) = self.panels.completion.as_ref().map(|p| p.selected) {
                    self.accept_completion(idx, window, cx);
                }
                true
            }
            "escape" => {
                self.panels.completion = None;
                self.focus_editor(window, cx);
                cx.notify();
                true
            }
            _ => false,
        }
    }

    /// S47: Verifies view, document, revision, caret position, read-only, and IME state
    /// before applying completion via a checked single-Undo transaction.
    pub(super) fn accept_completion(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(popup) = self.panels.completion.take() else {
            return;
        };
        if self.editor.read(cx).composing() {
            cx.notify();
            return;
        }
        let Some(word) = popup.candidates.get(index) else {
            cx.notify();
            return;
        };
        let suffix = word
            .strip_prefix(&popup.prefix)
            .unwrap_or(word.as_str())
            .to_owned();
        if suffix.is_empty() {
            self.focus_editor(window, cx);
            cx.notify();
            return;
        }
        let applied = self.editor.update(cx, |ed, cx| {
            let st = ed.app.view_state(ed.view)?;
            if st.read_only {
                return Err(crate::AppError::Edit(momiji_core::EditError::ReadOnly));
            }
            let cur_caret = st.selections.first().map(|s| s.range());
            if ed.view != popup.view
                || st.document != popup.doc
                || st.revision != popup.revision
                || cur_caret != Some(popup.caret..popup.caret)
            {
                return Err(crate::AppError::Edit(momiji_core::EditError::StaleRevision));
            }
            let new_pos = BytePos(popup.caret.0 + suffix.len());
            let tx = Transaction {
                edits: vec![Edit {
                    range: popup.caret..popup.caret,
                    replacement: suffix,
                }],
                selections: Some(vec![Selection::caret(new_pos)]),
            };
            ed.app
                .apply_checked_transaction(ed.view, popup.revision, tx)?;
            cx.notify();
            Ok::<(), crate::AppError>(())
        });
        if let Err(err) = applied {
            self.report(err, cx);
        } else {
            self.panels.replace_coord.invalidate();
        }
        self.focus_editor(window, cx);
        cx.notify();
    }

    /// S47: Offline keyword help for the identifier at the caret (zero network traffic).
    pub(super) fn show_keyword_help_at_caret(&mut self, cx: &mut Context<Self>) {
        let help = {
            let ed = self.editor.read(cx);
            let Ok(st) = ed.app.view_state(ed.view) else {
                return;
            };
            let Ok(snap) = ed.app.snapshot(ed.view) else {
                return;
            };
            let ft = ed.app.file_type(ed.view).unwrap_or(FileType::PlainText);
            let caret = st.selections.first().map_or(BytePos(0), |s| s.head);
            snap.byte_to_line(caret).ok().and_then(|line| {
                let lr = snap.line_range(line, false).ok()?;
                let text = snap.text(lr.clone()).ok()?;
                let rel = caret.0.saturating_sub(lr.start.0).min(text.len());
                let is_id = |c: char| c.is_alphanumeric() || c == '_';
                let s = text[..rel]
                    .char_indices()
                    .rev()
                    .take_while(|(_, c)| is_id(*c))
                    .last()
                    .map_or(rel, |(i, _)| i);
                let e = text[rel..]
                    .char_indices()
                    .take_while(|(_, c)| is_id(*c))
                    .last()
                    .map_or(rel, |(i, c)| rel + i + c.len_utf8());
                let word = &text[s..e];
                keyword_help(word, ft).map(|h| (word.to_owned(), h))
            })
        };
        self.notice = Some(match help {
            Some((w, h)) => format!("[{w}] {h}").into(),
            None => self
                .t(
                    "カーソル位置のキーワードヘルプが見つかりません",
                    "No offline keyword help for token at caret",
                )
                .into(),
        });
        cx.notify();
    }

    /// S64: Explicitly open validated URL (`https`/`http` only) or relative file reference at caret.
    pub(super) fn open_safe_reference_at_caret(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let res = {
            let ed = self.editor.read(cx);
            ed.app.safe_reference_at_caret(ed.view)
        };
        match res {
            Ok(Some(ReferenceTarget::Url(url))) => {
                cx.open_url(&url);
                let msg = if self.language == Language::Japanese {
                    format!("URL を開きました: {url}")
                } else {
                    format!("Opened URL: {url}")
                };
                self.notice = Some(msg.into());
            }
            Ok(Some(ReferenceTarget::RelativeFile(path))) => {
                if super::network_guard::is_known_network_path(&path) {
                    self.refuse_network_location(cx);
                } else if path.is_file() {
                    self.open_path_dedup(path, window, cx);
                } else {
                    let msg = if self.language == Language::Japanese {
                        format!("参照ファイルが見つかりません: {}", path.display())
                    } else {
                        format!("Referenced file not found: {}", path.display())
                    };
                    self.notice = Some(msg.into());
                }
            }
            Ok(None) => {
                self.notice = Some(
                    self.t(
                        "カーソル位置に URL またはファイル参照がありません",
                        "No URL or file reference at caret",
                    )
                    .into(),
                );
            }
            Err(ReferenceError::DisallowedScheme(scheme)) => {
                let msg = if self.language == Language::Japanese {
                    format!("許可されていない URI スキームを拒否しました: {scheme}:")
                } else {
                    format!("Refused disallowed URI scheme: {scheme}:")
                };
                self.notice = Some(msg.into());
            }
            Err(ReferenceError::PathTraversal) => {
                self.notice = Some(
                    self.t(
                        "基準ディレクトリ外へのパストラバーサルを拒否しました",
                        "Refused path traversal outside base directory",
                    )
                    .into(),
                );
            }
            Err(ReferenceError::Edit(err)) => self.report(err.into(), cx),
        }
        cx.notify();
    }

    pub(super) fn copy_formatted_to_clipboard(
        &mut self,
        format: CopyFormat,
        cx: &mut Context<Self>,
    ) {
        let res = {
            let ed = self.editor.read(cx);
            ed.app.copy_formatted(ed.view, format)
        };
        match res {
            Ok(text) => {
                crate::native::clipboard::write(cx, ClipboardItem::new_string(text));
                self.notice = Some(
                    self.t("書式付きでコピーしました", "Copied with formatting")
                        .into(),
                );
            }
            Err(err) => self.report(err, cx),
        }
        cx.notify();
    }

    pub(super) fn insert_timestamp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let stamp = format!("UNIX:{secs}");
        let _ = self.insert_text_checked(stamp, window, cx);
    }

    pub(super) fn open_outline_panel(&mut self, cx: &mut Context<Self>) {
        let items = {
            let ed = self.editor.read(cx);
            ed.app.outline_for_view(ed.view).unwrap_or_default()
        };
        self.panels.outline_items = items;
        self.panels.bottom_tab = Some(BottomPanelTab::Outline);
        cx.notify();
    }

    pub(super) fn open_bookmarks_panel(&mut self, cx: &mut Context<Self>) {
        let items = {
            let ed = self.editor.read(cx);
            ed.app.bookmark_entries(ed.view).unwrap_or_default()
        };
        self.panels.bookmark_items = items;
        self.panels.bottom_tab = Some(BottomPanelTab::Bookmarks);
        cx.notify();
    }

    pub(super) fn open_diff_panel(&mut self, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 {
            self.notice = Some(
                self.t(
                    "比較するには 2 つ以上のタブを開いてください",
                    "Open at least two tabs to compare",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let other = if self.active == 0 { 1 } else { 0 };
        let left_v = self.tabs[self.active].view;
        let right_v = self.tabs[other].view;
        let left_label = self.tabs[self.active].label.clone();
        let right_label = self.tabs[other].label.clone();
        let summary = self.editor.read(cx).app.diff_views(left_v, right_v).ok();
        if let Some(diff) = summary {
            self.panels.diff_summary = Some((left_label, right_label, diff));
            self.panels.bottom_tab = Some(BottomPanelTab::Diff);
        }
        cx.notify();
    }

    pub(super) fn open_companion_cpp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self
            .editor
            .read(cx)
            .app
            .document_path(self.editor.read(cx).view)
            .ok()
            .flatten();
        let Some(p) = path else {
            self.notice = Some(
                self.t(
                    "保存済みファイルでのみ利用できます",
                    "Only available for saved files",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        if super::network_guard::is_known_network_path(&p) {
            self.refuse_network_location(cx);
            return;
        }
        let candidates = crate::extras::find_companion_cpp_files(&p);
        let Some(target) = candidates.into_iter().next() else {
            self.notice = Some(
                self.t(
                    "対応する C/C++ ヘッダー・ソースが見つかりません",
                    "No companion C/C++ header/source found",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        // Phase 8-8-4 (design review M3): an already open companion keeps its caret.
        self.open_path_dedup(target, window, cx);
    }

    /// Phase 8-8-5: the key bindings in effect (defaults and the user's changes), as text.
    pub(super) fn export_keymap_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let japanese = self.language == Language::Japanese;
        let keymap = super::function_keys::active_keymap(cx).clone();
        let mut report = String::from(if japanese {
            "Momiji Editor キー割り当て一覧\n\nコマンド\t現在のキー\t既定のキー\t動作範囲\tID\n"
        } else {
            "Momiji Editor key bindings\n\nCommand\tKeys\tDefault\tScope\tID\n"
        });
        let none = if japanese { "（なし）" } else { "(none)" };
        for command in crate::keymap::COMMANDS {
            let join = |keys: &mut dyn Iterator<Item = String>| {
                let text = keys.collect::<Vec<_>>().join(" ");
                if text.is_empty() {
                    none.to_owned()
                } else {
                    text
                }
            };
            let current = join(
                &mut keymap
                    .keys(command.id)
                    .iter()
                    .map(|k| super::function_keys::display_working(k, japanese)),
            );
            let default = join(&mut command.defaults().iter().map(|k| crate::keymap::display(k)));
            report.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\n",
                if japanese { command.ja } else { command.en },
                current,
                default,
                command.scope.label(japanese),
                command.id
            ));
        }
        // The fixed key that always opens the settings (review cycle 1, L6).
        for (key, id) in crate::keymap::FIXED_EXTRA {
            report.push_str(&format!(
                "{}	{}	{}	{}	{}
",
                if japanese {
                    "設定を開く（固定）"
                } else {
                    "Open Settings (fixed)"
                },
                crate::keymap::display(key),
                crate::keymap::display(key),
                crate::keymap::KeyScope::Global.label(japanese),
                id
            ));
        }
        let label = self.t("キー一覧", "Keymap");
        self.open_text_in_new_tab(&report, label, window, cx);
    }

    pub(super) fn open_help_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = crate::extras::format_version_and_help(self.language == Language::Japanese);
        let label = self.t("ヘルプ・バージョン情報", "Help & Version");
        self.open_text_in_new_tab(&text, label, window, cx);
    }

    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    pub(super) fn render_find_bar(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        let opts = self.panels.search_options;
        let status_label: SharedString = match &self.panels.search_status {
            SearchScanStatus::Idle => "".into(),
            SearchScanStatus::Searching => self.t("検索中…", "Searching…").into(),
            SearchScanStatus::Cancelled => self.t("キャンセル済み", "Cancelled").into(),
            SearchScanStatus::Error(_) => self.t("エラー", "Error").into(),
            SearchScanStatus::Done {
                count,
                truncated: false,
            } => {
                if self.language == Language::Japanese {
                    format!("{count}件").into()
                } else {
                    format!("{count} matches").into()
                }
            }
            SearchScanStatus::Done {
                count,
                truncated: true,
            } => {
                if self.language == Language::Japanese {
                    format!("{count}件以上（表示上限）").into()
                } else {
                    format!("{count}+ (display cap)").into()
                }
            }
        };
        let replace_running = self.panels.replace_coord.is_running();

        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(10.))
            .py(px(6.))
            .bg(colors.chrome)
            .border_b_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().w(px(210.)).child(self.panels.find_input.clone()))
                    .child(panel_btn(
                        "find-case",
                        if opts.case_sensitive { "[Aa]" } else { "Aa" },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.search_options.case_sensitive =
                                !s.panels.search_options.case_sensitive;
                            s.on_search_criteria_changed(w, cx);
                        }),
                    ))
                    .child(panel_btn(
                        "find-word",
                        if opts.whole_word { "[W]" } else { "W" },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.search_options.whole_word =
                                !s.panels.search_options.whole_word;
                            s.on_search_criteria_changed(w, cx);
                        }),
                    ))
                    .child(panel_btn(
                        "find-regex",
                        if opts.regex { "[.*]" } else { ".*" },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.search_options.regex = !s.panels.search_options.regex;
                            s.on_search_criteria_changed(w, cx);
                        }),
                    ))
                    .child(panel_btn(
                        "find-sel",
                        if opts.in_selection {
                            self.t("[選択範囲]", "[In Sel]")
                        } else {
                            self.t("選択範囲", "In Sel")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.search_options.in_selection =
                                !s.panels.search_options.in_selection;
                            if s.panels.search_options.in_selection {
                                if !s.capture_selection_scope(cx) {
                                    s.notice = Some(
                                        s.describe_scope_error(ScopeError::EmptySelection).into(),
                                    );
                                }
                            } else {
                                s.panels.locked_selection_scope = None;
                            }
                            s.on_search_criteria_changed(w, cx);
                        }),
                    ))
                    .children(
                        (self.active_view_mode() == super::outline_panel::TabViewMode::Outline)
                            .then(|| {
                                let label = match self.outline.search_scope {
                                    super::outline_panel::OutlineSearchScope::WholeDocument => {
                                        self.t("範囲:全文", "Scope:All")
                                    }
                                    super::outline_panel::OutlineSearchScope::SelectedNodeOnly => {
                                        self.t("[範囲:ノード]", "[Scope:Node]")
                                    }
                                    super::outline_panel::OutlineSearchScope::SelectedSubtree => {
                                        self.t("[範囲:サブツリー]", "[Scope:Subtree]")
                                    }
                                };
                                panel_btn(
                                    "find-outline-scope",
                                    label,
                                    colors,
                                    cx.listener(|s, _, w, cx| {
                                        s.outline.search_scope = match s.outline.search_scope {
                                            super::outline_panel::OutlineSearchScope::WholeDocument => {
                                                super::outline_panel::OutlineSearchScope::SelectedNodeOnly
                                            }
                                            super::outline_panel::OutlineSearchScope::SelectedNodeOnly => {
                                                super::outline_panel::OutlineSearchScope::SelectedSubtree
                                            }
                                            super::outline_panel::OutlineSearchScope::SelectedSubtree => {
                                                super::outline_panel::OutlineSearchScope::WholeDocument
                                            }
                                        };
                                        s.on_search_criteria_changed(w, cx);
                                    }),
                                )
                            }),
                    )
                    .child(panel_btn(
                        "find-prev",
                        self.t("前へ", "Prev"),
                        colors,
                        cx.listener(|s, _, w, cx| s.do_find(false, w, cx)),
                    ))
                    .child(panel_btn(
                        "find-next",
                        self.t("次へ", "Next"),
                        colors,
                        cx.listener(|s, _, w, cx| s.do_find(true, w, cx)),
                    ))
                    .child(panel_btn(
                        "simple-grep-match",
                        self.t("一致行を抽出", "Extract Matching"),
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.start_simple_grep(ExtractMode::MatchingLines, w, cx)
                        }),
                    ))
                    .child(panel_btn(
                        "simple-grep-nonmatch",
                        self.t("非一致行を抽出", "Extract Non-Matching"),
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.start_simple_grep(ExtractMode::NonMatchingLines, w, cx)
                        }),
                    ))
                    .child(div().text_color(colors.secondary).child(status_label))
                    .child(div().flex_1())
                    .child(panel_btn(
                        "find-close",
                        "×",
                        colors,
                        cx.listener(|s, _, w, cx| s.close_find_panel(w, cx)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().w(px(210.)).child(self.panels.replace_input.clone()))
                    .child(panel_btn(
                        "replace-one",
                        self.t("置換", "Replace"),
                        colors,
                        cx.listener(|s, _, w, cx| s.do_replace_one(w, cx)),
                    ))
                    .child(panel_btn(
                        "replace-all",
                        self.t("すべて置換", "Replace All"),
                        colors,
                        cx.listener(|s, _, w, cx| s.do_replace_all(w, cx)),
                    ))
                    .when(replace_running, |d| {
                        d.child(panel_btn(
                            "replace-cancel",
                            self.t("置換中止", "Cancel Replace"),
                            colors,
                            cx.listener(|s, _, _, cx| s.cancel_replace_all(cx)),
                        ))
                    }),
            )
    }

    pub(super) fn render_goto_bar(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(10.))
            .py(px(6.))
            .bg(colors.chrome)
            .border_b_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(self.t("指定行へ移動:", "Go to Line:"))
            .child(div().w(px(120.)).child(self.panels.goto_input.clone()))
            .child(panel_btn(
                "goto-go",
                self.t("移動", "Go"),
                colors,
                cx.listener(|s, _, w, cx| s.do_goto_line(w, cx)),
            ))
            .child(panel_btn(
                "goto-close",
                "×",
                colors,
                cx.listener(|s, _, w, cx| {
                    s.panels.show_goto = false;
                    s.focus_editor(w, cx);
                    cx.notify();
                }),
            ))
    }

    /// S47: Completion candidate bar with sliding window, keyboard hints, and offline keyword help.
    pub(super) fn render_completion_bar(
        &self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let popup = self.panels.completion.as_ref()?;
        let total = popup.candidates.len();
        let window_size = 8usize;
        let win_start = popup.selected.saturating_sub(window_size / 2);
        let win_end = (win_start + window_size).min(total);
        let win_start = win_end.saturating_sub(window_size);
        let help_note: SharedString = popup
            .candidates
            .get(popup.selected)
            .and_then(|w| keyword_help(w, popup.file_type))
            .unwrap_or("")
            .into();

        let mut row = div()
            .flex()
            .items_center()
            .gap(px(4.))
            .px(px(10.))
            .py(px(4.))
            .bg(colors.chrome)
            .border_b_1()
            .border_color(colors.border)
            .text_size(px(11.5))
            .child(div().text_color(colors.secondary).child(format!(
                "{} ({}) [{}/{}]:",
                self.t("補完", "Complete"),
                popup.prefix,
                popup.selected + 1,
                total
            )));
        for (idx, word) in popup
            .candidates
            .iter()
            .enumerate()
            .skip(win_start)
            .take(win_end - win_start)
        {
            let label: SharedString = if idx == popup.selected {
                format!("[{word}]").into()
            } else {
                word.clone().into()
            };
            row = row.child(panel_btn(
                ("comp-item", idx),
                label,
                colors,
                cx.listener(move |s, _, w, cx| s.accept_completion(idx, w, cx)),
            ));
        }
        if !help_note.is_empty() {
            row = row.child(
                div()
                    .text_color(colors.secondary)
                    .ml(px(6.))
                    .child(help_note),
            );
        }
        row = row.child(div().flex_1()).child(panel_btn(
            "comp-close",
            "×",
            colors,
            cx.listener(|s, _, w, cx| {
                s.panels.completion = None;
                s.focus_editor(w, cx);
                cx.notify();
            }),
        ));
        Some(row)
    }

    /// S49: Function key bar (F1–F12, toggleable, Japanese/English).
    /// Phase 8-8-1 (DEF-3): labels, keys and clicks come from one table
    /// (`function_keys::FUNCTION_KEYS`); a click dispatches the same action
    /// the key does.
    pub(super) fn render_function_key_bar(
        &self,
        colors: Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if !self.panels.show_function_keys {
            return None;
        }
        let diff_tab_active = self.active_diff_tab_id().is_some();
        let outline_focused = self.outline.tree_focus.is_focused(window);
        let mut bar = div()
            .flex()
            .items_center()
            .gap(px(4.))
            .px(px(8.))
            .py(px(3.))
            .bg(colors.chrome)
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(11.));
        // Phase 8-8-5: each button shows and runs what its key runs now (the user's keymap).
        let japanese = matches!(self.language, Language::Japanese);
        for entry in
            super::function_keys::shown(super::function_keys::active_keymap(cx), diff_tab_active)
        {
            let name = if entry.command.is_some_and(|c| c.id == "nav.toggle_bookmark")
                && outline_focused
                && self.outline.selected_id.is_some()
            {
                self.t("名前変更", "Rename")
            } else {
                entry.label(japanese)
            };
            let label = format!("{} {}", entry.key_label(), name);
            let id = entry.command.map(|c| c.id);
            bar = bar.child(panel_btn(
                SharedString::from(format!("fk-{}", entry.key)),
                label,
                colors,
                cx.listener(move |_, _, w, cx| {
                    if let Some(action) = id.and_then(super::function_keys::action_for) {
                        w.dispatch_action(action, cx);
                    }
                }),
            ));
        }
        Some(bar)
    }

    pub(super) fn render_bottom_panel(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        let Some(tab) = self.panels.bottom_tab else {
            return div();
        };
        match tab {
            BottomPanelTab::SimpleGrep => self.render_simple_grep_panel(colors, cx),
            BottomPanelTab::FolderGrep => self.render_folder_grep_panel(colors, cx),
            BottomPanelTab::Outline => self.render_outline_panel(colors, cx),
            BottomPanelTab::Bookmarks => self.render_bookmarks_panel(colors, cx),
            BottomPanelTab::Diff => self.render_diff_panel(colors, cx),
            BottomPanelTab::RecentFavorites => self.render_recent_favorites_panel(colors, cx),
            BottomPanelTab::ControlChars => self.render_control_chars_panel(colors, cx),
        }
    }

    /// NB-R1-01 / NB-R1-02 / NB-R1-03 / B-R1-01: Paginated Simple Grep panel with Unicode-safe
    /// match highlighting, explicit cancel state, and explicit save encoding selector.
    fn render_simple_grep_panel(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        let Some(sg) = self.panels.simple_grep.as_ref() else {
            return div();
        };
        let mode_label = match sg.mode {
            ExtractMode::MatchingLines => self.t("一致行抽出", "Matching Lines"),
            ExtractMode::NonMatchingLines => self.t("非一致行抽出", "Non-Matching Lines"),
        };
        let mut opt_tags = Vec::new();
        if sg.options.regex {
            opt_tags.push(".*");
        }
        if sg.options.case_sensitive {
            opt_tags.push("Aa");
        }
        if sg.options.whole_word {
            opt_tags.push("W");
        }
        if sg.options.in_selection {
            opt_tags.push("Sel");
        }
        let opt_badge = if opt_tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", opt_tags.join(","))
        };

        let total_lines = sg.result.as_ref().map_or(0, |r| r.lines.len());
        let total_pages = total_lines.div_ceil(SIMPLE_GREP_PAGE_SIZE).max(1);
        let page = sg.page.min(total_pages - 1);
        let start_idx = page * SIMPLE_GREP_PAGE_SIZE;
        let end_idx = (start_idx + SIMPLE_GREP_PAGE_SIZE).min(total_lines);

        let status: SharedString = if sg.running {
            self.t("抽出中…", "Extracting…").into()
        } else if sg.cancelled {
            if self.language == Language::Japanese {
                format!(
                    "{mode_label}「{}」{opt_badge}: キャンセル済み（{total_lines} 行）",
                    sg.pattern
                )
                .into()
            } else {
                format!(
                    "{mode_label} '{}'{opt_badge}: Cancelled ({total_lines} lines)",
                    sg.pattern
                )
                .into()
            }
        } else if let Some(ref err) = sg.error {
            if self.language == Language::Japanese {
                format!("エラー: {err}").into()
            } else {
                format!("Error: {err}").into()
            }
        } else if let Some(ref res) = sg.result {
            let suffix = if res.truncated {
                self.t("（抽出上限で打ち切り）", " (truncated at extraction cap)")
            } else {
                ""
            };
            let range_note = if total_lines > SIMPLE_GREP_PAGE_SIZE {
                format!(" [{}–{}/{}]", start_idx + 1, end_idx, total_lines)
            } else {
                String::new()
            };
            if self.language == Language::Japanese {
                format!(
                    "{mode_label}「{}」{opt_badge}: 全 {} 行{range_note}{suffix}",
                    sg.pattern, res.total_matched_lines
                )
                .into()
            } else {
                format!(
                    "{mode_label} '{}'{opt_badge}: {} lines{range_note}{suffix}",
                    sg.pattern, res.total_matched_lines
                )
                .into()
            }
        } else {
            self.t("待機中", "Idle").into()
        };

        let enc_preset_label = SAVE_ENCODING_PRESETS
            .iter()
            .find(|&&(e, b, _)| e == sg.save_encoding && b == sg.save_bom)
            .map_or(files::encoding_label(sg.save_encoding), |&(_, _, lbl)| lbl);
        let enc_label: SharedString =
            format!("{}: {enc_preset_label}", self.t("文字", "Encoding")).into();
        let eol_label: SharedString = format!(
            "{}: {}",
            self.t("改行", "Line Endings"),
            sg.eol_mode.label(self.language == Language::Japanese)
        )
        .into();
        let ln_label: SharedString = if sg.include_line_numbers {
            self.t("[行番号]", "[Line#]").into()
        } else {
            self.t("行番号", "Line#").into()
        };
        let stale_cond = !sg.running
            && (sg.pattern != self.panels.find_input.read(cx).text()
                || sg.options != self.panels.search_options);
        let status: SharedString = if stale_cond {
            format!("{status} {}", self.t("[旧条件の結果]", "[Prior Criteria]")).into()
        } else {
            status
        };
        let highlight_bg = colors.tokens.search_match;

        let mut list = div()
            .id("simple-grep-results")
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .h(px(150.))
            .gap(px(2.));

        if let Some(ref res) = sg.result {
            for (i, item) in res.lines[start_idx..end_idx].iter().enumerate() {
                let line_idx = item.line;
                let max_bytes = 220usize;
                let mut clip = item.text.len().min(max_bytes);
                while clip > 0 && !item.text.is_char_boundary(clip) {
                    clip -= 1;
                }
                let preview = &item.text[..clip];
                let mut row_el = div()
                    .id(("sg-row", start_idx + i))
                    .flex()
                    .items_center()
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(3.))
                    .hover(|s| s.bg(colors.paper))
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .on_click(cx.listener(move |s, _, w, cx| {
                        s.simple_grep_jump_to_line(line_idx, w, cx);
                    }))
                    .child(
                        div()
                            .text_color(colors.secondary)
                            .mr(px(6.))
                            .child(format!("{:>5}:", line_idx.0 + 1)),
                    );

                // NB-R1-02: Unicode-safe match span highlighting
                let mut cursor = 0usize;
                for r in &item.match_ranges {
                    if r.start >= clip || r.end <= cursor {
                        continue;
                    }
                    let s = r.start.max(cursor).min(clip);
                    let e = r.end.min(clip);
                    if !preview.is_char_boundary(s) || !preview.is_char_boundary(e) || s >= e {
                        continue;
                    }
                    if s > cursor {
                        row_el = row_el.child(preview[cursor..s].to_owned());
                    }
                    row_el = row_el.child(
                        div()
                            .bg(highlight_bg)
                            .rounded(px(2.))
                            .child(preview[s..e].to_owned()),
                    );
                    cursor = e;
                }
                if cursor < preview.len() {
                    row_el = row_el.child(preview[cursor..].to_owned());
                }
                list = list.child(row_el);
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(10.))
            .py(px(6.))
            .bg(colors.chrome)
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().text_color(colors.secondary).child(status))
                    .child(div().flex_1())
                    .when(total_pages > 1, |d| {
                        d.child(panel_btn(
                            "sg-prev-page",
                            "◀",
                            colors,
                            cx.listener(|s, _, _, cx| {
                                if let Some(sg) = s.panels.simple_grep.as_mut() {
                                    sg.page = sg.page.saturating_sub(1);
                                    cx.notify();
                                }
                            }),
                        ))
                        .child(panel_btn(
                            "sg-next-page",
                            "▶",
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(sg) = s.panels.simple_grep.as_mut()
                                    && sg.page + 1 < total_pages
                                {
                                    sg.page += 1;
                                    cx.notify();
                                }
                            }),
                        ))
                    })
                    .when(sg.running, |d| {
                        d.child(panel_btn(
                            "sg-cancel",
                            self.t("中止", "Cancel"),
                            colors,
                            cx.listener(|s, _, _, cx| {
                                s.cancel_simple_grep();
                                cx.notify();
                            }),
                        ))
                    })
                    .child(panel_btn(
                        "sg-enc",
                        enc_label,
                        colors,
                        cx.listener(|s, _, _, cx| s.simple_grep_cycle_encoding(cx)),
                    ))
                    .child(panel_btn(
                        "sg-eol",
                        eol_label,
                        colors,
                        cx.listener(|s, _, _, cx| s.simple_grep_cycle_eol(cx)),
                    ))
                    .child(panel_btn(
                        "sg-ln",
                        ln_label,
                        colors,
                        cx.listener(|s, _, _, cx| s.simple_grep_toggle_line_numbers(cx)),
                    ))
                    .child(panel_btn(
                        "sg-new-tab",
                        self.t("新規タブ", "New Tab"),
                        colors,
                        cx.listener(|s, _, w, cx| s.simple_grep_open_in_new_tab(w, cx)),
                    ))
                    .child(panel_btn(
                        "sg-copy",
                        self.t("コピー", "Copy"),
                        colors,
                        cx.listener(|s, _, _, cx| s.simple_grep_copy(cx)),
                    ))
                    .child(panel_btn(
                        "sg-save",
                        self.t("保存", "Save"),
                        colors,
                        cx.listener(|s, _, w, cx| s.simple_grep_save(w, cx)),
                    ))
                    .child(panel_btn(
                        "sg-close",
                        "×",
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.cancel_simple_grep();
                            s.panels.bottom_tab = None;
                            s.focus_editor(w, cx);
                            cx.notify();
                        }),
                    )),
            )
            .child(list)
    }

    fn render_folder_grep_panel(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        let root_label: SharedString = self
            .panels
            .grep_root
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.t("(フォルダ未選択)", "(No folder)").to_owned())
            .into();
        let summary_text: SharedString = if self.panels.grep_running {
            self.t("フォルダGrep 実行中…", "Running Folder Grep…")
                .into()
        } else if let Some(ref s) = self.panels.grep_summary {
            let mut flags = String::new();
            if s.truncated {
                flags.push_str(self.t(" [上限打ち切り]", " [truncated]"));
            }
            if s.cancelled {
                flags.push_str(self.t(" [キャンセル]", " [cancelled]"));
            }
            if s.not_searched() > 0 {
                flags.push_str(self.t(" / 検索できなかった項目: ", " / Not searched: "));
                flags.push_str(&s.not_searched().to_string());
                flags.push_str(self.t(
                    "（使用中・権限なし・ネットワーク上・大きすぎる など）",
                    " (in use, no permission, on a network, too large, …)",
                ));
            }
            format!(
                "{}: {} / {}: {}{}",
                self.t("一致行", "Matching lines"),
                s.matches.len(),
                self.t("走査ファイル", "Files"),
                s.files_scanned,
                flags
            )
            .into()
        } else {
            "".into()
        };

        let mut list = div()
            .id("folder-grep-results")
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .h(px(140.))
            .gap(px(2.));
        if let Some(ref summary) = self.panels.grep_summary {
            for (i, hit) in summary.matches.iter().take(500).enumerate() {
                let hit_clone = hit.clone();
                let fname = hit
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let label: SharedString =
                    format!("{fname}:{}: {}", hit.line.0 + 1, hit.preview).into();
                list = list.child(
                    div()
                        .id(("fg-row", i))
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(3.))
                        .hover(|s| s.bg(colors.paper))
                        .cursor_pointer()
                        .text_size(px(11.5))
                        .on_click(cx.listener(move |s, _, w, cx| {
                            s.open_grep_match(hit_clone.clone(), w, cx);
                        }))
                        .child(label),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(10.))
            .py(px(6.))
            .bg(colors.chrome)
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .w(px(180.))
                            .child(self.panels.grep_query_input.clone()),
                    )
                    .child(div().w(px(130.)).child(self.panels.grep_glob_input.clone()))
                    .child(panel_btn(
                        "grep-folder",
                        self.t("フォルダ…", "Folder…"),
                        colors,
                        cx.listener(|s, _, w, cx| s.pick_grep_folder(w, cx)),
                    ))
                    .child(panel_btn(
                        "grep-run",
                        self.t("実行", "Run"),
                        colors,
                        cx.listener(|s, _, w, cx| s.start_grep(w, cx)),
                    ))
                    .when(self.panels.grep_running, |d| {
                        d.child(panel_btn(
                            "grep-cancel",
                            self.t("中止", "Cancel"),
                            colors,
                            cx.listener(|s, _, _, cx| s.cancel_grep(cx)),
                        ))
                    })
                    .child(div().text_color(colors.secondary).child(root_label))
                    .child(div().flex_1())
                    .child(div().text_color(colors.secondary).child(summary_text))
                    .child(panel_btn(
                        "grep-close",
                        "×",
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.show_grep = false;
                            s.panels.bottom_tab = None;
                            s.focus_editor(w, cx);
                            cx.notify();
                        }),
                    )),
            )
            .child(list)
    }

    fn render_recent_favorites_panel(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        let (recents, favs) = {
            let rf = self.editor.read(cx).app.recent_and_favorites();
            (rf.recent().to_vec(), rf.favorites().to_vec())
        };
        let mut list = div()
            .id("recent-fav-list")
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .h(px(140.))
            .gap(px(2.));
        for (i, p) in favs.iter().enumerate() {
            let path = p.clone();
            let label: SharedString = format!("★ {}", p.display()).into();
            list = list.child(
                div()
                    .id(("fav-row", i))
                    .px(px(6.))
                    .py(px(2.))
                    .hover(|s| s.bg(colors.paper))
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .on_click(cx.listener(move |s, _, w, cx| {
                        s.open_path_dedup(path.clone(), w, cx);
                    }))
                    .child(label),
            );
        }
        for (i, p) in recents.iter().enumerate() {
            let path = p.clone();
            let remove_path = p.clone();
            let label: SharedString = format!("  {}", p.display()).into();
            list = list.child(
                div()
                    .id(("rec-row", i))
                    .flex()
                    .items_center()
                    .px(px(6.))
                    .py(px(2.))
                    .hover(|s| s.bg(colors.paper))
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .on_click(cx.listener(move |s, _, w, cx| {
                        // Phase 8-8-3: an already-open document's tab is selected instead.
                        s.open_path_dedup(path.clone(), w, cx);
                    }))
                    .child(div().flex_1().truncate().child(label))
                    .child(
                        div()
                            .id(("rec-remove", i))
                            .px(px(6.))
                            .rounded_sm()
                            .hover(|s| s.bg(colors.selected))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation()
                            })
                            .on_click(cx.listener(move |s, _, _, cx| {
                                cx.stop_propagation();
                                s.remove_recent_file(&remove_path, cx);
                            }))
                            .child("×"),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(10.))
            .py(px(6.))
            .bg(colors.chrome)
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(self.t("履歴・お気に入り", "Recent & Favorites"))
                    .child(panel_btn(
                        "rf-toggle-fav",
                        self.t("現在をお気に入り切替", "Toggle Favorite"),
                        colors,
                        cx.listener(|s, _, _, cx| s.toggle_current_favorite(cx)),
                    ))
                    .child(panel_btn(
                        "rf-copy-path",
                        self.t("フルパスコピー", "Copy Full Path"),
                        colors,
                        cx.listener(|s, _, _, cx| s.copy_current_path(0, cx)),
                    ))
                    .child(panel_btn(
                        "rf-clear",
                        self.t("履歴クリア", "Clear Recent"),
                        colors,
                        cx.listener(|s, _, _, cx| s.clear_recent_files(cx)),
                    ))
                    .child(div().flex_1())
                    .child(panel_btn(
                        "rf-close",
                        "×",
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.bottom_tab = None;
                            s.focus_editor(w, cx);
                            cx.notify();
                        }),
                    )),
            )
            .child(list)
    }

    fn render_control_chars_panel(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        const ITEMS: [(&str, &str); 6] = [
            ("TAB (U+0009)", "\t"),
            ("VT (U+000B)", "\u{000B}"),
            ("FF (U+000C)", "\u{000C}"),
            ("NBSP (U+00A0)", "\u{00A0}"),
            ("全角空白 (U+3000)", "\u{3000}"),
            ("ZWSP (U+200B)", "\u{200B}"),
        ];
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(10.))
            .py(px(6.))
            .bg(colors.chrome)
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(self.t("制御・特殊文字挿入:", "Insert Control/Special:"));
        for (i, (label, ch)) in ITEMS.into_iter().enumerate() {
            let text = ch.to_owned();
            row = row.child(panel_btn(
                ("ctrl-ch", i),
                label,
                colors,
                cx.listener(move |s, _, w, cx| {
                    let _ = s.insert_text_checked(text.clone(), w, cx);
                }),
            ));
        }
        row.child(div().flex_1()).child(panel_btn(
            "ctrl-close",
            "×",
            colors,
            cx.listener(|s, _, w, cx| {
                s.panels.bottom_tab = None;
                s.focus_editor(w, cx);
                cx.notify();
            }),
        ))
    }

    fn render_outline_panel(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        let mut list = div()
            .id("outline-results")
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .h(px(140.))
            .gap(px(2.));
        for (i, item) in self.panels.outline_items.iter().enumerate() {
            let line = item.line;
            let indent = "  ".repeat(item.level.saturating_sub(1));
            let label: SharedString =
                format!("{indent}[{}] {} (L{})", item.kind, item.title, line.0 + 1).into();
            list = list.child(
                div()
                    .id(("out-row", i))
                    .px(px(6.))
                    .py(px(2.))
                    .hover(|s| s.bg(colors.paper))
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .on_click(cx.listener(move |s, _, w, cx| {
                        s.run_phase4_command(
                            CommandId::GotoLine,
                            CommandArgs::Line(line.0 + 1),
                            w,
                            cx,
                        );
                        s.focus_editor(w, cx);
                    }))
                    .child(label),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(10.))
            .py(px(6.))
            .bg(colors.chrome)
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(self.t("アウトライン（参照専用）", "Outline (Read-Only)"))
                    .child(div().flex_1())
                    .child(panel_btn(
                        "outline-close",
                        "×",
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.bottom_tab = None;
                            s.focus_editor(w, cx);
                            cx.notify();
                        }),
                    )),
            )
            .child(list)
    }

    fn render_bookmarks_panel(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        let mut list = div()
            .id("bookmarks-results")
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .h(px(140.))
            .gap(px(2.));
        for (i, (line, text)) in self.panels.bookmark_items.iter().enumerate() {
            let target = *line;
            let label: SharedString = format!("L{}: {text}", target.0 + 1).into();
            list = list.child(
                div()
                    .id(("bm-row", i))
                    .px(px(6.))
                    .py(px(2.))
                    .hover(|s| s.bg(colors.paper))
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .on_click(cx.listener(move |s, _, w, cx| {
                        s.run_phase4_command(
                            CommandId::GotoLine,
                            CommandArgs::Line(target.0 + 1),
                            w,
                            cx,
                        );
                        s.focus_editor(w, cx);
                    }))
                    .child(label),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(10.))
            .py(px(6.))
            .bg(colors.chrome)
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(self.t("ブックマーク一覧", "Bookmarks"))
                    .child(div().flex_1())
                    .child(panel_btn(
                        "bm-clear",
                        self.t("すべて解除", "Clear All"),
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.run_phase4_command(
                                CommandId::ClearBookmarks,
                                CommandArgs::None,
                                w,
                                cx,
                            );
                            s.open_bookmarks_panel(cx);
                        }),
                    ))
                    .child(panel_btn(
                        "bm-close",
                        "×",
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.bottom_tab = None;
                            s.focus_editor(w, cx);
                            cx.notify();
                        }),
                    )),
            )
            .child(list)
    }

    fn render_diff_panel(&self, colors: Palette, cx: &mut Context<Self>) -> gpui::Div {
        let Some((ref left_name, ref right_name, ref diff)) = self.panels.diff_summary else {
            return div();
        };
        let header: SharedString = format!(
            "DIFF: {left_name} ↔ {right_name} (+{} / -{}){}",
            diff.added,
            diff.removed,
            if diff.truncated { " [truncated]" } else { "" }
        )
        .into();
        let mut list = div()
            .id("diff-results")
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .h(px(140.))
            .gap(px(1.));
        for (i, entry) in diff.entries.iter().take(500).enumerate() {
            let prefix = match entry.kind {
                momiji_core::phase4_extras::DiffLineKind::Equal => " ",
                momiji_core::phase4_extras::DiffLineKind::Added => "+",
                momiji_core::phase4_extras::DiffLineKind::Removed => "-",
            };
            let target = entry.left_line;
            let label: SharedString = format!("{prefix} {}", entry.text).into();
            list = list.child(
                div()
                    .id(("diff-row", i))
                    .px(px(6.))
                    .py(px(1.))
                    .hover(|s| s.bg(colors.paper))
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .on_click(cx.listener(move |s, _, w, cx| {
                        if let Some(line) = target {
                            s.run_phase4_command(
                                CommandId::GotoLine,
                                CommandArgs::Line(line.0 + 1),
                                w,
                                cx,
                            );
                        }
                    }))
                    .child(label),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(10.))
            .py(px(6.))
            .bg(colors.chrome)
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(header)
                    .child(div().flex_1())
                    .child(panel_btn(
                        "diff-close",
                        "×",
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.bottom_tab = None;
                            s.focus_editor(w, cx);
                            cx.notify();
                        }),
                    )),
            )
            .child(list)
    }

    pub(super) fn render_settings_panel(
        &self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let disp = *self.active_display();
        let mode_badge = if self.active_view_mode() == super::outline_panel::TabViewMode::Outline {
            self.t("対象: アウトライン", "Scope: Outline")
        } else {
            self.t("対象: テキスト", "Scope: Text")
        };

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(12.))
            .py(px(8.))
            .bg(colors.chrome)
            .border_b_1()
            .border_color(colors.border)
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(self.t("設定・キーバインド", "Settings & Keybindings"))
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(3.))
                            .bg(colors.gutter)
                            .text_size(px(11.))
                            .text_color(colors.secondary)
                            .child(mode_badge),
                    )
                    .child(panel_btn(
                        "settings-keymap",
                        if self.keymap_panel.open {
                            self.t("[キー割り当て]", "[Key Bindings]")
                        } else {
                            self.t("キー割り当て…", "Key Bindings…")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| s.toggle_keymap_panel(w, cx)),
                    ))
                    .child(panel_btn(
                        "settings-ruler",
                        if disp.show_ruler {
                            self.t("[桁数ルーラー]", "[Ruler]")
                        } else {
                            self.t("桁数ルーラー", "Ruler")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.active_display_mut().show_ruler = !s.active_display().show_ruler;
                            s.apply_style(w, cx);
                            s.save_user_settings_to_disk();
                        }),
                    ))
                    .child(panel_btn(
                        "settings-lineno",
                        if disp.show_line_numbers {
                            self.t("[行番号]", "[Line #]")
                        } else {
                            self.t("行番号", "Line #")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.active_display_mut().show_line_numbers =
                                !s.active_display().show_line_numbers;
                            s.apply_style(w, cx);
                            s.save_user_settings_to_disk();
                        }),
                    ))
                    .child(panel_btn(
                        "settings-ws",
                        if disp.show_whitespace {
                            self.t("[可視文字一括]", "[Visible Chars]")
                        } else {
                            self.t("可視文字一括", "Visible Chars")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.toggle_all_whitespace(w, cx);
                        }),
                    ))
                    .child(panel_btn(
                        "settings-eol",
                        if disp.show_newlines {
                            self.t("[改行記号]", "[Newlines]")
                        } else {
                            self.t("改行記号", "Newlines")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.active_display_mut().show_newlines =
                                !s.active_display().show_newlines;
                            s.apply_style(w, cx);
                            s.save_user_settings_to_disk();
                        }),
                    ))
                    .child(panel_btn(
                        "settings-eof",
                        if disp.show_eof {
                            self.t("[EOF]", "[EOF]")
                        } else {
                            self.t("EOF", "EOF")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.active_display_mut().show_eof = !s.active_display().show_eof;
                            s.apply_style(w, cx);
                            s.save_user_settings_to_disk();
                        }),
                    ))
                    .child(panel_btn(
                        "settings-syntax",
                        if self.panels.syntax_highlight {
                            self.t("[構文強調]", "[Syntax]")
                        } else {
                            self.t("構文強調", "Syntax")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.syntax_highlight = !s.panels.syntax_highlight;
                            s.apply_style(w, cx);
                        }),
                    ))
                    // Phase 8-8-4 B-1 / B-2 / F.
                    .child(panel_btn(
                        "settings-auto-indent",
                        if self.panels.auto_indent {
                            self.t("[自動インデント]", "[Auto Indent]")
                        } else {
                            self.t("自動インデント", "Auto Indent")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.auto_indent = !s.panels.auto_indent;
                            s.apply_style(w, cx);
                            s.save_user_settings_to_disk();
                        }),
                    ))
                    .child(panel_btn(
                        "settings-indent-spaces",
                        if self.panels.indent_with_spaces {
                            self.t("[インデントに空白]", "[Indent with Spaces]")
                        } else {
                            self.t("インデントに空白", "Indent with Spaces")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.indent_with_spaces = !s.panels.indent_with_spaces;
                            s.apply_style(w, cx);
                            s.save_user_settings_to_disk();
                        }),
                    ))
                    .child(panel_btn(
                        "settings-drop-compare",
                        if self.panels.drop_two_files_compare {
                            self.t("[2 ファイルのドロップで比較]", "[Compare 2 Dropped Files]")
                        } else {
                            self.t("2 ファイルのドロップで比較", "Compare 2 Dropped Files")
                        },
                        colors,
                        cx.listener(|s, _, _, cx| {
                            s.panels.drop_two_files_compare = !s.panels.drop_two_files_compare;
                            s.save_user_settings_to_disk();
                            cx.notify();
                        }),
                    ))
                    .child(panel_btn(
                        "settings-auto-reload",
                        if self.external.auto_reload() {
                            self.t("[外部変更を自動反映]", "[Follow External Changes]")
                        } else {
                            self.t("外部変更を自動反映", "Follow External Changes")
                        },
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.external.set_auto_reload(!s.external.auto_reload());
                            s.save_user_settings_to_disk();
                            s.external_look_now(w, cx);
                            cx.notify();
                        }),
                    ))
                    .child(panel_btn(
                        "settings-fnkeys",
                        if self.panels.show_function_keys {
                            self.t("[Fキーバー]", "[Fn Bar]")
                        } else {
                            self.t("Fキーバー", "Fn Bar")
                        },
                        colors,
                        cx.listener(|s, _, _, cx| {
                            s.panels.show_function_keys = !s.panels.show_function_keys;
                            cx.notify();
                        }),
                    ))
                    // Phase 8-11-1: the main toolbar (icons, icons with names, hidden); applied
                    // at once and kept in the user settings.
                    .child(panel_btn(
                        "settings-toolbar",
                        match self.toolbar_style {
                            crate::settings::ToolbarStyle::Icons => {
                                self.t("ツールバー: アイコン", "Toolbar: Icons")
                            }
                            crate::settings::ToolbarStyle::IconsText => {
                                self.t("ツールバー: アイコンと名前", "Toolbar: Icons and Names")
                            }
                            crate::settings::ToolbarStyle::Hidden => {
                                self.t("ツールバー: 非表示", "Toolbar: Hidden")
                            }
                        },
                        colors,
                        cx.listener(|s, _, _, cx| {
                            s.toolbar_style = s.toolbar_style.next();
                            s.toolbar_overflow_open = false;
                            s.save_user_settings_to_disk();
                            cx.notify();
                        }),
                    ))
                    .child(panel_btn(
                        "settings-dict",
                        self.t("追加辞書読込…", "Load Dictionary…"),
                        colors,
                        cx.listener(|s, _, w, cx| s.load_dictionary_dialog(w, cx)),
                    ))
                    .child(panel_btn(
                        "settings-keymap",
                        self.t("キー一覧を出力", "Export Keymap"),
                        colors,
                        cx.listener(|s, _, w, cx| s.export_keymap_tab(w, cx)),
                    ))
                    .child(panel_btn(
                        "settings-help",
                        self.t("ヘルプ・バージョン", "Help & Version"),
                        colors,
                        cx.listener(|s, _, w, cx| s.open_help_tab(w, cx)),
                    ))
                    .child(div().flex_1())
                    .child(panel_btn(
                        "settings-close",
                        "×",
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.panels.show_settings = false;
                            s.cancel_key_capture();
                            s.focus_editor(w, cx);
                            cx.notify();
                        }),
                    )),
            )
            .child(self.render_sync_settings(colors, cx))
            .child(self.render_ai_settings_section(colors, cx))
    }

    pub(super) fn render_sync_settings(
        &self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let japanese = self.language == crate::settings::Language::Japanese;
        let mut section = div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .pt(px(6.))
            .border_t_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(self.t("同期フォルダ", "Sync Folders"))
                    .child(panel_btn(
                        "sync-add-root",
                        self.t("追加…", "Add…"),
                        colors,
                        cx.listener(|s, _, w, cx| s.prompt_add_sync_root(w, cx)),
                    ))
                    .child(panel_btn(
                        "sync-recheck-all",
                        self.t("再確認", "Recheck"),
                        colors,
                        cx.listener(|s, _, w, cx| s.recheck_sync_roots(w, cx)),
                    )),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(colors.secondary)
                    .child(self.t(
                    "同期は既存クライアントに任せます。クラウド同期完了は推測表示しません。",
                    "Cloud sync is delegated to the existing client. Completion is never inferred.",
                )),
            );
        if self.sync.roots().is_empty() {
            return section.child(
                div()
                    .text_size(px(10.5))
                    .text_color(colors.secondary)
                    .child(self.t("同期ルートは未設定です", "No sync root configured")),
            );
        }
        let rows: Vec<_> = self
            .sync
            .roots()
            .iter()
            .map(|entry| {
                (
                    entry.id,
                    entry.root.label(),
                    entry.root.service,
                    entry.root.service.label(japanese).to_owned(),
                    entry.root.enabled,
                    entry.status.label(japanese),
                    entry.root.path.to_string_lossy().into_owned(),
                    self.panels.sync_name_target == Some(entry.id),
                )
            })
            .collect();
        for (id, label, service, service_label, enabled, status, path, editing_name) in rows {
            let short_path = if path.chars().count() > 72 {
                let mut value: String = path.chars().take(69).collect();
                value.push_str("...");
                value
            } else {
                path
            };
            section = section.child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(5.))
                    .child(panel_btn(
                        ("sync-toggle", id),
                        if enabled {
                            self.t("[有効]", "[On]")
                        } else {
                            self.t("無効", "Off")
                        },
                        colors,
                        cx.listener(move |s, _, w, cx| {
                            s.set_sync_root_enabled(id, !enabled, w, cx)
                        }),
                    ))
                    .child(if editing_name {
                        div().w(px(170.)).child(self.panels.sync_name_input.clone())
                    } else {
                        div().text_size(px(11.)).child(label)
                    })
                    .child(panel_btn(
                        ("sync-service", id),
                        service_label,
                        colors,
                        cx.listener(move |s, _, _, cx| {
                            s.sync.set_service(id, service.next());
                            s.save_user_settings_to_disk();
                            cx.notify();
                        }),
                    ))
                    .child(if editing_name {
                        div().child(panel_btn(
                            ("sync-name-apply", id),
                            self.t("適用", "Apply"),
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                let name = s.panels.sync_name_input.read(cx).text();
                                s.rename_sync_root(id, name, cx);
                            }),
                        ))
                    } else {
                        div().child(panel_btn(
                            ("sync-name", id),
                            self.t("名前", "Name"),
                            colors,
                            cx.listener(move |s, _, w, cx| {
                                let name = s
                                    .sync
                                    .root(id)
                                    .map(|entry| entry.root.label())
                                    .unwrap_or_default();
                                s.panels.sync_name_target = Some(id);
                                s.panels.sync_name_input.update(cx, |input, cx| {
                                    input.set_text(&name, cx);
                                    input.focus_handle(cx).focus(w);
                                });
                                cx.notify();
                            }),
                        ))
                    })
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(colors.secondary)
                            .child(status),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(colors.secondary)
                            .child(short_path),
                    )
                    .child(panel_btn(
                        ("sync-check", id),
                        self.t("再確認", "Recheck"),
                        colors,
                        cx.listener(move |s, _, w, cx| {
                            s.sync.invalidate(id);
                            s.schedule_sync_check(id, w, cx);
                            cx.notify();
                        }),
                    ))
                    .child(panel_btn(
                        ("sync-remove", id),
                        self.t("解除", "Remove"),
                        colors,
                        cx.listener(move |s, _, _, cx| s.remove_sync_root(id, cx)),
                    )),
            );
        }
        section
    }
}
