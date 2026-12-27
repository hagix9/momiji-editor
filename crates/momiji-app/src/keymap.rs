// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-5 (Stage D–G): the one table of user-assignable key bindings.
//!
//! Every GUI key binding of the shell (menus, the function key bar and the keyboard) is built
//! from [`COMMANDS`] plus the user's `keys.<id>` settings, so what a menu or the bar shows is
//! what the keyboard does. This module is independent of GPUI: keys are GPUI keystroke strings
//! (`cmd-shift-k`, `f2`, `alt-left`) in a canonical modifier order; the native layer maps a
//! command id to its GPUI action.

use std::collections::BTreeMap;

/// Where a binding applies (the GPUI key context predicate).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyScope {
    /// Everywhere, including single-line text fields.
    Global,
    /// Outside single-line text fields (editor, outline, preview, file tree, comparison).
    Body,
    /// Outside comparison tabs and text fields.
    OutsideDiff,
    /// Comparison tabs only (not in text fields or the outline tree).
    Diff,
    /// Phase 8-9-2: the outline tree has the focus (not its rename or search field).
    OutlineTree,
}

impl KeyScope {
    /// The GPUI key context predicate (`None`: everywhere).
    pub fn predicate(self) -> Option<&'static str> {
        match self {
            Self::Global => None,
            Self::Body => Some("!MomijiTextInput"),
            Self::OutsideDiff => Some("!MomijiDiffTab && !MomijiTextInput"),
            Self::Diff => Some("MomijiDiffTab && !MomijiTextInput && !MomijiOutlineTree"),
            Self::OutlineTree => Some("MomijiOutlineTree && !MomijiTextInput"),
        }
    }

    /// Whether a keystroke can match in both scopes at the same time.
    pub fn overlaps(self, other: Self) -> bool {
        !matches!(
            (self, other),
            (Self::OutsideDiff, Self::Diff)
                | (Self::Diff, Self::OutsideDiff)
                | (Self::OutlineTree, Self::Diff)
                | (Self::Diff, Self::OutlineTree)
        )
    }

    /// Whether the scope applies to the shown tab (for the function key bar).
    pub fn shown(self, diff_tab_active: bool) -> bool {
        match self {
            Self::Global | Self::Body => true,
            Self::OutsideDiff => !diff_tab_active,
            Self::Diff => diff_tab_active,
            Self::OutlineTree => !diff_tab_active,
        }
    }

    pub fn label(self, japanese: bool) -> &'static str {
        match (self, japanese) {
            (Self::Global, true) => "どこでも（入力欄を含む）",
            (Self::Global, false) => "Everywhere (including text fields)",
            (Self::Body, true) => "本文（入力欄以外）",
            (Self::Body, false) => "Document (not in text fields)",
            (Self::OutsideDiff, true) => "比較タブ以外",
            (Self::OutsideDiff, false) => "Outside comparison tabs",
            (Self::Diff, true) => "比較タブ",
            (Self::Diff, false) => "Comparison tabs",
            (Self::OutlineTree, true) => "アウトラインのツリー",
            (Self::OutlineTree, false) => "Outline tree",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyCategory {
    File,
    Tab,
    Edit,
    Search,
    Navigate,
    View,
    Outline,
    Compare,
    App,
}

impl KeyCategory {
    pub fn label(self, japanese: bool) -> &'static str {
        match (self, japanese) {
            (Self::File, true) => "ファイル",
            (Self::File, false) => "File",
            (Self::Tab, true) => "タブ",
            (Self::Tab, false) => "Tabs",
            (Self::Edit, true) => "編集",
            (Self::Edit, false) => "Edit",
            (Self::Search, true) => "検索",
            (Self::Search, false) => "Search",
            (Self::Navigate, true) => "移動",
            (Self::Navigate, false) => "Navigate",
            (Self::View, true) => "表示",
            (Self::View, false) => "View",
            (Self::Outline, true) => "アウトライン",
            (Self::Outline, false) => "Outline",
            (Self::Compare, true) => "比較",
            (Self::Compare, false) => "Compare",
            (Self::App, true) => "アプリ",
            (Self::App, false) => "App",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct KeyCommand {
    /// Settings id (`keys.<id>`); the same id as `CommandId::key` where both exist.
    pub id: &'static str,
    pub ja: &'static str,
    pub en: &'static str,
    pub category: KeyCategory,
    pub scope: KeyScope,
    /// Default keys on macOS (canonical GPUI keystrokes); see [`KeyCommand::defaults()`].
    defaults: &'static [&'static str],
    /// Short label in the function key bar (Japanese / English).
    pub bar: Option<(&'static str, &'static str)>,
    /// Not changeable (quit, the ⌘K chord prefix).
    pub fixed: bool,
}

macro_rules! cmd {
    ($id:literal, $ja:literal, $en:literal, $cat:ident, $scope:ident, [$($k:literal),*]) => {
        KeyCommand { id: $id, ja: $ja, en: $en, category: KeyCategory::$cat,
            scope: KeyScope::$scope, defaults: &[$($k),*], bar: None, fixed: false }
    };
    ($id:literal, $ja:literal, $en:literal, $cat:ident, $scope:ident, [$($k:literal),*],
     bar($bja:literal, $ben:literal)) => {
        KeyCommand { id: $id, ja: $ja, en: $en, category: KeyCategory::$cat,
            scope: KeyScope::$scope, defaults: &[$($k),*], bar: Some(($bja, $ben)), fixed: false }
    };
    ($id:literal, $ja:expr, $en:expr, $cat:ident, $scope:ident, [$($k:literal),*], fixed) => {
        KeyCommand { id: $id, ja: $ja, en: $en, category: KeyCategory::$cat,
            scope: KeyScope::$scope, defaults: &[$($k),*], bar: None, fixed: true }
    };
}

/// All commands that have (or can have) a key binding.
pub static COMMANDS: &[KeyCommand] = &[
    cmd!(
        "file.new_tab",
        "新しいタブ",
        "New Tab",
        File,
        Global,
        ["cmd-n", "cmd-t"]
    ),
    cmd!("file.open", "開く…", "Open…", File, Global, ["cmd-o"]),
    cmd!("file.save", "保存", "Save", File, Global, ["cmd-s"]),
    cmd!(
        "file.save_as",
        "名前を付けて保存…",
        "Save As…",
        File,
        Global,
        ["shift-cmd-s"]
    ),
    cmd!(
        "file.save_all",
        "すべて保存",
        "Save All",
        File,
        Global,
        ["alt-cmd-s"]
    ),
    cmd!(
        "file.close_tab",
        "タブを閉じる",
        "Close Tab",
        Tab,
        Global,
        ["cmd-w"]
    ),
    cmd!(
        "tab.close_others",
        "他のタブを閉じる",
        "Close Other Tabs",
        Tab,
        Global,
        ["alt-cmd-w"]
    ),
    cmd!(
        "tab.close_all",
        "すべてのタブを閉じる",
        "Close All Tabs",
        Tab,
        Global,
        ["shift-cmd-w"]
    ),
    cmd!(
        "tab.next",
        "次のタブ",
        "Next Tab",
        Tab,
        Global,
        ["ctrl-tab", "shift-cmd-]", "cmd-}", "alt-cmd-right"]
    ),
    cmd!(
        "tab.prev",
        "前のタブ",
        "Previous Tab",
        Tab,
        Global,
        ["ctrl-shift-tab", "shift-cmd-[", "cmd-{", "alt-cmd-left"]
    ),
    cmd!("tab.select_1", "タブ 1", "Tab 1", Tab, Global, ["ctrl-1"]),
    cmd!("tab.select_2", "タブ 2", "Tab 2", Tab, Global, ["ctrl-2"]),
    cmd!("tab.select_3", "タブ 3", "Tab 3", Tab, Global, ["ctrl-3"]),
    cmd!("tab.select_4", "タブ 4", "Tab 4", Tab, Global, ["ctrl-4"]),
    cmd!("tab.select_5", "タブ 5", "Tab 5", Tab, Global, ["ctrl-5"]),
    cmd!("tab.select_6", "タブ 6", "Tab 6", Tab, Global, ["ctrl-6"]),
    cmd!("tab.select_7", "タブ 7", "Tab 7", Tab, Global, ["ctrl-7"]),
    cmd!("tab.select_8", "タブ 8", "Tab 8", Tab, Global, ["ctrl-8"]),
    cmd!(
        "tab.select_last",
        "最後のタブ",
        "Last Tab",
        Tab,
        Global,
        ["ctrl-9"]
    ),
    cmd!("edit.undo", "元に戻す", "Undo", Edit, Global, ["cmd-z"]),
    cmd!(
        "edit.redo",
        "やり直す",
        "Redo",
        Edit,
        Global,
        ["shift-cmd-z"]
    ),
    cmd!("edit.cut", "切り取り", "Cut", Edit, Global, ["cmd-x"]),
    cmd!("edit.copy", "コピー", "Copy", Edit, Global, ["cmd-c"]),
    cmd!("edit.paste", "貼り付け", "Paste", Edit, Global, ["cmd-v"]),
    cmd!(
        "edit.select_all",
        "すべてを選択",
        "Select All",
        Edit,
        Global,
        ["cmd-a"]
    ),
    cmd!(
        "edit.select_line",
        "行を選択",
        "Select Line",
        Edit,
        Body,
        ["cmd-l"]
    ),
    cmd!(
        "edit.duplicate_lines",
        "行の複製",
        "Duplicate Lines",
        Edit,
        Body,
        ["cmd-d"]
    ),
    cmd!(
        "edit.delete_lines",
        "行の削除",
        "Delete Lines",
        Edit,
        Body,
        ["shift-cmd-k"]
    ),
    cmd!(
        "edit.join_lines",
        "行の結合",
        "Join Lines",
        Edit,
        Body,
        ["cmd-j"]
    ),
    cmd!("edit.indent", "インデント", "Indent", Edit, Body, ["cmd-]"]),
    cmd!(
        "edit.unindent",
        "逆インデント",
        "Unindent",
        Edit,
        Body,
        ["cmd-["]
    ),
    cmd!(
        "edit.toggle_line_comment",
        "行コメントの切り替え",
        "Toggle Line Comment",
        Edit,
        Body,
        ["cmd-/"]
    ),
    cmd!(
        "edit.move_lines_up",
        "行を上へ移動",
        "Move Lines Up",
        Edit,
        Body,
        ["ctrl-cmd-up"]
    ),
    cmd!(
        "edit.move_lines_down",
        "行を下へ移動",
        "Move Lines Down",
        Edit,
        Body,
        ["ctrl-cmd-down"]
    ),
    cmd!(
        "edit.toggle_overwrite",
        "上書きモードの切り替え",
        "Toggle Overwrite Mode",
        Edit,
        Body,
        ["insert"]
    ),
    // Phase 8-8-6 (Stage B/C/F): multiple cursors, keyboard rectangles, bulk edit cancel.
    cmd!(
        "edit.add_cursor_above",
        "上の行にカーソルを追加",
        "Add Cursor Above",
        Edit,
        Body,
        ["alt-cmd-up"]
    ),
    cmd!(
        "edit.add_cursor_below",
        "下の行にカーソルを追加",
        "Add Cursor Below",
        Edit,
        Body,
        ["alt-cmd-down"]
    ),
    cmd!(
        "edit.add_next_occurrence",
        "次の一致を追加選択",
        "Add Next Occurrence",
        Edit,
        Body,
        ["alt-cmd-g"]
    ),
    cmd!(
        "edit.add_prev_occurrence",
        "前の一致を追加選択",
        "Add Previous Occurrence",
        Edit,
        Body,
        ["alt-shift-cmd-g"]
    ),
    cmd!(
        "edit.skip_occurrence",
        "この一致をスキップ",
        "Skip Occurrence",
        Edit,
        Body,
        ["alt-cmd-k"]
    ),
    cmd!(
        "edit.undo_last_cursor",
        "最後に追加した選択を取り消し",
        "Undo Last Cursor",
        Edit,
        Body,
        ["alt-cmd-u"]
    ),
    cmd!(
        "edit.select_all_occurrences",
        "一致をすべて選択",
        "Select All Occurrences",
        Edit,
        Body,
        ["ctrl-cmd-g"]
    ),
    cmd!(
        "edit.select_matches_in_selection",
        "選択範囲内の検索一致を選択",
        "Select Matches in Selection",
        Edit,
        Body,
        []
    ),
    cmd!(
        "edit.cursors_at_line_ends",
        "選択行の行末にカーソル",
        "Cursors at Line Ends",
        Edit,
        Body,
        ["alt-cmd-i"]
    ),
    cmd!(
        "edit.single_cursor",
        "単一カーソルに戻す",
        "Single Cursor",
        Edit,
        Body,
        []
    ),
    cmd!(
        "edit.rect_extend_up",
        "矩形選択を上へ広げる",
        "Extend Rectangle Up",
        Edit,
        Body,
        ["alt-shift-cmd-up"]
    ),
    cmd!(
        "edit.rect_extend_down",
        "矩形選択を下へ広げる",
        "Extend Rectangle Down",
        Edit,
        Body,
        ["alt-shift-cmd-down"]
    ),
    cmd!(
        "edit.rect_extend_left",
        "矩形選択を左へ広げる",
        "Extend Rectangle Left",
        Edit,
        Body,
        ["alt-shift-cmd-left"]
    ),
    cmd!(
        "edit.rect_extend_right",
        "矩形選択を右へ広げる",
        "Extend Rectangle Right",
        Edit,
        Body,
        ["alt-shift-cmd-right"]
    ),
    cmd!(
        "edit.rect_to_cursors",
        "矩形選択を複数カーソルに変換",
        "Rectangle to Cursors",
        Edit,
        Body,
        []
    ),
    cmd!(
        "edit.cancel_bulk_edit",
        "一括編集を取り消す",
        "Cancel Bulk Edit",
        Edit,
        Global,
        ["cmd-."]
    ),
    cmd!(
        "edit.trigger_completion",
        "入力補完",
        "Complete",
        Edit,
        OutsideDiff,
        ["f7"],
        bar("補完", "Complete")
    ),
    cmd!(
        "search.find",
        "検索",
        "Find",
        Search,
        Global,
        ["cmd-f", "f4"],
        bar("検索", "Find")
    ),
    cmd!("search.replace", "置換", "Replace", Search, Global, []),
    cmd!(
        "search.find_next",
        "次を検索",
        "Find Next",
        Search,
        Global,
        ["f3"],
        bar("次検索", "Find Next")
    ),
    cmd!(
        "search.extract_matching_lines",
        "一致行の抽出",
        "Extract Matching Lines",
        Search,
        Global,
        ["f5"],
        bar("一致行", "Match")
    ),
    cmd!(
        "search.grep",
        "Grep",
        "Grep",
        Search,
        Global,
        ["shift-cmd-f", "f6"],
        bar("Grep", "Grep")
    ),
    cmd!(
        "nav.goto_line",
        "指定行へ移動",
        "Go to Line",
        Navigate,
        Global,
        ["cmd-g"]
    ),
    cmd!(
        "nav.toggle_bookmark",
        "ブックマークの切り替え",
        "Toggle Bookmark",
        Navigate,
        Body,
        ["f2"],
        bar("BM切替", "Toggle BM")
    ),
    cmd!(
        "nav.next_bookmark",
        "次のブックマーク",
        "Next Bookmark",
        Navigate,
        Body,
        ["cmd-f2"]
    ),
    cmd!(
        "nav.prev_bookmark",
        "前のブックマーク",
        "Previous Bookmark",
        Navigate,
        Body,
        ["shift-f2"]
    ),
    cmd!(
        "nav.open_reference",
        "参照を開く",
        "Open Reference",
        Navigate,
        Global,
        ["f11"],
        bar("参照", "Link")
    ),
    cmd!(
        "help.show",
        "ヘルプ",
        "Help",
        App,
        Global,
        ["f1"],
        bar("ヘルプ", "Help")
    ),
    cmd!(
        "view.toggle_settings",
        "設定",
        "Settings",
        App,
        Global,
        ["f12"],
        bar("設定", "Prefs")
    ),
    cmd!(
        "view.show_outline",
        "構造（アウトライン一覧）",
        "Outline List",
        View,
        Global,
        ["f8"],
        bar("構造", "Outline")
    ),
    // Phase 8-8-7: no default key (every safe-looking chord collides with the IME, the OS or
    // an existing command); the user assigns one in the key binding settings.
    cmd!(
        "view.toggle_vi_mode",
        "Vi モードの切り替え",
        "Toggle Vi Mode",
        View,
        Global,
        []
    ),
    cmd!(
        "view.toggle_whitespace",
        "空白の表示",
        "Show Whitespace",
        View,
        Global,
        ["f9"],
        bar("空白", "Whitespace")
    ),
    cmd!(
        "view.recent_favorites",
        "最近使った項目・お気に入り",
        "Recent & Favorites",
        View,
        Global,
        ["f10"],
        bar("履歴", "Recent")
    ),
    cmd!(
        "view.font_increase",
        "文字を大きく",
        "Increase Font",
        View,
        Global,
        ["cmd-=", "shift-cmd-=", "cmd-+"]
    ),
    cmd!(
        "view.font_decrease",
        "文字を小さく",
        "Decrease Font",
        View,
        Global,
        ["cmd--"]
    ),
    cmd!(
        "view.font_reset",
        "文字の大きさを元に戻す",
        "Reset Font",
        View,
        Global,
        ["cmd-0"]
    ),
    cmd!(
        "view.toggle_outline_mode",
        "アウトライン表示の切り替え",
        "Toggle Outline Mode",
        View,
        Global,
        ["alt-cmd-o"]
    ),
    cmd!(
        "view.toggle_outline_pane",
        "アウトラインペインの切り替え",
        "Toggle Outline Pane",
        View,
        Global,
        ["alt-cmd-b"]
    ),
    cmd!(
        "view.toggle_file_tree",
        "ファイルツリーの切り替え",
        "Toggle File Tree",
        View,
        Global,
        ["alt-cmd-e"]
    ),
    cmd!(
        "view.mode_text",
        "テキスト表示",
        "Text Mode",
        View,
        Global,
        ["cmd-1"]
    ),
    cmd!(
        "view.mode_outline",
        "アウトライン表示",
        "Outline Mode",
        View,
        Global,
        ["cmd-2"]
    ),
    // Phase 8-9-2: outline tree operations (the arrow keys, ⌥↑↓, F2, Tab, Enter and Delete
    // of the tree stay built in, like the editor's caret keys).
    cmd!(
        "outline.add_sibling",
        "同じ階層に項目を追加",
        "Add Item Below",
        Outline,
        OutlineTree,
        ["cmd-enter"]
    ),
    cmd!(
        "outline.add_child",
        "子項目を追加",
        "Add Child Item",
        Outline,
        OutlineTree,
        ["shift-cmd-enter"]
    ),
    cmd!(
        "outline.expand_subtree",
        "子孫を含めて展開",
        "Expand Item and Descendants",
        Outline,
        OutlineTree,
        []
    ),
    cmd!(
        "outline.collapse_subtree",
        "子孫を含めて折りたたむ",
        "Collapse Item and Descendants",
        Outline,
        OutlineTree,
        []
    ),
    cmd!(
        "outline.paste_child",
        "子として貼り付け",
        "Paste as Child",
        Outline,
        OutlineTree,
        ["alt-cmd-v"]
    ),
    cmd!(
        "outline.expand_all",
        "すべて展開",
        "Expand All",
        Outline,
        Global,
        []
    ),
    cmd!(
        "outline.collapse_all",
        "すべて折りたたむ",
        "Collapse All",
        Outline,
        Global,
        []
    ),
    cmd!(
        "outline.toggle_focus",
        "ツリーと本文の切り替え",
        "Switch Tree / Body",
        Outline,
        Body,
        ["alt-tab"]
    ),
    cmd!(
        "outline.reveal_current",
        "現在の項目をツリーに表示",
        "Reveal Current Item",
        Outline,
        Body,
        ["alt-cmd-r"]
    ),
    cmd!(
        "view.mode_markdown_edit",
        "Markdown 編集表示",
        "Markdown Edit Mode",
        View,
        Global,
        ["cmd-3"]
    ),
    cmd!(
        "view.toggle_markdown_preview",
        "Markdown プレビューの切り替え",
        "Toggle Markdown Preview",
        View,
        Global,
        ["shift-cmd-v"]
    ),
    cmd!(
        "view.mode_markdown_split",
        "Markdown 左右分割表示",
        "Markdown Split View",
        View,
        Global,
        []
    ),
    cmd!(
        "view.mode_markdown_preview",
        "Markdown プレビューのみ表示",
        "Markdown Preview Only",
        View,
        Global,
        []
    ),
    cmd!(
        "edit.md_bold",
        "Markdown 太字の切り替え",
        "Markdown Bold",
        Edit,
        OutsideDiff,
        []
    ),
    cmd!(
        "edit.md_italic",
        "Markdown 斜体の切り替え",
        "Markdown Italic",
        Edit,
        OutsideDiff,
        []
    ),
    cmd!(
        "edit.md_inline_code",
        "Markdown インラインコードの切り替え",
        "Markdown Inline Code",
        Edit,
        OutsideDiff,
        []
    ),
    cmd!(
        "diff.next_hunk",
        "次の差分",
        "Next Difference",
        Compare,
        Diff,
        ["alt-down", "f7"],
        bar("次差分", "Next Diff")
    ),
    cmd!(
        "diff.prev_hunk",
        "前の差分",
        "Previous Difference",
        Compare,
        Diff,
        ["shift-f7", "alt-up"]
    ),
    cmd!(
        "diff.first_hunk",
        "最初の差分",
        "First Difference",
        Compare,
        Diff,
        ["alt-home"]
    ),
    cmd!(
        "diff.last_hunk",
        "最後の差分",
        "Last Difference",
        Compare,
        Diff,
        ["alt-end"]
    ),
    cmd!(
        "diff.merge_left_to_right",
        "左から右へ反映",
        "Merge Left to Right",
        Compare,
        Diff,
        ["alt-right"]
    ),
    cmd!(
        "diff.merge_right_to_left",
        "右から左へ反映",
        "Merge Right to Left",
        Compare,
        Diff,
        ["alt-left"]
    ),
    cmd!(
        "diff.recompare",
        "再比較",
        "Compare Again",
        Compare,
        Diff,
        ["shift-cmd-r"]
    ),
    cmd!("app.quit", "終了", "Quit", App, Global, ["cmd-q"], fixed),
    cmd!(
        "view.chord_cmd_k",
        if cfg!(windows) {
            "Ctrl+K に続くキー（Ctrl+K V など）"
        } else {
            "⌘K に続くキー（⌘K V など）"
        },
        if cfg!(windows) {
            "Ctrl+K chord prefix"
        } else {
            "⌘K chord prefix"
        },
        View,
        Global,
        ["cmd-k"],
        fixed
    ),
];

/// Keys always bound in addition to the table (the settings screen stays reachable).
pub static FIXED_EXTRA: &[(&str, &str)] = &[(
    if cfg!(windows) { "ctrl-," } else { "cmd-," },
    "view.toggle_settings",
)];

/// Phase 9: the default keys on Windows of the commands whose macOS defaults do not fit there
/// (⌘ keys, and keys Windows takes). Every other command has the same defaults everywhere.
static WINDOWS_DEFAULTS: &[(&str, &[&str])] = &[
    ("file.new_tab", &["ctrl-n", "ctrl-t"]),
    ("file.open", &["ctrl-o"]),
    ("file.save", &["ctrl-s"]),
    ("file.save_as", &["ctrl-shift-s"]),
    ("file.save_all", &["ctrl-alt-s"]),
    ("file.close_tab", &["ctrl-w", "ctrl-f4"]),
    ("tab.close_others", &["ctrl-alt-w"]),
    ("tab.close_all", &["ctrl-shift-w"]),
    ("tab.next", &["ctrl-tab", "ctrl-pagedown"]),
    ("tab.prev", &["ctrl-shift-tab", "ctrl-pageup"]),
    ("edit.undo", &["ctrl-z"]),
    ("edit.redo", &["ctrl-y", "ctrl-shift-z"]),
    ("edit.cut", &["ctrl-x"]),
    ("edit.copy", &["ctrl-c"]),
    ("edit.paste", &["ctrl-v"]),
    ("edit.select_all", &["ctrl-a"]),
    ("edit.select_line", &["ctrl-l"]),
    ("edit.duplicate_lines", &["ctrl-d"]),
    ("edit.delete_lines", &["ctrl-shift-k"]),
    ("edit.join_lines", &["ctrl-j"]),
    ("edit.indent", &["ctrl-]"]),
    ("edit.unindent", &["ctrl-["]),
    ("edit.toggle_line_comment", &["ctrl-/"]),
    ("edit.move_lines_up", &["ctrl-shift-up"]),
    ("edit.move_lines_down", &["ctrl-shift-down"]),
    ("edit.add_cursor_above", &["ctrl-alt-up"]),
    ("edit.add_cursor_below", &["ctrl-alt-down"]),
    ("edit.add_next_occurrence", &["ctrl-alt-g"]),
    ("edit.add_prev_occurrence", &["ctrl-alt-shift-g"]),
    ("edit.skip_occurrence", &["ctrl-alt-k"]),
    ("edit.undo_last_cursor", &["ctrl-alt-u"]),
    ("edit.select_all_occurrences", &["ctrl-shift-l"]),
    ("edit.cursors_at_line_ends", &["ctrl-alt-i"]),
    ("edit.rect_extend_up", &["alt-shift-up"]),
    ("edit.rect_extend_down", &["alt-shift-down"]),
    ("edit.rect_extend_left", &["alt-shift-left"]),
    ("edit.rect_extend_right", &["alt-shift-right"]),
    ("edit.cancel_bulk_edit", &["ctrl-."]),
    ("search.find", &["ctrl-f", "f4"]),
    ("search.replace", &["ctrl-h"]),
    ("search.grep", &["ctrl-shift-f", "f6"]),
    ("nav.goto_line", &["ctrl-g"]),
    ("nav.next_bookmark", &["ctrl-f2"]),
    // The plus key with Shift is "ctrl-+" (US "=", Japanese ";").
    ("view.font_increase", &["ctrl-=", "ctrl-+"]),
    ("view.font_decrease", &["ctrl--"]),
    ("view.font_reset", &["ctrl-0"]),
    ("view.toggle_outline_mode", &["ctrl-alt-o"]),
    ("view.toggle_outline_pane", &["ctrl-alt-b"]),
    ("view.toggle_file_tree", &["ctrl-alt-e"]),
    ("view.mode_text", &["ctrl-alt-1"]),
    ("view.mode_outline", &["ctrl-alt-2"]),
    ("view.mode_markdown_edit", &["ctrl-alt-3"]),
    ("outline.add_sibling", &["ctrl-enter"]),
    ("outline.add_child", &["ctrl-shift-enter"]),
    ("outline.paste_child", &["ctrl-alt-v"]),
    ("outline.toggle_focus", &["ctrl-alt-t"]),
    ("outline.reveal_current", &["ctrl-alt-r"]),
    ("view.toggle_markdown_preview", &["ctrl-shift-v"]),
    ("diff.recompare", &["ctrl-shift-r"]),
    ("app.quit", &["alt-f4"]),
    ("view.chord_cmd_k", &["ctrl-k"]),
];

impl KeyCommand {
    /// The default keys on the system this build runs on.
    pub fn defaults(&self) -> &'static [&'static str] {
        if cfg!(windows) {
            self.windows_defaults()
        } else {
            self.defaults
        }
    }

    fn windows_defaults(&self) -> &'static [&'static str] {
        WINDOWS_DEFAULTS
            .iter()
            .find(|(id, _)| *id == self.id)
            .map_or(self.defaults, |(_, keys)| *keys)
    }
}

/// The default key on this system of the command whose macOS default is `mac` (test scenes).
#[cfg(any(test, feature = "gui-test"))]
pub fn same_command_here(mac: &str) -> Option<&'static str> {
    let mac = canonical(mac)?;
    COMMANDS.iter().find_map(|c| {
        let i = c
            .defaults
            .iter()
            .position(|k| canonical(k).as_ref() == Some(&mac))?;
        let here = c.defaults();
        here.get(i).or_else(|| here.first()).copied()
    })
}

pub fn find(id: &str) -> Option<&'static KeyCommand> {
    COMMANDS.iter().find(|c| c.id == id)
}

fn index(id: &str) -> Option<usize> {
    COMMANDS.iter().position(|c| c.id == id)
}

// ----------------------------------------------------------------------------- keystrokes

const MODIFIERS: [&str; 5] = ["ctrl", "alt", "shift", "cmd", "fn"];

/// Canonical form of a GPUI keystroke (`cmd-shift-k` → `shift-cmd-k`): modifiers in the order
/// ctrl, alt, shift, cmd, fn, then the key in lower case. `None` for anything else.
pub fn canonical(gpui: &str) -> Option<String> {
    let gpui = gpui.trim();
    if gpui.is_empty() || gpui.contains(char::is_whitespace) {
        return None;
    }
    let (mods, key) = split_gpui(gpui)?;
    let key = key.to_lowercase();
    if !valid_key(&key) {
        return None;
    }
    Some(join(&mods, &key))
}

fn split_gpui(s: &str) -> Option<([bool; 5], String)> {
    let mut mods = [false; 5];
    let mut rest = s;
    while let Some((head, tail)) = rest.split_once('-') {
        // `cmd--` is the minus key; a trailing `-` is the key itself.
        if tail.is_empty() {
            break;
        }
        let Some(i) = MODIFIERS.iter().position(|m| *m == head.to_lowercase()) else {
            break;
        };
        if std::mem::replace(&mut mods[i], true) {
            return None;
        }
        rest = tail;
    }
    Some((mods, rest.to_owned()))
}

fn join(mods: &[bool; 5], key: &str) -> String {
    let mut out = String::new();
    for (m, on) in MODIFIERS.iter().zip(mods) {
        if *on {
            out.push_str(m);
            out.push('-');
        }
    }
    out.push_str(key);
    out
}

const NAMED: [&str; 17] = [
    "space",
    "tab",
    "escape",
    "enter",
    "backspace",
    "delete",
    "insert",
    "left",
    "right",
    "up",
    "down",
    "home",
    "end",
    "pageup",
    "pagedown",
    "f1",
    "f2",
];

fn valid_key(key: &str) -> bool {
    if NAMED.contains(&key) {
        return true;
    }
    if let Some(n) = key.strip_prefix('f')
        && !n.starts_with('0')
        && n.parse::<u8>().is_ok_and(|n| (1..=24).contains(&n))
    {
        return true;
    }
    let mut chars = key.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_graphic())
}

/// Parses one key of a settings value (`Cmd+Shift+K`, `F2`, `Ctrl+Tab`, `Cmd++`).
pub fn parse_setting_key(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let mut mods = [false; 5];
    let (prefix, key) = match value.strip_suffix("++") {
        Some(prefix) => (prefix, "+"),
        None => match value.rsplit_once('+') {
            Some((prefix, key)) => (prefix, key),
            None => ("", value),
        },
    };
    if !prefix.is_empty() {
        for part in prefix.split('+') {
            let i = match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => 0,
                "alt" | "option" | "opt" => 1,
                "shift" => 2,
                "cmd" | "command" => 3,
                "fn" => 4,
                _ => return None,
            };
            if std::mem::replace(&mut mods[i], true) {
                return None;
            }
        }
    }
    let key = match key.to_ascii_lowercase().as_str() {
        "esc" => "escape".to_owned(),
        "return" => "enter".to_owned(),
        "pgup" => "pageup".to_owned(),
        "pgdn" => "pagedown".to_owned(),
        other => other.to_owned(),
    };
    if key.chars().any(char::is_whitespace) || !valid_key(&key) {
        return None;
    }
    Some(join(&mods, &key))
}

/// Settings form of a canonical key (`shift-cmd-k` → `Shift+Cmd+K`).
pub fn setting_text(key: &str) -> String {
    let Some((mods, k)) = split_gpui(key) else {
        return key.to_owned();
    };
    let mut parts: Vec<String> = Vec::new();
    for (name, on) in ["Ctrl", "Alt", "Shift", "Cmd", "Fn"].iter().zip(mods) {
        if on {
            parts.push((*name).to_owned());
        }
    }
    parts.push(match k.as_str() {
        "escape" => "Esc".to_owned(),
        k if k.len() > 1 => {
            let mut c = k.chars();
            c.next()
                .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                .unwrap_or_default()
        }
        k => k.to_ascii_uppercase(),
    });
    parts.join("+")
}

/// How a key is shown: `⇧⌘K` on macOS, `Ctrl+Shift+K` on Windows.
pub fn display(key: &str) -> String {
    if cfg!(windows) {
        return setting_text(key);
    }
    let Some((mods, k)) = split_gpui(key) else {
        return key.to_owned();
    };
    let mut out = String::new();
    for (glyph, on) in ["⌃", "⌥", "⇧", "⌘", "fn "].iter().zip(mods) {
        if on {
            out.push_str(glyph);
        }
    }
    out.push_str(match k.as_str() {
        "left" => "←",
        "right" => "→",
        "up" => "↑",
        "down" => "↓",
        "enter" => "↩",
        "tab" => "⇥",
        "escape" => "Esc",
        "backspace" => "⌫",
        "delete" => "⌦",
        "space" => "Space",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PgUp",
        "pagedown" => "PgDn",
        "insert" => "Insert",
        _ => "",
    });
    if out.chars().last().is_none_or(|c| "⌃⌥⇧⌘ ".contains(c)) {
        out.push_str(&k.to_uppercase());
    }
    out
}

// ----------------------------------------------------------------------------- reservations

/// Why a key cannot be assigned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reserved {
    /// Used by macOS (⌘Space, ⌘Tab, ⌘H, ⌘M …).
    Os,
    /// A fixed key of Momiji (⌘Q, ⌘, , ⌘K).
    Fixed,
    /// Built into text editing (arrows, Home/End, Page keys with at most one of ⌘⌃⌥;
    /// Backspace, Delete, Enter, Tab, Esc without ⌘⌃⌥).
    EditorBuiltIn,
    /// Types text (no ⌘ or ⌃ and not a function or Insert key; ⌥ + a key types characters).
    TextInput,
}

impl Reserved {
    pub fn message(self, japanese: bool) -> &'static str {
        match (self, japanese) {
            (Self::Os, true) if cfg!(windows) => "Windows が使うキーのため割り当てられません",
            (Self::Os, false) if cfg!(windows) => "This key is used by Windows",
            (Self::Os, true) => "macOS が使うキーのため割り当てられません",
            (Self::Os, false) => "This key is used by macOS",
            (Self::Fixed, true) => concat!(
                "Momiji の固定のキー（終了・設定・",
                crate::os_words::main_key!(),
                "K）のため割り当てられません"
            ),
            (Self::Fixed, false) => concat!(
                "This is a fixed Momiji key (Quit, Settings, ",
                crate::os_words::main_key!(),
                "K)"
            ),
            (Self::EditorBuiltIn, true) => {
                "文字の編集・カーソル移動に使うキーのため割り当てられません"
            }
            (Self::EditorBuiltIn, false) => "This key is used for text editing and caret movement",
            (Self::TextInput, true) if cfg!(windows) => {
                "文字の入力に使うキーのため割り当てられません（Ctrl を含めるか、ファンクションキーを使ってください）"
            }
            (Self::TextInput, false) if cfg!(windows) => {
                "This key types text (include Ctrl, or use a function key)"
            }
            (Self::TextInput, true) => {
                "文字の入力に使うキーのため割り当てられません（⌘ か ⌃ を含めるか、ファンクションキーを使ってください）"
            }
            (Self::TextInput, false) => {
                "This key types text (include ⌘ or ⌃, or use a function key)"
            }
        }
    }
}

/// Keys macOS takes before the app (or uses for input sources, screenshots, windows). The
/// list is not exhaustive: a key the user has given to another system feature is not known.
const OS_KEYS: [&str; 18] = [
    "cmd-space",
    "alt-cmd-space",
    "ctrl-space",
    "ctrl-alt-space",
    "ctrl-cmd-space",
    "cmd-tab",
    "shift-cmd-tab",
    "alt-cmd-escape",
    "cmd-h",
    "alt-cmd-h",
    "cmd-m",
    "cmd-`",
    "shift-cmd-3",
    "shift-cmd-4",
    "shift-cmd-5",
    "ctrl-cmd-q",
    "ctrl-cmd-f",
    "alt-cmd-d",
];

/// Keys Windows takes before the app, or that switch windows, input methods and the desktop.
const WINDOWS_OS_KEYS: [&str; 10] = [
    "ctrl-alt-delete",
    "alt-tab",
    "alt-shift-tab",
    "ctrl-alt-tab",
    "alt-escape",
    "alt-space",
    "ctrl-escape",
    "ctrl-shift-escape",
    "ctrl-space",
    "alt-`",
];

fn os_key(key: &str, windows_logo: bool) -> bool {
    if cfg!(windows) {
        windows_logo || WINDOWS_OS_KEYS.contains(&key)
    } else {
        OS_KEYS.contains(&key)
    }
}

/// Cut, copy, paste, select all, undo and redo: the keys text fields handle themselves.
pub const STANDARD_EDIT_KEYS: &[&str] = if cfg!(windows) {
    &[
        "ctrl-x",
        "ctrl-c",
        "ctrl-v",
        "ctrl-a",
        "ctrl-z",
        "ctrl-y",
        "ctrl-shift-z",
    ]
} else {
    &["cmd-x", "cmd-c", "cmd-v", "cmd-a", "cmd-z", "shift-cmd-z"]
};

/// Splits a `keys.<id>` value at the commas between keys. A comma right after `+` is the comma
/// key itself (`Ctrl+,`), not a separator (review cycle 1, M3).
pub fn split_setting_keys(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, ch) in value.char_indices() {
        if ch != ',' {
            continue;
        }
        let before = &value[start..i];
        // "Ctrl+," : the comma is the key. "Ctrl++," : the key is "+", so this comma separates.
        let comma_is_key = before.ends_with('+') && !before.ends_with("++");
        if !comma_is_key {
            parts.push(before);
            start = i + 1;
        }
    }
    parts.push(&value[start..]);
    parts
}

/// Whether `key` (canonical) may be bound to `command`. A command's own default keys are
/// always allowed (restoring a default never fails).
pub fn reserved(command: &KeyCommand, key: &str) -> Option<Reserved> {
    if command.defaults().contains(&key) {
        return None;
    }
    let Some((mods, k)) = split_gpui(key) else {
        return Some(Reserved::TextInput);
    };
    let [ctrl, alt, _shift, cmd, _fn] = mods;
    if os_key(key, cmd) {
        return Some(Reserved::Os);
    }
    if FIXED_EXTRA.iter().any(|(k, _)| *k == key)
        || COMMANDS
            .iter()
            .filter(|c| c.fixed)
            .any(|c| c.defaults().contains(&key))
    {
        return Some(Reserved::Fixed);
    }
    let strong = [ctrl, alt, cmd].iter().filter(|m| **m).count();
    let caret_key = matches!(
        k.as_str(),
        "left" | "right" | "up" | "down" | "home" | "end" | "pageup" | "pagedown"
    );
    if caret_key && strong < 2 {
        return Some(Reserved::EditorBuiltIn);
    }
    if matches!(
        k.as_str(),
        "backspace" | "delete" | "enter" | "tab" | "escape"
    ) && strong == 0
    {
        return Some(Reserved::EditorBuiltIn);
    }
    // ⌥⌫ / ⌥⌦ delete a word, ⌥↩ inserts a line break in a text field (macOS text editing).
    if matches!(k.as_str(), "backspace" | "delete" | "enter") && alt && !ctrl && !cmd {
        return Some(Reserved::EditorBuiltIn);
    }
    // The standard editing keys of every text field (cut, copy, paste, select all, undo,
    // redo) stay with the text fields: a key binding without a scope would otherwise take
    // them from the search box (review cycle 1, M2). Their own commands keep them.
    if STANDARD_EDIT_KEYS.contains(&key) {
        return Some(Reserved::EditorBuiltIn);
    }
    let function = k.len() > 1 && k.starts_with('f') && k[1..].parse::<u8>().is_ok();
    if !ctrl
        && !cmd
        && !function
        && !caret_key
        && k != "insert"
        && !k.is_empty()
        && !matches!(
            k.as_str(),
            "backspace" | "delete" | "enter" | "tab" | "escape"
        )
    {
        return Some(Reserved::TextInput);
    }
    None
}

// ----------------------------------------------------------------------------- keymap

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeymapIssueKind {
    UnknownCommand,
    InvalidKey,
    FixedCommand,
    Reserved(Reserved),
    /// Conflicts with another command's key (the setting was not used).
    Conflict {
        key: String,
        other: &'static str,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeymapIssue {
    pub setting: String,
    pub kind: KeymapIssueKind,
}

/// A command that already uses a key in an overlapping scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyConflict {
    pub key: String,
    pub other: &'static KeyCommand,
}

/// The effective key bindings: the defaults with the user's changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keymap {
    keys: Vec<Vec<String>>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self {
            keys: COMMANDS
                .iter()
                .map(|c| c.defaults().iter().map(|k| (*k).to_owned()).collect())
                .collect(),
        }
    }
}

pub const SETTING_PREFIX: &str = "keys.";

impl Keymap {
    /// Reads `keys.<id>` entries (`Cmd+Shift+K`, several keys separated by `,`, or `none`). An
    /// entry that is invalid, reserved or conflicting is not used (the default stays) and is
    /// reported; nothing here can make the keymap unusable.
    pub fn from_settings<'a>(
        entries: impl IntoIterator<Item = (&'a String, &'a String)>,
    ) -> (Self, Vec<KeymapIssue>) {
        let mut map = Self::default();
        let mut issues = Vec::new();
        let mut user: Vec<(usize, String)> = Vec::new();
        for (key, value) in entries {
            let Some(id) = key.strip_prefix(SETTING_PREFIX) else {
                continue;
            };
            let Some(i) = index(id) else {
                // Legacy command ids without a GUI binding are validated by `settings`.
                if crate::CommandId::from_key(id).is_none() {
                    issues.push(KeymapIssue {
                        setting: key.clone(),
                        kind: KeymapIssueKind::UnknownCommand,
                    });
                }
                continue;
            };
            let command = &COMMANDS[i];
            if command.fixed {
                issues.push(KeymapIssue {
                    setting: key.clone(),
                    kind: KeymapIssueKind::FixedCommand,
                });
                continue;
            }
            let value = value.trim();
            let parsed: Option<Vec<String>> = if value.eq_ignore_ascii_case("none") {
                Some(Vec::new())
            } else {
                split_setting_keys(value)
                    .into_iter()
                    .map(parse_setting_key)
                    .collect()
            };
            let Some(mut keys) = parsed else {
                issues.push(KeymapIssue {
                    setting: key.clone(),
                    kind: KeymapIssueKind::InvalidKey,
                });
                continue;
            };
            keys.dedup();
            if let Some(reason) = keys.iter().find_map(|k| reserved(command, k)) {
                issues.push(KeymapIssue {
                    setting: key.clone(),
                    kind: KeymapIssueKind::Reserved(reason),
                });
                continue;
            }
            map.keys[i] = keys;
            user.push((i, key.clone()));
        }
        // A user binding that conflicts is dropped (its default is restored), repeatedly, so
        // two settings that swap keys both stay and a conflict never survives.
        loop {
            let mut dropped = false;
            for (i, setting) in &user {
                if map.keys[*i] == COMMANDS[*i].defaults() {
                    continue;
                }
                if let Some(conflict) = map.keys[*i]
                    .iter()
                    .find_map(|k| map.conflicts(COMMANDS[*i].id, k).into_iter().next())
                {
                    issues.push(KeymapIssue {
                        setting: setting.clone(),
                        kind: KeymapIssueKind::Conflict {
                            key: conflict.key,
                            other: conflict.other.id,
                        },
                    });
                    map.keys[*i] = COMMANDS[*i]
                        .defaults()
                        .iter()
                        .map(|k| (*k).to_owned())
                        .collect();
                    dropped = true;
                }
            }
            if !dropped {
                break;
            }
        }
        (map, issues)
    }

    pub fn keys(&self, id: &str) -> &[String] {
        index(id).map_or(&[], |i| &self.keys[i])
    }

    pub fn is_default(&self, id: &str) -> bool {
        index(id).is_some_and(|i| self.keys[i] == COMMANDS[i].defaults())
    }

    pub fn is_all_default(&self) -> bool {
        *self == Self::default()
    }

    /// Other commands that use `key` in a scope overlapping `id`'s scope (fixed keys included).
    pub fn conflicts(&self, id: &str, key: &str) -> Vec<KeyConflict> {
        let Some(me) = find(id) else {
            return Vec::new();
        };
        let mut out: Vec<KeyConflict> = COMMANDS
            .iter()
            .zip(&self.keys)
            .filter(|(c, keys)| {
                c.id != id && c.scope.overlaps(me.scope) && keys.iter().any(|k| k == key)
            })
            .map(|(c, _)| KeyConflict {
                key: key.to_owned(),
                other: c,
            })
            .collect();
        for (k, owner) in FIXED_EXTRA {
            if *k == key
                && *owner != id
                && let Some(other) = find(owner)
            {
                out.push(KeyConflict {
                    key: key.to_owned(),
                    other,
                });
            }
        }
        out
    }

    /// Assigns `key` as the only key of `id`. With `replace`, the key is first removed from the
    /// conflicting commands (the user chose this explicitly); otherwise a conflict is returned
    /// and nothing changes.
    pub fn assign(&mut self, id: &str, key: &str, replace: bool) -> Result<(), AssignError> {
        let i = index(id).ok_or(AssignError::UnknownCommand)?;
        let command = &COMMANDS[i];
        if command.fixed {
            return Err(AssignError::Fixed);
        }
        let key = canonical(key).ok_or(AssignError::InvalidKey)?;
        if let Some(reason) = reserved(command, &key) {
            return Err(AssignError::Reserved(reason));
        }
        let conflicts = self.conflicts(id, &key);
        if conflicts
            .iter()
            .any(|c| c.other.fixed || FIXED_EXTRA.iter().any(|(k, _)| *k == key))
        {
            return Err(AssignError::Reserved(Reserved::Fixed));
        }
        if !conflicts.is_empty() {
            if !replace {
                return Err(AssignError::Conflict(conflicts));
            }
            for conflict in &conflicts {
                if let Some(j) = index(conflict.other.id) {
                    self.keys[j].retain(|k| *k != key);
                }
            }
        }
        self.keys[i] = vec![key];
        Ok(())
    }

    pub fn unbind(&mut self, id: &str) -> Result<(), AssignError> {
        let i = index(id).ok_or(AssignError::UnknownCommand)?;
        if COMMANDS[i].fixed {
            return Err(AssignError::Fixed);
        }
        self.keys[i].clear();
        Ok(())
    }

    /// Restores `id`'s defaults. Fails with the conflicts if another command now uses one of
    /// them (nothing changes); with `replace` the key is taken from that command.
    pub fn reset(&mut self, id: &str, replace: bool) -> Result<(), AssignError> {
        let i = index(id).ok_or(AssignError::UnknownCommand)?;
        let conflicts: Vec<KeyConflict> = COMMANDS[i]
            .defaults()
            .iter()
            .flat_map(|k| self.conflicts(id, k))
            .collect();
        if !conflicts.is_empty() {
            if !replace {
                return Err(AssignError::Conflict(conflicts));
            }
            for conflict in &conflicts {
                if let Some(j) = index(conflict.other.id) {
                    self.keys[j].retain(|k| *k != conflict.key);
                }
            }
        }
        self.keys[i] = COMMANDS[i]
            .defaults()
            .iter()
            .map(|k| (*k).to_owned())
            .collect();
        Ok(())
    }

    pub fn reset_all(&mut self) {
        *self = Self::default();
    }

    /// `keys.<id>` entries for the commands that differ from their defaults.
    pub fn settings_entries(&self) -> BTreeMap<String, String> {
        COMMANDS
            .iter()
            .zip(&self.keys)
            .filter(|(c, keys)| !c.fixed && keys.as_slice() != c.defaults())
            .map(|(c, keys)| {
                let value = if keys.is_empty() {
                    "none".to_owned()
                } else {
                    keys.iter()
                        .map(|k| setting_text(k))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                (format!("{SETTING_PREFIX}{}", c.id), value)
            })
            .collect()
    }

    /// Writes this keymap into settings entries: every `keys.<id>` of a table command is
    /// replaced (other entries, including legacy `keys.*` ids, are kept as they are).
    pub fn write_settings(&self, entries: &mut BTreeMap<String, String>) {
        entries.retain(|k, _| {
            k.strip_prefix(SETTING_PREFIX)
                .is_none_or(|id| index(id).is_none())
        });
        entries.extend(self.settings_entries());
    }

    /// Every (command, key) pair to bind, fixed extras included.
    pub fn bindings(&self) -> Vec<(&'static KeyCommand, String)> {
        let mut out: Vec<_> = COMMANDS
            .iter()
            .zip(&self.keys)
            .flat_map(|(c, keys)| keys.iter().map(move |k| (c, k.clone())))
            .collect();
        for (k, id) in FIXED_EXTRA {
            if let Some(c) = find(id) {
                out.push((c, (*k).to_owned()));
            }
        }
        out
    }

    /// The command bound to function key `fkey` (`f1` …) for the shown tab.
    pub fn function_key(&self, fkey: &str, diff_tab_active: bool) -> Option<&'static KeyCommand> {
        COMMANDS
            .iter()
            .zip(&self.keys)
            .find(|(c, keys)| c.scope.shown(diff_tab_active) && keys.iter().any(|k| k == fkey))
            .map(|(c, _)| c)
    }

    /// Commands matching `query` (Japanese / English name, id, category or key display).
    pub fn search(&self, query: &str) -> Vec<&'static KeyCommand> {
        let q = query.trim().to_lowercase();
        COMMANDS
            .iter()
            .zip(&self.keys)
            .filter(|(c, keys)| {
                q.is_empty()
                    || c.ja.to_lowercase().contains(&q)
                    || c.en.to_lowercase().contains(&q)
                    || c.id.contains(&q)
                    || c.category.label(true).contains(&q)
                    || c.category.label(false).to_lowercase().contains(&q)
                    || keys.iter().any(|k| {
                        display(k).to_lowercase().contains(&q)
                            || setting_text(k).to_lowercase().contains(&q)
                    })
            })
            .map(|(c, _)| c)
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssignError {
    UnknownCommand,
    Fixed,
    InvalidKey,
    Reserved(Reserved),
    Conflict(Vec<KeyConflict>),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn windows_defaults_are_canonical_conflict_free_and_without_the_logo_key() {
        for (id, _) in WINDOWS_DEFAULTS {
            assert!(find(id).is_some(), "unknown command {id}");
        }
        for (i, c) in COMMANDS.iter().enumerate() {
            for k in c.windows_defaults() {
                assert_eq!(canonical(k).as_deref(), Some(*k), "{} {k}", c.id);
                assert!(!k.contains("cmd-"), "{} {k}", c.id);
                assert!(!WINDOWS_OS_KEYS.contains(k), "{} {k}", c.id);
                assert_ne!(*k, "ctrl-,", "{} {k}", c.id);
                assert!(
                    COMMANDS[i + 1..].iter().all(|other| {
                        !other.scope.overlaps(c.scope) || !other.windows_defaults().contains(k)
                    }),
                    "{} {k} conflicts",
                    c.id
                );
            }
        }
        for (id, key) in [
            ("file.new_tab", "ctrl-n"),
            ("file.open", "ctrl-o"),
            ("file.save", "ctrl-s"),
            ("file.save_as", "ctrl-shift-s"),
            ("edit.undo", "ctrl-z"),
            ("edit.redo", "ctrl-y"),
            ("edit.redo", "ctrl-shift-z"),
            ("search.find", "ctrl-f"),
            ("search.replace", "ctrl-h"),
            ("tab.next", "ctrl-tab"),
            ("file.close_tab", "ctrl-w"),
            ("app.quit", "alt-f4"),
        ] {
            assert!(
                find(id).unwrap().windows_defaults().contains(&key),
                "{id} {key}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_reserved_keys_and_display() {
        let comment = find("edit.toggle_line_comment").unwrap();
        for (key, reason) in [
            ("cmd-u", Reserved::Os),
            ("alt-tab", Reserved::Os),
            ("alt-f4", Reserved::Fixed),
            ("ctrl-,", Reserved::Fixed),
            ("ctrl-k", Reserved::Fixed),
            ("ctrl-c", Reserved::EditorBuiltIn),
            ("ctrl-y", Reserved::EditorBuiltIn),
            ("ctrl-left", Reserved::EditorBuiltIn),
            ("a", Reserved::TextInput),
            ("alt-a", Reserved::TextInput),
        ] {
            assert_eq!(reserved(comment, key), Some(reason), "{key}");
        }
        assert_eq!(reserved(comment, "ctrl-u"), None);
        assert_eq!(display("ctrl-shift-k"), "Ctrl+Shift+K");
        assert_eq!(display("alt-f4"), "Alt+F4");
        let mut map = Keymap::default();
        map.assign("edit.join_lines", "ctrl-d", true).unwrap();
        let mut settings = BTreeMap::new();
        map.write_settings(&mut settings);
        assert_eq!(settings["keys.edit.join_lines"], "Ctrl+D");
        let (loaded, issues) = Keymap::from_settings(&settings);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(loaded, map);
    }

    #[test]
    fn defaults_are_canonical_unique_and_conflict_free() {
        let map = Keymap::default();
        let mut ids = std::collections::BTreeSet::new();
        for c in COMMANDS {
            assert!(ids.insert(c.id), "duplicate id {}", c.id);
            for k in c.defaults() {
                assert_eq!(canonical(k).as_deref(), Some(*k), "{} {k}", c.id);
                assert!(map.conflicts(c.id, k).is_empty(), "{} {k} conflicts", c.id);
            }
        }
        for c in COMMANDS {
            if let Some(cmd) = crate::CommandId::from_key(c.id) {
                assert_eq!(cmd.key(), c.id);
            }
        }
    }

    #[test]
    fn function_keys_shown_once_per_tab_kind() {
        let map = Keymap::default();
        for diff in [false, true] {
            for n in 1..=12 {
                let f = format!("f{n}");
                assert!(map.function_key(&f, diff).is_some(), "{f} diff={diff}");
            }
        }
        assert_eq!(
            map.function_key("f7", false).unwrap().id,
            "edit.trigger_completion"
        );
        assert_eq!(map.function_key("f7", true).unwrap().id, "diff.next_hunk");
    }

    // The macOS default keys; Windows: `windows_reserved_keys_and_display`.
    #[cfg(not(windows))]
    #[test]
    fn setting_text_round_trips() {
        for c in COMMANDS {
            for k in c.defaults() {
                assert_eq!(
                    parse_setting_key(&setting_text(k)).as_deref(),
                    Some(*k),
                    "{k}"
                );
            }
        }
        assert_eq!(
            parse_setting_key("Cmd+Shift+K").as_deref(),
            Some("shift-cmd-k")
        );
        assert_eq!(parse_setting_key("cmd++").as_deref(), Some("cmd-+"));
        assert_eq!(parse_setting_key("Cmd+-").as_deref(), Some("cmd--"));
        assert_eq!(
            parse_setting_key("Option+Cmd+Esc").as_deref(),
            Some("alt-cmd-escape")
        );
        assert_eq!(parse_setting_key("Cmd+Foo"), None);
        assert_eq!(parse_setting_key("Hyper+K"), None);
        assert_eq!(parse_setting_key(""), None);
        assert_eq!(display("shift-cmd-k"), "⇧⌘K");
        assert_eq!(display("alt-left"), "⌥←");
        assert_eq!(display("f2"), "F2");
        assert_eq!(display("cmd-/"), "⌘/");
    }

    // The macOS default keys; Windows: `windows_reserved_keys_and_display`.
    #[cfg(not(windows))]
    #[test]
    fn comma_keys_survive_the_settings_round_trip() {
        // Review cycle 1, M3: "Ctrl+," was split at its own comma.
        assert_eq!(split_setting_keys("Ctrl+,"), ["Ctrl+,"]);
        assert_eq!(split_setting_keys("Ctrl+,, Cmd+K"), ["Ctrl+,", " Cmd+K"]);
        assert_eq!(split_setting_keys("Cmd++, Cmd+-"), ["Cmd++", " Cmd+-"]);
        assert_eq!(split_setting_keys("Cmd+D,Cmd+E"), ["Cmd+D", "Cmd+E"]);
        let mut map = Keymap::default();
        map.assign("edit.join_lines", "ctrl-,", false)
            .expect("assignable");
        map.assign("edit.duplicate_lines", "shift-ctrl-,", false)
            .expect("assignable");
        let mut entries = std::collections::BTreeMap::new();
        map.write_settings(&mut entries);
        let (back, issues) = Keymap::from_settings(&entries);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(back.keys("edit.join_lines"), ["ctrl-,"]);
        assert_eq!(
            back.keys("edit.duplicate_lines"),
            map.keys("edit.duplicate_lines")
        );
    }

    // The macOS default keys; Windows: `windows_reserved_keys_and_display`.
    #[cfg(not(windows))]
    #[test]
    fn text_field_editing_keys_stay_with_text_fields() {
        // Review cycle 1, M2: a key without a scope would take ⌘C etc. from text fields.
        let save = find("file.save").expect("command");
        for k in STANDARD_EDIT_KEYS {
            assert_eq!(reserved(save, k), Some(Reserved::EditorBuiltIn), "{k}");
        }
        for k in ["alt-backspace", "alt-delete", "alt-enter"] {
            assert_eq!(reserved(save, k), Some(Reserved::EditorBuiltIn), "{k}");
        }
        // The commands that own them keep them, and other ⌘ keys stay assignable.
        assert_eq!(reserved(find("edit.copy").expect("command"), "cmd-c"), None);
        assert_eq!(reserved(save, "cmd-u"), None);
    }

    // The macOS default keys; Windows: `windows_reserved_keys_and_display`.
    #[cfg(not(windows))]
    #[test]
    fn reserved_keys() {
        let comment = find("edit.toggle_line_comment").unwrap();
        for (key, reason) in [
            ("cmd-space", Reserved::Os),
            ("ctrl-space", Reserved::Os),
            ("shift-cmd-4", Reserved::Os),
            ("cmd-q", Reserved::Fixed),
            ("cmd-,", Reserved::Fixed),
            ("cmd-k", Reserved::Fixed),
            ("alt-left", Reserved::EditorBuiltIn),
            ("shift-alt-right", Reserved::EditorBuiltIn),
            ("cmd-up", Reserved::EditorBuiltIn),
            ("enter", Reserved::EditorBuiltIn),
            ("shift-tab", Reserved::EditorBuiltIn),
            ("a", Reserved::TextInput),
            ("alt-a", Reserved::TextInput),
            ("shift-1", Reserved::TextInput),
            ("space", Reserved::TextInput),
        ] {
            assert_eq!(reserved(comment, key), Some(reason), "{key}");
        }
        for key in [
            "cmd-u",
            "ctrl-u",
            "f5",
            "shift-f5",
            "ctrl-cmd-left",
            "cmd-backspace",
            "insert",
        ] {
            assert_eq!(reserved(comment, key), None, "{key}");
        }
        // A command's own defaults stay assignable (Option+arrows in comparison tabs).
        assert_eq!(
            reserved(find("diff.merge_right_to_left").unwrap(), "alt-left"),
            None
        );
    }

    // The macOS default keys; Windows: `windows_reserved_keys_and_display`.
    #[cfg(not(windows))]
    #[test]
    fn settings_apply_reject_and_never_leave_conflicts() {
        let (map, issues) = Keymap::from_settings(&entries(&[
            ("keys.edit.toggle_line_comment", "Cmd+U"),
            ("keys.edit.join_lines", "none"),
            ("keys.edit.indent", "Cmd+S"),      // conflicts with Save
            ("keys.edit.unindent", "Alt+Left"), // editor built-in
            ("keys.edit.select_line", "Cmd+Nope"), // invalid
            ("keys.app.quit", "Cmd+X"),         // fixed command
            ("keys.no.such", "Cmd+Y"),          // unknown
            ("keys.edit.set_selection", "Cmd+Y"), // legacy command id: not reported here
            ("ui.language", "ja"),
        ]));
        assert_eq!(map.keys("edit.toggle_line_comment"), ["cmd-u"]);
        assert!(map.keys("edit.join_lines").is_empty());
        assert_eq!(map.keys("edit.indent"), ["cmd-]"]);
        assert_eq!(map.keys("edit.unindent"), ["cmd-["]);
        assert_eq!(map.keys("edit.select_line"), ["cmd-l"]);
        assert_eq!(map.keys("app.quit"), ["cmd-q"]);
        let kinds: Vec<_> = issues
            .iter()
            .map(|i| (i.setting.as_str(), &i.kind))
            .collect();
        assert!(kinds.contains(&(
            "keys.edit.indent",
            &KeymapIssueKind::Conflict {
                key: "cmd-s".into(),
                other: "file.save"
            }
        )));
        assert!(kinds.contains(&(
            "keys.edit.unindent",
            &KeymapIssueKind::Reserved(Reserved::EditorBuiltIn)
        )));
        assert!(kinds.contains(&("keys.edit.select_line", &KeymapIssueKind::InvalidKey)));
        assert!(kinds.contains(&("keys.app.quit", &KeymapIssueKind::FixedCommand)));
        assert!(kinds.contains(&("keys.no.such", &KeymapIssueKind::UnknownCommand)));
        assert_eq!(issues.len(), 5);
        // No two overlapping commands share a key after loading.
        for (c, k) in map.bindings() {
            assert!(map.conflicts(c.id, &k).is_empty() || c.id == "view.toggle_settings");
        }
    }

    // The macOS default keys; Windows: `windows_reserved_keys_and_display`.
    #[cfg(not(windows))]
    #[test]
    fn swapping_two_keys_in_settings_is_allowed() {
        let (map, issues) = Keymap::from_settings(&entries(&[
            ("keys.edit.duplicate_lines", "Cmd+J"),
            ("keys.edit.join_lines", "Cmd+D"),
        ]));
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(map.keys("edit.duplicate_lines"), ["cmd-j"]);
        assert_eq!(map.keys("edit.join_lines"), ["cmd-d"]);
    }

    // The macOS default keys; Windows: `windows_reserved_keys_and_display`.
    #[cfg(not(windows))]
    #[test]
    fn assign_reports_conflicts_and_replaces_only_when_asked() {
        let mut map = Keymap::default();
        let before = map.clone();
        let err = map.assign("edit.join_lines", "cmd-d", false).unwrap_err();
        let AssignError::Conflict(conflicts) = err else {
            panic!("{err:?}")
        };
        assert_eq!(conflicts[0].other.id, "edit.duplicate_lines");
        assert_eq!(map, before, "nothing changes without an explicit choice");
        map.assign("edit.join_lines", "cmd-d", true).unwrap();
        assert_eq!(map.keys("edit.join_lines"), ["cmd-d"]);
        assert!(map.keys("edit.duplicate_lines").is_empty());
        // Different, non-overlapping scopes may share a key.
        let mut map = Keymap::default();
        map.assign("diff.recompare", "f8", false).unwrap_err(); // F8 is global
        map.assign("edit.trigger_completion", "f7", false).unwrap();
        map.assign("diff.prev_hunk", "f9", true).unwrap();
        assert_eq!(map.keys("view.toggle_whitespace"), Vec::<String>::new());
        // Fixed keys and fixed commands.
        assert_eq!(
            map.assign("edit.indent", "cmd-,", true),
            Err(AssignError::Reserved(Reserved::Fixed))
        );
        assert_eq!(
            map.assign("app.quit", "cmd-u", true),
            Err(AssignError::Fixed)
        );
        assert_eq!(map.unbind("view.chord_cmd_k"), Err(AssignError::Fixed));
    }

    // The macOS default keys; Windows: `windows_reserved_keys_and_display`.
    #[cfg(not(windows))]
    #[test]
    fn reset_and_settings_round_trip() {
        let mut map = Keymap::default();
        map.assign("edit.join_lines", "cmd-d", true).unwrap();
        map.unbind("search.grep").unwrap();
        let mut settings = entries(&[("ui.language", "ja"), ("keys.edit.set_selection", "Cmd+Y")]);
        map.write_settings(&mut settings);
        assert_eq!(settings["keys.edit.join_lines"], "Cmd+D");
        assert_eq!(settings["keys.edit.duplicate_lines"], "none");
        assert_eq!(settings["keys.search.grep"], "none");
        assert_eq!(
            settings["keys.edit.set_selection"], "Cmd+Y",
            "legacy entry kept"
        );
        assert_eq!(settings["ui.language"], "ja");
        let (loaded, issues) = Keymap::from_settings(&settings);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(loaded, map);
        // Restoring Duplicate Lines needs Cmd+D back: refused until the user chooses.
        let mut reset = loaded.clone();
        assert!(matches!(
            reset.reset("edit.duplicate_lines", false),
            Err(AssignError::Conflict(_))
        ));
        reset.reset("edit.duplicate_lines", true).unwrap();
        assert_eq!(reset.keys("edit.duplicate_lines"), ["cmd-d"]);
        assert!(reset.keys("edit.join_lines").is_empty());
        reset.reset_all();
        assert!(reset.is_all_default());
        let mut settings2 = settings.clone();
        reset.write_settings(&mut settings2);
        assert!(!settings2.keys().any(|k| k.starts_with("keys.edit.join")));
        assert_eq!(settings2["keys.edit.set_selection"], "Cmd+Y");
    }

    #[test]
    fn search_finds_japanese_english_and_keys() {
        let map = Keymap::default();
        assert!(
            map.search("コメント")
                .iter()
                .any(|c| c.id == "edit.toggle_line_comment")
        );
        assert!(
            map.search("comment")
                .iter()
                .any(|c| c.id == "edit.toggle_line_comment")
        );
        assert!(
            map.search(concat!(crate::os_words::main_key!(), "/"))
                .iter()
                .any(|c| c.id == "edit.toggle_line_comment")
        );
        assert!(
            map.search(if cfg!(windows) { "ctrl+/" } else { "cmd+/" })
                .iter()
                .any(|c| c.id == "edit.toggle_line_comment")
        );
        assert_eq!(map.search("").len(), COMMANDS.len());
    }
}
