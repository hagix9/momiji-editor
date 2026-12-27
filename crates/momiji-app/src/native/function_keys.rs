//! Phase 8-8-1 (DEF-3) / Phase 8-8-5 (Stage D–G): GPUI key bindings, the function key bar and
//! the menus' shortcut display all come from one keymap ([`crate::keymap`] plus the user's
//! `keys.*` settings), so the label a user reads, the key they press and the button they click
//! always run the same action.

use gpui::{
    Action, App as Gpui, DummyKeyboardMapper, Global, KeyBinding, KeyBindingContextPredicate,
};

use crate::keymap::{KeyCommand, KeyScope, Keymap};

use super::*;

/// The keymap in effect (a GPUI global so every window and the bar read the same one).
#[derive(Default)]
pub(super) struct ActiveKeymap(pub(super) Keymap);

impl Global for ActiveKeymap {}

/// The GPUI action of a table command.
pub(super) fn action_for(id: &str) -> Option<Box<dyn Action>> {
    Some(match id {
        "file.new_tab" => Box::new(NewTab),
        "file.open" => Box::new(OpenFile),
        "file.save" => Box::new(SaveFile),
        "file.save_as" => Box::new(SaveFileAs),
        "file.save_all" => Box::new(SaveAll),
        "file.close_tab" => Box::new(CloseTab),
        "tab.close_others" => Box::new(CloseOtherTabs),
        "tab.close_all" => Box::new(CloseAllTabs),
        "tab.next" => Box::new(NextTab),
        "tab.prev" => Box::new(PreviousTab),
        "tab.select_1" => Box::new(ActivateTab1),
        "tab.select_2" => Box::new(ActivateTab2),
        "tab.select_3" => Box::new(ActivateTab3),
        "tab.select_4" => Box::new(ActivateTab4),
        "tab.select_5" => Box::new(ActivateTab5),
        "tab.select_6" => Box::new(ActivateTab6),
        "tab.select_7" => Box::new(ActivateTab7),
        "tab.select_8" => Box::new(ActivateTab8),
        "tab.select_last" => Box::new(ActivateLastTab),
        "edit.undo" => Box::new(Undo),
        "edit.redo" => Box::new(Redo),
        "edit.cut" => Box::new(Cut),
        "edit.copy" => Box::new(Copy),
        "edit.paste" => Box::new(Paste),
        "edit.select_all" => Box::new(SelectAll),
        "edit.select_line" => Box::new(SelectLine),
        "edit.duplicate_lines" => Box::new(DuplicateLines),
        "edit.delete_lines" => Box::new(DeleteLines),
        "edit.join_lines" => Box::new(JoinLines),
        "edit.indent" => Box::new(IndentLines),
        "edit.unindent" => Box::new(UnindentLines),
        "edit.toggle_line_comment" => Box::new(ToggleLineComment),
        "edit.move_lines_up" => Box::new(MoveLinesUp),
        "edit.move_lines_down" => Box::new(MoveLinesDown),
        "edit.toggle_overwrite" => Box::new(ToggleOverwrite),
        "edit.trigger_completion" => Box::new(TriggerCompletionAction),
        "edit.add_cursor_above" => Box::new(AddCursorAbove),
        "edit.add_cursor_below" => Box::new(AddCursorBelow),
        "edit.add_next_occurrence" => Box::new(AddNextOccurrence),
        "edit.add_prev_occurrence" => Box::new(AddPrevOccurrence),
        "edit.skip_occurrence" => Box::new(SkipOccurrence),
        "edit.undo_last_cursor" => Box::new(UndoLastCursor),
        "edit.select_all_occurrences" => Box::new(SelectAllOccurrences),
        "edit.select_matches_in_selection" => Box::new(SelectMatchesInSelection),
        "edit.cursors_at_line_ends" => Box::new(CursorsAtLineEnds),
        "edit.single_cursor" => Box::new(SingleCursor),
        "edit.rect_extend_up" => Box::new(RectExtendUp),
        "edit.rect_extend_down" => Box::new(RectExtendDown),
        "edit.rect_extend_left" => Box::new(RectExtendLeft),
        "edit.rect_extend_right" => Box::new(RectExtendRight),
        "edit.rect_to_cursors" => Box::new(RectToCursors),
        "edit.cancel_bulk_edit" => Box::new(CancelBulkEdit),
        "search.find" => Box::new(ToggleFind),
        "search.replace" => Box::new(ShowReplace),
        "search.find_next" => Box::new(FindNextAction),
        "search.extract_matching_lines" => Box::new(ExtractMatchingAction),
        "search.grep" => Box::new(ToggleGrep),
        "nav.goto_line" => Box::new(GotoLineAction),
        "nav.toggle_bookmark" => Box::new(ToggleBookmarkAction),
        "nav.next_bookmark" => Box::new(NextBookmarkAction),
        "nav.prev_bookmark" => Box::new(PrevBookmarkAction),
        "nav.open_reference" => Box::new(OpenSafeReferenceAction),
        "help.show" => Box::new(ShowHelpAction),
        "view.toggle_settings" => Box::new(ToggleSettings),
        "view.show_outline" => Box::new(ShowOutlineAction),
        "view.toggle_whitespace" => Box::new(ToggleWhitespace),
        "view.toggle_vi_mode" => Box::new(ToggleViMode),
        "view.recent_favorites" => Box::new(ShowRecentFavoritesAction),
        "view.font_increase" => Box::new(IncreaseFont),
        "view.font_decrease" => Box::new(DecreaseFont),
        "view.font_reset" => Box::new(ResetFont),
        "view.toggle_outline_mode" => Box::new(ToggleOutlineMode),
        "view.toggle_outline_pane" => Box::new(ToggleOutlinePane),
        "view.toggle_file_tree" => Box::new(ToggleFileTree),
        "view.mode_text" => Box::new(OutlineModeText),
        "view.mode_outline" => Box::new(OutlineModeOutline),
        "outline.add_sibling" => Box::new(OutlineTreeAddSibling),
        "outline.add_child" => Box::new(OutlineTreeAddChild),
        "outline.expand_subtree" => Box::new(OutlineExpandSubtree),
        "outline.collapse_subtree" => Box::new(OutlineCollapseSubtree),
        "outline.paste_child" => Box::new(OutlinePasteChild),
        "outline.expand_all" => Box::new(OutlineExpandAll),
        "outline.collapse_all" => Box::new(OutlineCollapseAll),
        "outline.toggle_focus" => Box::new(OutlineToggleFocus),
        "outline.reveal_current" => Box::new(OutlineRevealCurrent),
        "view.mode_markdown_edit" => Box::new(OutlineModeMarkdown),
        "view.toggle_markdown_preview" => Box::new(ToggleMarkdownPreview),
        "view.mode_markdown_split" => Box::new(ModeMarkdownSplit),
        "view.mode_markdown_preview" => Box::new(ModeMarkdownPreview),
        "edit.md_bold" => Box::new(MarkdownBold),
        "edit.md_italic" => Box::new(MarkdownItalic),
        "edit.md_inline_code" => Box::new(MarkdownInlineCode),
        "view.chord_cmd_k" => Box::new(ChordCmdK),
        "diff.next_hunk" => Box::new(DiffNextHunkAction),
        "diff.prev_hunk" => Box::new(DiffPrevHunkAction),
        "diff.first_hunk" => Box::new(DiffFirstHunkAction),
        "diff.last_hunk" => Box::new(DiffLastHunkAction),
        "diff.merge_left_to_right" => Box::new(DiffMergeLeftToRightAction),
        "diff.merge_right_to_left" => Box::new(DiffMergeRightToLeftAction),
        "diff.recompare" => Box::new(DiffRecompareAction),
        "app.quit" => Box::new(Quit),
        _ => return None,
    })
}

/// Every GPUI key binding of `keymap`. A binding that cannot be built (never for the table's
/// canonical keys) is skipped rather than aborting startup.
pub(super) fn key_bindings(keymap: &Keymap) -> Vec<KeyBinding> {
    keymap
        .bindings()
        .into_iter()
        .filter(|(_, key)| !types_text(key))
        .filter_map(|(command, key)| {
            let action = action_for(command.id)?;
            let predicate = command
                .scope
                .predicate()
                .and_then(|p| KeyBindingContextPredicate::parse(p).ok())
                .map(Into::into);
            KeyBinding::load(&key, action, predicate, false, None, &DummyKeyboardMapper).ok()
        })
        .collect()
}

/// Phase 9-2 (P91-IA-04): whether `key` types a character on the keyboard layout in use. Windows
/// treats Ctrl+Alt as AltGr, so such a key must stay a character and is not bound.
pub(super) fn types_text(key: &str) -> bool {
    #[cfg(windows)]
    return super::win_input::types_text(key, None);
    #[cfg(not(windows))]
    {
        let _ = key;
        false
    }
}

/// A key for the settings screen and the key list, with a note when it cannot run its command.
pub(super) fn display_working(key: &str, japanese: bool) -> String {
    let shown = crate::keymap::display(key);
    match (types_text(key), japanese) {
        (false, _) => shown,
        (true, true) => format!("{shown}（この配列では文字入力）"),
        (true, false) => format!("{shown} (types a character on this keyboard)"),
    }
}

/// The first key of a command that really runs it, for display.
pub(super) fn working_key(id: &str, cx: &Gpui) -> Option<String> {
    active_keymap(cx)
        .keys(id)
        .iter()
        .find(|key| !types_text(key))
        .cloned()
}

/// How to undo, for a notice: the current key as this system writes it, or the command's name.
pub(super) fn undo_hint(japanese: bool, cx: &Gpui) -> String {
    match working_key("edit.undo", cx) {
        Some(key) => crate::keymap::display(&key),
        None if japanese => "「元に戻す」".to_owned(),
        None => "Undo".to_owned(),
    }
}

/// Makes `keymap` the one in effect: replaces every key binding (no old binding survives) and
/// stores it for the bar and the settings screen. The caller reinstalls the menus so their
/// shortcut display follows.
pub(super) fn apply_keymap(cx: &mut Gpui, keymap: Keymap) {
    cx.clear_key_bindings();
    cx.bind_keys(key_bindings(&keymap));
    cx.set_global(ActiveKeymap(keymap));
}

/// Whether a command of `scope` may run with the focus described by `stack` — the same rule as
/// the scope's key context predicate.
pub(super) fn scope_allows(scope: KeyScope, stack: &[gpui::KeyContext]) -> bool {
    let has = |name: &str| stack.iter().any(|c| c.contains(name));
    let text = has(TEXT_INPUT_CONTEXT);
    let diff = has(DIFF_TAB_CONTEXT);
    match scope {
        KeyScope::Global => true,
        KeyScope::Body => !text,
        KeyScope::OutsideDiff => !diff && !text,
        KeyScope::Diff => diff && !text && !has(OUTLINE_TREE_CONTEXT),
        KeyScope::OutlineTree => has(OUTLINE_TREE_CONTEXT) && !text,
    }
}

fn guard<A: Action>(element: gpui::Div, id: &'static str) -> gpui::Div {
    let scope = crate::keymap::find(id).map_or(KeyScope::Global, |c| c.scope);
    element.capture_action(move |_: &A, window: &mut gpui::Window, cx: &mut Gpui| {
        if !scope_allows(scope, &window.context_stack()) {
            cx.stop_propagation();
        }
    })
}

/// Phase 8-8-5 (design review H2): macOS menu key equivalents ignore key context predicates (a
/// keystroke the keymap did not match can still fire the menu item). Every command whose scope
/// is not `Global` is therefore checked again, in the capture phase at the shell root, before
/// any handler runs: outside its scope it does nothing, whichever way it was invoked.
pub(super) fn guard_scoped_actions(root: gpui::Div) -> gpui::Div {
    let root = guard::<SelectLine>(root, "edit.select_line");
    let root = guard::<DuplicateLines>(root, "edit.duplicate_lines");
    let root = guard::<DeleteLines>(root, "edit.delete_lines");
    let root = guard::<JoinLines>(root, "edit.join_lines");
    let root = guard::<IndentLines>(root, "edit.indent");
    let root = guard::<UnindentLines>(root, "edit.unindent");
    let root = guard::<ToggleLineComment>(root, "edit.toggle_line_comment");
    let root = guard::<MarkdownBold>(root, "edit.md_bold");
    let root = guard::<MarkdownItalic>(root, "edit.md_italic");
    let root = guard::<MarkdownInlineCode>(root, "edit.md_inline_code");
    let root = guard::<MoveLinesUp>(root, "edit.move_lines_up");
    let root = guard::<MoveLinesDown>(root, "edit.move_lines_down");
    let root = guard::<ToggleOverwrite>(root, "edit.toggle_overwrite");
    let root = guard::<TriggerCompletionAction>(root, "edit.trigger_completion");
    let root = guard::<AddCursorAbove>(root, "edit.add_cursor_above");
    let root = guard::<AddCursorBelow>(root, "edit.add_cursor_below");
    let root = guard::<AddNextOccurrence>(root, "edit.add_next_occurrence");
    let root = guard::<AddPrevOccurrence>(root, "edit.add_prev_occurrence");
    let root = guard::<SkipOccurrence>(root, "edit.skip_occurrence");
    let root = guard::<UndoLastCursor>(root, "edit.undo_last_cursor");
    let root = guard::<SelectAllOccurrences>(root, "edit.select_all_occurrences");
    let root = guard::<SelectMatchesInSelection>(root, "edit.select_matches_in_selection");
    let root = guard::<CursorsAtLineEnds>(root, "edit.cursors_at_line_ends");
    let root = guard::<SingleCursor>(root, "edit.single_cursor");
    let root = guard::<RectExtendUp>(root, "edit.rect_extend_up");
    let root = guard::<RectExtendDown>(root, "edit.rect_extend_down");
    let root = guard::<RectExtendLeft>(root, "edit.rect_extend_left");
    let root = guard::<RectExtendRight>(root, "edit.rect_extend_right");
    let root = guard::<RectToCursors>(root, "edit.rect_to_cursors");
    let root = guard::<ToggleBookmarkAction>(root, "nav.toggle_bookmark");
    let root = guard::<NextBookmarkAction>(root, "nav.next_bookmark");
    let root = guard::<PrevBookmarkAction>(root, "nav.prev_bookmark");
    let root = guard::<DiffNextHunkAction>(root, "diff.next_hunk");
    let root = guard::<DiffPrevHunkAction>(root, "diff.prev_hunk");
    let root = guard::<DiffFirstHunkAction>(root, "diff.first_hunk");
    let root = guard::<DiffLastHunkAction>(root, "diff.last_hunk");
    let root = guard::<DiffMergeLeftToRightAction>(root, "diff.merge_left_to_right");
    let root = guard::<DiffMergeRightToLeftAction>(root, "diff.merge_right_to_left");
    let root = guard::<OutlineTreeAddSibling>(root, "outline.add_sibling");
    let root = guard::<OutlineTreeAddChild>(root, "outline.add_child");
    let root = guard::<OutlineExpandSubtree>(root, "outline.expand_subtree");
    let root = guard::<OutlineCollapseSubtree>(root, "outline.collapse_subtree");
    let root = guard::<OutlinePasteChild>(root, "outline.paste_child");
    let root = guard::<OutlineToggleFocus>(root, "outline.toggle_focus");
    let root = guard::<OutlineRevealCurrent>(root, "outline.reveal_current");
    guard::<DiffRecompareAction>(root, "diff.recompare")
}

pub(super) fn active_keymap(cx: &Gpui) -> &Keymap {
    cx.try_global::<ActiveKeymap>().map_or_else(
        || {
            static DEFAULT: std::sync::OnceLock<Keymap> = std::sync::OnceLock::new();
            DEFAULT.get_or_init(Keymap::default)
        },
        |k| &k.0,
    )
}

/// One button of the function key bar.
pub(super) struct BarEntry {
    /// `f1` … `f12`.
    pub(super) key: String,
    pub(super) command: Option<&'static KeyCommand>,
}

impl BarEntry {
    /// `F1` … `F12`.
    pub(super) fn key_label(&self) -> String {
        self.key.to_uppercase()
    }

    pub(super) fn label(&self, japanese: bool) -> &'static str {
        let Some(c) = self.command else {
            return "";
        };
        match (c.bar, japanese) {
            (Some((ja, _)), true) => ja,
            (Some((_, en)), false) => en,
            (None, true) => c.ja,
            (None, false) => c.en,
        }
    }
}

/// F1–F12 for the shown tab: the command each key runs there (none when unassigned).
pub(super) fn shown(keymap: &Keymap, diff_tab_active: bool) -> Vec<BarEntry> {
    (1..=12)
        .map(|n| {
            let key = format!("f{n}");
            let command = keymap.function_key(&key, diff_tab_active);
            BarEntry { key, command }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::COMMANDS;

    #[test]
    fn every_table_command_has_an_action() {
        for c in COMMANDS {
            assert!(action_for(c.id).is_some(), "{}", c.id);
        }
    }

    #[test]
    fn every_function_key_is_shown_exactly_once_per_tab_kind() {
        let map = Keymap::default();
        for diff in [false, true] {
            let entries = shown(&map, diff);
            assert_eq!(entries.len(), 12);
            assert!(entries.iter().all(|e| e.command.is_some()), "diff={diff}");
        }
    }

    #[test]
    fn scope_predicates_match_shell_contexts() {
        assert_eq!(
            KeyScope::Body.predicate(),
            Some(format!("!{}", super::super::TEXT_INPUT_CONTEXT).as_str())
        );
        assert_eq!(
            KeyScope::Body.predicate(),
            Some(super::super::EDITOR_TEXT_KEY_CONTEXT)
        );
        assert_eq!(
            KeyScope::Diff.predicate(),
            Some(super::super::DIFF_KEY_CONTEXT)
        );
        assert!(
            KeyScope::OutsideDiff
                .predicate()
                .unwrap()
                .contains(super::super::DIFF_TAB_CONTEXT)
        );
    }

    #[test]
    fn guarded_actions_are_exactly_the_scoped_commands() {
        // Every command whose scope is not Global is guarded (the list in
        // `guard_scoped_actions` must follow the table).
        let src = include_str!("function_keys.rs");
        for c in COMMANDS.iter().filter(|c| c.scope != KeyScope::Global) {
            assert!(
                src.contains(&format!("(root, \"{}\")", c.id)),
                "{} not guarded",
                c.id
            );
        }
    }

    #[test]
    fn scope_allows_follows_the_predicates() {
        let ctx = |names: &[&'static str]| {
            let mut c = gpui::KeyContext::default();
            for n in names {
                c.add(*n);
            }
            c
        };
        let editor = [ctx(&["MomijiShell"]), ctx(&["MomijiEditor"])];
        let field = [ctx(&["MomijiShell"]), ctx(&["MomijiTextInput"])];
        let diff = [
            ctx(&["MomijiShell", "MomijiDiffTab"]),
            ctx(&["MomijiEditor"]),
        ];
        let diff_tree = [
            ctx(&["MomijiShell", "MomijiDiffTab"]),
            ctx(&["MomijiOutlineTree"]),
        ];
        assert!(scope_allows(KeyScope::Body, &editor));
        assert!(!scope_allows(KeyScope::Body, &field));
        assert!(scope_allows(KeyScope::OutsideDiff, &editor));
        assert!(!scope_allows(KeyScope::OutsideDiff, &diff));
        assert!(scope_allows(KeyScope::Diff, &diff));
        assert!(!scope_allows(KeyScope::Diff, &editor));
        assert!(!scope_allows(KeyScope::Diff, &diff_tree));
        assert!(scope_allows(KeyScope::Global, &field));
    }

    #[test]
    fn every_binding_loads() {
        let map = Keymap::default();
        assert_eq!(key_bindings(&map).len(), map.bindings().len());
    }
}
