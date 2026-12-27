// SPDX-License-Identifier: Apache-2.0
//! Phase 8-11-1: the main toolbar (icons, or icons with names) between the window's title and
//! the tab row.
//!
//! A button has no editing, saving or searching code of its own: a command button sends the same
//! GPUI action as its menu item and key (`function_keys::action_for`); the view-mode and outline
//! buttons call the same functions as the menus' handlers and the outline's context menu. Each
//! handler keeps its own checks; the toolbar adds a disabled state (checked again when clicked).
//! Names and keys come from the key table, so a changed key shows in the tooltip.

use gpui::{Hsla, MouseButton, hsla};

use super::outline_panel::TabViewMode;
use super::*;
use crate::settings::ToolbarStyle;

/// The colour family of a button (a guide, not a fixed specification).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Tone {
    /// New: young-leaf green.
    New,
    /// Open: warm yamabuki yellow.
    Open,
    /// Save, Save As, Save All: soft blue.
    Save,
    /// Undo, Redo: soft lavender.
    History,
    /// Cut, Copy, Paste: soft blue-green.
    Clipboard,
    /// Find, Replace, Grep: soft rose.
    Search,
    /// View modes and Vi: the theme's maple accent.
    Mode,
    /// Markdown formatting.
    Markdown,
    /// Outline operations.
    Outline,
}

/// The colour of a tone on the light or the dark chrome. The light colours are darker and the
/// dark ones lighter and less saturated, so each icon keeps about 3:1 against its background;
/// every button also differs by shape, never by colour alone.
pub(super) fn tone_color(tone: Tone, dark: bool, accent: Hsla) -> Hsla {
    let (h, s, light_l, dark_l) = match tone {
        Tone::New => (100.0, 0.45, 0.36, 0.70),
        Tone::Open => (40.0, 0.80, 0.38, 0.70),
        Tone::Save => (210.0, 0.55, 0.45, 0.72),
        Tone::History => (265.0, 0.35, 0.50, 0.76),
        Tone::Clipboard => (178.0, 0.45, 0.33, 0.66),
        Tone::Search => (345.0, 0.55, 0.48, 0.74),
        Tone::Markdown => (325.0, 0.40, 0.45, 0.74),
        Tone::Outline => (150.0, 0.35, 0.35, 0.68),
        Tone::Mode => return accent,
    };
    let s = if dark { s * 0.75 } else { s };
    hsla(h / 360.0, s, if dark { dark_l } else { light_l }, 1.0)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum OutlineOp {
    AddSibling,
    AddChild,
    Up,
    Down,
    Promote,
    Demote,
    ExpandAll,
    CollapseAll,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Op {
    /// A command of the key table (same action as its menu item and key).
    Command(&'static str),
    /// Open the find bar (if closed) and put the cursor in its replace field.
    Replace,
    /// Switch the tab's view mode (same as the old mode buttons and the View menu).
    Mode(TabViewMode),
    /// An outline operation (same as the outline's context menu).
    Outline(OutlineOp),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Item {
    pub id: &'static str,
    pub icon: &'static str,
    pub tone: Tone,
    pub op: Op,
    pub ja: &'static str,
    pub en: &'static str,
    /// A short explanation for the tooltip.
    pub tip_ja: &'static str,
    pub tip_en: &'static str,
}

const fn item(
    id: &'static str,
    icon: &'static str,
    tone: Tone,
    op: Op,
    names: (&'static str, &'static str),
    tips: (&'static str, &'static str),
) -> Item {
    Item {
        id,
        icon,
        tone,
        op,
        ja: names.0,
        en: names.1,
        tip_ja: tips.0,
        tip_en: tips.1,
    }
}

/// The basic groups, in order: file, edit, search.
pub(super) const BASIC: &[&[Item]] = &[
    &[
        item(
            "tb-new",
            "toolbar/new.svg",
            Tone::New,
            Op::Command("file.new_tab"),
            ("新規", "New"),
            (
                "新しい文書をタブで開きます",
                "Opens a new document in a tab",
            ),
        ),
        item(
            "tb-open",
            "toolbar/open.svg",
            Tone::Open,
            Op::Command("file.open"),
            ("開く", "Open"),
            ("ファイルを開きます", "Opens a file"),
        ),
        item(
            "tb-save",
            "toolbar/save.svg",
            Tone::Save,
            Op::Command("file.save"),
            ("保存", "Save"),
            ("文書を保存します", "Saves the document"),
        ),
        item(
            "tb-save-as",
            "toolbar/save_as.svg",
            Tone::Save,
            Op::Command("file.save_as"),
            ("名前を付けて保存", "Save As"),
            ("別の名前で保存します", "Saves under another name"),
        ),
        item(
            "tb-save-all",
            "toolbar/save_all.svg",
            Tone::Save,
            Op::Command("file.save_all"),
            ("すべて保存", "Save All"),
            (
                "未保存の文書をすべて保存します",
                "Saves every unsaved document",
            ),
        ),
    ],
    &[
        item(
            "tb-undo",
            "toolbar/undo.svg",
            Tone::History,
            Op::Command("edit.undo"),
            ("元に戻す", "Undo"),
            ("直前の編集を取り消します", "Undoes the last edit"),
        ),
        item(
            "tb-redo",
            "toolbar/redo.svg",
            Tone::History,
            Op::Command("edit.redo"),
            ("やり直し", "Redo"),
            ("取り消した編集をやり直します", "Redoes the undone edit"),
        ),
        item(
            "tb-cut",
            "toolbar/cut.svg",
            Tone::Clipboard,
            Op::Command("edit.cut"),
            ("切り取り", "Cut"),
            ("選択しているものを切り取ります", "Cuts what is selected"),
        ),
        item(
            "tb-copy",
            "toolbar/copy.svg",
            Tone::Clipboard,
            Op::Command("edit.copy"),
            ("コピー", "Copy"),
            ("選択しているものをコピーします", "Copies what is selected"),
        ),
        item(
            "tb-paste",
            "toolbar/paste.svg",
            Tone::Clipboard,
            Op::Command("edit.paste"),
            ("貼り付け", "Paste"),
            (
                "クリップボードの内容を貼り付けます",
                "Pastes from the clipboard",
            ),
        ),
    ],
    &[
        item(
            "tb-find",
            "toolbar/find.svg",
            Tone::Search,
            Op::Command("search.find"),
            ("検索", "Find"),
            ("文書の中を検索します", "Finds text in the document"),
        ),
        item(
            "tb-replace",
            "toolbar/replace.svg",
            Tone::Search,
            Op::Replace,
            ("置換", "Replace"),
            (
                "検索バーの置換欄を開きます",
                "Opens the replace field of the find bar",
            ),
        ),
        item(
            "tb-grep",
            "toolbar/grep.svg",
            Tone::Search,
            Op::Command("search.grep"),
            ("Grep", "Grep"),
            (
                "フォルダの中のファイルを検索します",
                "Searches the files of a folder",
            ),
        ),
    ],
];

/// The view modes (shown for document tabs). The Markdown views (edit, split, preview) keep
/// their own switch at the top right of the document (Phase 8-9-1 D1); the toolbar has one
/// entry to them, so the two never duplicate each other.
pub(super) const MODES: &[Item] = &[
    item(
        "tb-mode-text",
        "toolbar/mode_text.svg",
        Tone::Mode,
        Op::Mode(TabViewMode::Text),
        ("テキスト", "Text"),
        ("通常のテキスト表示にします", "Shows the plain text"),
    ),
    item(
        "tb-mode-outline",
        "toolbar/mode_outline.svg",
        Tone::Mode,
        Op::Mode(TabViewMode::Outline),
        ("アウトライン", "Outline"),
        ("アウトライン表示にします", "Shows the outline"),
    ),
    item(
        "tb-mode-markdown",
        "toolbar/md_edit.svg",
        Tone::Mode,
        Op::Mode(TabViewMode::MarkdownEdit),
        ("Markdown", "Markdown"),
        (
            "Markdown 表示にします（編集・分割・プレビューは文書の右上で切り替えます）",
            "Shows the Markdown views (switch edit, split and preview at the top right of the document)",
        ),
    ),
];

/// Text mode: Vi mode on and off.
pub(super) const TEXT_EXTRA: &[Item] = &[item(
    "tb-vi",
    "toolbar/vi.svg",
    Tone::Mode,
    Op::Command("view.toggle_vi_mode"),
    ("Vi モード", "Vi Mode"),
    ("Vi モードを切り替えます", "Turns Vi mode on or off"),
)];

/// Markdown edit and split modes: the existing formatting commands.
pub(super) const MARKDOWN_EXTRA: &[Item] = &[
    item(
        "tb-md-bold",
        "toolbar/md_bold.svg",
        Tone::Markdown,
        Op::Command("edit.md_bold"),
        ("太字", "Bold"),
        ("選択範囲を太字にします", "Makes the selection bold"),
    ),
    item(
        "tb-md-italic",
        "toolbar/md_italic.svg",
        Tone::Markdown,
        Op::Command("edit.md_italic"),
        ("斜体", "Italic"),
        ("選択範囲を斜体にします", "Makes the selection italic"),
    ),
    item(
        "tb-md-code",
        "toolbar/md_code.svg",
        Tone::Markdown,
        Op::Command("edit.md_inline_code"),
        ("コード", "Code"),
        (
            "選択範囲をインラインコードにします",
            "Makes the selection inline code",
        ),
    ),
];

/// Outline mode: the outline's own operations.
pub(super) const OUTLINE_EXTRA: &[Item] = &[
    item(
        "tb-ol-add",
        "toolbar/ol_add.svg",
        Tone::Outline,
        Op::Outline(OutlineOp::AddSibling),
        ("項目を追加", "Add Item"),
        (
            "選択中の項目の後に追加します",
            "Adds an item after the selected one",
        ),
    ),
    item(
        "tb-ol-add-child",
        "toolbar/ol_add_child.svg",
        Tone::Outline,
        Op::Outline(OutlineOp::AddChild),
        ("子項目を追加", "Add Child"),
        (
            "選択中の項目の下に追加します",
            "Adds an item under the selected one",
        ),
    ),
    item(
        "tb-ol-up",
        "toolbar/ol_up.svg",
        Tone::Outline,
        Op::Outline(OutlineOp::Up),
        ("上へ移動", "Move Up"),
        ("項目を上へ移します", "Moves the item up"),
    ),
    item(
        "tb-ol-down",
        "toolbar/ol_down.svg",
        Tone::Outline,
        Op::Outline(OutlineOp::Down),
        ("下へ移動", "Move Down"),
        ("項目を下へ移します", "Moves the item down"),
    ),
    item(
        "tb-ol-promote",
        "toolbar/ol_promote.svg",
        Tone::Outline,
        Op::Outline(OutlineOp::Promote),
        ("階層を上げる", "Promote"),
        ("項目の階層を一つ上げます", "Moves the item one level up"),
    ),
    item(
        "tb-ol-demote",
        "toolbar/ol_demote.svg",
        Tone::Outline,
        Op::Outline(OutlineOp::Demote),
        ("階層を下げる", "Demote"),
        ("項目の階層を一つ下げます", "Moves the item one level down"),
    ),
    item(
        "tb-ol-expand",
        "toolbar/ol_expand.svg",
        Tone::Outline,
        Op::Outline(OutlineOp::ExpandAll),
        ("すべて展開", "Expand All"),
        ("すべての項目を開きます", "Expands every item"),
    ),
    item(
        "tb-ol-collapse",
        "toolbar/ol_collapse.svg",
        Tone::Outline,
        Op::Outline(OutlineOp::CollapseAll),
        ("すべて折り畳む", "Collapse All"),
        ("すべての項目を閉じます", "Collapses every item"),
    ),
];

/// What decides the enabled state of the buttons (read on the GUI thread, no I/O).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ToolState {
    /// A document tab (not a comparison, folder comparison or large-file view) is shown.
    pub doc_tab: bool,
    pub mode: Option<TabViewMode>,
    pub read_only: bool,
    pub dirty: bool,
    pub any_dirty: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub has_selection: bool,
    pub ime_composing: bool,
    pub saving: bool,
    pub bulk_running: bool,
    pub conflict: bool,
    pub vi_on: bool,
    /// An outline item is being renamed: moving items would take its field away.
    pub renaming: bool,
    /// A text input, the outline tree or the preview has the focus. The edit actions go to the
    /// focused element, so what they can do follows it and not the document's selection.
    pub input_focused: bool,
    pub tree_focused: bool,
    pub preview_focused: bool,
    /// The view state could not be read: every document operation is off (fail safe).
    pub unknown: bool,
}

impl ToolState {
    /// Whether a button may run now. Every handler keeps its own checks; this only refuses
    /// more, never less.
    pub fn enabled(&self, op: Op) -> bool {
        let doc = self.doc_tab && !self.unknown;
        let editing_view =
            doc && !matches!(self.mode, Some(TabViewMode::MarkdownPreview)) && !self.ime_composing;
        let can_change = editing_view && !self.read_only && !self.bulk_running;
        // An input decides for itself (undo, cut, copy and paste of its own text).
        if self.input_focused
            && matches!(
                op,
                Op::Command("edit.undo" | "edit.redo" | "edit.cut" | "edit.copy" | "edit.paste")
            )
        {
            return !self.ime_composing;
        }
        match op {
            Op::Command("file.new_tab") | Op::Command("file.open") => !self.ime_composing,
            Op::Command("file.save") => {
                doc && self.dirty
                    && !self.read_only
                    && !self.saving
                    && !self.ime_composing
                    && !self.bulk_running
                    && !self.conflict
            }
            Op::Command("file.save_as") => {
                doc && !self.saving && !self.ime_composing && !self.bulk_running
            }
            Op::Command("file.save_all") => {
                self.any_dirty && !self.saving && !self.ime_composing && !self.bulk_running
            }
            Op::Command("edit.undo") => can_change && self.can_undo,
            Op::Command("edit.redo") => can_change && self.can_redo,
            Op::Command("edit.cut") => can_change && (self.has_selection || self.tree_focused),
            // The preview copies its selection, or all of it; the tree copies the item.
            Op::Command("edit.copy") => {
                doc && !self.ime_composing
                    && (self.has_selection
                        || self.tree_focused
                        || self.preview_focused
                        || self.mode == Some(TabViewMode::MarkdownPreview))
            }
            Op::Command("edit.paste") => can_change,
            Op::Command("search.find") => doc && !self.ime_composing,
            Op::Replace => can_change,
            Op::Command("search.grep") => !self.ime_composing,
            Op::Command("view.toggle_vi_mode") => doc && !self.ime_composing,
            Op::Command("edit.md_bold" | "edit.md_italic" | "edit.md_inline_code") => {
                can_change
                    && matches!(
                        self.mode,
                        Some(TabViewMode::MarkdownEdit | TabViewMode::MarkdownSplit)
                    )
            }
            Op::Mode(_) => doc && !self.ime_composing && !self.bulk_running,
            // They only change what the tree shows.
            Op::Outline(OutlineOp::ExpandAll | OutlineOp::CollapseAll) => {
                doc && matches!(self.mode, Some(TabViewMode::Outline))
                    && !self.renaming
                    && !self.ime_composing
            }
            Op::Outline(_) => {
                doc && matches!(self.mode, Some(TabViewMode::Outline))
                    && !self.renaming
                    && !self.read_only
                    && !self.ime_composing
                    && !self.bulk_running
            }
            Op::Command(_) => false,
        }
    }

    /// Whether a toggle button shows as on.
    pub fn selected(&self, op: Op) -> bool {
        match op {
            Op::Mode(TabViewMode::MarkdownEdit) => self.doc_tab && is_markdown(self.mode),
            Op::Mode(m) => self.doc_tab && self.mode == Some(m),
            Op::Command("view.toggle_vi_mode") => self.vi_on,
            _ => false,
        }
    }
}

fn is_markdown(mode: Option<TabViewMode>) -> bool {
    matches!(
        mode,
        Some(TabViewMode::MarkdownEdit | TabViewMode::MarkdownSplit | TabViewMode::MarkdownPreview)
    )
}

/// The groups shown for a state: the basic groups, the view modes and the mode's own group.
pub(super) fn groups_for(state: &ToolState) -> Vec<&'static [Item]> {
    let mut groups: Vec<&'static [Item]> = BASIC.to_vec();
    if state.doc_tab {
        groups.push(MODES);
        match state.mode {
            Some(TabViewMode::Text) => groups.push(TEXT_EXTRA),
            Some(TabViewMode::MarkdownEdit | TabViewMode::MarkdownSplit) => {
                groups.push(MARKDOWN_EXTRA)
            }
            Some(TabViewMode::Outline) => groups.push(OUTLINE_EXTRA),
            _ => {}
        }
    }
    groups
}

pub(super) const BUTTON: f32 = 28.;
const GAP: f32 = 2.;
const SEPARATOR: f32 = 11.;
const PADDING_X: f32 = 10.;
const OVERFLOW_BUTTON: f32 = 32.;
pub(super) const TOOLBAR_HEIGHT: f32 = 36.;

/// The laid-out width of a button whose name is `label` wide. The element gets exactly this
/// width, so what `layout` counts is what the window shows.
pub(super) fn button_width(style: ToolbarStyle, label: f32) -> f32 {
    match style {
        // 6 px padding on each side, a 1 px border, the icon, a 4 px gap and the name.
        ToolbarStyle::IconsText => 2. * 7. + 16. + 4. + label.ceil() + 1.,
        _ => BUTTON,
    }
}

/// The real width of a button's name in the window's font (the text system caches the line).
pub(super) fn measured_width(
    item: &Item,
    style: ToolbarStyle,
    japanese: bool,
    window: &Window,
) -> f32 {
    if style != ToolbarStyle::IconsText {
        return button_width(style, 0.);
    }
    let name = if japanese { item.ja } else { item.en };
    let run = gpui::TextRun {
        len: name.len(),
        font: window.text_style().font(),
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window
        .text_system()
        .shape_line(name.into(), px(12.), &[run], None);
    button_width(style, f32::from(line.width))
}

#[cfg(feature = "gui-test")]
thread_local! {
    /// Test hook: the right edge of the last element laid out in the toolbar row.
    pub(super) static LAST_RIGHT_EDGE: std::cell::Cell<f32> = const { std::cell::Cell::new(0.) };
}

/// Splits the groups into what fits in `width` and what goes to the overflow menu. The order
/// is kept: once a button does not fit, it and every later one go to the menu.
pub(super) fn layout(
    groups: &[&'static [Item]],
    width_of: impl Fn(&Item) -> f32,
    width: f32,
) -> (Vec<Vec<Item>>, Vec<Item>) {
    let total: f32 = groups
        .iter()
        .enumerate()
        .map(|(i, g)| {
            g.iter().map(|it| width_of(it) + GAP).sum::<f32>() + if i > 0 { SEPARATOR } else { 0. }
        })
        .sum();
    let budget = if total + 2. * PADDING_X <= width {
        width - 2. * PADDING_X
    } else {
        width - 2. * PADDING_X - OVERFLOW_BUTTON
    };
    let mut used = 0.;
    let mut shown: Vec<Vec<Item>> = Vec::new();
    let mut overflow = Vec::new();
    let mut full = false;
    for (i, group) in groups.iter().enumerate() {
        let mut row = Vec::new();
        if !full && i > 0 {
            used += SEPARATOR;
        }
        for it in group.iter() {
            let w = width_of(it) + GAP;
            if full || used + w > budget {
                full = true;
                overflow.push(*it);
            } else {
                used += w;
                row.push(*it);
            }
        }
        if !row.is_empty() {
            shown.push(row);
        }
    }
    (shown, overflow)
}

impl Shell {
    pub(super) fn toolbar_state(&self, window: &Window, cx: &gpui::App) -> ToolState {
        let mut state = ToolState {
            vi_on: self.vi.enabled,
            ..ToolState::default()
        };
        let editor = self.editor.read(cx);
        state.bulk_running = editor.bulk_running();
        // Another save, a dialog or Save All in progress: its handler refuses a second one.
        state.saving = self.bulk_op_running || self.prompting || self.pending_save_as.is_some();
        // A composition in any input (find, rename, LAN...), not only in the document.
        state.ime_composing = self.any_ime_composing(cx);
        state.renaming = self.outline.is_renaming();
        state.input_focused = self.frame_drawn && text_field_has_focus(window);
        state.tree_focused = self.outline.tree_focus.is_focused(window);
        // The same documents as Save All. A view that cannot be read (for example one borrowed
        // by a folder comparison and closed since) is skipped there too; it says nothing about
        // the document shown here.
        state.any_dirty = self.all_live_views_with_labels().iter().any(|(v, _)| {
            editor
                .app
                .view_state(*v)
                .is_ok_and(|st| st.dirty && !st.read_only)
        });
        let Some(tab) = self.tabs.get(self.active) else {
            return state;
        };
        state.doc_tab = tab.diff_tab.is_none()
            && tab.folder_compare_tab.is_none()
            && tab.large_file.is_none()
            && tab.lazy_large_file.is_none()
            && tab.restore_slot_id.is_none();
        if !state.doc_tab {
            return state;
        }
        state.mode = Some(self.active_view_mode());
        state.preview_focused = self.markdown_cfg.preview_focus.is_focused(window);
        let view = editor.view;
        match (editor.app.view_state(view), editor.app.ime_state(view)) {
            (Ok(st), Ok(ime)) => {
                state.read_only = st.read_only;
                state.dirty = st.dirty;
                state.can_undo = st.undo_depth > 0;
                state.can_redo = st.redo_depth > 0;
                state.has_selection = st.selections.iter().any(|s| !s.range().is_empty());
                state.saving |= st.save == crate::SaveStatus::InProgress;
                state.ime_composing |= ime.marked.is_some();
                state.conflict = self
                    .phase7
                    .external_conflict
                    .as_ref()
                    .is_some_and(|c| c.view == view || c.doc_id == st.document);
            }
            _ => state.unknown = true,
        }
        state
    }

    /// The tooltip of a button: its name, its key from the key table (so a changed key shows)
    /// and a short explanation.
    pub(super) fn toolbar_tooltip(&self, item: &Item, cx: &gpui::App) -> SharedString {
        let japanese = self.language == Language::Japanese;
        let name = if japanese { item.ja } else { item.en };
        let key = match item.op {
            Op::Command(id) => {
                super::function_keys::working_key(id, cx).map(|k| crate::keymap::display(&k))
            }
            _ => None,
        };
        let tip = if japanese { item.tip_ja } else { item.tip_en };
        match key {
            Some(key) => format!("{name}（{key}）\n{tip}").into(),
            None => format!("{name}\n{tip}").into(),
        }
    }

    /// Runs a button, after checking its state again (a stale render never runs a refused
    /// operation).
    pub(super) fn run_toolbar_op(&mut self, op: Op, window: &mut Window, cx: &mut Context<Self>) {
        self.toolbar_overflow_open = false;
        self.clear_chord_cmd_k();
        if !self.toolbar_state(window, cx).enabled(op) {
            cx.notify();
            return;
        }
        match op {
            Op::Command(id) => {
                if let Some(action) = super::function_keys::action_for(id) {
                    self.dispatch_toolbar_action(action, window, cx);
                }
            }
            Op::Replace => {
                self.show_replace(window, cx);
            }
            // Already in a Markdown view: the Markdown button keeps it (the switch at the top
            // right of the document chooses among them).
            Op::Mode(TabViewMode::MarkdownEdit) if is_markdown(Some(self.active_view_mode())) => {}
            Op::Mode(mode) => self.set_tab_view_mode(mode, window, cx),
            // The same refusal as the Add commands of the menu.
            Op::Outline(_) if self.lan_refuses_document_command(window, cx) => {}
            Op::Outline(o) => match o {
                OutlineOp::AddSibling => self.outline_add_sibling(window, cx),
                OutlineOp::AddChild => self.outline_add_child(window, cx),
                OutlineOp::Up => self.outline_move_up(window, cx),
                OutlineOp::Down => self.outline_move_down(window, cx),
                OutlineOp::Promote => self.outline_promote(window, cx),
                OutlineOp::Demote => self.outline_demote(window, cx),
                OutlineOp::ExpandAll => {
                    self.dispatch_toolbar_action(Box::new(OutlineExpandAll), window, cx)
                }
                OutlineOp::CollapseAll => {
                    self.dispatch_toolbar_action(Box::new(OutlineCollapseAll), window, cx)
                }
            },
        }
        cx.notify();
    }

    /// The find bar with the focus in its replacement field.
    pub(super) fn show_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.panels.show_find {
            self.toggle_find(window, cx);
        }
        if self.panels.show_find {
            self.panels
                .replace_input
                .read(cx)
                .focus_handle(cx)
                .focus(window);
        }
    }

    /// Sends an action to the focused element, as the menus do. When that element is not in the
    /// drawn frame (its panel was closed, for example) no handler would be found: the action
    /// then goes to the shell, and the focus stays where it was.
    pub(super) fn dispatch_toolbar_action(
        &self,
        action: Box<dyn gpui::Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.is_action_available(action.as_ref(), cx) {
            window.dispatch_action(action, cx);
            return;
        }
        let before = window.focused(cx);
        self.shell_focus.focus(window);
        // The target is the element focused now, not when the action runs.
        window.dispatch_action(action, cx);
        if let Some(before) = before {
            before.focus(window);
        }
    }

    fn toolbar_button_el(
        &self,
        item: Item,
        state: &ToolState,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let enabled = state.enabled(item.op);
        let selected = state.selected(item.op);
        let dark = colors.tokens.dark;
        let tone = tone_color(item.tone, dark, colors.accent);
        let icon_color = if enabled {
            tone
        } else {
            colors.secondary.opacity(0.45)
        };
        let japanese = self.language == Language::Japanese;
        let with_text = self.toolbar_style == ToolbarStyle::IconsText;
        let mut el = div()
            .id(item.id)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap_1()
            .h(px(BUTTON))
            .min_w(px(BUTTON))
            .px(px(if with_text { 6. } else { 0. }))
            .rounded(px(7.))
            .border_1()
            .border_color(if selected {
                tone.opacity(0.55)
            } else {
                gpui::transparent_black()
            })
            .bg(if selected {
                tone.opacity(if dark { 0.22 } else { 0.14 })
            } else {
                gpui::transparent_black()
            })
            .tooltip(tooltip_label(self.toolbar_tooltip(&item, cx), colors))
            .child(
                svg()
                    .path(item.icon)
                    .w(px(16.))
                    .h(px(16.))
                    .flex_shrink_0()
                    .text_color(icon_color),
            );
        if with_text {
            el = el.child(
                div()
                    .text_size(px(12.))
                    .whitespace_nowrap()
                    .text_color(if enabled {
                        colors.text
                    } else {
                        colors.secondary.opacity(0.6)
                    })
                    .child(if japanese { item.ja } else { item.en }),
            );
        }
        if enabled {
            let op = item.op;
            el = el
                .cursor_pointer()
                .hover(move |s| s.bg(tone.opacity(if dark { 0.18 } else { 0.10 })))
                .active(move |s| s.bg(tone.opacity(if dark { 0.30 } else { 0.20 })))
                .on_click(cx.listener(move |s, _, w, cx| s.run_toolbar_op(op, w, cx)));
        }
        el
    }

    /// The main toolbar, or `None` when it is hidden.
    pub(super) fn render_main_toolbar(
        &mut self,
        colors: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if self.toolbar_style == ToolbarStyle::Hidden {
            return None;
        }
        let state = self.toolbar_state(window, cx);
        let japanese = self.language == Language::Japanese;
        let groups = groups_for(&state);
        let width = f32::from(window.viewport_size().width);
        let style = self.toolbar_style;
        let (shown, overflow) = layout(
            &groups,
            |it| measured_width(it, style, japanese, window),
            width,
        );
        if overflow.is_empty() {
            self.toolbar_overflow_open = false;
        }
        let row = div();
        #[cfg(feature = "gui-test")]
        let row = row.on_children_prepainted(|bounds, _, _| {
            let right = bounds
                .iter()
                .map(|b| f32::from(b.right()))
                .fold(0., f32::max);
            LAST_RIGHT_EDGE.with(|c| c.set(right));
        });
        let mut row = row
            .id("main-toolbar")
            .relative()
            .flex()
            .items_center()
            .gap(px(GAP))
            .h(px(TOOLBAR_HEIGHT))
            .px(px(PADDING_X))
            .bg(colors.chrome)
            .border_b_1()
            .border_color(colors.border)
            .overflow_hidden();
        for (i, group) in shown.into_iter().enumerate() {
            if i > 0 {
                row = row.child(
                    div()
                        .mx(px(4.))
                        .w(px(1.))
                        .h(px(18.))
                        .flex_shrink_0()
                        .bg(colors.border),
                );
            }
            for it in group {
                let w = measured_width(&it, style, japanese, window);
                row = row.child(self.toolbar_button_el(it, &state, colors, cx).w(px(w)));
            }
        }
        let mut wrapper = div().relative().child(row);
        if !overflow.is_empty() {
            let open = self.toolbar_overflow_open;
            let more = div()
                .id("tb-more")
                .absolute()
                .right(px(PADDING_X))
                .top(px((TOOLBAR_HEIGHT - BUTTON) / 2.))
                .flex()
                .items_center()
                .justify_center()
                .w(px(BUTTON))
                .h(px(BUTTON))
                .rounded(px(7.))
                .cursor_pointer()
                .bg(if open { colors.selected } else { colors.chrome })
                .hover(|s| s.bg(colors.selected))
                .tooltip(tooltip_label(
                    self.t("その他の操作", "More actions").into(),
                    colors,
                ))
                .on_click(cx.listener(|s, _, _, cx| {
                    s.toolbar_overflow_open = !s.toolbar_overflow_open;
                    cx.notify();
                }))
                .child(
                    svg()
                        .path("toolbar/more.svg")
                        .w(px(16.))
                        .h(px(16.))
                        .text_color(colors.text),
                );
            wrapper = wrapper.child(more);
            if open {
                let mut menu = div()
                    .id("tb-overflow-menu")
                    .absolute()
                    .right(px(PADDING_X))
                    .top(px(TOOLBAR_HEIGHT - 2.))
                    .py(px(4.))
                    .min_w(px(200.))
                    .rounded(px(8.))
                    .bg(colors.paper)
                    .border_1()
                    .border_color(colors.border)
                    .shadow_md()
                    .occlude()
                    // A short window scrolls the menu, so every entry can be reached.
                    .max_h(px((f32::from(window.viewport_size().height)
                        - TOOLBAR_HEIGHT
                        - 8.)
                        .max(80.)))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .on_mouse_down_out(cx.listener(|s, e: &gpui::MouseDownEvent, w, cx| {
                        // The overflow button toggles the menu itself: closing here first
                        // would make its click open the menu again.
                        let left = f32::from(w.viewport_size().width) - PADDING_X - BUTTON;
                        let (x, y) = (f32::from(e.position.x), f32::from(e.position.y));
                        if y < TOOLBAR_HEIGHT && x >= left {
                            return;
                        }
                        s.toolbar_overflow_open = false;
                        cx.notify();
                    }))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
                for it in overflow {
                    let enabled = state.enabled(it.op);
                    let tone = tone_color(it.tone, colors.tokens.dark, colors.accent);
                    let key = match it.op {
                        Op::Command(id) => super::function_keys::working_key(id, cx)
                            .map(|k| crate::keymap::display(&k)),
                        _ => None,
                    };
                    let mut entry = div()
                        .id(SharedString::from(format!("{}-menu", it.id)))
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py(px(5.))
                        .text_size(px(12.))
                        .text_color(if enabled {
                            colors.text
                        } else {
                            colors.secondary.opacity(0.6)
                        })
                        .child(
                            svg()
                                .path(it.icon)
                                .w(px(16.))
                                .h(px(16.))
                                .flex_shrink_0()
                                .text_color(if enabled {
                                    tone
                                } else {
                                    colors.secondary.opacity(0.45)
                                }),
                        )
                        .child(div().flex_1().child(if japanese { it.ja } else { it.en }))
                        .children(key.map(|k| div().text_color(colors.secondary).child(k)));
                    if state.selected(it.op) {
                        // The current mode: marked by shape as well as by colour.
                        entry = entry
                            .bg(tone.opacity(if colors.tokens.dark { 0.22 } else { 0.14 }))
                            .child(div().text_color(tone).child("●"));
                    }
                    if enabled {
                        let op = it.op;
                        entry = entry
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.selected))
                            .on_click(cx.listener(move |s, _, w, cx| s.run_toolbar_op(op, w, cx)));
                    }
                    menu = menu.child(entry);
                }
                // Painted (and hit) above everything drawn after the toolbar.
                wrapper = wrapper.child(gpui::deferred(menu).with_priority(1));
            }
        }
        Some(wrapper.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<Item> {
        let mut v: Vec<Item> = BASIC.iter().flat_map(|g| g.iter().copied()).collect();
        for g in [MODES, TEXT_EXTRA, MARKDOWN_EXTRA, OUTLINE_EXTRA] {
            v.extend(g.iter().copied());
        }
        v
    }

    #[test]
    fn every_command_button_has_an_action_and_a_known_key_entry() {
        for it in all() {
            if let Op::Command(id) = it.op {
                assert!(
                    super::super::function_keys::action_for(id).is_some(),
                    "{id}"
                );
                assert!(crate::keymap::find(id).is_some(), "{id}");
            }
        }
    }

    #[test]
    fn ids_and_icons_are_unique_and_every_icon_is_embedded() {
        let items = all();
        let mut ids: Vec<_> = items.iter().map(|i| i.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), items.len());
        for it in items {
            assert!(
                super::super::embedded_asset(it.icon).is_some(),
                "{}",
                it.icon
            );
        }
        assert!(super::super::embedded_asset("toolbar/more.svg").is_some());
    }

    fn editable() -> ToolState {
        ToolState {
            doc_tab: true,
            mode: Some(TabViewMode::Text),
            dirty: true,
            any_dirty: true,
            can_undo: true,
            can_redo: true,
            has_selection: true,
            ..ToolState::default()
        }
    }

    #[test]
    fn a_normal_document_enables_the_basic_buttons() {
        let s = editable();
        for g in BASIC {
            for it in g.iter() {
                assert!(s.enabled(it.op), "{}", it.id);
            }
        }
    }

    #[test]
    fn refused_states_disable_the_buttons() {
        let save = Op::Command("file.save");
        let undo = Op::Command("edit.undo");
        let redo = Op::Command("edit.redo");
        let cut = Op::Command("edit.cut");
        let copy = Op::Command("edit.copy");
        let paste = Op::Command("edit.paste");
        // No unsaved change.
        let s = ToolState {
            dirty: false,
            ..editable()
        };
        assert!(!s.enabled(save));
        // Read-only.
        let s = ToolState {
            read_only: true,
            ..editable()
        };
        for op in [save, undo, redo, cut, paste, Op::Replace] {
            assert!(!s.enabled(op), "{op:?}");
        }
        assert!(s.enabled(copy));
        // No history.
        let s = ToolState {
            can_undo: false,
            can_redo: false,
            ..editable()
        };
        assert!(!s.enabled(undo) && !s.enabled(redo));
        // No selection.
        let s = ToolState {
            has_selection: false,
            ..editable()
        };
        assert!(!s.enabled(cut) && !s.enabled(copy) && s.enabled(paste));
        // IME composition: nothing that edits, saves or switches.
        let s = ToolState {
            ime_composing: true,
            ..editable()
        };
        for op in [
            save,
            Op::Command("file.save_as"),
            Op::Command("file.save_all"),
            undo,
            redo,
            cut,
            copy,
            paste,
            Op::Replace,
            Op::Mode(TabViewMode::Outline),
            Op::Command("file.new_tab"),
        ] {
            assert!(!s.enabled(op), "{op:?}");
        }
        // A save in progress, a bulk edit, an external-change conflict.
        let s = ToolState {
            saving: true,
            ..editable()
        };
        assert!(!s.enabled(save) && !s.enabled(Op::Command("file.save_as")));
        let s = ToolState {
            bulk_running: true,
            ..editable()
        };
        for op in [save, undo, redo, cut, paste, Op::Command("file.save_all")] {
            assert!(!s.enabled(op), "{op:?}");
        }
        let s = ToolState {
            conflict: true,
            ..editable()
        };
        assert!(!s.enabled(save));
        // No document tab, or an unreadable state.
        let s = ToolState {
            doc_tab: false,
            ..editable()
        };
        for op in [save, undo, cut, copy, paste, Op::Command("search.find")] {
            assert!(!s.enabled(op), "{op:?}");
        }
        assert!(s.enabled(Op::Command("file.new_tab")) && s.enabled(Op::Command("file.open")));
        let s = ToolState {
            unknown: true,
            ..editable()
        };
        for op in [save, undo, cut, copy, paste] {
            assert!(!s.enabled(op), "{op:?}");
        }
        // The preview shows no editor: nothing that edits.
        let s = ToolState {
            mode: Some(TabViewMode::MarkdownPreview),
            ..editable()
        };
        for op in [undo, cut, paste, Op::Replace, Op::Command("edit.md_bold")] {
            assert!(!s.enabled(op), "{op:?}");
        }
        // Outline operations only in outline mode.
        assert!(!editable().enabled(Op::Outline(OutlineOp::Up)));
        let s = ToolState {
            mode: Some(TabViewMode::Outline),
            ..editable()
        };
        assert!(s.enabled(Op::Outline(OutlineOp::Up)));
    }

    #[test]
    fn the_mode_group_follows_the_view_mode() {
        let ids = |s: &ToolState| -> Vec<&str> {
            groups_for(s)
                .iter()
                .flat_map(|g| g.iter().map(|i| i.id))
                .collect()
        };
        let text = ids(&editable());
        assert!(text.contains(&"tb-vi") && !text.contains(&"tb-md-bold"));
        let md = ids(&ToolState {
            mode: Some(TabViewMode::MarkdownSplit),
            ..editable()
        });
        assert!(md.contains(&"tb-md-bold") && !md.contains(&"tb-vi"));
        let ol = ids(&ToolState {
            mode: Some(TabViewMode::Outline),
            ..editable()
        });
        assert!(ol.contains(&"tb-ol-add-child") && !ol.contains(&"tb-md-bold"));
        let none = ids(&ToolState::default());
        assert!(!none.contains(&"tb-mode-text") && none.contains(&"tb-save"));
    }

    #[test]
    fn a_narrow_window_moves_the_rest_to_the_overflow_menu_in_order() {
        let s = editable();
        let groups = groups_for(&s);
        let count: usize = groups.iter().map(|g| g.len()).sum();
        let (shown, overflow) = layout(&groups, |_| BUTTON, 2000.);
        assert!(overflow.is_empty());
        assert_eq!(shown.iter().map(Vec::len).sum::<usize>(), count);
        for width in [120., 300., 480., 640.] {
            for style in [ToolbarStyle::Icons, ToolbarStyle::IconsText] {
                for japanese in [true, false] {
                    let label = |it: &Item| {
                        let name = if japanese { it.ja } else { it.en };
                        button_width(style, name.chars().count() as f32 * 9.)
                    };
                    let (shown, overflow) = layout(&groups, label, width);
                    let flat: Vec<&str> = shown
                        .iter()
                        .flatten()
                        .chain(overflow.iter())
                        .map(|i| i.id)
                        .collect();
                    let all: Vec<&str> =
                        groups.iter().flat_map(|g| g.iter().map(|i| i.id)).collect();
                    assert_eq!(flat, all, "order kept at {width}");
                    // What is shown fits beside the overflow button.
                    let used: f32 = shown
                        .iter()
                        .enumerate()
                        .map(|(i, g)| {
                            g.iter().map(|it| label(it) + GAP).sum::<f32>()
                                + if i > 0 { SEPARATOR } else { 0. }
                        })
                        .sum();
                    let room = width
                        - 2. * PADDING_X
                        - if overflow.is_empty() {
                            0.
                        } else {
                            OVERFLOW_BUTTON
                        };
                    assert!(used <= room, "{used} > {room} at {width}");
                }
            }
        }
    }

    #[test]
    fn the_style_setting_round_trips() {
        for s in [
            ToolbarStyle::Icons,
            ToolbarStyle::IconsText,
            ToolbarStyle::Hidden,
        ] {
            assert_eq!(ToolbarStyle::parse(s.as_str()), Some(s));
        }
        assert_eq!(ToolbarStyle::parse("big"), None);
        assert_eq!(
            ToolbarStyle::Icons.next().next().next(),
            ToolbarStyle::Icons
        );
    }

    /// WCAG relative luminance.
    fn luminance(c: Hsla) -> f32 {
        let c = gpui::Rgba::from(c);
        let f = |v: f32| {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * f(c.r) + 0.7152 * f(c.g) + 0.0722 * f(c.b)
    }

    #[test]
    fn every_icon_colour_has_a_contrast_of_three_to_one_on_the_toolbar() {
        for (dark, sakura) in [(false, false), (false, true), (true, false)] {
            let t = theme::ThemeTokens::new(dark, sakura);
            for it in all() {
                let (a, b) = (
                    luminance(tone_color(it.tone, dark, t.accent)),
                    luminance(t.chrome),
                );
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(
                    ratio >= 3.0,
                    "{} dark={dark} sakura={sakura}: {ratio:.2}",
                    it.id
                );
            }
        }
    }

    #[test]
    fn the_focused_element_decides_what_the_edit_buttons_can_do() {
        let copy = Op::Command("edit.copy");
        let paste = Op::Command("edit.paste");
        let promote = Op::Outline(OutlineOp::Promote);
        let expand = Op::Outline(OutlineOp::ExpandAll);
        // A read-only document without a selection, the find field focused.
        let s = ToolState {
            read_only: true,
            has_selection: false,
            input_focused: true,
            ..editable()
        };
        assert!(s.enabled(copy) && s.enabled(paste) && !s.enabled(Op::Command("file.save")));
        assert!(
            !ToolState {
                ime_composing: true,
                ..s
            }
            .enabled(paste)
        );
        // The preview and the tree copy without a document selection.
        let s = ToolState {
            has_selection: false,
            ..editable()
        };
        assert!(
            ToolState {
                mode: Some(TabViewMode::MarkdownPreview),
                ..s
            }
            .enabled(copy)
        );
        let tree = ToolState {
            mode: Some(TabViewMode::Outline),
            tree_focused: true,
            ..s
        };
        assert!(tree.enabled(copy) && tree.enabled(Op::Command("edit.cut")));
        // Read-only outline: folding stays available, moving does not.
        let ro = ToolState {
            read_only: true,
            ..tree
        };
        assert!(ro.enabled(expand) && !ro.enabled(promote) && !ro.enabled(Op::Command("edit.cut")));
        assert!(
            !ToolState {
                renaming: true,
                ..tree
            }
            .enabled(promote)
        );
    }

    #[test]
    fn tones_differ_between_themes_and_from_each_other() {
        let accent = hsla(0.03, 0.7, 0.5, 1.0);
        let tones = [
            Tone::New,
            Tone::Open,
            Tone::Save,
            Tone::History,
            Tone::Clipboard,
            Tone::Search,
            Tone::Markdown,
            Tone::Outline,
        ];
        for t in tones {
            let (l, d) = (tone_color(t, false, accent), tone_color(t, true, accent));
            assert!(d.l > l.l, "{t:?}: the dark theme uses a lighter colour");
        }
        for (i, a) in tones.iter().enumerate() {
            for b in &tones[i + 1..] {
                assert_ne!(tone_color(*a, false, accent), tone_color(*b, false, accent));
            }
        }
    }
}
