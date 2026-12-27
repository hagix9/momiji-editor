// SPDX-License-Identifier: Apache-2.0

//! macOS GPUI window and command routing.

#[cfg(feature = "gui-test")]
mod a3_harness;
#[cfg(feature = "gui-test")]
mod a6_harness;
#[cfg(feature = "gui-test")]
mod a6_r2_harness;
#[cfg(feature = "gui-test")]
mod a6_r3_harness;
mod ai_panel;
#[cfg(feature = "gui-test")]
mod b_harness;
#[cfg(feature = "gui-test")]
mod b_r1_harness;
mod bundle_language;
pub(crate) mod clipboard;
mod cursor_commands;
mod diff_panel;
mod editor;
mod editor_menu;
#[cfg(feature = "gui-test")]
mod editor_menu_harness;
mod external_sync;
#[cfg(target_os = "macos")]
mod file_promise;
#[cfg(windows)]
#[path = "file_promise_windows.rs"]
mod file_promise;
mod file_tree_panel;
mod files;
mod folder_compare_panel;
mod function_keys;
#[cfg(feature = "gui-test")]
mod harness;
mod kept_files;
mod keymap_panel;
mod lan_panel;
mod large_diff_panel;
mod markdown_jobs;
mod markdown_panel;
mod markdown_virtual;
mod menu_bar;
mod network_guard;
mod outline_panel;
#[cfg(feature = "gui-test")]
mod p10_1_harness;
#[cfg(feature = "gui-test")]
mod p10_1_r1_harness;
#[cfg(feature = "gui-test")]
mod p10_3_harness;
#[cfg(feature = "gui-test")]
mod p10_4_harness;
#[cfg(feature = "gui-test")]
mod p8_10_1_harness;
#[cfg(feature = "gui-test")]
mod p8_10_1_r1_harness;
#[cfg(feature = "gui-test")]
mod p8_10_2_harness;
#[cfg(feature = "gui-test")]
mod p8_10_2_memory;
#[cfg(feature = "gui-test")]
mod p8_2_harness;
#[cfg(feature = "gui-test")]
mod p8_2_r1_harness;
#[cfg(feature = "gui-test")]
mod p8_2_r2_harness;
#[cfg(feature = "gui-test")]
mod p8_2_r3_harness;
#[cfg(feature = "gui-test")]
mod p8_2_r4_harness;
#[cfg(feature = "gui-test")]
mod p8_2_r5_harness;
#[cfg(feature = "gui-test")]
mod p8_3_harness;
#[cfg(feature = "gui-test")]
mod p8_3_r2_harness;
#[cfg(feature = "gui-test")]
mod p8_3_r3_harness;
#[cfg(feature = "gui-test")]
mod p8_5_harness;
#[cfg(feature = "gui-test")]
mod p8_6_2b_r1_harness;
#[cfg(feature = "gui-test")]
mod p8_7_2_harness;
#[cfg(feature = "gui-test")]
mod p8_8_1_harness;
#[cfg(feature = "gui-test")]
mod p8_8_2_harness;
#[cfg(feature = "gui-test")]
mod p8_8_3_harness;
#[cfg(feature = "gui-test")]
mod p8_8_4_harness;
#[cfg(feature = "gui-test")]
mod p8_8_4_perf;
#[cfg(feature = "gui-test")]
mod p8_8_5_harness;
#[cfg(feature = "gui-test")]
mod p8_8_5_perf;
#[cfg(feature = "gui-test")]
mod p8_8_6_harness;
#[cfg(feature = "gui-test")]
mod p8_8_6_perf;
#[cfg(feature = "gui-test")]
mod p8_8_7_harness;
#[cfg(feature = "gui-test")]
mod p8_8_7_r1_harness;
#[cfg(feature = "gui-test")]
mod p8_8_7_r2_harness;
#[cfg(feature = "gui-test")]
mod p8_9_1_harness;
#[cfg(feature = "gui-test")]
mod p8_9_1_r1_harness;
#[cfg(feature = "gui-test")]
mod p8_9_2_harness;
#[cfg(all(feature = "gui-test", target_os = "macos"))]
mod p9_5_panel_harness;
mod panels;
#[cfg(feature = "gui-test")]
mod phase7_harness;
mod phase7_runtime;
mod pinch;
mod recovery_banner;
mod save_leftovers;
mod shell_io;
mod startup_input;
mod tab_ops;
#[cfg(feature = "gui-test")]
mod test_os;
mod text_input;
mod theme;
mod toolbar;
mod user_dirs;
mod vi_mode;
#[cfg(windows)]
mod wheel_zoom;
#[cfg(windows)]
mod win_input;
#[cfg(windows)]
mod win_instance;

use gpui::prelude::*;
use gpui::{
    App as Gpui, Application, Bounds, ClickEvent, Context, Entity, Focusable, Hsla, KeyDownEvent,
    Menu, MenuItem, MouseButton, MouseMoveEvent, MouseUpEvent, OsAction, PromptLevel, SharedString,
    Subscription, TitlebarOptions, Window, WindowAppearance, WindowBounds, WindowOptions, actions,
    div, px, relative, size, svg,
};
use std::path::Path;

use momiji_core::{BytePos, LineIndex};

use crate::settings::{
    AUTO_INDENT_KEY, AUTO_RELOAD_EXTERNAL_KEY, CompatibilityProfile, DEFAULT_FONT_SIZE,
    DROP_TWO_FILES_COMPARE_KEY, FONT_SIZE_KEY, HIGHLIGHT_CURRENT_LINE_KEY, INDENT_WITH_SPACES_KEY,
    LANGUAGE_KEY, Language, MARKDOWN_ALLOW_LOCAL_IMAGES_KEY, MARKDOWN_EXPORT_THEME_KEY,
    MARKDOWN_INITIAL_MODE_KEY, MARKDOWN_PREVIEW_FONT_SIZE_KEY, MARKDOWN_PREVIEW_THEME_KEY,
    MARKDOWN_SPLIT_RATIO_KEY, MARKDOWN_SYNC_SCROLL_KEY, MATCH_BRACKETS_KEY, MAX_FONT_SIZE,
    MIN_FONT_SIZE, OUTLINE_HIGHLIGHT_CURRENT_LINE_KEY, OUTLINE_SHOW_EOF_KEY,
    OUTLINE_SHOW_FULLWIDTH_SPACES_KEY, OUTLINE_SHOW_LINE_NUMBERS_KEY, OUTLINE_SHOW_NEWLINES_KEY,
    OUTLINE_SHOW_RULER_KEY, OUTLINE_SHOW_SPACES_KEY, OUTLINE_SHOW_TABS_KEY,
    OUTLINE_SHOW_WHITESPACE_KEY, OperatingSystem, PREFER_SHIFT_JIS_KEY, ResolvedSettings,
    SETTINGS_SCHEMA_VERSION, SHOW_EOF_KEY, SHOW_FULLWIDTH_SPACES_KEY, SHOW_LINE_NUMBERS_KEY,
    SHOW_NEWLINES_KEY, SHOW_RULER_KEY, SHOW_SPACES_KEY, SHOW_TABS_KEY, SHOW_WHITESPACE_KEY,
    SOFT_WRAP_KEY, SYNTAX_HIGHLIGHT_KEY, SettingsFileHandle, SettingsLayer, SettingsLayers,
    THEME_KEY, Theme, VI_MODE_KEY,
};
use crate::{App, AppError, CommandArgs, CommandId, Mode, SaveStatus, ViewId};

/// gui-test only: deterministic answer for the REAL quit confirmation path. `-1` means no
/// override (the real `window.prompt` is shown); `0` = cancel; `1` = discard and quit.
/// R4 E-05 uses this to exercise the production `request_quit` flow without simulating user data.
#[cfg(feature = "gui-test")]
static QUIT_PROMPT_ANSWER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(feature = "gui-test")]
pub(crate) fn set_quit_prompt_answer(answer: Option<usize>) {
    QUIT_PROMPT_ANSWER.store(
        answer.map_or(-1, |value| value as i32),
        std::sync::atomic::Ordering::SeqCst,
    );
}

#[cfg(feature = "gui-test")]
fn quit_prompt_answer() -> Option<usize> {
    let value = QUIT_PROMPT_ANSWER.load(std::sync::atomic::Ordering::SeqCst);
    (value >= 0).then_some(value as usize)
}

/// gui-test only: forces the synchronous quit-time recovery persistence to fail so the
/// fail-closed refusal path (Q17) can be verified without corrupting real recovery data.
#[cfg(feature = "gui-test")]
static QUIT_RECOVERY_FAIL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "gui-test")]
pub(crate) fn set_quit_recovery_fail_for_test(fail: bool) {
    QUIT_RECOVERY_FAIL.store(fail, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "gui-test")]
fn quit_recovery_fail_for_test() -> bool {
    QUIT_RECOVERY_FAIL.load(std::sync::atomic::Ordering::SeqCst)
}

/// gui-test only: deterministic answer index for the REAL encoding-selection dialog
/// (`choose_encoding`), so its GUI-return timing and the production reinterpret
/// continuation can be exercised without a modal prompt. `-1` = no override.
#[cfg(feature = "gui-test")]
static ENCODING_PROMPT_ANSWER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(feature = "gui-test")]
pub(crate) fn set_encoding_prompt_answer(answer: Option<usize>) {
    ENCODING_PROMPT_ANSWER.store(
        answer.map_or(-1, |value| value as i32),
        std::sync::atomic::Ordering::SeqCst,
    );
}

#[cfg(feature = "gui-test")]
fn encoding_prompt_answer() -> Option<usize> {
    let value = ENCODING_PROMPT_ANSWER.load(std::sync::atomic::Ordering::SeqCst);
    (value >= 0).then_some(value as usize)
}
use cursor_commands::CursorCommand;
use editor::{Editor, EditorAction, EditorStyle};

// Phase 8-8-6: multiple cursors, keyboard rectangles and bulk edit cancellation.
actions!(
    momiji,
    [
        AddCursorAbove,
        AddCursorBelow,
        AddNextOccurrence,
        AddPrevOccurrence,
        SkipOccurrence,
        UndoLastCursor,
        SelectAllOccurrences,
        SelectMatchesInSelection,
        CursorsAtLineEnds,
        SingleCursor,
        RectExtendUp,
        RectExtendDown,
        RectExtendLeft,
        RectExtendRight,
        RectToCursors,
        CancelBulkEdit,
    ]
);

actions!(
    momiji,
    [
        NewTab,
        OpenFile,
        SaveFile,
        SaveFileAs,
        CloseTab,
        Quit,
        Undo,
        Redo,
        Cut,
        Copy,
        Paste,
        SelectAll,
        SelectLine,
        DuplicateLines,
        MoveLinesUp,
        MoveLinesDown,
        DeleteLines,
        JoinLines,
        IndentLines,
        UnindentLines,
        TrimTrailing,
        SortLinesAsc,
        DeduplicateLines,
        ToUpper,
        ToLower,
        ToHalfwidth,
        ToFullwidth,
        ToHiragana,
        ToKatakana,
        TabsToSpaces,
        SpacesToTabs,
        ToggleFind,
        ShowReplace,
        FindNextAction,
        FindPrevAction,
        ToggleGrep,
        ExtractMatchingAction,
        ExtractNonMatchingAction,
        GotoLineAction,
        MatchBracketAction,
        JumpBackAction,
        JumpForwardAction,
        NextModifiedAction,
        PrevModifiedAction,
        ToggleBookmarkAction,
        NextBookmarkAction,
        PrevBookmarkAction,
        ShowBookmarksAction,
        ShowOutlineAction,
        ShowDiffAction,
        ShowFolderCompareAction,
        OpenCompanionCppAction,
        CopyWithLineNumbersAction,
        CopyQuotedAction,
        CopyColoredHtmlAction,
        InsertTimestampAction,
        InsertControlCharAction,
        InsertFileAction,
        TriggerCompletionAction,
        LoadDictionaryAction,
        ShowKeywordHelpAction,
        OpenSafeReferenceAction,
        ShowRecentFavoritesAction,
        ToggleFavoriteAction,
        CopyFullPathAction,
        CopyFileNameAction,
        ToggleFunctionKeysAction,
        ExportKeymapAction,
        ShowHelpAction,
        AboutAction,
        SyncOpenFolderAction,
        SyncSettingsAction,
        NasKeptFilesAction,
        SyncRecheckAction,
        SyncConflictCandidatesAction,
        ToggleWhitespace,
        ToggleRuler,
        ToggleLineNumbers,
        ToggleSpaces,
        ToggleFullwidthSpaces,
        ToggleTabs,
        ToggleNewlines,
        ToggleEof,
        CycleFileType,
        ToggleSettings,
        ToggleLanguage,
        CycleTheme,
        ToggleWrap,
        IncreaseFont,
        DecreaseFont,
        ResetFont,
        CycleFont,
        ToggleSplit,
        ToggleOutlineMode,
        ToggleOutlinePane,
        ToggleFileTree,
        OpenFileTreeFolder,
        OutlineModeText,
        OutlineModeOutline,
        OutlineModeMarkdown,
        ModeMarkdownSplit,
        ModeMarkdownPreview,
        ToggleMarkdownPreview,
        ToggleMarkdownSplit,
        ChordCmdK,
        MarkdownSyncToggle,
        MarkdownBold,
        MarkdownItalic,
        MarkdownInlineCode,
        MarkdownPreviewThemeCycle,
        MarkdownExportHtml,
        MarkdownExportPdf,
        MarkdownPrint,
        OutlineAddItem,
        OutlineAddChildItem,
        OutlineExpandAll,
        OutlineCollapseAll,
        OutlineTreeAddSibling,
        OutlineTreeAddChild,
        OutlineExpandSubtree,
        OutlineCollapseSubtree,
        OutlinePasteChild,
        OutlineToggleFocus,
        OutlineRevealCurrent,
        OutlineParseAuto,
        OutlineParseMarkdown,
        OutlineParsePlainText,
        OutlineParseDisabled,
        OutlineSaveSidecar,
        OutlineJumpLink,
        OutlineExportMarkdown,
        OutlineExportTitles,
        OutlineImportPortable,
        OutlineExportPortable,
        OutlineToggleFullDocument,
        EncodingMenu,
        NewlineMenu,
        SaveWithEncodingMenu,
        LegacyJapanesePreferenceMenu,
        OpenCompareDialogAction,
        CompareWithFileAction,
        CompareWithSavedOriginalAction,
        CompareWithClipboardAction,
        DiffFirstHunkAction,
        DiffPrevHunkAction,
        DiffNextHunkAction,
        DiffLastHunkAction,
        DiffMergeLeftToRightAction,
        DiffMergeRightToLeftAction,
        DiffRecompareAction,
        DiffCancelAction,
        DiffToggleSyncScrollAction,
        DiffSwapSidesAction,
        ToggleAiPanel,
        ToggleLanPanel,
        EnableAiFromMenu,
        AiSummarize,
        AiTranslate,
        AiProofread,
        AiRewrite,
        AiFormatMarkdown,
        AiExplainCode,
        AiGenerateOutline,
        AiCustomInstruction,
        SaveAll,
        CloseOtherTabs,
        CloseAllTabs,
        CloseTabsToRight,
        CloseTabsToLeft,
        ReloadFromDisk,
        NextTab,
        PreviousTab,
        ActivateTab1,
        ActivateTab2,
        ActivateTab3,
        ActivateTab4,
        ActivateTab5,
        ActivateTab6,
        ActivateTab7,
        ActivateTab8,
        ActivateLastTab,
        RevealInFinder,
        ClearRecentFiles,
        // Phase 8-8-4 editing operations.
        ToggleLineComment,
        TrimLeading,
        RemoveEmptyLines,
        CollapseBlankLines,
        SortLinesDesc,
        DeduplicateLinesIgnoreCase,
        AlnumToHalfwidth,
        AlnumToFullwidth,
        KanaToHalfwidth,
        KanaToFullwidth,
        SpaceToHalfwidth,
        SpaceToFullwidth,
        CopyLines,
        CutLines,
        SelectWord,
        Deselect,
        ToggleOverwrite,
        ToggleAutoIndent,
        ToggleViMode
    ]
);

/// Phase 8-8-3: opens one entry of the File > Open Recent submenu (by path, never by position).
#[derive(Clone, PartialEq, gpui::Action)]
#[action(namespace = momiji, no_json)]
struct OpenRecentFile {
    path: std::path::PathBuf,
}

/// Phase 8-8-3: the recent-file paths shown in File > Open Recent (menus are rebuilt with
/// `set_menus` whenever the list changes; the list itself lives in the shell).
static RECENT_MENU_PATHS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// How many recent files the menu shows (the stored list keeps up to 32).
const RECENT_MENU_MAX: usize = 15;

/// Phase 8-8-3: the dragged value of a tab being reordered.
#[derive(Clone, Copy, Debug)]
struct DraggedTab {
    tab_id: u64,
}

/// The small floating label drawn under the pointer while a tab is dragged.
struct DraggedTabView {
    label: SharedString,
}

impl Render for DraggedTabView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(gpui::rgba(0x8080_80c0))
            .text_size(px(12.))
            .child(self.label.clone())
    }
}

const TITLE: &str = "Momiji Editor";

/// The system the settings are resolved for.
const THIS_SYSTEM: OperatingSystem = if cfg!(windows) {
    OperatingSystem::Windows
} else {
    OperatingSystem::MacOs
};

pub fn run() {
    // Phase 8-6-L1-R1: before AppKit/gpui initialization, align the bundle-domain
    // AppleLanguages preference with the EFFECTIVE in-app language (explicit
    // user setting, else the product default Japanese) so standard dialogs
    // follow the app language from the very first launch. Priority: explicit
    // in-app setting > product default > per-app OS preference > system
    // language. The write only moves the effective language to the front and
    // preserves other fallbacks; failures fall back silently to system dialogs.
    sync_bundle_language_before_start();
    // Phase 9-2: files opened from Explorer go to the Momiji that is already running.
    #[cfg(windows)]
    if win_instance::hand_over() {
        return;
    }
    #[cfg(feature = "gui-test")]
    let test = harness::Options::from_args();

    let application = Application::new().with_assets(MomijiAssets);
    // Phase 8-8-3: Finder "Open" / "Open With" / drag onto the Dock icon. Registered before
    // `run` so a launch-by-document is not missed; the callback only queues `file://` paths,
    // which the shell opens on the GUI thread through its duplicate check and network refusal.
    application.on_open_urls(tab_ops::queue_open_urls);
    application.run(move |cx| {
        bind_keys(cx);
        // Phase 9-2: which Ctrl+Alt keys type characters depends on the keyboard layout.
        #[cfg(windows)]
        cx.on_keyboard_layout_change(|cx| {
            let keymap = function_keys::active_keymap(cx).clone();
            function_keys::apply_keymap(cx, keymap);
            cx.refresh_windows();
        })
        .detach();
        install_menus(cx, Language::Japanese);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                // Bounded shutdown of the process-wide AI runtime when the last window closes
                // (prevents hanging the GUI thread while waiting for tracked workers).
                let _ = crate::ai_runtime::AiProcessRuntime::global()
                    .shutdown_with_timeout(std::time::Duration::from_millis(500));
                lan_panel::wait_for_sharing_to_end();
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1000.), px(700.)), cx);
        #[cfg(feature = "gui-test")]
        let title = test.as_ref().map_or(TITLE, harness::Options::title);
        #[cfg(not(feature = "gui-test"))]
        let title = TITLE;
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(470.), px(320.))),
                ..Default::default()
            },
            |window, cx| {
                cx.new(|cx| {
                    #[cfg(feature = "gui-test")]
                    let mut shell = Shell::new(window, cx);
                    #[cfg(not(feature = "gui-test"))]
                    let shell = Shell::new(window, cx);
                    #[cfg(feature = "gui-test")]
                    if let Some(options) = test {
                        harness::install(options, &mut shell, window, cx);
                    }
                    shell
                })
            },
        );
        match opened {
            Ok(_) => cx.activate(true),
            Err(error) => {
                eprintln!("Momiji window initialization failed: {error}");
                cx.quit();
            }
        }
    });
}

fn tr(language: Language, japanese: &'static str, english: &'static str) -> &'static str {
    match language {
        Language::Japanese => japanese,
        Language::English => english,
    }
}

fn install_menus(cx: &Gpui, lang: Language) {
    install_menus_with_ai(cx, lang, false);
}

/// Phase 8-8-3: File > Open Recent (file name and parent folder; opening goes through the
/// duplicate check, so an already-open document's tab is selected).
fn recent_files_menu(lang: Language) -> Menu {
    let t = |ja: &'static str, en: &'static str| match lang {
        Language::Japanese => ja,
        Language::English => en,
    };
    let paths = RECENT_MENU_PATHS
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default();
    let mut items: Vec<MenuItem> = paths
        .into_iter()
        .map(|path| {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            let parent = path
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let label = if parent.is_empty() {
                name
            } else {
                format!("{name} — {parent}")
            };
            MenuItem::action(label, OpenRecentFile { path })
        })
        .collect();
    if items.is_empty() {
        items.push(MenuItem::action(
            t("（履歴なし）", "(No Recent Files)"),
            ShowRecentFavoritesAction,
        ));
    }
    items.push(MenuItem::separator());
    items.push(MenuItem::action(
        t("履歴を消去", "Clear Recent Files"),
        ClearRecentFiles,
    ));
    Menu {
        name: t("最近使ったファイル", "Open Recent").into(),
        items,
    }
}

pub(super) fn install_menus_with_ai(cx: &Gpui, lang: Language, ai_enabled: bool) {
    let t = |ja, en| tr(lang, ja, en);
    cx.set_menus(vec![
        Menu {
            name: TITLE.into(),
            items: vec![
                MenuItem::action(
                    t("Momiji Editor について", "About Momiji Editor"),
                    AboutAction,
                ),
                MenuItem::separator(),
                MenuItem::action(t("Momiji を終了", "Quit Momiji"), Quit),
            ],
        },
        Menu {
            name: t("ファイル", "File").into(),
            items: vec![
                MenuItem::action(t("新規", "New"), NewTab),
                MenuItem::action(t("開く…", "Open…"), OpenFile),
                MenuItem::submenu(recent_files_menu(lang)),
                MenuItem::action(
                    t("履歴・お気に入り", "Recent & Favorites"),
                    ShowRecentFavoritesAction,
                ),
                MenuItem::action(
                    t("現在をお気に入り切替", "Toggle Favorite"),
                    ToggleFavoriteAction,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    t("同期フォルダを開く", "Open Sync Folder"),
                    SyncOpenFolderAction,
                ),
                MenuItem::action(t("同期設定", "Sync Settings"), SyncSettingsAction),
                MenuItem::action(
                    t("同期状態を再確認", "Recheck Sync Status"),
                    SyncRecheckAction,
                ),
                MenuItem::action(
                    t("競合候補を確認", "Check Conflict Candidates"),
                    SyncConflictCandidatesAction,
                ),
                MenuItem::action(t("フルパスをコピー", "Copy Full Path"), CopyFullPathAction),
                MenuItem::action(
                    t(
                        concat!(crate::os_words::file_manager!(ja), " で表示"),
                        concat!("Reveal in ", crate::os_words::file_manager!(en)),
                    ),
                    RevealInFinder,
                ),
                MenuItem::action(
                    t("ファイル名をコピー", "Copy File Name"),
                    CopyFileNameAction,
                ),
                MenuItem::separator(),
                MenuItem::action(t("保存", "Save"), SaveFile),
                MenuItem::action(t("名前を付けて保存…", "Save As…"), SaveFileAs),
                MenuItem::action(t("すべて保存", "Save All"), SaveAll),
                MenuItem::action(
                    t("文字コードを指定して保存…", "Save with Encoding…"),
                    SaveWithEncodingMenu,
                ),
                MenuItem::action(
                    t(
                        "残したファイルの記録（閲覧のみ）…",
                        "Files Left in Place (View Only)…",
                    ),
                    NasKeptFilesAction,
                ),
                MenuItem::action(
                    t("ディスクから再読み込み", "Reload from Disk"),
                    ReloadFromDisk,
                ),
                MenuItem::separator(),
                MenuItem::action(t("タブを閉じる", "Close Tab"), CloseTab),
                MenuItem::action(t("他のタブを閉じる", "Close Other Tabs"), CloseOtherTabs),
                MenuItem::action(
                    t("右側のタブを閉じる", "Close Tabs to the Right"),
                    CloseTabsToRight,
                ),
                MenuItem::action(
                    t("左側のタブを閉じる", "Close Tabs to the Left"),
                    CloseTabsToLeft,
                ),
                MenuItem::action(t("すべてのタブを閉じる", "Close All Tabs"), CloseAllTabs),
                MenuItem::separator(),
                MenuItem::action(t("次のタブ", "Next Tab"), NextTab),
                MenuItem::action(t("前のタブ", "Previous Tab"), PreviousTab),
            ],
        },
        Menu {
            name: t("編集", "Edit").into(),
            items: vec![
                MenuItem::action(t("元に戻す", "Undo"), Undo),
                MenuItem::action(t("やり直す", "Redo"), Redo),
                MenuItem::separator(),
                // The standard editing commands of macOS: without them the text fields of the
                // system's own panels (Open, Save, Go to Folder) get no ⌘X, ⌘C, ⌘V and ⌘A.
                MenuItem::os_action(t("切り取り", "Cut"), Cut, OsAction::Cut),
                MenuItem::os_action(t("コピー", "Copy"), Copy, OsAction::Copy),
                MenuItem::os_action(t("貼り付け", "Paste"), Paste, OsAction::Paste),
                MenuItem::separator(),
                // Phase 8-8-4 (Stage D): editing operations grouped by purpose.
                MenuItem::submenu(Menu {
                    name: t("選択", "Selection").into(),
                    items: vec![
                        MenuItem::os_action(
                            t("すべて選択", "Select All"),
                            SelectAll,
                            OsAction::SelectAll,
                        ),
                        MenuItem::action(t("行を選択", "Select Line"), SelectLine),
                        MenuItem::action(t("単語を選択", "Select Word"), SelectWord),
                        MenuItem::action(t("選択を解除", "Deselect"), Deselect),
                    ],
                }),
                // Phase 8-8-6 (Stage B/C): multiple cursors and rectangles.
                MenuItem::submenu(Menu {
                    name: t("複数カーソル・矩形", "Multiple Cursors & Rectangle").into(),
                    items: vec![
                        MenuItem::action(
                            t("上の行にカーソルを追加", "Add Cursor Above"),
                            AddCursorAbove,
                        ),
                        MenuItem::action(
                            t("下の行にカーソルを追加", "Add Cursor Below"),
                            AddCursorBelow,
                        ),
                        MenuItem::action(
                            t("選択行の行末にカーソル", "Cursors at Line Ends"),
                            CursorsAtLineEnds,
                        ),
                        MenuItem::separator(),
                        MenuItem::action(
                            t("次の一致を追加選択", "Add Next Occurrence"),
                            AddNextOccurrence,
                        ),
                        MenuItem::action(
                            t("前の一致を追加選択", "Add Previous Occurrence"),
                            AddPrevOccurrence,
                        ),
                        MenuItem::action(
                            t("この一致をスキップ", "Skip Occurrence"),
                            SkipOccurrence,
                        ),
                        MenuItem::action(
                            t("最後に追加した選択を取り消し", "Undo Last Cursor"),
                            UndoLastCursor,
                        ),
                        MenuItem::action(
                            t("一致をすべて選択", "Select All Occurrences"),
                            SelectAllOccurrences,
                        ),
                        MenuItem::action(
                            t("選択範囲内の検索一致を選択", "Select Matches in Selection"),
                            SelectMatchesInSelection,
                        ),
                        MenuItem::separator(),
                        MenuItem::action(
                            t("矩形選択を上へ広げる", "Extend Rectangle Up"),
                            RectExtendUp,
                        ),
                        MenuItem::action(
                            t("矩形選択を下へ広げる", "Extend Rectangle Down"),
                            RectExtendDown,
                        ),
                        MenuItem::action(
                            t("矩形選択を左へ広げる", "Extend Rectangle Left"),
                            RectExtendLeft,
                        ),
                        MenuItem::action(
                            t("矩形選択を右へ広げる", "Extend Rectangle Right"),
                            RectExtendRight,
                        ),
                        MenuItem::action(
                            t("矩形選択を複数カーソルに変換", "Rectangle to Cursors"),
                            RectToCursors,
                        ),
                        MenuItem::separator(),
                        MenuItem::action(t("単一カーソルに戻す", "Single Cursor"), SingleCursor),
                        MenuItem::action(
                            t("一括編集を取り消す", "Cancel Bulk Edit"),
                            CancelBulkEdit,
                        ),
                    ],
                }),
                MenuItem::submenu(Menu {
                    name: t("行", "Lines").into(),
                    items: vec![
                        MenuItem::action(t("行を複製", "Duplicate Lines"), DuplicateLines),
                        MenuItem::action(t("行を削除", "Delete Lines"), DeleteLines),
                        MenuItem::action(t("行を上へ移動", "Move Lines Up"), MoveLinesUp),
                        MenuItem::action(t("行を下へ移動", "Move Lines Down"), MoveLinesDown),
                        MenuItem::action(t("行を結合", "Join Lines"), JoinLines),
                        MenuItem::separator(),
                        MenuItem::action(t("行をコピー", "Copy Lines"), CopyLines),
                        MenuItem::action(t("行を切り取り", "Cut Lines"), CutLines),
                    ],
                }),
                MenuItem::submenu(Menu {
                    name: t("Markdown 書式", "Markdown Format").into(),
                    items: vec![
                        MenuItem::action(t("太字", "Bold"), MarkdownBold),
                        MenuItem::action(t("斜体", "Italic"), MarkdownItalic),
                        MenuItem::action(t("インラインコード", "Inline Code"), MarkdownInlineCode),
                    ],
                }),
                MenuItem::submenu(Menu {
                    name: t("インデント・コメント", "Indent & Comment").into(),
                    items: vec![
                        MenuItem::action(t("インデント", "Indent"), IndentLines),
                        MenuItem::action(t("逆インデント", "Unindent"), UnindentLines),
                        MenuItem::action(
                            t("行コメントの切り替え", "Toggle Line Comment"),
                            ToggleLineComment,
                        ),
                        MenuItem::separator(),
                        MenuItem::action(
                            t("自動インデントの切り替え", "Toggle Auto Indent"),
                            ToggleAutoIndent,
                        ),
                    ],
                }),
                MenuItem::submenu(Menu {
                    name: t(
                        "空白（選択行／なければ文書全体）",
                        "Whitespace (Selection or Document)",
                    )
                    .into(),
                    items: vec![
                        MenuItem::action(
                            t("行末の空白を削除", "Trim Trailing Whitespace"),
                            TrimTrailing,
                        ),
                        MenuItem::action(
                            t("行頭の空白を削除", "Trim Leading Whitespace"),
                            TrimLeading,
                        ),
                        MenuItem::action(t("空行を削除", "Remove Empty Lines"), RemoveEmptyLines),
                        MenuItem::action(
                            t("連続する空行を 1 行にまとめる", "Collapse Blank Lines"),
                            CollapseBlankLines,
                        ),
                        MenuItem::separator(),
                        MenuItem::action(t("タブを空白に変換", "Tabs to Spaces"), TabsToSpaces),
                        MenuItem::action(t("空白をタブに変換", "Spaces to Tabs"), SpacesToTabs),
                    ],
                }),
                MenuItem::submenu(Menu {
                    name: t(
                        "並べ替え・重複（選択行／なければ文書全体）",
                        "Sort & Duplicates (Selection or Document)",
                    )
                    .into(),
                    items: vec![
                        MenuItem::action(
                            t("行を昇順に並べ替え", "Sort Lines Ascending"),
                            SortLinesAsc,
                        ),
                        MenuItem::action(
                            t("行を降順に並べ替え", "Sort Lines Descending"),
                            SortLinesDesc,
                        ),
                        MenuItem::action(
                            t("重複行を削除", "Remove Duplicate Lines"),
                            DeduplicateLines,
                        ),
                        MenuItem::action(
                            t(
                                "重複行を削除（大文字・小文字を区別しない）",
                                "Remove Duplicate Lines (Ignore Case)",
                            ),
                            DeduplicateLinesIgnoreCase,
                        ),
                    ],
                }),
                MenuItem::action(
                    t("上書きモードの切り替え", "Toggle Overwrite Mode"),
                    ToggleOverwrite,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    t("行番号付きでコピー", "Copy with Line Numbers"),
                    CopyWithLineNumbersAction,
                ),
                MenuItem::action(t("引用符付きでコピー", "Copy Quoted"), CopyQuotedAction),
                MenuItem::action(
                    t("色付き HTML でコピー", "Copy Colored HTML"),
                    CopyColoredHtmlAction,
                ),
                MenuItem::action(t("日時を挿入", "Insert Timestamp"), InsertTimestampAction),
                MenuItem::action(
                    t("制御・特殊文字を挿入…", "Insert Control/Special Char…"),
                    InsertControlCharAction,
                ),
                MenuItem::action(t("ファイルを挿入…", "Insert File…"), InsertFileAction),
                MenuItem::action(t("入力補完", "Complete Word"), TriggerCompletionAction),
                MenuItem::action(
                    t("追加辞書を読み込む…", "Load Completion Dictionary…"),
                    LoadDictionaryAction,
                ),
                MenuItem::action(t("キーワードヘルプ", "Keyword Help"), ShowKeywordHelpAction),
            ],
        },
        Menu {
            name: t("変換", "Convert").into(),
            items: vec![
                MenuItem::action(t("大文字へ変換", "Uppercase"), ToUpper),
                MenuItem::action(t("小文字へ変換", "Lowercase"), ToLower),
                MenuItem::separator(),
                MenuItem::action(t("半角へ変換（すべて）", "To Halfwidth (All)"), ToHalfwidth),
                MenuItem::action(t("全角へ変換（すべて）", "To Fullwidth (All)"), ToFullwidth),
                // Phase 8-8-4 B-6: only the chosen kind of characters.
                MenuItem::submenu(Menu {
                    name: t(
                        "種類を指定して半角・全角変換",
                        "Halfwidth / Fullwidth by Kind",
                    )
                    .into(),
                    items: vec![
                        MenuItem::action(
                            t(
                                "英数字・記号を半角へ",
                                "Letters, Digits, Symbols to Halfwidth",
                            ),
                            AlnumToHalfwidth,
                        ),
                        MenuItem::action(
                            t(
                                "英数字・記号を全角へ",
                                "Letters, Digits, Symbols to Fullwidth",
                            ),
                            AlnumToFullwidth,
                        ),
                        MenuItem::action(
                            t("カタカナを半角へ", "Katakana to Halfwidth"),
                            KanaToHalfwidth,
                        ),
                        MenuItem::action(
                            t("カタカナを全角へ", "Katakana to Fullwidth"),
                            KanaToFullwidth,
                        ),
                        MenuItem::action(
                            t("空白を半角へ", "Spaces to Halfwidth"),
                            SpaceToHalfwidth,
                        ),
                        MenuItem::action(
                            t("空白を全角へ", "Spaces to Fullwidth"),
                            SpaceToFullwidth,
                        ),
                    ],
                }),
                MenuItem::action(t("ひらがなへ変換", "To Hiragana"), ToHiragana),
                MenuItem::action(t("カタカナへ変換", "To Katakana"), ToKatakana),
                MenuItem::separator(),
                MenuItem::action(t("タブを空白に変換", "Tabs to Spaces"), TabsToSpaces),
                MenuItem::action(t("空白をタブに変換", "Spaces to Tabs"), SpacesToTabs),
            ],
        },
        Menu {
            name: t("検索", "Search").into(),
            items: vec![
                MenuItem::action(t("検索・置換…", "Find & Replace…"), ToggleFind),
                MenuItem::action(t("次を検索", "Find Next"), FindNextAction),
                MenuItem::action(t("前を検索", "Find Previous"), FindPrevAction),
                MenuItem::action(
                    t("現在文書から一致行を抽出", "Extract Matching Lines"),
                    ExtractMatchingAction,
                ),
                MenuItem::action(
                    t("現在文書から非一致行を抽出", "Extract Non-Matching Lines"),
                    ExtractNonMatchingAction,
                ),
                MenuItem::separator(),
                MenuItem::action(t("フォルダ Grep 検索…", "Grep in Folder…"), ToggleGrep),
                MenuItem::separator(),
                MenuItem::action(t("指定行へ移動…", "Go to Line…"), GotoLineAction),
                MenuItem::action(
                    t("対応括弧へ移動", "Jump to Matching Bracket"),
                    MatchBracketAction,
                ),
                MenuItem::action(t("ジャンプ履歴を戻る", "Jump Back"), JumpBackAction),
                MenuItem::action(t("ジャンプ履歴を進む", "Jump Forward"), JumpForwardAction),
                MenuItem::action(t("次の変更行", "Next Modified Line"), NextModifiedAction),
                MenuItem::action(
                    t("前の変更行", "Previous Modified Line"),
                    PrevModifiedAction,
                ),
                MenuItem::action(
                    t(
                        "対応する C/C++ ヘッダー/ソースを開く",
                        "Open Companion C/C++ File",
                    ),
                    OpenCompanionCppAction,
                ),
                MenuItem::action(
                    t(
                        "カーソル位置の URL / ファイルを開く",
                        "Open URL / File Reference",
                    ),
                    OpenSafeReferenceAction,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    t("ブックマーク設定／解除", "Toggle Bookmark"),
                    ToggleBookmarkAction,
                ),
                MenuItem::action(t("次のブックマーク", "Next Bookmark"), NextBookmarkAction),
                MenuItem::action(
                    t("前のブックマーク", "Previous Bookmark"),
                    PrevBookmarkAction,
                ),
                MenuItem::action(t("ブックマーク一覧", "Bookmarks List"), ShowBookmarksAction),
                MenuItem::separator(),
                MenuItem::action(t("アウトライン解析", "Outline"), ShowOutlineAction),
                MenuItem::action(
                    t("他タブとの差分比較 (DIFF)", "Compare Tabs (DIFF)"),
                    ShowDiffAction,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    t("ファイル・テキスト比較…", "Compare Files / Text…"),
                    OpenCompareDialogAction,
                ),
                MenuItem::action(
                    t("フォルダ比較…", "Compare Folders…"),
                    ShowFolderCompareAction,
                ),
                MenuItem::action(
                    t(
                        "現在の文書と別ファイルを比較…",
                        "Compare Current with File…",
                    ),
                    CompareWithFileAction,
                ),
                MenuItem::action(
                    t("保存済み原本と比較", "Compare with Saved Original"),
                    CompareWithSavedOriginalAction,
                ),
                MenuItem::action(
                    t("クリップボードと比較", "Compare with Clipboard"),
                    CompareWithClipboardAction,
                ),
            ],
        },
        Menu {
            name: t("表示", "View").into(),
            items: vec![
                MenuItem::action(t("通常テキストモード", "Text Mode"), OutlineModeText),
                MenuItem::action(t("アウトラインモード", "Outline Mode"), OutlineModeOutline),
                MenuItem::action(
                    t("Markdown 編集モード", "Markdown Edit Mode"),
                    OutlineModeMarkdown,
                ),
                MenuItem::action(
                    t(
                        concat!(
                            "Markdown 分割プレビュー (",
                            crate::os_words::main_key!(),
                            "K V)"
                        ),
                        concat!(
                            "Markdown Split Preview (",
                            crate::os_words::main_key!(),
                            "K V)"
                        ),
                    ),
                    ToggleMarkdownSplit,
                ),
                MenuItem::action(
                    t("Markdown プレビュー切替", "Toggle Markdown Preview"),
                    ToggleMarkdownPreview,
                ),
                MenuItem::action(
                    t("Markdown 左右分割表示", "Markdown Split View"),
                    ModeMarkdownSplit,
                ),
                MenuItem::action(
                    t("Markdown プレビューのみ表示", "Markdown Preview Only"),
                    ModeMarkdownPreview,
                ),
                MenuItem::action(
                    t("Markdown 編集・プレビュー同期", "Toggle Markdown Sync"),
                    MarkdownSyncToggle,
                ),
                MenuItem::action(
                    t(
                        "Markdown プレビューテーマ切替",
                        "Cycle Markdown Preview Theme",
                    ),
                    MarkdownPreviewThemeCycle,
                ),
                MenuItem::action(
                    t("Markdown を HTML 出力…", "Export Markdown to HTML…"),
                    MarkdownExportHtml,
                ),
                MenuItem::action(
                    t("Markdown を PDF 出力…", "Export Markdown to PDF…"),
                    MarkdownExportPdf,
                ),
                MenuItem::action(t("Markdown を印刷…", "Print Markdown…"), MarkdownPrint),
                MenuItem::action(
                    t("アウトラインペイン表示切替", "Toggle Outline Pane"),
                    ToggleOutlinePane,
                ),
                MenuItem::action(
                    t("ファイルツリー表示切替", "Toggle File Tree"),
                    ToggleFileTree,
                ),
                MenuItem::action(t("LAN 共有", "LAN Sharing"), ToggleLanPanel),
                MenuItem::action(
                    t(
                        "フォルダをファイルツリーで開く…",
                        "Open Folder in File Tree…",
                    ),
                    OpenFileTreeFolder,
                ),
                MenuItem::separator(),
                MenuItem::action(t("折り返し", "Toggle Wrap"), ToggleWrap),
                MenuItem::action(t("桁数ルーラー表示", "Toggle Ruler"), ToggleRuler),
                MenuItem::action(t("行番号表示", "Toggle Line Numbers"), ToggleLineNumbers),
                MenuItem::action(
                    t("可視文字を一括切替", "Toggle All Visible Characters"),
                    ToggleWhitespace,
                ),
                MenuItem::action(t("半角空白を表示", "Toggle Halfwidth Spaces"), ToggleSpaces),
                MenuItem::action(
                    t("全角空白を表示", "Toggle Fullwidth Spaces"),
                    ToggleFullwidthSpaces,
                ),
                MenuItem::action(t("タブ記号を表示", "Toggle Tab Markers"), ToggleTabs),
                MenuItem::action(
                    t("改行記号を表示", "Toggle Newline Markers"),
                    ToggleNewlines,
                ),
                MenuItem::action(t("EOF を表示", "Toggle EOF Marker"), ToggleEof),
                MenuItem::action(t("ファイルタイプ切替", "Cycle File Type"), CycleFileType),
                MenuItem::action(t("分割表示", "Toggle Split Preview"), ToggleSplit),
                MenuItem::action(t("等幅フォント切替", "Cycle Monospace Font"), CycleFont),
                MenuItem::action(t("文字を拡大", "Increase Font Size"), IncreaseFont),
                MenuItem::action(t("文字を縮小", "Decrease Font Size"), DecreaseFont),
                MenuItem::action(t("文字サイズを標準に戻す", "Reset Font Size"), ResetFont),
                MenuItem::separator(),
                MenuItem::action(
                    t("ファンクションキーバー表示", "Toggle Function Key Bar"),
                    ToggleFunctionKeysAction,
                ),
                MenuItem::action(
                    t("設定・キーバインド", "Settings & Keybindings"),
                    ToggleSettings,
                ),
                MenuItem::action(t("キー一覧を出力", "Export Keymap"), ExportKeymapAction),
                MenuItem::action(
                    t("ヘルプ・バージョン情報", "Help & Version"),
                    ShowHelpAction,
                ),
                MenuItem::action(t("テーマ切替", "Cycle Theme"), CycleTheme),
                MenuItem::action(t("Vi モードの切り替え", "Toggle Vi Mode"), ToggleViMode),
                MenuItem::action(t("Switch to English", "日本語に切替"), ToggleLanguage),
            ],
        },
        Menu {
            name: t("アウトライン", "Outline").into(),
            items: vec![
                MenuItem::action(t("項目を追加", "Add Item"), OutlineAddItem),
                MenuItem::action(t("子項目を追加", "Add Child Item"), OutlineAddChildItem),
                MenuItem::separator(),
                MenuItem::action(t("すべて展開", "Expand All"), OutlineExpandAll),
                MenuItem::action(t("すべて折り畳み", "Collapse All"), OutlineCollapseAll),
                MenuItem::action(
                    t("現在の項目をツリーに表示", "Reveal Current Item"),
                    OutlineRevealCurrent,
                ),
                MenuItem::action(
                    t("ツリーと本文の切り替え", "Switch Tree / Body"),
                    OutlineToggleFocus,
                ),
                MenuItem::action(
                    t(
                        "ノード本文表示／全文表示を切替",
                        "Toggle Node Body / Full View",
                    ),
                    OutlineToggleFullDocument,
                ),
                MenuItem::separator(),
                MenuItem::action(t("解析: 自動認識", "Parse: Auto"), OutlineParseAuto),
                MenuItem::action(
                    t("解析: Markdown 見出し", "Parse: Markdown Headings"),
                    OutlineParseMarkdown,
                ),
                MenuItem::action(
                    t("解析: TXT 階層構造", "Parse: PlainText Hierarchy"),
                    OutlineParsePlainText,
                ),
                MenuItem::action(
                    t("解析: 無効化（通常テキスト扱い）", "Parse: Disabled"),
                    OutlineParseDisabled,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    t(
                        ".outline.toml メタデータを保存",
                        "Save .outline.toml Metadata",
                    ),
                    OutlineSaveSidecar,
                ),
                MenuItem::action(
                    t(
                        "クリップボードのノードリンクへ移動",
                        "Jump to Clipboard Node Link",
                    ),
                    OutlineJumpLink,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    t(
                        "Markdown エクスポート（新規タブ）",
                        "Export Markdown (New Tab)",
                    ),
                    OutlineExportMarkdown,
                ),
                MenuItem::action(
                    t(
                        "見出し一覧エクスポート（新規タブ）",
                        "Export Titles (New Tab)",
                    ),
                    OutlineExportTitles,
                ),
                MenuItem::action(
                    t("持ち運びファイルを開く…", "Import Portable Outline…"),
                    OutlineImportPortable,
                ),
                MenuItem::action(
                    t(
                        "持ち運びファイルを作成（新規タブ）",
                        "Export Portable Single File",
                    ),
                    OutlineExportPortable,
                ),
            ],
        },
        Menu {
            name: t("形式", "Format").into(),
            items: vec![
                MenuItem::action(
                    t("文字コードを指定して開き直す…", "Reopen with Encoding…"),
                    EncodingMenu,
                ),
                MenuItem::action(
                    t("文字コードを指定して保存…", "Save with Encoding…"),
                    SaveWithEncodingMenu,
                ),
                MenuItem::action(t("改行コード…", "Line Ending…"), NewlineMenu),
                MenuItem::separator(),
                MenuItem::action(
                    t(
                        "Shift_JIS と CP932 の優先…",
                        "Shift_JIS or CP932 Preference…",
                    ),
                    LegacyJapanesePreferenceMenu,
                ),
            ],
        },
        Menu {
            name: "AI".into(),
            items: if !ai_enabled {
                vec![MenuItem::action(
                    t("AI 機能を有効にする…", "Enable AI Features…"),
                    EnableAiFromMenu,
                )]
            } else {
                vec![
                    MenuItem::action(t("AI パネルを開閉", "Toggle AI Panel"), ToggleAiPanel),
                    MenuItem::separator(),
                    MenuItem::action(t("選択文章の要約", "Summarize Selection"), AiSummarize),
                    MenuItem::action(t("翻訳", "Translate"), AiTranslate),
                    MenuItem::action(
                        t("誤字脱字・文章校正", "Proofread & Fix Typos"),
                        AiProofread,
                    ),
                    MenuItem::action(t("文章の書き直し", "Rewrite Text"), AiRewrite),
                    MenuItem::action(t("Markdown 整形", "Format Markdown"), AiFormatMarkdown),
                    MenuItem::action(
                        t("コード・設定ファイル説明", "Explain Code / Config"),
                        AiExplainCode,
                    ),
                    MenuItem::action(
                        t("アウトライン生成・整理", "Generate / Organize Outline"),
                        AiGenerateOutline,
                    ),
                    MenuItem::action(
                        t("任意指示による文章処理", "Custom Instruction"),
                        AiCustomInstruction,
                    ),
                    MenuItem::separator(),
                    MenuItem::action(t("AI 設定…", "AI Settings…"), ToggleSettings),
                ]
            },
        },
    ]);
}

impl Shell {
    /// Phase 8-8-1: key context of the shell root. `MomijiDiffTab` is added
    /// only while the active tab is a comparison tab, which enables the
    /// comparison shortcuts there and nowhere else.
    fn shell_key_context(&self) -> gpui::KeyContext {
        let mut context = gpui::KeyContext::default();
        context.add("MomijiShell");
        if self.active_diff_tab_id().is_some() {
            context.add(DIFF_TAB_CONTEXT);
        }
        context
    }
}

/// Phase 8-8-5 (IA-06): the width the tab strip (brand mark, tabs, "+") keeps however narrow
/// the window is (the window's minimum width is 470).
pub(super) const TAB_STRIP_MIN_WIDTH: f32 = 180.;

/// Phase 8-8-1: key context set on the shell root while the active tab is a
/// comparison tab.
pub(super) const DIFF_TAB_CONTEXT: &str = "MomijiDiffTab";
/// Phase 8-8-1: key context of single-line text fields (find, grep, settings…).
pub(super) const TEXT_INPUT_CONTEXT: &str = "MomijiTextInput";
/// Phase 8-8-1: key context of the outline tree pane.
pub(super) const OUTLINE_TREE_CONTEXT: &str = "MomijiOutlineTree";
/// Predicate for comparison-only shortcuts (Phase 8-8-5: the keymap's `KeyScope::Diff`; kept
/// here so a test pins the two together).
#[cfg(test)]
const DIFF_KEY_CONTEXT: &str = "MomijiDiffTab && !MomijiTextInput && !MomijiOutlineTree";
/// Phase 8-8-1 (A-3): editing commands that act on the document's text are not
/// taken from a focused text field (find, replace, grep, settings, AI, rename):
/// there the keys belong to the field, and the document is not what the user
/// is looking at. Phase 8-8-5: the keymap's `KeyScope::Body`.
#[cfg(test)]
const EDITOR_TEXT_KEY_CONTEXT: &str = "!MomijiTextInput";

/// Phase 8-8-1 (A-3, review cycle 2): whether a single-line text field has
/// focus, by the same rule as [`EDITOR_TEXT_KEY_CONTEXT`]. The document
/// editing actions also check it themselves, because macOS can deliver their
/// shortcut as a menu key equivalent when the keymap finds no binding.
#[cfg(feature = "gui-test")]
pub(super) fn text_field_has_focus_for_test(window: &Window) -> bool {
    text_field_has_focus(window)
}

fn text_field_has_focus(window: &Window) -> bool {
    window
        .context_stack()
        .iter()
        .any(|context| context.contains(TEXT_INPUT_CONTEXT))
}

/// Phase 8-8-5: every key binding comes from the keymap table (`crate::keymap`) and the
/// user's `keys.*` settings (`function_keys::apply_keymap`); the defaults until the shell has
/// read the settings.
fn bind_keys(cx: &mut Gpui) {
    function_keys::apply_keymap(cx, crate::keymap::Keymap::default());
}

/// Phase 8-8-3: process-unique, monotonically increasing tab identity. A tab's position
/// in `Shell::tabs` changes when tabs are reordered or closed, so every deferred tab
/// operation (context menu, drag reorder, bulk close) names its target by this ID.
static NEXT_TAB_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone)]
struct Tab {
    /// Phase 8-8-3: stable identity (never reused within the process).
    id: u64,
    view: ViewId,
    label: SharedString,
    outline: outline_panel::TabOutlineState,
    markdown: markdown_panel::TabMarkdownState,
    markdown_split_ratio: Option<f32>,
    large_file: Option<phase7_runtime::LargeFileTabState>,
    /// Deferred large-file metadata `(path, encoding, viewport_byte)` opened lazily on tab activation.
    lazy_large_file: Option<(std::path::PathBuf, Option<momiji_storage::Encoding>, u64)>,
    /// Deterministic session-restore slot ID so out-of-order async loads never reorder tabs.
    restore_slot_id: Option<u64>,
    /// Path reserved for this slot before async loading completes (used for CLI deduplication).
    pending_session_path: Option<std::path::PathBuf>,
    /// Additional Phase A-3: comparison tab state ID (stored in `Shell::diff_tabs`).
    diff_tab: Option<u64>,
    /// Additional Phase A-5: folder comparison tab state ID (stored in `Shell::folder_compare_tabs`).
    folder_compare_tab: Option<u64>,
}

impl Tab {
    fn new(view: ViewId, label: SharedString) -> Self {
        Self {
            id: NEXT_TAB_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            view,
            label,
            outline: outline_panel::TabOutlineState::default(),
            markdown: markdown_panel::TabMarkdownState::default(),
            markdown_split_ratio: None,
            large_file: None,
            lazy_large_file: None,
            restore_slot_id: None,
            pending_session_path: None,
            diff_tab: None,
            folder_compare_tab: None,
        }
    }
}

/// R8-FC-R1 (R1-02): one in-flight reinterpretation of a tab.
#[derive(Clone, Copy, Debug)]
struct ReinterpretPending {
    seq: u64,
    /// False once the user cancelled it: its result is never applied.
    wanted: bool,
}

struct Shell {
    editor: Entity<Editor>,
    tabs: Vec<Tab>,
    active: usize,
    language: Language,
    theme: Theme,
    tab_width: usize,
    wrap: bool,
    font_size: f32,
    pending_font_size: Option<f32>,
    font_save_seq: u64,
    user_settings_layer: SettingsLayer,
    /// The settings file handle, shared with a background save (Phase 8-8-5: a key binding
    /// change writes the settings off the GUI thread). Every write holds the lock, so a write
    /// on the GUI thread (another setting, quitting) waits for one already running.
    user_settings_handle: std::sync::Arc<std::sync::Mutex<SettingsSaveState>>,
    /// Incremented for every settings write that is started (GUI thread only).
    settings_save_generation: u64,
    user_settings_read_only: bool,
    alternative_font: bool,
    split: bool,
    notice: Option<SharedString>,
    about_open: bool,
    sync: crate::sync_runtime::SyncRuntime,
    sync_timer_running: bool,
    mount_runtime: crate::mount_runtime::MountRuntime,
    /// Dedicated 2 MiB / active 1 / finishing 4 sub-budget for async outline sidecar saves (Phase 8-6-2B B-03).
    sidecar_io: crate::mount_runtime::BoundedNetworkIoCoordinator,
    /// Bounded execution slots for network body saves (active 2 / finishing 8), isolated from local saves (B-01/B-03).
    network_body_io: crate::mount_runtime::BoundedNetworkIoCoordinator,
    /// Publication-boundary controls of body saves currently in flight (R5 quit contract).
    /// Registered when a save starts and removed when its completion/timeout is applied;
    /// a confirmed quit uses them to cancel-before-publish instead of faking cancellation.
    in_flight_publish_controls: Vec<crate::storage::SavePublishControl>,
    mount_timer_running: bool,
    save_as_request_seq: u64,
    pending_save_as: Option<shell_io::PendingSaveAs>,
    #[cfg(feature = "gui-test")]
    save_as_defer_prompt: bool,
    prompting: bool,
    /// Phase 8-8-5 Stage C: generation of the latest file insert; an older result is dropped.
    pub(super) file_insert_generation: u64,
    /// R8-FC-R1 (R1-02): in-flight reinterpretations, one per tab.
    reinterpret_pending: std::collections::BTreeMap<crate::DocumentId, ReinterpretPending>,
    reinterpret_seq: u64,
    /// R8-FC-R1 (R1-01): startup hint about files left in place. Unlike
    /// `notice` (cleared by tab switches and most actions) it stays after the
    /// save status until the user opens the record list, so a file opened at
    /// startup cannot hide it.
    kept_startup_notice: Option<SharedString>,
    /// R8-FC-R2 (R2-01): set once a quit has passed its checks. No new file
    /// I/O (external-change checks, mount or sync-root probes) is started
    /// after that: on an unresponsive network mount such a call blocks in the
    /// kernel and keeps the exiting process alive until the mount answers.
    quitting: bool,
    isolated: bool,
    panels: panels::Phase4Panels,
    outline: outline_panel::OutlinePaneState,
    file_tree: file_tree_panel::FileTreePaneState,
    markdown_cfg: markdown_panel::MarkdownPaneConfig,
    /// Phase 8-11-1: how the main toolbar is shown (`view.toolbar`).
    toolbar_style: crate::settings::ToolbarStyle,
    /// Phase 8-11-1: the toolbar's overflow menu is open.
    toolbar_overflow_open: bool,
    /// Phase 9: the open menu of the menu bar inside the window (Windows).
    menu_bar: menu_bar::MenuBarState,
    /// Phase 8-11-1: holds the focus while no editor, preview or input is drawn (a large-file
    /// view, a comparison being read). GPUI sends an action to the focused element of the drawn
    /// frame; with the focus on an element that is not drawn, menus and keys did nothing.
    shell_focus: gpui::FocusHandle,
    /// Phase 8-11-1: a frame was drawn (GPUI panics when asked about the focused element
    /// before that), and the focus it was drawn with.
    frame_drawn: bool,
    toolbar_focus_seen: Option<gpui::FocusHandle>,
    /// Phase 8-9-1: the cached preview view and the key it was last drawn for.
    md_preview: Entity<markdown_panel::MarkdownPreviewView>,
    md_preview_key: std::cell::RefCell<Option<markdown_panel::PreviewKey>>,
    /// The preview's scroll range and viewport height at the last shell redraw (bit patterns).
    md_preview_layout: std::cell::Cell<(u32, u32)>,
    pending_chord_cmd_k: bool,
    pending_chord_generation: u64,
    phase7: phase7_runtime::Phase7Runtime,
    diff_tabs: std::collections::BTreeMap<u64, diff_panel::DiffTabState>,
    large_diff_tabs: std::collections::BTreeMap<u64, large_diff_panel::LargeDiffTab>,
    next_diff_tab_id: u64,
    diff_poll_running: bool,
    folder_compare_tabs:
        std::collections::BTreeMap<u64, folder_compare_panel::FolderCompareTabState>,
    next_folder_tab_id: u64,
    folder_poll_running: bool,
    live_doc_registry: std::sync::Arc<crate::folder_compare_session::LiveDocumentRegistry>,
    /// Phase 8-10-1: what is known about the open documents' files on disk.
    external: external_sync::ExternalSync,
    diff_loader: crate::diff_session::ComparisonLoadManager,
    pending_diff_loads: std::collections::BTreeMap<u64, diff_panel::PendingDiffLoadTarget>,
    pending_diff_pairs: std::collections::BTreeMap<u64, diff_panel::PendingNewDiffPair>,
    next_diff_pair_id: u64,
    compare_dialog: Option<diff_panel::CompareDialogState>,
    tab_context_menu: Option<diff_panel::TabContextMenuState>,
    editor_menu: Option<editor_menu::EditorMenu>,
    /// Phase 8-8-3: a Save All / save-and-close queue is running.
    bulk_op_running: bool,
    /// Phase 8-8-3: views whose save finished with a follow-up still being prepared (the
    /// existing-target overwrite confirmation), so the save queue keeps waiting.
    save_followup_views: std::collections::BTreeSet<ViewId>,
    /// Phase 8-8-3: the outcome of the last save queue (gui-test verification reads it).
    last_save_queue_report: Option<tab_ops::SaveQueueReport>,
    /// Phase 8-8-3: paths whose open (dedup probe + load) is in flight.
    opening_paths: std::collections::BTreeSet<std::path::PathBuf>,
    /// Phase 10-4: the files named at start that are still opening (`startup_input.rs`).
    startup_open: Option<startup_input::StartupOpen>,
    /// Those of them whose failure is still to be reported when the session restores them.
    startup_named: Vec<std::path::PathBuf>,
    started: std::time::Instant,
    /// Phase 8-8-4 A-3: paths whose identity probe came back stale once and ran again.
    dedup_retried: std::collections::BTreeSet<std::path::PathBuf>,
    /// Phase 8-8-3: shown again after the next tab activation (see `activate_tab_internal`).
    notice_after_open: Option<(SharedString, std::time::Instant)>,
    /// Phase 8-8-3: the tab strip scrolls horizontally; it is brought to the active tab whenever
    /// the active tab or the number of tabs changes (keyboard switching, opening, reordering).
    tabs_scroll: gpui::ScrollHandle,
    /// Active tab id, tab count, active index and window width (whole points) the tab strip
    /// was last scrolled for: a narrower window keeps the current tab in view (Phase 8-8-5 H-1).
    tabs_scrolled_for: Option<(u64, usize, usize, i32)>,
    /// Renders that still repeat the scroll request: GPUI decides from the previous frame's
    /// layout, so on the first frame (no layout yet) a single request would be lost.
    tabs_scroll_pending: u8,
    /// Phase 8-8-5: the key binding screen of the settings panel.
    keymap_panel: keymap_panel::KeymapPanel,
    /// Phase 8-8-7: Vi mode (setting, transient state, register, keystroke interceptor).
    vi: vi_mode::ViState,
    keymap_search_sub: Option<gpui::Subscription>,
    /// Phase 8-8-4 A-1: the shown tab was removed on a path without a `Window`
    /// (`remove_reserved_restore_slot`); the next render switches the editor to `active`.
    reactivate_after_slot_removal: bool,
    /// Phase 8-8-3: files waiting to be opened one at a time (Finder open requests, drops).
    open_queue: std::collections::VecDeque<std::path::PathBuf>,
    /// Phase 9-2: folders already looked at for files of a save that was cut off.
    leftovers_seen: std::collections::BTreeSet<std::path::PathBuf>,
    ai: ai_panel::AiPanelState,
    /// Phase 8-10-2: the LAN sharing panel, made when it is first opened.
    lan: Option<gpui::Entity<lan_panel::LanPanel>>,
    lan_open: bool,
    lan_events: Option<Subscription>,
    _observe_editor: Subscription,
    _observe_appearance: Subscription,
    _observe_activation: Subscription,
    #[cfg(feature = "gui-test")]
    fixture: Option<harness::Fixture>,
}

/// Pre-AppKit bundle-language sync (Phase 8-6-L1-R1): loads the persisted user
/// settings layer exactly as `Shell::new` does and syncs the EFFECTIVE language
/// (explicit setting or product default), including the very first launch.
/// A missing/unreadable settings file resolves to the default language and the
/// sync proceeds on that basis (fallback entries are preserved by the sync
/// itself). This never blocks startup and never fails a save.
fn sync_bundle_language_before_start() {
    let language = match user_settings_path() {
        Some(path) => match SettingsLayer::load_checked(&path) {
            Ok((Some(layer), _handle)) => {
                ResolvedSettings::resolve(
                    THIS_SYSTEM,
                    CompatibilityProfile::Momiji,
                    SettingsLayers {
                        user: Some(&layer),
                        ..Default::default()
                    },
                )
                .language
                .value
            }
            _ => Language::Japanese,
        },
        None => Language::Japanese,
    };
    let _ = bundle_language::sync_bundle_apple_languages(language);
}

pub(super) fn user_settings_path() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("MOMIJI_CONFIG_DIR")
        && !dir.is_empty()
    {
        return Some(std::path::PathBuf::from(dir).join("settings.toml"));
    }
    user_dirs::config_dir().map(|dir| dir.join("settings.toml"))
}

fn sync_protected_paths() -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let Some(data) = phase7_runtime::user_data_dir() {
        paths.push(data);
    }
    if let Some(settings) = user_settings_path()
        && let Some(parent) = settings.parent()
    {
        paths.push(parent.to_path_buf());
    }
    for key in ["MOMIJI_DATA_DIR", "MOMIJI_CONFIG_DIR"] {
        if let Some(dir) = std::env::var_os(key)
            && !dir.is_empty()
        {
            paths.push(std::path::PathBuf::from(dir));
        }
    }
    paths.extend(user_dirs::config_dir());
    paths.sort();
    paths.dedup();
    paths
}

enum SyncTaskResult {
    Root(Result<momiji_storage::sync::ValidatedSyncRoot, momiji_storage::sync::SyncRootError>),
    Registration(
        Result<momiji_storage::sync::ValidatedSyncRoot, momiji_storage::sync::SyncRootError>,
    ),
    Document(Result<momiji_storage::sync::DocumentResolution, momiji_storage::sync::SyncRootError>),
    Conflict(
        Result<
            Option<momiji_storage::sync::ConflictScanOutcome>,
            momiji_storage::sync::SyncRootError,
        >,
    ),
}

fn sync_file_url(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    let mut encoded = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            ' ' => encoded.push_str("%20"),
            '#' => encoded.push_str("%23"),
            '?' => encoded.push_str("%3F"),
            other => encoded.push(other),
        }
    }
    format!("file://{encoded}")
}

impl Shell {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut app = App::new();
        let live_doc_registry = crate::folder_compare_session::LiveDocumentRegistry::new();
        app.set_document_arbitrator(std::sync::Arc::clone(&live_doc_registry));
        let document = app.create_document("").expect("initial document id");
        let view = app.add_view(document, Mode::Text).expect("initial view id");
        app.focus(view).expect("initial view");
        let mut user_settings_handle = None;
        let mut user_settings_read_only = false;
        let mut startup_settings_notice: Option<SharedString> = None;
        let loaded_layer = match user_settings_path() {
            Some(path) => match SettingsLayer::load_checked(&path) {
                Ok((opt_layer, handle)) => {
                    user_settings_handle = Some(handle);
                    opt_layer.unwrap_or_else(|| {
                        SettingsLayer::new(
                            SETTINGS_SCHEMA_VERSION,
                            std::collections::BTreeMap::new(),
                        )
                        .expect("empty settings layer")
                    })
                }
                Err(err) => {
                    user_settings_read_only = true;
                    startup_settings_notice = Some(SharedString::from(format!(
                        "設定ファイルの安全な読み込みに失敗したため上書きを抑止しました / Settings load failed (read-only): {err}"
                    )));
                    SettingsLayer::new(SETTINGS_SCHEMA_VERSION, std::collections::BTreeMap::new())
                        .expect("empty settings layer")
                }
            },
            None => SettingsLayer::new(SETTINGS_SCHEMA_VERSION, std::collections::BTreeMap::new())
                .expect("empty settings layer"),
        };
        let settings = ResolvedSettings::resolve(
            THIS_SYSTEM,
            CompatibilityProfile::Momiji,
            SettingsLayers {
                user: Some(&loaded_layer),
                ..Default::default()
            },
        );
        // Phase 8-6-L1-R1: keep the bundle-domain AppleLanguages aligned with
        // the effective language including first launch (idempotent; no write
        // when the desired language already fronts the preserved fallbacks).
        let _ = bundle_language::sync_bundle_apple_languages(settings.language.value);
        let editor = cx.new(|cx| Editor::new(app, view, cx));
        editor.read(cx).focus.focus(window);
        let observe = cx.observe_in(&editor, window, |shell, _, window, cx| {
            // Phase 8-8-6: the end of a background bulk edit becomes a notice.
            if let Some(outcome) = shell.editor.update(cx, |ed, _| ed.take_bulk_outcome()) {
                // Phase 8-8-7-R1 (IA-02): a large step of a Vi counted undo or redo.
                let replay = {
                    use crate::bulk_gate::BulkKind::{Redo, Undo};
                    use editor::multicursor::BulkOutcome;
                    use vi_mode::ReplayStop;
                    match &outcome {
                        BulkOutcome::Applied {
                            kind: Undo | Redo,
                            changed: true,
                            ..
                        } => Some(None),
                        BulkOutcome::Applied {
                            kind: Undo | Redo, ..
                        } => Some(Some(ReplayStop::Refused)),
                        BulkOutcome::Cancelled(Undo | Redo) => Some(Some(ReplayStop::Cancelled)),
                        BulkOutcome::Discarded(Undo | Redo, _) => {
                            Some(Some(ReplayStop::Interrupted))
                        }
                        BulkOutcome::Failed(Undo | Redo, _) => Some(Some(ReplayStop::Refused)),
                        _ => None,
                    }
                };
                let block_edit = match &outcome {
                    editor::multicursor::BulkOutcome::Applied {
                        kind: crate::bulk_gate::BulkKind::Edit,
                        ..
                    } => Some(true),
                    editor::multicursor::BulkOutcome::Cancelled(
                        crate::bulk_gate::BulkKind::Edit,
                    )
                    | editor::multicursor::BulkOutcome::Discarded(
                        crate::bulk_gate::BulkKind::Edit,
                        _,
                    )
                    | editor::multicursor::BulkOutcome::Failed(
                        crate::bulk_gate::BulkKind::Edit,
                        _,
                    ) => Some(false),
                    _ => None,
                };
                shell.notice = Some(shell.describe_bulk_outcome(outcome).into());
                shell.invalidate_search_after_bulk(window, cx);
                if let Some(stop) = replay {
                    shell.vi_replay_bulk_done(stop, window, cx);
                }
                if let Some(applied) = block_edit {
                    shell.vi_block_edit_done(applied, window, cx);
                }
            }
            if shell.active_view_mode() == outline_panel::TabViewMode::Outline {
                let ed = shell.editor.read(cx);
                let cur_rev = ed.app.snapshot(ed.view).ok().map(|s| s.revision());
                if cur_rev.is_some_and(|r| r != shell.outline.tree.revision) {
                    shell.schedule_outline_reparse(window, cx);
                }
            }
            if shell.is_markdown_preview_visible() {
                shell.schedule_markdown_parse(cx);
                shell.sync_preview_from_editor(cx);
            }
            shell.notify_diff_tabs_on_editor_change(window, cx);
            shell.sync_live_document_registry(cx);
            if shell.ai.settings.enabled {
                let ed = shell.editor.read(cx);
                if let Ok(vs) = ed.app.view_state(ed.view) {
                    let doc_id = vs.document.as_u64();
                    let view_id = ed.view.as_u64();
                    let rev = vs.revision.generation();
                    let (sel_start, sel_end) = vs
                        .selections
                        .first()
                        .map(|s| {
                            let r = s.range();
                            (r.start.0, r.end.0)
                        })
                        .unwrap_or((0, 0));
                    let cur = (doc_id, view_id, rev, sel_start, sel_end);
                    let prev = shell.ai.last_observed_target;
                    shell.ai.last_observed_target = Some(cur);
                    if let Some((prev_doc, prev_view, prev_rev, prev_s0, prev_s1)) = prev {
                        if prev_doc == doc_id && prev_rev != rev {
                            // Document text edited: invalidate pending/in-flight and mark completed proposal superseded.
                            shell.ai.prep_seq = shell.ai.prep_seq.saturating_add(1);
                            shell.ai.prep_task = None;
                            shell.ai.controller.on_document_changed(
                                crate::ai_runtime::AiProcessRuntime::global(),
                                doc_id,
                            );
                        } else if prev_doc != doc_id
                            || prev_view != view_id
                            || prev_s0 != sel_start
                            || prev_s1 != sel_end
                        {
                            // H-04: Selection moved/cleared or tab/document switched without edit:
                            // invalidate pre-send DNS prep, pending approval, and post-approval/pre-send
                            // requests while keeping already-completed proposals intact.
                            shell.ai.prep_seq = shell.ai.prep_seq.saturating_add(1);
                            shell.ai.prep_task = None;
                            shell.ai.controller.invalidate_pending_and_inflight_target(
                                crate::ai_runtime::AiProcessRuntime::global(),
                            );
                        }
                    } else if shell.ai.controller.pending_approval.is_some()
                        || shell.ai.controller.active_live_tracker.is_some()
                        || shell.ai.controller.phase
                            == crate::ai_features::AiPanelPhase::ResolvingEndpoint
                    {
                        // Fail-closed guard: if an editor change arrives before an initial
                        // baseline was seeded while a pre-send request is live, invalidate it.
                        shell.ai.prep_seq = shell.ai.prep_seq.saturating_add(1);
                        shell.ai.prep_task = None;
                        shell.ai.controller.invalidate_pending_and_inflight_target(
                            crate::ai_runtime::AiProcessRuntime::global(),
                        );
                    }
                }
            }
            if matches!(
                shell.editor.read(cx).last_error,
                Some(AppError::CopyCommitInProgress)
            ) {
                shell.report(AppError::CopyCommitInProgress, cx);
            }
            shell.flush_pending_font_size(window, cx);
            cx.notify();
        });
        let appearance = cx.observe_window_appearance(window, |shell, window, cx| {
            shell.apply_style(window, cx);
        });
        let activation = cx.observe_window_activation(window, |shell, window, cx| {
            shell.clear_chord_cmd_k();
            // Phase 8-9-2-R1 (P892-IA-02, IA-01): a window that goes to the background ends a
            // pane resize and an outline drag (their release may come to another window).
            if !window.is_window_active() {
                shell.outline_resize_end(cx);
                if shell.outline.dragging_id.is_some() || shell.outline.press.is_some() {
                    shell.cancel_outline_drag(cx);
                }
            }
            if window.is_window_active() && !shell.quitting {
                shell.check_external(window, cx);
                shell.recheck_active_sync_root(window, cx);
            }
            cx.notify();
        });
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak.update(cx, |shell, cx| shell.request_quit(window, cx));
            false
        });
        let initial_rev = editor
            .read(cx)
            .app
            .snapshot(view)
            .expect("initial snapshot")
            .revision();
        let mut panels = panels::Phase4Panels::new(window, cx);
        panels.text_display = panels::DisplayFlags {
            show_ruler: settings.show_ruler.value,
            show_line_numbers: settings.show_line_numbers.value,
            show_whitespace: settings.show_whitespace.value,
            show_spaces: settings.show_spaces.value,
            show_fullwidth_spaces: settings.show_fullwidth_spaces.value,
            show_tabs: settings.show_tabs.value,
            show_newlines: settings.show_newlines.value,
            show_eof: settings.show_eof.value,
            highlight_current_line: settings.highlight_current_line.value,
        };
        panels.outline_display = panels::DisplayFlags {
            show_ruler: settings.outline_show_ruler.value,
            show_line_numbers: settings.outline_show_line_numbers.value,
            show_whitespace: settings.outline_show_whitespace.value,
            show_spaces: settings.outline_show_spaces.value,
            show_fullwidth_spaces: settings.outline_show_fullwidth_spaces.value,
            show_tabs: settings.outline_show_tabs.value,
            show_newlines: settings.outline_show_newlines.value,
            show_eof: settings.outline_show_eof.value,
            highlight_current_line: settings.outline_highlight_current_line.value,
        };
        panels.match_brackets = settings.match_brackets.value;
        panels.auto_indent = settings.auto_indent.value;
        let vi_enabled = settings.vi_mode.value;
        panels.indent_with_spaces = settings.indent_with_spaces.value;
        panels.drop_two_files_compare = settings.drop_two_files_compare.value;
        panels.syntax_highlight = settings.syntax_highlight.value;

        let initial_file_tree_root = settings
            .file_tree_root
            .value
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from);
        let file_tree = file_tree_panel::FileTreePaneState::new(
            initial_file_tree_root,
            settings.file_tree_show_hidden.value,
            &settings.file_tree_exclude.value,
            cx,
        );

        let markdown_cfg = markdown_panel::MarkdownPaneConfig::new(
            settings.markdown_initial_mode.value,
            settings.markdown_preview_theme.value,
            f32::from(settings.markdown_preview_font_size.value),
            (f32::from(settings.markdown_split_ratio.value) / 100.0).clamp(0.20, 0.80),
            settings.markdown_sync_scroll.value,
            settings.markdown_allow_local_images.value,
            settings.markdown_export_theme.value,
            window,
            cx,
        );

        static NEXT_AI_WINDOW_ID: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let sync = crate::sync_runtime::SyncRuntime::from_entries(loaded_layer.entries());
        let initial_ai_settings =
            crate::ai_settings::AiSettings::from_settings_layer(&loaded_layer);
        let ai_window_id = NEXT_AI_WINDOW_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let ai_state = ai_panel::AiPanelState::new(ai_window_id, initial_ai_settings, cx);
        let mount_runtime = crate::mount_runtime::MountRuntime::new();
        let sidecar_io =
            crate::mount_runtime::BoundedNetworkIoCoordinator::new_sidecar_sub_budget_linked(
                mount_runtime.sidecar_reserved_counter(),
            );
        let mut shell = Self {
            editor,
            // Phase 8-9-2 (R1-IA-05): the first tab is named in the UI language.
            tabs: vec![Tab::new(
                view,
                match settings.language.value {
                    Language::English => "Untitled",
                    Language::Japanese => "無題",
                }
                .into(),
            )],
            active: 0,
            language: settings.language.value,
            theme: settings.theme.value,
            tab_width: usize::from(settings.tab_width.value),
            wrap: {
                // Phase 8-8-2: documents that Shift_JIS and CP932 read identically open
                // in the preferred one (setting, default CP932).
                momiji_storage::set_preferred_legacy_japanese(if settings.prefer_shift_jis.value {
                    momiji_storage::Encoding::ShiftJis
                } else {
                    momiji_storage::Encoding::Cp932
                });
                settings.soft_wrap.value
            },
            font_size: f32::from(settings.font_size.value),
            pending_font_size: None,
            font_save_seq: 0,
            user_settings_layer: loaded_layer,
            user_settings_handle: std::sync::Arc::new(std::sync::Mutex::new(SettingsSaveState {
                handle: user_settings_handle,
                written_generation: 0,
            })),
            settings_save_generation: 0,
            user_settings_read_only,
            alternative_font: false,
            split: false,
            notice: startup_settings_notice,
            about_open: false,
            sync,
            sync_timer_running: false,
            mount_runtime,
            sidecar_io,
            network_body_io:
                crate::mount_runtime::BoundedNetworkIoCoordinator::new_network_body_save(),
            in_flight_publish_controls: Vec::new(),
            mount_timer_running: false,
            save_as_request_seq: 0,
            pending_save_as: None,
            #[cfg(feature = "gui-test")]
            save_as_defer_prompt: false,
            prompting: false,
            file_insert_generation: 0,
            reinterpret_pending: std::collections::BTreeMap::new(),
            reinterpret_seq: 0,
            kept_startup_notice: None,
            quitting: false,
            isolated: false,
            panels,
            outline: outline_panel::OutlinePaneState::new(initial_rev, window, cx),
            file_tree,
            markdown_cfg,
            toolbar_style: settings.toolbar_style.value,
            toolbar_overflow_open: false,
            menu_bar: Default::default(),
            shell_focus: cx.focus_handle(),
            frame_drawn: false,
            toolbar_focus_seen: None,
            md_preview: {
                let shell = cx.weak_entity();
                cx.new(|_| markdown_panel::MarkdownPreviewView { shell })
            },
            md_preview_key: std::cell::RefCell::new(None),
            md_preview_layout: std::cell::Cell::new((0, 0)),
            pending_chord_cmd_k: false,
            pending_chord_generation: 0,
            phase7: phase7_runtime::Phase7Runtime::init(false),
            diff_tabs: std::collections::BTreeMap::new(),
            large_diff_tabs: std::collections::BTreeMap::new(),
            next_diff_tab_id: 1,
            diff_poll_running: false,
            folder_compare_tabs: std::collections::BTreeMap::new(),
            next_folder_tab_id: 1,
            folder_poll_running: false,
            live_doc_registry,
            external: external_sync::ExternalSync::new(settings.auto_reload_external.value),
            diff_loader: crate::diff_session::ComparisonLoadManager::new(
                crate::diff_session::global_worker_pool(),
            ),
            pending_diff_loads: std::collections::BTreeMap::new(),
            pending_diff_pairs: std::collections::BTreeMap::new(),
            next_diff_pair_id: 1,
            compare_dialog: None,
            tab_context_menu: None,
            editor_menu: None,
            bulk_op_running: false,
            save_followup_views: std::collections::BTreeSet::new(),
            last_save_queue_report: None,
            opening_paths: std::collections::BTreeSet::new(),
            startup_open: None,
            startup_named: Vec::new(),
            started: std::time::Instant::now(),
            dedup_retried: std::collections::BTreeSet::new(),
            notice_after_open: None,
            tabs_scroll: gpui::ScrollHandle::new(),
            tabs_scrolled_for: None,
            tabs_scroll_pending: 0,
            keymap_panel: keymap_panel::KeymapPanel::default(),
            vi: vi_mode::ViState::new(vi_enabled),
            keymap_search_sub: None,
            reactivate_after_slot_removal: false,
            open_queue: std::collections::VecDeque::new(),
            leftovers_seen: std::collections::BTreeSet::new(),
            ai: ai_state,
            lan: None,
            lan_open: false,
            lan_events: None,
            _observe_editor: observe,
            _observe_appearance: appearance,
            _observe_activation: activation,
            #[cfg(feature = "gui-test")]
            fixture: None,
        };
        shell.load_recent_from_disk(cx);
        shell.load_dictionary_from_disk();
        shell.apply_style(window, cx);
        shell.ai_sync_runtime_enabled_on_start();
        // Phase 8-8-5: the user's key bindings (`keys.*`). A bad entry is not used (its default
        // stays) and is reported; it can never make the keymap or the settings screen unusable.
        shell.reload_keymap_from_settings(cx);
        // Always reinstall menus in the resolved startup language (the run()-time
        // Japanese install is only a placeholder before the first window exists);
        // previously English startups kept Japanese menus unless AI was enabled.
        install_menus_with_ai(cx, shell.language, shell.ai.settings.enabled);
        // Phase 7: restore saved session lazily (and deduplicate CLI-specified file paths).
        if let Some((ja, en)) = shell.phase7.lock_error_notice.clone() {
            let lock_notice = if shell.language == Language::Japanese {
                ja
            } else {
                en
            };
            shell.notice = Some(SharedString::from(lock_notice));
        }
        let is_cli_folder_diff = shell.try_open_cli_folder_diff_from_args(window, cx);
        let is_cli_diff = !is_cli_folder_diff && shell.try_open_cli_diff_from_args(window, cx);
        let is_test_arg = std::env::args().skip(1).any(|a| a.starts_with("--"));
        // Also for windows opened with `--diff` / `--diff-folders`; a verification run starts it
        // itself when it needs it.
        #[cfg(feature = "gui-test")]
        let verification_run = harness::Options::from_args().is_some();
        #[cfg(not(feature = "gui-test"))]
        let verification_run = false;
        if !verification_run {
            shell.start_external_sync(window, cx);
        }
        #[cfg(windows)]
        if !is_test_arg && shell.phase7.lock_acquired {
            win_instance::listen();
        }
        #[cfg(windows)]
        win_instance::started();
        if !is_test_arg && !is_cli_diff && !is_cli_folder_diff {
            shell.restore_phase7_session_on_startup(window, cx);
            let named = std::env::args_os().skip(1).map(Into::into).collect();
            shell.open_startup_paths(named, window, cx);
            // Finder's files may already wait for the first turn of the loop below.
            shell.hold_input_for_finder(&tab_ops::pending_open_paths(), cx);
        }
        // Phase 8-6-NAS-FREEZE: read-only view of the frozen NAS feature's
        // record of files left on shares (background, local disk only).
        shell.start_kept_ledger(window, cx);
        shell.install_vi_interceptor(cx);
        // Phase 8-8-3: open Finder requests queued by `on_open_urls` (a cheap mutex check every
        // 200 ms, every 16 ms while files are waiting to open one at a time; nothing is opened
        // while a dialog or bulk operation is active).
        let mut busy = shell.startup_open.is_some();
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(if busy {
                        16
                    } else {
                        200
                    }))
                    .await;
                match weak.update_in(cx, |s, w, cx| {
                    #[cfg(windows)]
                    if !s.quitting
                        && let Some(paths) = win_instance::take_request()
                    {
                        tab_ops::queue_open_paths(paths);
                        w.activate_window();
                    }
                    s.drain_pending_open_paths(w, cx);
                    s.settle_startup_input(w, cx);
                    !s.open_queue.is_empty()
                        || !s.opening_paths.is_empty()
                        || s.startup_open.is_some()
                }) {
                    Ok(b) => busy = b,
                    Err(_) => break,
                }
            }
        })
        .detach();
        // Periodic background autosave (every 30s) & crash-distinction session snapshot.
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(30))
                    .await;
                let ok = weak
                    .update_in(cx, |s, w, cx| {
                        s.trigger_private_autosave(w, cx);
                        s.sweep_recovery_records(cx);
                        s.persist_phase7_session_in_background(w, cx);
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        })
        .detach();

        // Install macOS native trackpad pinch (NSEventMaskMagnify) monitor and poll lightly.
        // On Windows a pinch arrives as a wheel turn marked with Ctrl (`wheel_zoom`).
        pinch::install_magnify_monitor();
        #[cfg(windows)]
        wheel_zoom::install(window);
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(45))
                    .await;
                let delta = pinch::take_pending_magnification();
                if delta.abs() > 1e-6 {
                    let ok = weak
                        .update_in(cx, |shell, window, cx| {
                            shell.apply_magnification_delta(delta, window, cx);
                        })
                        .is_ok();
                    if !ok {
                        break;
                    }
                } else if weak.upgrade().is_none() {
                    break;
                }
            }
        })
        .detach();

        if !shell.sync.set_protected_paths(sync_protected_paths()) {
            shell.notice = Some(SharedString::from(
                shell
                    .sync
                    .protected_error()
                    .map(|error| {
                        error.message(shell.language == crate::settings::Language::Japanese)
                    })
                    .unwrap_or("Private-path protection is incomplete"),
            ));
        }
        shell.schedule_all_sync_checks(window, cx);
        shell
    }

    fn t(&self, japanese: &'static str, english: &'static str) -> &'static str {
        tr(self.language, japanese, english)
    }

    fn use_dark(&self, window: &Window) -> bool {
        match self.theme {
            Theme::Sakura | Theme::Light => false,
            Theme::Dark => true,
            Theme::System => matches!(
                window.appearance(),
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            ),
        }
    }

    /// Sakura cream light palette is the default light editor theme (both for `Theme::Sakura`
    /// and for `Theme::System` when macOS is in Light appearance). `Theme::Light` selects the
    /// classic crisp light editor palette.
    fn use_sakura_light(&self, window: &Window) -> bool {
        match self.theme {
            Theme::Sakura => true,
            Theme::System => !self.use_dark(window),
            Theme::Light | Theme::Dark => false,
        }
    }

    fn font_family(&self) -> &'static str {
        crate::os_words::CODE_FONTS[usize::from(self.alternative_font)]
    }

    pub(super) fn active_display(&self) -> &panels::DisplayFlags {
        if self.active_view_mode() == outline_panel::TabViewMode::Outline {
            &self.panels.outline_display
        } else {
            &self.panels.text_display
        }
    }

    pub(super) fn active_display_mut(&mut self) -> &mut panels::DisplayFlags {
        if self.active_view_mode() == outline_panel::TabViewMode::Outline {
            &mut self.panels.outline_display
        } else {
            &mut self.panels.text_display
        }
    }

    /// Phase 8-8-5: reads `keys.*` from the user settings layer and makes it the keymap in
    /// effect (key bindings replaced at once; the caller reinstalls the menus when needed).
    pub(super) fn reload_keymap_from_settings(&mut self, cx: &mut Context<Self>) {
        let (keymap, issues) =
            crate::keymap::Keymap::from_settings(self.user_settings_layer.entries());
        function_keys::apply_keymap(cx, keymap);
        if let Some(first) = issues.first() {
            // Shown even when another startup notice is up (review cycle 1, L5).
            let earlier = self
                .notice
                .take()
                .map(|n| format!("{n} / "))
                .unwrap_or_default();
            self.notice = Some(SharedString::from(format!(
                "{earlier}{} ({}{})",
                self.t(
                    "キー割り当ての設定の一部を使えなかったため、既定のキーを使います",
                    "Some key binding settings could not be used; their default keys are used",
                ),
                first.setting,
                if issues.len() > 1 {
                    format!(" +{}", issues.len() - 1)
                } else {
                    String::new()
                }
            )));
        }
    }

    pub(super) fn save_user_settings_to_disk(&mut self) {
        if !self.prepare_user_settings_save() {
            return;
        }
        self.settings_save_generation += 1;
        let generation = self.settings_save_generation;
        let path = user_settings_path();
        let result = write_user_settings(
            &self.user_settings_handle,
            &self.user_settings_layer,
            path,
            generation,
        );
        self.finish_user_settings_save(result);
    }

    /// Phase 8-8-5: the same save, with the file written on a background thread so the GUI
    /// does not wait for the disk (a key binding change). The settings are taken now; an
    /// older background write never replaces a newer one (generation check under the lock).
    pub(super) fn save_user_settings_in_background(&mut self, cx: &mut Context<Self>) {
        if !self.prepare_user_settings_save() {
            return;
        }
        self.settings_save_generation += 1;
        let generation = self.settings_save_generation;
        let state = std::sync::Arc::clone(&self.user_settings_handle);
        let layer = self.user_settings_layer.clone();
        let path = user_settings_path();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_spawn(
                    async move { write_user_settings(&state, &layer, path, generation) },
                )
                .await;
            let _ = weak.update(cx, |s, cx| {
                s.finish_user_settings_save(result);
                cx.notify();
            });
        })
        .detach();
    }

    fn finish_user_settings_save(
        &mut self,
        result: Option<Result<(), crate::settings::SettingsFileError>>,
    ) {
        match result {
            // Phase 8-6-L1: the language was just persisted; align the bundle-domain
            // AppleLanguages for the next launch (the OS reads it at process start, so a
            // restart is required).
            Some(Ok(())) => {
                let _ = bundle_language::sync_bundle_apple_languages(self.language);
            }
            Some(Err(err)) => {
                let msg = crate::settings::format_settings_save_error(
                    &err,
                    self.language == Language::Japanese,
                );
                self.notice = Some(SharedString::from(msg));
            }
            // No settings path, or a newer write already done.
            None => {}
        }
    }

    /// Puts the current preferences into the settings layer. False when nothing is to be
    /// written (fixture, or a read-only settings file: the notice says so).
    fn prepare_user_settings_save(&mut self) -> bool {
        if self.isolated {
            return false;
        }
        if self.user_settings_read_only {
            self.notice = Some(SharedString::from(self.t(
                "設定ファイルが読み取り専用のため保存をスキップしました（上位バージョンまたは安全でないパス）",
                "Settings save skipped: settings file is read-only (unsupported version or unsafe path)",
            )));
            return false;
        }
        let entries = self.user_settings_layer.entries_mut();
        entries.insert(
            LANGUAGE_KEY.into(),
            match self.language {
                Language::Japanese => "ja",
                Language::English => "en",
            }
            .into(),
        );
        entries.insert(THEME_KEY.into(), self.theme.as_str().into());
        entries.insert(
            FONT_SIZE_KEY.into(),
            (self.font_size.round() as u8)
                .clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
                .to_string(),
        );
        entries.insert(SOFT_WRAP_KEY.into(), self.wrap.to_string());
        entries.insert(
            PREFER_SHIFT_JIS_KEY.into(),
            (momiji_storage::preferred_legacy_japanese() == momiji_storage::Encoding::ShiftJis)
                .to_string(),
        );
        // Text mode display flags
        let td = self.panels.text_display;
        entries.insert(SHOW_RULER_KEY.into(), td.show_ruler.to_string());
        entries.insert(
            SHOW_LINE_NUMBERS_KEY.into(),
            td.show_line_numbers.to_string(),
        );
        entries.insert(SHOW_WHITESPACE_KEY.into(), td.show_whitespace.to_string());
        entries.insert(SHOW_SPACES_KEY.into(), td.show_spaces.to_string());
        entries.insert(
            SHOW_FULLWIDTH_SPACES_KEY.into(),
            td.show_fullwidth_spaces.to_string(),
        );
        entries.insert(SHOW_TABS_KEY.into(), td.show_tabs.to_string());
        entries.insert(SHOW_NEWLINES_KEY.into(), td.show_newlines.to_string());
        entries.insert(SHOW_EOF_KEY.into(), td.show_eof.to_string());
        entries.insert(
            HIGHLIGHT_CURRENT_LINE_KEY.into(),
            td.highlight_current_line.to_string(),
        );
        // Outline mode independent display flags (B-FINAL-01)
        let od = self.panels.outline_display;
        entries.insert(OUTLINE_SHOW_RULER_KEY.into(), od.show_ruler.to_string());
        entries.insert(
            OUTLINE_SHOW_LINE_NUMBERS_KEY.into(),
            od.show_line_numbers.to_string(),
        );
        entries.insert(
            OUTLINE_SHOW_WHITESPACE_KEY.into(),
            od.show_whitespace.to_string(),
        );
        entries.insert(OUTLINE_SHOW_SPACES_KEY.into(), od.show_spaces.to_string());
        entries.insert(
            OUTLINE_SHOW_FULLWIDTH_SPACES_KEY.into(),
            od.show_fullwidth_spaces.to_string(),
        );
        entries.insert(OUTLINE_SHOW_TABS_KEY.into(), od.show_tabs.to_string());
        entries.insert(
            OUTLINE_SHOW_NEWLINES_KEY.into(),
            od.show_newlines.to_string(),
        );
        entries.insert(OUTLINE_SHOW_EOF_KEY.into(), od.show_eof.to_string());
        entries.insert(
            OUTLINE_HIGHLIGHT_CURRENT_LINE_KEY.into(),
            od.highlight_current_line.to_string(),
        );
        entries.insert(
            MATCH_BRACKETS_KEY.into(),
            self.panels.match_brackets.to_string(),
        );
        entries.insert(AUTO_INDENT_KEY.into(), self.panels.auto_indent.to_string());
        entries.insert(VI_MODE_KEY.into(), self.vi.enabled.to_string());
        entries.insert(
            INDENT_WITH_SPACES_KEY.into(),
            self.panels.indent_with_spaces.to_string(),
        );
        entries.insert(
            DROP_TWO_FILES_COMPARE_KEY.into(),
            self.panels.drop_two_files_compare.to_string(),
        );
        entries.insert(
            AUTO_RELOAD_EXTERNAL_KEY.into(),
            self.external.auto_reload().to_string(),
        );
        entries.insert(
            SYNTAX_HIGHLIGHT_KEY.into(),
            self.panels.syntax_highlight.to_string(),
        );
        // Phase 6: Markdown independent preferences
        entries.insert(
            MARKDOWN_INITIAL_MODE_KEY.into(),
            self.markdown_cfg.initial_mode.as_str().into(),
        );
        entries.insert(
            MARKDOWN_PREVIEW_THEME_KEY.into(),
            self.markdown_cfg.preview_theme.as_str().into(),
        );
        entries.insert(
            MARKDOWN_PREVIEW_FONT_SIZE_KEY.into(),
            (self.markdown_cfg.preview_font_size.round() as u8)
                .clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
                .to_string(),
        );
        entries.insert(
            MARKDOWN_SPLIT_RATIO_KEY.into(),
            ((self.markdown_cfg.split_ratio * 100.0).round() as u8)
                .clamp(20, 80)
                .to_string(),
        );
        entries.insert(
            MARKDOWN_SYNC_SCROLL_KEY.into(),
            self.markdown_cfg.sync_scroll.to_string(),
        );
        entries.insert(
            MARKDOWN_ALLOW_LOCAL_IMAGES_KEY.into(),
            self.markdown_cfg.allow_local_images.to_string(),
        );
        entries.insert(
            MARKDOWN_EXPORT_THEME_KEY.into(),
            self.markdown_cfg.export_theme.as_str().into(),
        );
        entries.insert(
            crate::settings::TOOLBAR_STYLE_KEY.into(),
            self.toolbar_style.as_str().into(),
        );
        self.sync.encode_entries(entries);
        self.ai
            .settings
            .write_to_settings_layer(&mut self.user_settings_layer);
        true
    }

    pub(super) fn clear_chord_cmd_k(&mut self) {
        if self.pending_chord_cmd_k {
            self.pending_chord_cmd_k = false;
            self.pending_chord_generation = self.pending_chord_generation.wrapping_add(1);
            if let Some(notice) = &self.notice
                && (notice.starts_with(concat!(crate::os_words::main_key!(), "K 入力待ち:"))
                    || notice.starts_with(concat!(crate::os_words::main_key!(), "K chord:")))
            {
                self.notice = None;
            }
        }
    }

    /// Returns true if ANY IME-capable input (main editor, find/replace/grep/goto, or outline
    /// rename/search) currently has active uncommitted marked text (B-FINAL-03).
    pub(super) fn any_ime_composing(&self, cx: &gpui::App) -> bool {
        self.editor.read(cx).composing()
            || self.panels.find_input.read(cx).composing()
            || self.panels.replace_input.read(cx).composing()
            || self.panels.grep_query_input.read(cx).composing()
            || self.panels.grep_glob_input.read(cx).composing()
            || self.panels.goto_input.read(cx).composing()
            || self.panels.sync_name_input.read(cx).composing()
            || self.outline.rename_input.read(cx).composing()
            || self.outline.title_search_input.read(cx).composing()
            || self.markdown_cfg.search_input.read(cx).composing()
            || self.lan_composing(cx)
            || self.ai.composing(cx)
            || (self.keymap_panel.search.as_ref()).is_some_and(|i| i.read(cx).composing())
            || (self.folder_compare_tabs.values()).any(|t| t.search_input.read(cx).composing())
    }

    /// Phase 9-2: a composition left behind in one of these fields (the focus went on, or the
    /// panel was closed) would hold up every command; it ends with the text it shows.
    fn finish_left_compositions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !window.is_window_active() {
            return; // Only another application is in front; the composition goes on later.
        }
        let ai_open = self.ai.settings.enabled && self.ai.controller.panel_open;
        let settings = self.panels.show_settings;
        let mut fields: Vec<_> = (self.ai.inputs().into_iter())
            .map(|field| (field.clone(), ai_open || settings))
            .collect();
        fields.extend(self.keymap_panel.search.clone().map(|f| (f, settings)));
        let others = [
            &self.panels.find_input,
            &self.panels.replace_input,
            &self.panels.grep_query_input,
            &self.panels.grep_glob_input,
            &self.panels.goto_input,
            &self.panels.sync_name_input,
            &self.outline.rename_input,
            &self.outline.title_search_input,
            &self.markdown_cfg.search_input,
        ];
        fields.extend(others.map(|field| (field.clone(), true)));
        fields.extend((self.folder_compare_tabs.values()).map(|t| (t.search_input.clone(), true)));
        for (field, shown) in fields {
            let input = field.read(cx);
            if input.composing() && !(shown && input.focus_handle(cx).is_focused(window)) {
                field.update(cx, |input, cx| input.finish_composition(cx));
            }
        }
    }

    /// Phase 9-2: a click that would leave the text being composed is refused with a notice, as
    /// the keys are (the uncommitted text would be lost).
    pub(super) fn refuse_while_composing(&mut self, cx: &mut Context<Self>) -> bool {
        let composing = self.any_ime_composing(cx);
        if composing {
            self.notice = Some(
                self.t(
                    "日本語入力の変換中は切り替えられません（確定または取り消してから操作してください）",
                    "Not available while text is being composed; commit or cancel it first",
                )
                .into(),
            );
            cx.notify();
        }
        composing
    }

    pub(super) fn flush_pending_font_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_font_size
            && !self.any_ime_composing(cx)
        {
            self.pending_font_size = None;
            self.set_font_size(pending, false, window, cx);
        }
    }

    pub(super) fn set_font_size(
        &mut self,
        next: f32,
        debounce_save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let clamped = next.clamp(f32::from(MIN_FONT_SIZE), f32::from(MAX_FONT_SIZE));
        // Protect active IME composition across ALL inputs: defer visual font resize until
        // composition ends, accumulating/preserving the exact target size (B-FINAL-03).
        if self.any_ime_composing(cx) {
            self.pending_font_size = Some(clamped);
            return;
        }
        self.pending_font_size = None;
        if (clamped - self.font_size).abs() < 0.05 {
            return;
        }
        self.font_size = clamped;
        self.apply_style(window, cx);
        if debounce_save {
            self.save_font_size_soon(window, cx);
        } else {
            self.save_user_settings_to_disk();
        }
    }

    /// Writes the settings once a pinch has rested, not at each of its steps.
    pub(super) fn save_font_size_soon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.font_save_seq = self.font_save_seq.wrapping_add(1);
        let seq = self.font_save_seq;
        cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(300))
                .await;
            let _ = weak.update_in(cx, |shell, _, cx| {
                if shell.font_save_seq == seq {
                    shell.save_user_settings_to_disk();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn adjust_font_size(
        &mut self,
        delta: f32,
        debounce_save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // B-FINAL-03: Accumulate relative to pending_font_size when IME composition is active
        // so repeated pinch/zoom operations during IME composition preserve full cumulative delta.
        let base = self.pending_font_size.unwrap_or(self.font_size);
        self.set_font_size(base + delta, debounce_save, window, cx);
    }

    /// Applies a native or synthetic magnification delta through the production Shell path
    /// (B-FINAL-03): ignores deltas when the window is inactive, scales uniformly, and respects
    /// active IME composition deferral.
    pub(super) fn apply_magnification_delta(
        &mut self,
        delta: f64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if delta.is_finite() && delta.abs() > 1e-6 && window.is_window_active() {
            if self.is_markdown_preview_zoom_target(window) {
                if self.step_markdown_preview_font_size((delta * 14.0) as f32, cx) {
                    self.save_font_size_soon(window, cx);
                }
            } else {
                self.adjust_font_size((delta * 14.0) as f32, true, window, cx);
            }
        }
    }

    /// Drains any pending magnification queued in `pinch` and applies it through the production
    /// Shell path. Used by automated tests via `pinch::inject_synthetic_magnification`.
    #[cfg(feature = "gui-test")]
    pub(super) fn drain_pending_magnification(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = pinch::take_pending_magnification();
        self.apply_magnification_delta(delta, window, cx);
    }

    /// Phase 8-8-2: selection state for the status bar: characters of one selection,
    /// the number of ranges of a multi-selection, or a rectangle. `None` for a caret.
    fn selection_status_label(&self, cx: &gpui::App) -> Option<SharedString> {
        let editor = self.editor.read(cx);
        // Phase 8-8-6 (F-1): a running bulk edit (no percentage: it cannot be known).
        if editor.bulk_running() {
            let replay = editor.bulk_kind().and_then(|kind| match kind {
                crate::bulk_gate::BulkKind::Undo => Some(true),
                crate::bulk_gate::BulkKind::Redo => Some(false),
                _ => None,
            });
            return Some(
                match (replay, editor.bulk_cancel_requested()) {
                    (None, true) => self.t("一括編集を取り消し中…", "Cancelling bulk edit…"),
                    (None, false) => self.t(
                        concat!(
                            "一括編集中…（",
                            crate::os_words::main_key!(),
                            ". で取り消し）"
                        ),
                        concat!(
                            "Bulk edit running… (",
                            crate::os_words::main_key!(),
                            ". cancels)"
                        ),
                    ),
                    (Some(true), true) => self.t("元に戻す操作を取り消し中…", "Cancelling undo…"),
                    (Some(true), false) => self.t(
                        concat!(
                            "元に戻しています…（",
                            crate::os_words::main_key!(),
                            ". で取り消し）"
                        ),
                        concat!("Undoing… (", crate::os_words::main_key!(), ". cancels)"),
                    ),
                    (Some(false), true) => self.t("やり直す操作を取り消し中…", "Cancelling redo…"),
                    (Some(false), false) => self.t(
                        concat!(
                            "やり直しています…（",
                            crate::os_words::main_key!(),
                            ". で取り消し）"
                        ),
                        concat!("Redoing… (", crate::os_words::main_key!(), ". cancels)"),
                    ),
                }
                .into(),
            );
        }
        // Phase 8-8-6 (Stage D): a composition entered at several places says so.
        let targets = editor.composition_targets();
        if targets > 1 {
            return Some(if self.language == Language::Japanese {
                format!("変換は主カーソルに表示・確定で {targets} か所へ入力").into()
            } else {
                format!("Composing at the primary cursor; commits to {targets} places").into()
            });
        }
        if editor.has_rectangle() {
            return Some(self.t("矩形選択", "Rectangle").into());
        }
        let state = editor.app.view_state(editor.view).ok()?;
        // Phase 8-8-6 (B-5): several carets without a selection.
        if state.selections.len() > 1 && state.selections.iter().all(|s| s.range().is_empty()) {
            return Some(if self.language == Language::Japanese {
                format!("{} カーソル", state.selections.len()).into()
            } else {
                format!("{} cursors", state.selections.len()).into()
            });
        }
        let ranges: Vec<_> = state
            .selections
            .iter()
            .map(|selection| selection.range())
            .filter(|range| range.start != range.end)
            .collect();
        match ranges.as_slice() {
            [] => None,
            [range] => {
                let snapshot = editor.app.snapshot(editor.view).ok()?;
                let chars = snapshot
                    .byte_to_scalar(range.end)
                    .ok()?
                    .0
                    .saturating_sub(snapshot.byte_to_scalar(range.start).ok()?.0);
                Some(if self.language == Language::Japanese {
                    format!("{chars} 字選択").into()
                } else {
                    format!("{chars} chars selected").into()
                })
            }
            many => Some(if self.language == Language::Japanese {
                format!("{} 箇所選択", many.len()).into()
            } else {
                format!("{} selections", many.len()).into()
            }),
        }
    }

    /// Phase 8-8-2: chooses which of Shift_JIS and CP932 opens documents that both read
    /// identically. Takes effect for documents opened afterwards; open documents and
    /// explicitly chosen encodings are not changed.
    fn choose_legacy_japanese_preference(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting {
            return;
        }
        let current = momiji_storage::preferred_legacy_japanese();
        let detail = if self.language == Language::Japanese {
            format!(
                "Shift_JIS と CP932 のどちらでも同じ内容に読める文書を開くときに使う文字コードです。\n\
                 現在：{}\n\
                 両者で読み方が違う文字（＼〜‖−¢£¬ など）を含む文書は、これまでどおり選択を求めます。\n\
                 開いている文書と、文字コードを指定して開いた文書は変わりません。",
                if current == momiji_storage::Encoding::ShiftJis {
                    "Shift_JIS"
                } else {
                    "CP932"
                }
            )
        } else {
            format!(
                "The encoding used to open documents that Shift_JIS and CP932 read as the same text.\n\
                 Current: {}\n\
                 Documents with characters the two read differently (＼〜‖−¢£¬ and others) still ask you to choose.\n\
                 Open documents and documents opened with a chosen encoding do not change.",
                if current == momiji_storage::Encoding::ShiftJis {
                    "Shift_JIS"
                } else {
                    "CP932"
                }
            )
        };
        let buttons = [
            self.t("CP932（Windows 互換・既定）", "CP932 (Windows, default)"),
            self.t("Shift_JIS", "Shift_JIS"),
            self.t("キャンセル", "Cancel"),
        ];
        self.prompting = true;
        let response = window.prompt(
            PromptLevel::Info,
            self.t("Shift_JIS と CP932 の優先", "Shift_JIS or CP932 Preference"),
            Some(&detail),
            &buttons,
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let choice = response.await.ok();
            let _ = weak.update_in(cx, |s, _, cx| {
                s.prompting = false;
                let chosen = match choice {
                    Some(0) => Some(momiji_storage::Encoding::Cp932),
                    Some(1) => Some(momiji_storage::Encoding::ShiftJis),
                    _ => None,
                };
                if let Some(encoding) = chosen {
                    momiji_storage::set_preferred_legacy_japanese(encoding);
                    s.save_user_settings_to_disk();
                    s.notice = Some(SharedString::from(match (s.language, encoding) {
                        (Language::Japanese, momiji_storage::Encoding::ShiftJis) => {
                            "Shift_JIS と CP932 で同じ内容の文書は、これから Shift_JIS で開きます"
                        }
                        (Language::Japanese, _) => {
                            "Shift_JIS と CP932 で同じ内容の文書は、これから CP932 で開きます"
                        }
                        (_, momiji_storage::Encoding::ShiftJis) => {
                            "Documents that Shift_JIS and CP932 read the same now open as Shift_JIS"
                        }
                        _ => "Documents that Shift_JIS and CP932 read the same now open as CP932",
                    }));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Phase 8-8-2: shows the whole current notice (the status bar may cut it short).
    fn show_notice_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(notice) = self.notice.clone() else {
            return;
        };
        if self.prompting {
            return;
        }
        self.prompting = true;
        let ok = self.t("OK", "OK");
        let response = window.prompt(
            PromptLevel::Info,
            self.t("通知", "Notice"),
            Some(notice.as_ref()),
            &[ok],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let _ = response.await;
            let _ = weak.update_in(cx, |s, _, cx| {
                s.prompting = false;
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn reset_font_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_font_size(f32::from(DEFAULT_FONT_SIZE), false, window, cx);
    }

    pub(super) fn toggle_all_whitespace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.active_display().show_whitespace;
        let disp = self.active_display_mut();
        disp.show_whitespace = next;
        disp.show_spaces = next;
        disp.show_fullwidth_spaces = next;
        disp.show_tabs = next;
        disp.show_newlines = next;
        disp.show_eof = next;
        self.apply_style(window, cx);
        self.save_user_settings_to_disk();
    }

    fn apply_style(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dark = self.use_dark(window);
        let sakura = self.use_sakura_light(window);
        let tokens = theme::ThemeTokens::new(dark, sakura);
        theme::set_active(dark, sakura);
        let (
            background,
            foreground,
            gutter_background,
            gutter_foreground,
            ruler_background,
            ruler_foreground,
            ruler_border,
            ruler_caret,
            selection,
            caret,
            current_line_bg,
            current_line_underline,
            search_match_bg,
            bracket_match_bg,
            bookmark_color,
            whitespace_color,
            eol_color,
            syntax_keyword,
            syntax_comment,
            syntax_string,
            syntax_number,
            syntax_type,
        ) = (
            tokens.paper,
            tokens.text,
            tokens.gutter,
            tokens.secondary,
            tokens.ruler_bg,
            tokens.ruler_fg,
            tokens.ruler_border,
            tokens.ruler_caret,
            tokens.selection,
            tokens.caret,
            tokens.current_line_bg,
            tokens.current_line_underline,
            tokens.search_match,
            tokens.bracket_match,
            tokens.bookmark,
            tokens.whitespace,
            tokens.eol,
            tokens.syntax_keyword,
            tokens.syntax_comment,
            tokens.syntax_string,
            tokens.syntax_number,
            tokens.syntax_type,
        );
        let is_outline = self.active_view_mode() == outline_panel::TabViewMode::Outline;
        let disp = *self.active_display();
        // B-FINAL-01: Never force-hide ruler or visible marks in Outline mode; honor the mode's
        // independent DisplayFlags. For EOF, avoid mislabeling a focused node's body end as full
        // document EOF while focused on a single node.
        let show_eof = if is_outline && self.outline.focus_selected_node {
            false
        } else {
            disp.show_eof
        };
        let match_brackets = self.panels.match_brackets;
        let syntax_highlight = self.panels.syntax_highlight;
        let auto_indent = self.panels.auto_indent;
        let indent_with_spaces = self.panels.indent_with_spaces;
        let markdown_lists = matches!(
            self.active_view_mode(),
            outline_panel::TabViewMode::MarkdownEdit | outline_panel::TabViewMode::MarkdownSplit
        );
        self.editor.update(cx, |editor, cx| {
            editor.set_style(
                EditorStyle {
                    background,
                    foreground,
                    gutter_background,
                    gutter_foreground,
                    ruler_background,
                    ruler_foreground,
                    ruler_border,
                    ruler_caret,
                    selection,
                    caret,
                    current_line_bg,
                    current_line_underline,
                    search_match_bg,
                    bracket_match_bg,
                    bookmark_color,
                    whitespace_color,
                    eol_color,
                    syntax_keyword,
                    syntax_comment,
                    syntax_string,
                    syntax_number,
                    syntax_type,
                    font_family: self.font_family().into(),
                    font_size: px(self.font_size),
                    tab_width: self.tab_width,
                    wrap: self.wrap,
                    show_ruler: disp.show_ruler,
                    show_line_numbers: disp.show_line_numbers,
                    show_spaces: disp.show_spaces,
                    show_fullwidth_spaces: disp.show_fullwidth_spaces,
                    show_tabs: disp.show_tabs,
                    show_newlines: disp.show_newlines,
                    show_eof,
                    highlight_current_line: disp.highlight_current_line,
                    match_brackets,
                    syntax_highlight,
                    auto_indent,
                    indent_with_spaces,
                    markdown_lists,
                },
                cx,
            )
        });
        cx.notify();
    }

    /// Opens the product "About" surface. It is deliberately small: brand
    /// mark, product name, real version and licence, using the same tokens as
    /// the rest of the shell.
    pub(super) fn open_about(&mut self, cx: &mut Context<Self>) {
        self.about_open = true;
        cx.notify();
    }

    /// Actual content shown by the About surface (also used by the B-R1
    /// acceptance harness so a mere tab name cannot satisfy the check).
    pub(super) fn about_content(&self) -> (SharedString, &'static str, SharedString) {
        (
            SharedString::from(self.t("Momiji Editor", "Momiji Editor")),
            env!("CARGO_PKG_VERSION"),
            brand_mark_path(),
        )
    }

    fn render_about_overlay(
        &self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        if !self.about_open {
            return None;
        }
        let (name, version, mark) = self.about_content();
        Some(
            div()
                .id("about-overlay")
                .absolute()
                .top_0()
                .left_0()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::rgba(0x00000066))
                .child(
                    div()
                        .w(px(360.))
                        .p_6()
                        .rounded_md()
                        .bg(colors.paper)
                        .border_1()
                        .border_color(colors.border)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .text_color(colors.text)
                        .child(
                            svg()
                                .path(mark)
                                .w(px(72.))
                                .h(px(72.))
                                .text_color(colors.accent),
                        )
                        .child(div().text_size(px(18.)).child(name))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.secondary)
                                .child(format!("v{version}")),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.secondary)
                                .child("Apache-2.0"),
                        )
                        .child(
                            div()
                                .id("about-close")
                                .mt_2()
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .bg(colors.accent)
                                .text_color(colors.paper)
                                .cursor_pointer()
                                .on_click(cx.listener(|s, _, _, cx| {
                                    s.about_open = false;
                                    cx.notify();
                                }))
                                .child(self.t("閉じる", "Close")),
                        ),
                ),
        )
    }

    fn refresh_sync_protection(&mut self) -> bool {
        if self.sync.set_protected_paths(sync_protected_paths()) {
            true
        } else {
            self.notice = Some(SharedString::from(
                self.sync
                    .protected_error()
                    .map(|error| {
                        error.message(self.language == crate::settings::Language::Japanese)
                    })
                    .unwrap_or("Private-path protection is incomplete"),
            ));
            false
        }
    }

    fn sync_ready_or_notice(&mut self, cx: &mut Context<Self>) -> bool {
        if self.sync.sync_available() {
            return true;
        }
        self.notice = Some(SharedString::from(
            self.sync
                .protected_error()
                .map(|error| error.message(self.language == crate::settings::Language::Japanese))
                .unwrap_or(self.t(
                    "私有領域の保護情報が不完全なため同期機能を利用できません",
                    "Sync is unavailable because private-path protection is incomplete",
                )),
        ));
        cx.notify();
        false
    }

    fn arm_sync_timer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sync_timer_running || !self.sync.has_pending_requests() {
            return;
        }
        self.sync_timer_running = true;
        cx.spawn_in(window, async move |weak, cx| {
            while let Some(delay) = weak
                .update_in(cx, |shell, _, _| shell.sync.next_deadline_in())
                .ok()
                .flatten()
            {
                cx.background_executor()
                    .timer(delay.min(std::time::Duration::from_millis(250)))
                    .await;
                let keep = weak
                    .update_in(cx, |shell, _, cx| {
                        shell.sync.expire_overdue();
                        if shell.sync.take_timeout_events() > 0 {
                            shell.notice = Some(SharedString::from(shell.t(
                                "同期確認がタイムアウトしました。再確認してください",
                                "Sync check timed out; recheck required",
                            )));
                            cx.notify();
                        }
                        shell.sync.has_pending_requests()
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
            let _ = weak.update_in(cx, |shell, window, cx| {
                shell.sync_timer_running = false;
                if shell.sync.has_pending_requests() {
                    shell.arm_sync_timer(window, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn schedule_all_sync_checks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sync.sync_available() {
            return;
        }
        let ids: Vec<u64> = self
            .sync
            .roots()
            .iter()
            .filter(|entry| entry.root.enabled)
            .map(|entry| entry.id)
            .collect();
        for id in ids {
            self.schedule_sync_check(id, window, cx);
        }
    }

    pub(super) fn schedule_sync_check(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sync_ready_or_notice(cx) {
            return;
        }
        if self.sync.root(id).is_none() {
            return;
        }
        match self.sync.submit_root_check(id) {
            crate::sync_runtime::SubmitOutcome::Started(start) => {
                self.spawn_sync_task(start, window, cx);
            }
            crate::sync_runtime::SubmitOutcome::Queued => {}
            crate::sync_runtime::SubmitOutcome::Full => {
                self.notice = Some(SharedString::from(self.t(
                    "同期確認の待機上限に達しました。後で再確認してください",
                    "Sync-check queue is full; recheck later",
                )));
                cx.notify();
            }
        }
        self.arm_sync_timer(window, cx);
    }

    pub(super) fn ensure_active_sync_document(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sync.has_roots() || !self.sync.sync_available() {
            return;
        }
        let view = self.editor.read(cx).view;
        let path = self
            .editor
            .read(cx)
            .app
            .file_info(view)
            .ok()
            .and_then(|info| info.path);
        let Some(path) = path else {
            return;
        };
        if self.sync.document_location(&path).is_some() || self.sync.document_pending(&path) {
            return;
        }
        match self.sync.submit_document_check(&path) {
            crate::sync_runtime::SubmitOutcome::Started(start) => {
                self.spawn_sync_task(start, window, cx);
            }
            crate::sync_runtime::SubmitOutcome::Queued => {}
            crate::sync_runtime::SubmitOutcome::Full => {
                self.notice = Some(SharedString::from(
                    self.t("同期確認の待機上限に達しました", "Sync-check queue is full"),
                ));
                cx.notify();
            }
        }
        self.arm_sync_timer(window, cx);
    }

    fn spawn_sync_task(
        &mut self,
        start: crate::sync_runtime::SyncStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::sync_runtime::{SyncStart, SyncTaskKind};
        let SyncStart {
            request_id,
            generation,
            protected_generation,
            task,
        } = start;
        cx.spawn_in(window, async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    #[cfg(feature = "gui-test")]
                    crate::sync_runtime::test_gate_wait_if_held();
                    match task {
                        SyncTaskKind::RootValidation {
                            root,
                            protected,
                            others,
                            ..
                        } => SyncTaskResult::Root(momiji_storage::sync::revalidate_sync_root(
                            &root, &protected, &others,
                        )),
                        SyncTaskKind::RootRegistration {
                            candidate,
                            protected,
                            existing,
                            ..
                        } => {
                            SyncTaskResult::Registration(momiji_storage::sync::validate_sync_root(
                                &candidate, &protected, &existing,
                            ))
                        }
                        SyncTaskKind::DocumentPath {
                            path,
                            roots,
                            protected,
                        } => SyncTaskResult::Document(
                            momiji_storage::sync::resolve_document_membership(
                                &path, &roots, &protected,
                            ),
                        ),
                        SyncTaskKind::ConflictScan {
                            path,
                            roots,
                            protected,
                            root_id,
                            root_identity,
                        } => {
                            let result = match momiji_storage::sync::resolve_document_membership(
                                &path, &roots, &protected,
                            ) {
                                Ok(resolution) => match resolution.root {
                                    Some((id, identity))
                                        if id == root_id && identity == root_identity =>
                                    {
                                        let canonical = resolution.canonical;
                                        let directory = canonical.parent().map(Path::to_path_buf);
                                        let name = canonical
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or_default()
                                            .to_owned();
                                        match directory {
                                            Some(directory) => {
                                                momiji_storage::sync::scan_conflict_candidates(
                                                    &directory,
                                                    &name,
                                                    momiji_storage::sync::MAX_CONFLICT_CANDIDATES,
                                                )
                                                .map(Some)
                                                .map_err(|error| {
                                                    momiji_storage::sync::SyncRootError::Io(
                                                        error.to_string(),
                                                    )
                                                })
                                            }
                                            None => Ok(None),
                                        }
                                    }
                                    _ => Ok(None),
                                },
                                Err(error) => Err(error),
                            };
                            SyncTaskResult::Conflict(result)
                        }
                    }
                })
                .await;
            let _ = weak.update_in(cx, |shell, window, cx| {
                shell.complete_sync_task(
                    request_id,
                    generation,
                    protected_generation,
                    result,
                    window,
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    fn complete_sync_task(
        &mut self,
        request_id: u64,
        generation: u64,
        protected_generation: u64,
        result: SyncTaskResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::sync_runtime::{FinishOutcome, TaskSummary};
        let Some(FinishOutcome {
            request_id: finished_request_id,
            generation: finished_generation,
            protected_generation: finished_protected_generation,
            summary,
            next,
            timed_out,
            already_timed_out_by_timer,
            timeout_applied,
            superseded,
        }) = self.sync.finish(request_id)
        else {
            // Unknown or duplicate completion must not release another request.
            return;
        };
        // N-P8-2-R5-02: On EVERY early-discard path (generation mismatch, protection-generation
        // mismatch, or superseded request), ALWAYS drop request-owned payloads (`result` and
        // `summary`) strictly BEFORE calling `release_finished(request_id)`.
        if finished_generation != generation
            || finished_protected_generation != protected_generation
            || superseded
        {
            drop(result);
            drop(summary);
            self.sync.release_finished(request_id);
            if let Some(next) = next {
                self.spawn_sync_task(next, window, cx);
            }
            self.arm_sync_timer(window, cx);
            return;
        }
        let protection_current = self.sync.sync_available()
            && finished_protected_generation == self.sync.protected_generation();
        // Scoped block ensures `summary` and `result` are completely consumed and dropped
        // strictly BEFORE `self.sync.release_finished(request_id)` below (N-P8-2-R5-02).
        {
            match (summary, result) {
                (TaskSummary::RootValidation { root_id }, SyncTaskResult::Root(result)) => {
                    if !timed_out && protection_current {
                        self.sync.apply_root_result_checked(
                            root_id,
                            finished_generation,
                            finished_protected_generation,
                            result,
                        );
                    }
                }
                (
                    TaskSummary::RootRegistration {
                        display_name,
                        service,
                        ..
                    },
                    SyncTaskResult::Registration(result),
                ) => {
                    if !protection_current {
                        // Stale protection generation or sync unavailable: discard silently without
                        // persisting settings or overwriting newer notices (B-P8-2-R3-02 §5.2).
                    } else if timed_out {
                        if !already_timed_out_by_timer && timeout_applied {
                            self.notice = Some(SharedString::from(self.t(
                                "同期ルートの登録確認がタイムアウトしました",
                                "Sync-root registration timed out",
                            )));
                        }
                    } else if finished_generation != self.sync.root_generation() {
                        // Older root generation: discard without overwriting newer state.
                    } else {
                        match result {
                            Ok(validated) => {
                                if self
                                    .sync
                                    .add_validated(validated, &display_name, service)
                                    .is_some()
                                {
                                    self.save_user_settings_to_disk();
                                    self.notice = Some(SharedString::from(
                                        self.t("同期ルートを追加しました", "Sync root added"),
                                    ));
                                } else {
                                    self.notice = Some(SharedString::from(self.t(
                                        "同期ルートを追加できませんでした（上限・重複・予算）",
                                        "Could not add sync root (limit, duplicate, or budget)",
                                    )));
                                }
                            }
                            Err(error) => {
                                self.notice = Some(SharedString::from(error.message(
                                    self.language == crate::settings::Language::Japanese,
                                )));
                            }
                        }
                    }
                }
                (TaskSummary::DocumentPath { path }, SyncTaskResult::Document(result)) => {
                    if !timed_out && protection_current {
                        let _ = self.sync.apply_document_result_outcome(
                            path,
                            finished_request_id,
                            finished_generation,
                            finished_protected_generation,
                            result,
                        );
                    }
                }
                (TaskSummary::ConflictScan { path }, SyncTaskResult::Conflict(result)) => {
                    use crate::sync_runtime::SyncApplyOutcome;
                    if !protection_current {
                        // Stale protection generation: discard without mutating hints or notices.
                    } else if timed_out {
                        // B-P8-2-R3-03 §6.2: Timeout hint was ALREADY applied via the common checked
                        // path inside `expire_overdue_at` or `finish_at`. Never re-apply stale
                        // hints or overwrite newer notices on late completion.
                        if !already_timed_out_by_timer && timeout_applied {
                            self.notice = Some(SharedString::from(self.t(
                                "競合候補の探索がタイムアウトしました（候補の有無は未確定）",
                                "Conflict scan timed out (candidates undetermined)",
                            )));
                        }
                    } else {
                        match result {
                            Ok(Some(outcome))
                                if finished_generation == self.sync.root_generation() =>
                            {
                                let count = outcome.candidates.len();
                                let names: Vec<String> = outcome
                                    .candidates
                                    .iter()
                                    .take(3)
                                    .filter_map(|candidate| {
                                        candidate.file_name().and_then(|n| n.to_str())
                                    })
                                    .map(str::to_owned)
                                    .collect();
                                match self.sync.apply_conflict_result_outcome(
                                    path,
                                    outcome.candidates,
                                    outcome.truncated,
                                    finished_request_id,
                                    finished_generation,
                                    finished_protected_generation,
                                ) {
                                    SyncApplyOutcome::Applied => {
                                        self.notice = Some(SharedString::from(
                                            if count == 0 && outcome.truncated {
                                                self.t(
                                                    "競合候補の探索上限に到達しました（候補の有無は未確定）",
                                                    "Conflict scan limit reached (candidates undetermined)",
                                                )
                                                .to_owned()
                                            } else if count == 0 {
                                                self.t(
                                                    "競合コピー候補は見つかりませんでした",
                                                    "No conflict candidates found",
                                                )
                                                .to_owned()
                                            } else if outcome.truncated {
                                                format!(
                                                    "{} {} {}",
                                                    self.t(
                                                        "競合コピー候補:",
                                                        "Conflict candidates:"
                                                    ),
                                                    count,
                                                    self.t(
                                                        "（部分結果・探索上限に到達）",
                                                        "(partial; scan limit reached)"
                                                    )
                                                )
                                            } else {
                                                format!(
                                                    "{} {}: {}",
                                                    self.t(
                                                        "競合コピー候補:",
                                                        "Conflict candidates:"
                                                    ),
                                                    count,
                                                    names.join(", ")
                                                )
                                            },
                                        ));
                                    }
                                    // N-P8-2-R4-01: Report management-limit error ONLY on actual
                                    // `LimitExceeded`; NEVER overwrite notices on Superseded /
                                    // StaleGeneration / ProtectionUnavailable / InvalidInput.
                                    SyncApplyOutcome::LimitExceeded => {
                                        self.notice = Some(SharedString::from(self.t(
                                            "競合候補を保持できませんでした（管理上限）",
                                            "Conflict candidates could not be retained (limit)",
                                        )));
                                    }
                                    SyncApplyOutcome::Superseded
                                    | SyncApplyOutcome::StaleGeneration
                                    | SyncApplyOutcome::ProtectionUnavailable
                                    | SyncApplyOutcome::InvalidInput => {}
                                }
                            }
                            Ok(None) if finished_generation == self.sync.root_generation() => {
                                if self.sync.apply_conflict_result_outcome(
                                    path,
                                    Vec::new(),
                                    false,
                                    finished_request_id,
                                    finished_generation,
                                    finished_protected_generation,
                                ) == SyncApplyOutcome::Applied
                                {
                                    self.notice = Some(SharedString::from(self.t(
                                        "所属が変わったため競合候補の探索を中止しました（再確認してください）",
                                        "Document membership changed; conflict scan aborted",
                                    )));
                                }
                            }
                            Ok(_) => {}
                            Err(error) if finished_generation == self.sync.root_generation() => {
                                if self.sync.apply_conflict_result_outcome(
                                    path,
                                    Vec::new(),
                                    false,
                                    finished_request_id,
                                    finished_generation,
                                    finished_protected_generation,
                                ) == SyncApplyOutcome::Applied
                                {
                                    self.notice = Some(SharedString::from(format!(
                                        "{}: {error}",
                                        self.t(
                                            "競合候補の確認に失敗しました",
                                            "Failed to check conflict candidates"
                                        )
                                    )));
                                }
                            }
                            Err(_) => {}
                        }
                    }
                }
                _ => {}
            }
        }
        self.sync.release_finished(request_id);
        if let Some(next) = next {
            self.spawn_sync_task(next, window, cx);
        }
        self.arm_sync_timer(window, cx);
    }

    fn recheck_active_sync_root(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quitting {
            return;
        }
        let view = self.editor.read(cx).view;
        let path = self
            .editor
            .read(cx)
            .app
            .file_info(view)
            .ok()
            .and_then(|info| info.path);
        let Some(path) = path else {
            return;
        };
        let id = self
            .sync
            .document_location(&path)
            .filter(|location| !location.unavailable && !location.root_unavailable)
            .and_then(|location| location.root_id);
        let Some(id) = id else {
            return;
        };
        let Some(entry) = self.sync.root(id) else {
            return;
        };
        if matches!(
            entry.status,
            crate::sync_runtime::SyncRootStatus::Checking
                | crate::sync_runtime::SyncRootStatus::Queued
        ) {
            return;
        }
        if self.sync.recheck_due(id) {
            self.sync.invalidate(id);
            self.schedule_sync_check(id, window, cx);
        }
    }

    pub(super) fn recheck_sync_roots(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.refresh_sync_protection() || !self.sync_ready_or_notice(cx) {
            return;
        }
        self.sync.invalidate_all();
        self.sync.clear_conflict_hints();
        self.schedule_all_sync_checks(window, cx);
        self.notice = Some(SharedString::from(
            self.t("同期ルートを再確認しています", "Rechecking sync roots"),
        ));
        cx.notify();
        self.arm_sync_timer(window, cx);
    }

    pub(super) fn rename_sync_root(&mut self, id: u64, name: String, cx: &mut Context<Self>) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            self.notice = Some(SharedString::from(self.t(
                "同期ルート名を空にはできません",
                "Sync-root name cannot be empty",
            )));
        } else if self.sync.set_display_name(id, trimmed) {
            self.save_user_settings_to_disk();
        } else {
            self.notice = Some(SharedString::from(
                self.t("同期ルート名が長すぎます", "Sync-root name is too long"),
            ));
        }
        self.panels.sync_name_target = None;
        cx.notify();
    }

    pub(super) fn remove_sync_root(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.sync.remove(id) {
            self.save_user_settings_to_disk();
            cx.notify();
        }
    }

    pub(super) fn set_sync_root_enabled(
        &mut self,
        id: u64,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync.set_enabled(id, enabled);
        self.save_user_settings_to_disk();
        if enabled {
            self.schedule_sync_check(id, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn prompt_add_sync_root(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sync.can_add() {
            self.notice = Some(SharedString::from(self.t(
                "同期ルートの登録上限に達しました",
                "Sync-root limit reached",
            )));
            cx.notify();
            return;
        }
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(self.t("同期フォルダを選択", "Select Sync Folder").into()),
        });
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = weak.update_in(cx, |shell, window, cx| {
                    shell.add_sync_root_path(path, window, cx);
                });
            }
        })
        .detach();
    }

    /// Adds a sync root through the same validation path used by the folder
    /// picker. No file/folder is created, moved, uploaded or scanned here.
    pub(super) fn add_sync_root_path(
        &mut self,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.refresh_sync_protection() || !self.sync_ready_or_notice(cx) {
            return;
        }
        if !self.sync.can_add() {
            self.notice = Some(SharedString::from(self.t(
                "同期ルートの登録上限に達しました",
                "Sync-root limit reached",
            )));
            cx.notify();
            return;
        }
        match self.sync.submit_root_registration(
            &path,
            None,
            momiji_storage::sync::SyncService::Other,
        ) {
            crate::sync_runtime::SubmitOutcome::Started(start) => {
                self.spawn_sync_task(start, window, cx);
            }
            crate::sync_runtime::SubmitOutcome::Queued => {}
            crate::sync_runtime::SubmitOutcome::Full => {
                self.notice = Some(SharedString::from(self.t(
                    "同期確認の上限に達したため登録できません",
                    "Sync limit reached; registration refused",
                )));
                cx.notify();
            }
        }
        self.arm_sync_timer(window, cx);
    }

    pub(super) fn open_sync_folder(&mut self, cx: &mut Context<Self>) {
        let path = self
            .editor
            .read(cx)
            .app
            .file_info(self.editor.read(cx).view)
            .ok()
            .and_then(|info| info.path);
        let root = path
            .as_deref()
            .and_then(|path| self.sync.document_location(path))
            .filter(|location| !location.unavailable && !location.root_unavailable)
            .and_then(|location| location.root_id)
            .and_then(|id| self.sync.root(id))
            .or_else(|| self.sync.roots().iter().find(|entry| entry.root.enabled));
        if let Some(root) = root {
            if cfg!(windows) {
                cx.open_with_system(&root.root.path);
            } else {
                cx.open_url(&sync_file_url(&root.root.path));
            }
        } else {
            self.notice = Some(SharedString::from(
                self.t("同期ルートが設定されていません", "No sync root configured"),
            ));
            cx.notify();
        }
    }

    pub(super) fn check_conflict_candidates(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = self.editor.read(cx).view;
        let path = self
            .editor
            .read(cx)
            .app
            .file_info(view)
            .ok()
            .and_then(|info| info.path);
        let Some(path) = path else {
            self.notice = Some(SharedString::from(self.t(
                "保存済みファイルではありません",
                "The document is not a saved file",
            )));
            cx.notify();
            return;
        };
        if !self.refresh_sync_protection() || !self.sync_ready_or_notice(cx) {
            return;
        }
        let Some(location) = self.sync.document_location(&path) else {
            self.ensure_active_sync_document(window, cx);
            self.ensure_active_mount_check(window, cx);
            self.notice = Some(SharedString::from(self.t(
                "同期所属を確認しています。完了後に再実行してください",
                "Document membership is being checked; try again",
            )));
            cx.notify();
            return;
        };
        if location.unavailable || location.root_unavailable {
            self.notice = Some(SharedString::from(self.t(
                "同期所属を確認できないため競合候補を探索しません",
                "Conflict scan skipped because membership is unavailable",
            )));
            cx.notify();
            return;
        }
        let Some(root_id) = location.root_id else {
            self.notice = Some(SharedString::from(self.t(
                "同期管理外の文書です",
                "The document is outside sync management",
            )));
            cx.notify();
            return;
        };
        let Some(identity) = location.root_identity else {
            self.notice = Some(SharedString::from(self.t(
                "同期所属を確認できないため競合候補を探索しません",
                "Conflict scan skipped because membership is unavailable",
            )));
            cx.notify();
            return;
        };
        if !self
            .sync
            .root(root_id)
            .is_some_and(|entry| entry.root.enabled && entry.root.identity == identity)
        {
            self.notice = Some(SharedString::from(self.t(
                "同期ルートが変化したため所属を再確認してください",
                "Sync root changed; recheck document membership",
            )));
            cx.notify();
            return;
        }
        match self.sync.submit_conflict_scan(&path) {
            crate::sync_runtime::SubmitOutcome::Started(start) => {
                self.spawn_sync_task(start, window, cx);
            }
            crate::sync_runtime::SubmitOutcome::Queued => {}
            crate::sync_runtime::SubmitOutcome::Full => {
                self.notice = Some(SharedString::from(self.t(
                    "競合候補探索の上限に達しました",
                    "Conflict scan limit reached",
                )));
                cx.notify();
            }
        }
        self.arm_sync_timer(window, cx);
    }

    fn sync_status(&self, cx: &gpui::App) -> Option<(SharedString, Hsla)> {
        if !self.sync.has_roots() {
            return None;
        }
        if !self.sync.sync_available() {
            return Some((
                SharedString::from(self.t(
                    "同期: 利用不可（私有領域保護）",
                    "Sync: unavailable (private-path protection)",
                )),
                self.sync_palette().tokens.warning,
            ));
        }
        let editor = self.editor.read(cx);
        let view = editor.view;
        let state = editor.app.view_state(view).ok();
        let path = editor.app.file_info(view).ok().and_then(|info| info.path);
        let external = self
            .phase7
            .external_conflict
            .as_ref()
            .is_some_and(|conflict| conflict.view == view);
        let conflict = path
            .as_deref()
            .and_then(|path| self.sync.conflict_hint(path))
            .is_some();
        let save_uncertain = state
            .as_ref()
            .is_some_and(|state| matches!(state.save, SaveStatus::Uncertain));
        let dirty = state.as_ref().is_some_and(|state| state.dirty);
        let file_unavailable = path
            .as_deref()
            .and_then(|path| self.sync.document_location(path))
            .is_some_and(|location| location.unavailable);
        let display = self.sync.display_state(
            path.as_deref(),
            crate::sync_runtime::SyncDocConditions {
                dirty,
                save_uncertain,
                external_modified: external,
                conflict_candidate: conflict,
                file_unavailable,
                loading: state.is_none(),
            },
        );
        let japanese = self.language == crate::settings::Language::Japanese;
        let label = if display == momiji_storage::sync::SyncDisplayState::NotManaged {
            if self.sync.invalid_count() > 0 {
                if japanese {
                    "同期: ルート要確認"
                } else {
                    "Sync: root needs attention"
                }
            } else {
                return None;
            }
        } else {
            display.label(japanese)
        };
        if label.is_empty() {
            return None;
        }
        let warning = matches!(
            display,
            momiji_storage::sync::SyncDisplayState::ExternalModified
                | momiji_storage::sync::SyncDisplayState::ConflictCandidate
                | momiji_storage::sync::SyncDisplayState::ManagedSaveUncertain
                | momiji_storage::sync::SyncDisplayState::RootUnavailable
                | momiji_storage::sync::SyncDisplayState::FileUnavailable
        );
        let palette = self.sync_palette();
        let color = if warning {
            palette.tokens.warning
        } else {
            palette.secondary
        };
        Some((SharedString::from(label), color))
    }

    fn sync_palette(&self) -> Palette {
        Palette::from_tokens(theme::active())
    }

    pub(super) fn ensure_active_mount_check(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (path, baseline) = {
            let editor = self.editor.read(cx);
            let view = editor.view;
            let path = editor.app.file_info(view).ok().and_then(|info| info.path);
            let baseline = editor.app.document_mount_identity(view).ok().flatten();
            (path, baseline)
        };
        let Some(path) = path else {
            return;
        };
        // Never let an automatic focus recheck overwrite an unresolved `SaveUncertain` warning;
        // explicit user recheck (`force_recheck == true`), Save As, or reload resolves it.
        if matches!(
            self.mount_runtime.status_for(&path),
            Some(crate::mount_runtime::MountDocStatus::SaveUncertain)
        ) {
            return;
        }
        let needs_check = self
            .mount_runtime
            .status_for(&path)
            .is_some_and(|st| st.is_network_or_attention())
            || baseline.as_ref().is_some_and(|m| !m.is_local());
        if !needs_check
            || self.mount_runtime.is_recently_verified_network(
                &path,
                std::time::Instant::now(),
                std::time::Duration::from_secs(
                    crate::sync_runtime::SYNC_FOCUS_RECHECK_COOLDOWN_SECS,
                ),
            )
        {
            return;
        }
        self.request_mount_probe(path, baseline, false, window, cx);
    }

    pub(super) fn request_mount_probe(
        &mut self,
        path: std::path::PathBuf,
        expected_baseline: Option<momiji_storage::MountIdentity>,
        force_recheck: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = std::time::Instant::now();
        match self
            .mount_runtime
            .submit_probe(path, expected_baseline, force_recheck, now)
        {
            crate::mount_runtime::MountSubmitOutcome::Started(task) => {
                self.spawn_mount_task(task, window, cx);
                self.arm_mount_timer(window, cx);
                cx.notify();
            }
            crate::mount_runtime::MountSubmitOutcome::Queued { .. } => {
                self.arm_mount_timer(window, cx);
                cx.notify();
            }
            crate::mount_runtime::MountSubmitOutcome::Deduplicated => {}
            crate::mount_runtime::MountSubmitOutcome::RejectedLimit
            | crate::mount_runtime::MountSubmitOutcome::RejectedPathTooLong => {
                self.notice = Some(
                    self.t(
                        "ネットワーク状態確認の上限に達しています（既存の処理完了をお待ちください）",
                        "Network mount check limit reached; wait for in-flight checks to finish",
                    )
                    .into(),
                );
                cx.notify();
            }
        }
    }

    fn spawn_mount_task(
        &mut self,
        task: crate::mount_runtime::MountProbeTask,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request_id = task.request_id;
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg
                .spawn(async move {
                    crate::mount_runtime::MountProbeResult::execute(
                        &task,
                        &crate::mount_runtime::AppMountProbe,
                    )
                })
                .await;
            let _ = weak.update_in(cx, |shell, window, cx| {
                shell.complete_mount_task(request_id, result, window, cx);
            });
        })
        .detach();
    }

    pub(super) fn complete_mount_task(
        &mut self,
        request_id: u64,
        result: crate::mount_runtime::MountProbeResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = std::time::Instant::now();
        let outcome = self.mount_runtime.finish_at(request_id, &result, now);
        // Drop owned background result strictly BEFORE releasing reservation (Phase 8-2 invariant).
        drop(result);
        self.mount_runtime.release_finished(request_id);

        let Some(outcome) = outcome else {
            return;
        };
        let japanese = self.language == crate::settings::Language::Japanese;
        let _ = self.mount_runtime.take_timeout_events();
        if matches!(
            outcome.apply_outcome,
            crate::mount_runtime::MountApplyOutcome::Applied
                | crate::mount_runtime::MountApplyOutcome::TimedOut
        ) && let Some(ref status) = outcome.new_status
            && let Some(msg) =
                crate::mount_runtime::MountRuntime::format_notice_for_status(status, japanese)
        {
            self.notice = Some(SharedString::from(msg));
        }
        if let Some(next_task) = outcome.next_task {
            self.spawn_mount_task(next_task, window, cx);
        }
        self.arm_mount_timer(window, cx);
        cx.notify();
    }

    fn arm_mount_timer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mount_timer_running {
            return;
        }
        let Some(deadline) = self.mount_runtime.next_deadline() else {
            return;
        };
        let delay = deadline
            .saturating_duration_since(std::time::Instant::now())
            .max(std::time::Duration::from_millis(20));
        self.mount_timer_running = true;
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            bg.timer(delay).await;
            let _ = weak.update_in(cx, |shell, window, cx| {
                shell.mount_timer_running = false;
                let now = std::time::Instant::now();
                let changed = shell.mount_runtime.expire_overdue_at(now);
                let timeouts = shell.mount_runtime.take_timeout_events();
                if timeouts > 0 {
                    let japanese = shell.language == crate::settings::Language::Japanese;
                    if let Some(msg) = crate::mount_runtime::MountRuntime::format_notice_for_status(
                        &crate::mount_runtime::MountDocStatus::TimedOut,
                        japanese,
                    ) {
                        shell.notice = Some(SharedString::from(msg));
                    }
                }
                if changed || timeouts > 0 {
                    cx.notify();
                }
                shell.arm_mount_timer(window, cx);
            });
        })
        .detach();
    }

    fn mount_status(&self, cx: &gpui::App) -> Option<(SharedString, Hsla)> {
        let editor = self.editor.read(cx);
        let view = editor.view;
        let path = editor.app.file_info(view).ok().and_then(|info| info.path)?;
        let save_uncertain = editor
            .app
            .view_state(view)
            .ok()
            .is_some_and(|st| matches!(st.save, SaveStatus::Uncertain));
        let japanese = self.language == crate::settings::Language::Japanese;
        let status = if save_uncertain {
            match self.mount_runtime.status_for(&path) {
                Some(s) if s.is_network_or_attention() => {
                    Some(crate::mount_runtime::MountDocStatus::SaveUncertain)
                }
                _ => None,
            }
        } else {
            self.mount_runtime.status_for(&path).cloned()
        }?;
        let label = status.label(japanese)?;
        let warning = matches!(
            status,
            crate::mount_runtime::MountDocStatus::Unavailable { .. }
                | crate::mount_runtime::MountDocStatus::TimedOut
                | crate::mount_runtime::MountDocStatus::MountChanged { .. }
                | crate::mount_runtime::MountDocStatus::SaveUncertain
                | crate::mount_runtime::MountDocStatus::Unknown
        );
        let palette = self.sync_palette();
        let color = if warning {
            palette.tokens.warning
        } else {
            palette.secondary
        };
        Some((SharedString::from(label), color))
    }

    fn activate_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_internal(index, true, window, cx);
    }

    /// Phase 8-11-1: `switch_view` focuses the editor, but some tabs do not draw it. The focus
    /// goes to what the tab does draw, so its menus and keys keep working.
    pub(super) fn focus_drawn_surface(&self, window: &mut Window, cx: &Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        // The editable side of a comparison is the editor itself (it takes the focus); a
        // read-only side and a large comparison draw no editor.
        let read_only_comparison = tab.diff_tab.is_some_and(|id| {
            self.diff_tabs.get(&id).is_none_or(|dt| {
                dt.side_view(dt.active_pane).is_none()
                    || dt.side_read_only(dt.active_pane, &self.editor.read(cx).app)
            })
        });
        if tab.large_file.is_some()
            || tab.lazy_large_file.is_some()
            || tab.folder_compare_tab.is_some()
            || read_only_comparison
        {
            self.shell_focus.focus(window);
        } else if tab.diff_tab.is_none()
            && self.active_view_mode() == outline_panel::TabViewMode::MarkdownPreview
        {
            self.markdown_cfg.preview_focus.focus(window);
        }
    }

    fn activate_tab_internal(
        &mut self,
        index: usize,
        from_user: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Source review L7: a restore slot was removed and the render that re-shows the tab has
        // not run yet. The outline pane still holds the removed tab's state: park `active` so
        // the stash below does not write it into the tab that took its place.
        let parked = std::mem::take(&mut self.reactivate_after_slot_removal);
        if parked {
            self.active = usize::MAX;
        }
        if let Some(tab) = self.tabs.get(index) {
            let switched = self.editor.update(cx, |editor, cx| {
                if index != self.active {
                    editor.clear_comparison_frames();
                }
                editor.switch_view(tab.view, window, cx)
            });
            if switched.is_ok() {
                if from_user && self.phase7.restoring_active_slot.is_some() {
                    self.phase7.user_switched_tab_during_restore = true;
                }
                // Phase 8-9-2-R1 (P892-IA-01, IA-02): a drag or a pane resize of the tab being
                // left ends here; what the drag opened closes before the tab's state is stored.
                if self.outline.dragging_id.is_some() || self.outline.press.is_some() {
                    self.cancel_outline_drag(cx);
                }
                self.outline_resize_end(cx);
                self.stash_active_tab_outline_state();
                self.active = index;
                self.notice = None;
                // Phase 8-8-3: a notice meant for the tab being opened (e.g. "folders were not
                // opened" after a mixed drop) survives that tab's activation once.
                if let Some((n, at)) = self.notice_after_open.take()
                    && at.elapsed() < std::time::Duration::from_secs(10)
                {
                    self.notice = Some(n);
                }
                self.panels.locked_selection_scope = None;
                self.invalidate_for_tab_or_edit(window, cx);
                self.restore_active_tab_outline_state();
                if self.active_view_mode() == outline_panel::TabViewMode::Outline {
                    self.schedule_outline_reparse(window, cx);
                }
                if self
                    .tabs
                    .get(index)
                    .is_some_and(|t| t.lazy_large_file.is_some() && t.large_file.is_none())
                {
                    self.materialize_lazy_large_file_tab(index, window, cx);
                }
                self.sync_editor_focus_range(cx);
                if let Some(diff_id) = self.tabs.get(index).and_then(|t| t.diff_tab) {
                    self.sync_diff_direct_edit_target(diff_id, window, cx);
                    self.activate_large_diff_if_needed(diff_id, window, cx);
                }
                // Phase 8-9-1-R1 (P891-IA-04): bounds the parse results of hidden previews.
                self.update_hidden_previews(cx);
                self.apply_style(window, cx);
                // Phase 8-9-2 (R1-IA-04): a tab switch shows the tab where it was left. The
                // focus range and style applied above may ask for a caret reveal, which would
                // scroll a view whose caret is off screen; explicit moves still reveal.
                self.editor.update(cx, |editor, _| editor.clear_reveal());
                self.external_tab_shown(window, cx);
                self.toolbar_overflow_open = false;
                self.focus_drawn_surface(window, cx);
                cx.notify();
            }
        }
        // Never leave `active` parked (above, or by the caller) when the switch failed; a
        // failed switch keeps the render-time re-show pending (cycle 2 LOW-3).
        if self.active == usize::MAX && !self.tabs.is_empty() {
            self.active = index.min(self.tabs.len() - 1);
            if parked {
                self.reactivate_after_slot_removal = true;
            }
        }
    }

    fn add_document(
        &mut self,
        label: SharedString,
        contents: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = self.editor.update(cx, |editor, _| {
            let document = editor.app.create_document(contents)?;
            editor.app.add_view(document, Mode::Text)
        });
        match view {
            Ok(view) => {
                self.tabs.push(Tab::new(view, label));
                self.activate_tab(self.tabs.len() - 1, window, cx);
            }
            Err(error) => self.report(error, cx),
        }
    }

    fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.isolated {
            self.add_document(self.t("無題", "Untitled").into(), "", window, cx);
        }
    }

    fn report(&mut self, error: AppError, cx: &mut Context<Self>) {
        self.notice = Some(files::describe_error(&error, self.language).into());
        cx.notify();
    }

    fn route(&mut self, action: EditorAction, window: &mut Window, cx: &mut Context<Self>) {
        // Phase 8-8-4 §0.4: no editor action during IME composition (it would first commit the
        // composing text), and no change to a read-only or placeholder view.
        self.clear_chord_cmd_k();
        self.editor_menu = None;
        if self.any_ime_composing(cx) {
            self.notice = Some(
                self.t(
                    "日本語入力の変換中は実行できません（確定または取り消してから実行してください）",
                    "Not available while text is being composed (commit or cancel it first)",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let changes = matches!(
            action,
            EditorAction::Cut
                | EditorAction::CutLines
                | EditorAction::Paste
                | EditorAction::DeleteForward
                | EditorAction::Undo
                | EditorAction::Redo
        );
        if changes
            && (self.active_diff_tab_id().is_none() || self.startup_open.is_some())
            && let Some(Some(reason)) = self.edit_refusal(window, cx)
        {
            self.notice = Some(reason.into());
            cx.notify();
            return;
        }
        // A-3-R1 §6.1: When a comparison tab is active, guarantee that editing/Undo/Redo
        // routes strictly to the active editable pane's ViewId, and NEVER mutates the
        // opposite document when a read-only pane is selected.
        if let Some(diff_id) = self.active_diff_tab_id() {
            let (target_view, ro) = {
                let app = &self.editor.read(cx).app;
                match self.diff_tabs.get(&diff_id) {
                    Some(dt) => (
                        dt.side_view(dt.active_pane),
                        dt.side_read_only(dt.active_pane, app),
                    ),
                    None => (None, true),
                }
            };
            if ro || target_view.is_none() {
                if matches!(action, EditorAction::Copy)
                    && self.large_diff_tabs.contains_key(&diff_id)
                {
                    self.copy_large_diff_selection(diff_id, cx);
                    return;
                }
                // Copy and line copy read only (source review L5: the same for both).
                if !matches!(action, EditorAction::Copy | EditorAction::CopyLines)
                    || self.large_diff_tabs.contains_key(&diff_id)
                {
                    self.notice = Some(
                        self.t(
                            "選択中の比較ペインは読み取り専用のため編集できません",
                            "Selected comparison pane is read-only",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
            } else if let Some(view) = target_view {
                self.editor.update(cx, |editor, cx| {
                    let _ = editor.switch_view(view, window, cx);
                    editor.action(action, window, cx);
                });
                return;
            }
        }
        self.editor
            .update(cx, |editor, cx| editor.action(action, window, cx));
    }

    pub(super) fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting {
            return;
        }
        let Some(tab) = self.tabs.get(index).cloned() else {
            return;
        };
        // B-A3-01: Comparison tabs enforce full unsaved-document protection across BOTH sides.
        if let Some(diff_id) = tab.diff_tab {
            self.close_diff_tab_protected(index, diff_id, window, cx);
            return;
        }
        if let Some(folder_id) = tab.folder_compare_tab {
            // Phase 8-11-1-R1: closing shows a document again, which would drop the text being
            // composed in it.
            if self.any_ime_composing(cx) {
                self.notice = Some(
                    self.t(
                        "IME 未確定入力中のためタブを閉じられません",
                        "Cannot close tab while IME composition is active",
                    )
                    .into(),
                );
                cx.notify();
                return;
            }
            self.close_folder_compare_tab(index, folder_id, window, cx);
            return;
        }
        // B-A3-01: Normal tabs also check document reference counts so closing a tab whose
        // Document is still live in a comparison tab does not destroy the shared Document,
        // while closing the LAST reference to a dirty/saving/IME-active Document protects it.
        match self.check_views_close_protection(&[(tab.view, tab.label.clone())], cx) {
            diff_panel::CloseProtectionCheck::SafeToProceed => {
                self.remove_tab(index, window, cx);
            }
            diff_panel::CloseProtectionCheck::BlockedSaveInProgress => {
                self.report(AppError::SaveInProgress, cx);
            }
            diff_panel::CloseProtectionCheck::BlockedImeComposing => {
                self.notice = Some(
                    self.t(
                        "IME 未確定入力中のためタブを閉じられません",
                        "Cannot close tab while IME composition is active",
                    )
                    .into(),
                );
                cx.notify();
            }
            diff_panel::CloseProtectionCheck::BlockedInvalidState(msg) => {
                self.notice = Some(SharedString::from(msg));
                cx.notify();
            }
            diff_panel::CloseProtectionCheck::NeedsConfirmation(endangered) => {
                // Phase 8-8-3: Save and Close / Don't Save / Cancel (formerly Cancel / Discard
                // only). Saving closes the tab only after the save is confirmed; Don't Save
                // re-verifies the approved document and revision before closing.
                self.confirm_close_with_unsaved(vec![tab.id], endangered, window, cx);
            }
        }
    }

    fn remove_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_markdown_parse_for_tab(index, cx);
        let mut tab = self.tabs.remove(index);
        if let Some(lf) = tab.large_file.as_mut() {
            lf.cancel_workers_and_clear_cache();
        }
        if let Some(diff_id) = tab.diff_tab
            && self.large_diff_tabs.remove(&diff_id).is_none()
        {
            self.cleanup_diff_tab_on_remove(diff_id, cx);
        } else {
            self.ai.controller.on_tab_closed(
                crate::ai_runtime::AiProcessRuntime::global(),
                tab.view.as_u64(),
            );
            self.invalidate_pending_save_as_for_view(tab.view);
            self.phase7.external_watchers.remove(&tab.view);
            self.editor
                .update(cx, |editor, _| editor.close_view(tab.view));
        }
        if self.tabs.is_empty() {
            self.new_tab(window, cx);
            return;
        }
        let active = if index < self.active {
            self.active - 1
        } else {
            self.active.min(self.tabs.len() - 1)
        };
        self.activate_tab(active, window, cx);
    }

    fn cleanup_all_diff_resources_for_exit(&mut self) {
        self.diff_loader.close_nonblocking();
        self.pending_diff_loads.clear();
        self.pending_diff_pairs.clear();
        self.large_diff_tabs.clear();
        for dt in self.diff_tabs.values_mut() {
            dt.clear_display_index();
            dt.session.close_nonblocking();
        }
    }

    fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting {
            return;
        }
        // Phase 10-4: text still held for a file that is opening counts as unsaved.
        if !self.editor.read(cx).composing() {
            self.enter_held_input(window, cx);
        }
        // Phase 8-8-6 (F-5): a running bulk edit is cancelled and never applied on quit; the
        // background work stops at its next check, so the exit contract is unaffected.
        self.editor.update(cx, |ed, cx| {
            ed.cancel_bulk_edit(cx);
        });
        // B-A3-01: Inspect EVERY live view across all normal tabs AND BOTH sides of every
        // comparison tab (never relying only on `tab.view` anchor views).
        // R5 R4-02 quit contract: in-progress/uncertain saves are confirmed-and-cancelled
        // (below), never a hard block that traps the user until a stalled NAS recovers.
        match self.check_views_quit_protection(cx) {
            diff_panel::CloseProtectionCheck::BlockedSaveInProgress => {
                self.report(AppError::SaveInProgress, cx);
            }
            diff_panel::CloseProtectionCheck::BlockedImeComposing => {
                self.notice = Some(
                    self.t(
                        "IME 未確定入力中のため終了できません",
                        "Cannot quit while IME composition is active",
                    )
                    .into(),
                );
                cx.notify();
            }
            diff_panel::CloseProtectionCheck::BlockedInvalidState(msg) => {
                self.notice = Some(SharedString::from(msg));
                cx.notify();
            }
            diff_panel::CloseProtectionCheck::SafeToProceed => {
                // Clean quit: stalled mount/sidecar/sync workers are cancelled (flags only,
                // never joined) so a dead NAS cannot block exit; their leases die with the
                // process and any journaled work is re-judged from recovery data on restart.
                self.quitting = true;
                for control in &self.in_flight_publish_controls {
                    let _ = control.cancel_before_publish();
                }
                self.stop_lan_sharing(cx);
                self.ai.prep_task = None;
                self.ai.models_task = None;
                self.ai.chat_task = None;
                self.ai
                    .controller
                    .on_window_closed(crate::ai_runtime::AiProcessRuntime::global());
                self.sync.cancel_all();
                self.mount_runtime.invalidate_all();
                self.sidecar_io.cancel_all();
                self.network_body_io.cancel_all();
                if let Err(error) = self.persist_recovery_for_quit(window, cx) {
                    self.quitting = false;
                    self.notice = Some(
                        format!(
                            "{}: {error}",
                            self.t(
                                "終了前の復旧情報の保存に失敗したため終了しませんでした",
                                "Failed to preserve recovery information before quitting; not quitting",
                            )
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                self.save_user_settings_to_disk();
                // All document content is already on disk on this path; a session-store
                // failure must not trap the user in a clean quit.
                let _ = self.persist_phase7_session(true, window, cx);
                self.prepare_markdown_for_app_exit(cx);
                self.cleanup_all_diff_resources_for_exit();
                window.remove_window();
            }
            diff_panel::CloseProtectionCheck::NeedsConfirmation(endangered) => {
                if self.isolated {
                    self.finish_quit_with_answer(Some(1), endangered, window, cx);
                    return;
                }
                let has_inflight_or_uncertain = {
                    let app = &self.editor.read(cx).app;
                    self.all_live_views_with_labels().iter().any(|(v, _)| {
                        app.view_state(*v).is_ok_and(|state| {
                            matches!(state.save, SaveStatus::InProgress | SaveStatus::Uncertain)
                        })
                    })
                };
                self.prompting = true;
                #[cfg(feature = "gui-test")]
                if let Some(answer) = quit_prompt_answer() {
                    self.prompting = false;
                    self.finish_quit_with_answer(Some(answer), endangered, window, cx);
                    return;
                }
                let answer = window.prompt(
                    PromptLevel::Warning,
                    self.t(
                        "未保存の文書があります",
                        "Some documents have unsaved changes",
                    ),
                    Some(if has_inflight_or_uncertain {
                        self.t(
                            "実行中または結果不確定の保存があります。終了すると、公開前の保存は中止され、公開開始済みの保存は不確定として扱われ（成功とは扱いません）、復旧情報から再判定されます。未保存の変更は復旧用に保全されます。",
                            "A save is running or its outcome is uncertain. Quitting cancels it before publication where still possible; a started publication is treated as uncertain (never as saved) and re-judged from recovery data. Unsaved changes are preserved as recovery drafts.",
                        )
                    } else {
                        // Phase 8-11-1: what the quit really does. The changes are not
                        // written to the files; they are kept as recovery drafts and offered
                        // at the next start (`persist_recovery_for_quit`).
                        self.t(
                            "未保存の変更はファイルに保存されません。変更は復旧用に保管され、次回の起動時に復旧候補として表示されます。",
                            "The unsaved changes are not saved to the files. They are kept for recovery and offered at the next start.",
                        )
                    }),
                    &[
                        self.t("キャンセル", "Cancel"),
                        self.t("保存せずに終了", "Quit Without Saving"),
                    ],
                    cx,
                );
                cx.spawn_in(window, async move |weak, cx| {
                    let response = answer.await.ok();
                    let _ = weak.update_in(cx, |shell, window, cx| {
                        shell.prompting = false;
                        shell.finish_quit_with_answer(response, endangered, window, cx);
                    });
                })
                .detach();
            }
        }
    }

    /// Applies the answer of the real quit confirmation (Cancel or Quit Without Saving). Used by the
    /// production prompt future and, under `gui-test`, by the deterministic answer hook.
    fn finish_quit_with_answer(
        &mut self,
        response: Option<usize>,
        endangered: Vec<diff_panel::EndangeredDoc>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if response != Some(1) {
            // User cancelled: documents, edits, save state and workers are all preserved.
            return;
        }
        // R5 R4-02: quit-specific re-verification allows InProgress/Uncertain (handled below)
        // but still aborts if a confirmed document changed revision during the prompt.
        if let Err(msg) = self.reverify_endangered_docs_for_quit(&endangered, cx) {
            self.notice = Some(SharedString::from(msg));
            cx.notify();
            return;
        }
        // R2-01: from here on no new file I/O is started (reset if the quit is refused).
        self.quitting = true;
        // 1. Preserve recovery information BEFORE cancelling anything or exiting. If this
        //    fails, refuse to quit: never fake a successful safe exit on data loss.
        if let Err(error) = self.persist_recovery_for_quit(window, cx) {
            self.quitting = false;
            self.notice = Some(
                format!(
                    "{}: {error}",
                    self.t(
                        "終了前の復旧情報の保存に失敗したため終了しませんでした（未保存の変更は保持されています。ローカルへの別名保存などが安全な選択肢です）",
                        "Failed to preserve recovery information before quitting; not quitting (unsaved changes are preserved; Save As to a local folder is a safe option)",
                    )
                )
                .into(),
            );
            cx.notify();
            return;
        }
        // 2. Cancel-before-publish (CAS) for every in-flight body save that has not started
        //    publication, then flag all runtimes. A save that already crossed the publication
        //    boundary stays Uncertain with its PendingCommit journal intact for restart
        //    re-judgment; an issued OS syscall is never claimed undone. Workers are never
        //    joined here, so stalled workers cannot block this exit.
        for control in &self.in_flight_publish_controls {
            let _ = control.cancel_before_publish();
        }
        self.stop_lan_sharing(cx);
        self.ai.prep_task = None;
        self.ai.models_task = None;
        self.ai.chat_task = None;
        self.ai
            .controller
            .on_window_closed(crate::ai_runtime::AiProcessRuntime::global());
        self.sync.cancel_all();
        self.mount_runtime.invalidate_all();
        self.sidecar_io.cancel_all();
        self.network_body_io.cancel_all();
        self.save_user_settings_to_disk();
        // 3. Session persistence must succeed for an endangered quit (recovery drafts above
        //    already remain valid if we refuse here).
        if !self.persist_phase7_session(true, window, cx) {
            self.quitting = false;
            self.notice = Some(
                self.t(
                    "終了前のセッション保存に失敗したため終了しませんでした（未保存の変更は保持されています）",
                    "Failed to save the session before quitting; not quitting (unsaved changes are preserved)",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.prepare_markdown_for_app_exit(cx);
        self.cleanup_all_diff_resources_for_exit();
        window.remove_window();
    }
}

impl App {
    fn close_native_view(&mut self, view: ViewId) {
        let _ = self.ime_cancel(view);
        if self.focus == Some(view) {
            self.focus = None;
        }
        if let Some(removed) = self.views.remove(&view)
            && !self
                .views
                .values()
                .any(|other| other.document == removed.document)
        {
            self.documents.remove(&removed.document);
        }
    }
}

#[derive(Clone, Copy)]
struct Palette {
    paper: Hsla,
    chrome: Hsla,
    gutter: Hsla,
    border: Hsla,
    text: Hsla,
    secondary: Hsla,
    accent: Hsla,
    selected: Hsla,
    tokens: theme::ThemeTokens,
}

impl Palette {
    fn from_tokens(tokens: theme::ThemeTokens) -> Self {
        Self {
            paper: tokens.paper,
            chrome: tokens.chrome,
            gutter: tokens.gutter,
            border: tokens.border,
            text: tokens.text,
            secondary: tokens.secondary,
            accent: tokens.accent,
            selected: tokens.selected,
            tokens,
        }
    }
}

/// The brand mark is embedded so the binary always renders it, even when the
/// app bundle is moved or the checkout is not present at runtime.
pub(super) struct MomijiAssets;

/// Phase 8-11-1: the embedded toolbar icons (`assets/icons/toolbar/`, drawn for Momiji,
/// Apache-2.0). Only these exact names are served.
pub(super) fn embedded_asset(path: &str) -> Option<&'static [u8]> {
    let bytes: &'static [u8] = match path {
        "toolbar/new.svg" => include_bytes!("../../../../assets/icons/toolbar/new.svg"),
        "toolbar/open.svg" => include_bytes!("../../../../assets/icons/toolbar/open.svg"),
        "toolbar/save.svg" => include_bytes!("../../../../assets/icons/toolbar/save.svg"),
        "toolbar/save_as.svg" => include_bytes!("../../../../assets/icons/toolbar/save_as.svg"),
        "toolbar/save_all.svg" => include_bytes!("../../../../assets/icons/toolbar/save_all.svg"),
        "toolbar/undo.svg" => include_bytes!("../../../../assets/icons/toolbar/undo.svg"),
        "toolbar/redo.svg" => include_bytes!("../../../../assets/icons/toolbar/redo.svg"),
        "toolbar/cut.svg" => include_bytes!("../../../../assets/icons/toolbar/cut.svg"),
        "toolbar/copy.svg" => include_bytes!("../../../../assets/icons/toolbar/copy.svg"),
        "toolbar/paste.svg" => include_bytes!("../../../../assets/icons/toolbar/paste.svg"),
        "toolbar/find.svg" => include_bytes!("../../../../assets/icons/toolbar/find.svg"),
        "toolbar/replace.svg" => include_bytes!("../../../../assets/icons/toolbar/replace.svg"),
        "toolbar/grep.svg" => include_bytes!("../../../../assets/icons/toolbar/grep.svg"),
        "toolbar/vi.svg" => include_bytes!("../../../../assets/icons/toolbar/vi.svg"),
        "toolbar/mode_text.svg" => include_bytes!("../../../../assets/icons/toolbar/mode_text.svg"),
        "toolbar/mode_outline.svg" => {
            include_bytes!("../../../../assets/icons/toolbar/mode_outline.svg")
        }
        "toolbar/md_edit.svg" => include_bytes!("../../../../assets/icons/toolbar/md_edit.svg"),
        "toolbar/md_bold.svg" => include_bytes!("../../../../assets/icons/toolbar/md_bold.svg"),
        "toolbar/md_italic.svg" => include_bytes!("../../../../assets/icons/toolbar/md_italic.svg"),
        "toolbar/md_code.svg" => include_bytes!("../../../../assets/icons/toolbar/md_code.svg"),
        "toolbar/ol_add.svg" => include_bytes!("../../../../assets/icons/toolbar/ol_add.svg"),
        "toolbar/ol_add_child.svg" => {
            include_bytes!("../../../../assets/icons/toolbar/ol_add_child.svg")
        }
        "toolbar/ol_up.svg" => include_bytes!("../../../../assets/icons/toolbar/ol_up.svg"),
        "toolbar/ol_down.svg" => include_bytes!("../../../../assets/icons/toolbar/ol_down.svg"),
        "toolbar/ol_promote.svg" => {
            include_bytes!("../../../../assets/icons/toolbar/ol_promote.svg")
        }
        "toolbar/ol_demote.svg" => include_bytes!("../../../../assets/icons/toolbar/ol_demote.svg"),
        "toolbar/ol_expand.svg" => include_bytes!("../../../../assets/icons/toolbar/ol_expand.svg"),
        "toolbar/ol_collapse.svg" => {
            include_bytes!("../../../../assets/icons/toolbar/ol_collapse.svg")
        }
        "toolbar/more.svg" => include_bytes!("../../../../assets/icons/toolbar/more.svg"),
        _ => return None,
    };
    Some(bytes)
}

impl gpui::AssetSource for MomijiAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if path.ends_with("momiji-mark.svg") {
            Ok(Some(std::borrow::Cow::Borrowed(include_bytes!(
                "../../../../assets/branding/momiji-mark.svg"
            ))))
        } else {
            Ok(embedded_asset(path).map(std::borrow::Cow::Borrowed))
        }
    }

    fn list(&self, _path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

impl Shell {
    /// Phase 8-11-1: the unsaved mark of a tab. A comparison tab is unsaved when the
    /// document of either of its sides is (a read-only side counts too: its document is
    /// unsaved, wherever it was edited); its `view` is only the anchor of the tab, so it
    /// alone never decides the mark of a comparison tab.
    pub(super) fn tab_has_unsaved_changes(&self, tab: &Tab, cx: &gpui::App) -> bool {
        let app = &self.editor.read(cx).app;
        match tab.diff_tab {
            Some(diff_id) => self.diff_tabs.get(&diff_id).is_some_and(|dt| {
                dt.owned_views()
                    .into_iter()
                    .any(|(_, v)| app.view_state(v).is_ok_and(|s| s.dirty))
            }),
            None => app.view_state(tab.view).is_ok_and(|s| s.dirty),
        }
    }
}

pub(super) fn brand_mark_path() -> SharedString {
    static PATH: std::sync::OnceLock<SharedString> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(dir.join("../Resources/momiji-mark.svg"));
            candidates.push(dir.join("momiji-mark.svg"));
        }
        // Phase 8-11-1: the checkout path is only a fallback for development and
        // test builds; a release product never carries the build machine's path.
        #[cfg(any(debug_assertions, feature = "gui-test"))]
        candidates.push(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../assets/branding/momiji-mark.svg"),
        );
        for path in candidates {
            if path.is_file() {
                return path.to_string_lossy().into_owned().into();
            }
        }
        // Phase 8-11-1 (review N8): `MomijiAssets` serves the embedded mark for any path that
        // ends with this name, so a binary outside the bundle still shows it.
        SharedString::from("momiji-mark.svg")
    })
    .clone()
}

/// Phase 8-9-1 D1: a one-line tooltip.
struct TooltipLabel {
    text: SharedString,
    colors: Palette,
}

impl Render for TooltipLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(self.colors.border)
            .bg(self.colors.paper)
            .text_color(self.colors.text)
            .text_size(px(12.))
            .child(self.text.clone())
    }
}

fn tooltip_label(
    text: SharedString,
    colors: Palette,
) -> impl Fn(&mut Window, &mut Gpui) -> gpui::AnyView {
    move |_, cx| {
        let text = text.clone();
        cx.new(|_| TooltipLabel { text, colors }).into()
    }
}

impl Shell {
    /// gui-test: whether the Markdown view switch is shown now.
    #[cfg(feature = "gui-test")]
    pub(super) fn render_markdown_mode_switch_for_test(&self, cx: &mut Context<Self>) -> bool {
        let colors = Palette::from_tokens(theme::ThemeTokens::new(false, false));
        self.render_markdown_mode_switch(colors, cx).is_some()
    }

    /// Phase 8-9-1 D1: the view switch at the top right of a Markdown document (edit only,
    /// split, preview only), as in VS Code's editor title bar. Shown only while the active tab
    /// is in a Markdown view; the current view is highlighted and marked for accessibility.
    fn render_markdown_mode_switch(
        &self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        use outline_panel::TabViewMode as M;
        let mode = self.active_view_mode();
        if !matches!(
            mode,
            M::MarkdownEdit | M::MarkdownSplit | M::MarkdownPreview
        ) {
            return None;
        }
        let tab = self.tabs.get(self.active)?;
        if tab.diff_tab.is_some()
            || tab.folder_compare_tab.is_some()
            || tab.large_file.is_some()
            || tab.lazy_large_file.is_some()
        {
            return None;
        }
        let button = |id: &'static str,
                      target: M,
                      label: &'static str,
                      tip: &'static str,
                      cx: &mut Context<Self>| {
            let current = mode == target;
            div()
                .id(id)
                .px_2()
                .py(px(2.))
                .rounded_md()
                .cursor_pointer()
                .text_size(px(11.))
                .border_1()
                .border_color(if current {
                    colors.accent
                } else {
                    colors.border
                })
                .bg(if current {
                    colors.selected
                } else {
                    colors.chrome
                })
                .text_color(if current {
                    colors.text
                } else {
                    colors.secondary
                })
                .hover(|s| s.bg(colors.selected))
                .tooltip(tooltip_label(tip.into(), colors))
                .on_click(cx.listener(move |s, _, w, cx| s.set_tab_view_mode(target, w, cx)))
                .child(if current {
                    format!("● {label}")
                } else {
                    label.to_owned()
                })
        };
        Some(
            div()
                .id("md-mode-switch")
                .flex()
                .flex_row()
                .justify_end()
                .items_center()
                .gap_1()
                .px_2()
                .py(px(2.))
                .bg(colors.chrome)
                .border_b_1()
                .border_color(colors.border)
                .child(button(
                    "md-switch-edit",
                    M::MarkdownEdit,
                    self.t("編集", "Edit"),
                    self.t("編集のみ表示", "Show the editor only"),
                    cx,
                ))
                .child(button(
                    "md-switch-split",
                    M::MarkdownSplit,
                    self.t("分割", "Split"),
                    self.t(
                        "編集とプレビューを左右に並べて表示",
                        "Show the editor and the preview side by side",
                    ),
                    cx,
                ))
                .child(button(
                    "md-switch-preview",
                    M::MarkdownPreview,
                    self.t("プレビュー", "Preview"),
                    self.t("プレビューのみ表示", "Show the preview only"),
                    cx,
                ))
                .into_any_element(),
        )
    }
}

fn toolbar_button(
    label: &'static str,
    colors: Palette,
    listener: impl Fn(&ClickEvent, &mut Window, &mut Gpui) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(label)
        .px_2()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .text_size(px(12.))
        .hover(|s| s.bg(colors.selected))
        .on_click(listener)
        .child(label)
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.vi_frame(window, cx);
        self.finish_left_compositions(window, cx);
        #[cfg(windows)]
        win_input::composition_frame(self.any_ime_composing(cx), window, cx);
        if std::mem::take(&mut self.reactivate_after_slot_removal) && !self.tabs.is_empty() {
            let index = self.active.min(self.tabs.len() - 1);
            // The outline pane still holds the removed tab's state: park `active` out of range
            // so activation does not stash it into the tab that took its place, and keep the
            // notice that explained the removal.
            let notice = self.notice.clone();
            self.active = usize::MAX;
            self.activate_tab_internal(index, false, window, cx);
            if self.active == usize::MAX {
                self.active = index;
            }
            if self.notice.is_none() {
                self.notice = notice;
            }
        }
        self.sync.expire_overdue();
        self.ensure_active_sync_document(window, cx);
        self.ensure_active_mount_check(window, cx);
        if self.active_view_mode() == outline_panel::TabViewMode::Outline {
            let cur_rev = self
                .editor
                .read(cx)
                .app
                .snapshot(self.editor.read(cx).view)
                .ok()
                .map(|s| s.revision());
            if cur_rev.is_some() && cur_rev != Some(self.outline.tree.revision) {
                self.schedule_outline_reparse(window, cx);
            }
            if !self.outline.focus_selected_node
                && !self.outline.tree_focus.is_focused(window)
                && !self.outline.is_renaming()
            {
                self.sync_outline_to_body_caret(cx);
            }
        }
        self.flush_pending_font_size(window, cx);
        let colors = Palette::from_tokens(theme::ThemeTokens::new(
            self.use_dark(window),
            self.use_sakura_light(window),
        ));
        let file_tree_pane = self.render_file_tree_pane(colors, window, cx);
        let outline_pane = if file_tree_pane.is_some() {
            None
        } else {
            self.render_outline_pane(colors, window, cx)
        };
        let outline_popup_overlay = self.render_outline_context_menu_overlay(colors, window, cx);
        let active_mode = self.active_view_mode();
        // Phase 8-11-1: the main toolbar (between the window title and the tab row).
        let main_toolbar = self.render_main_toolbar(colors, window, cx);
        // Phase 9: Windows has no menu bar outside the window.
        let menu_bar = cfg!(windows).then(|| self.render_menu_bar(colors, window, cx));
        self.frame_drawn = true;
        // The toolbar asks the last frame what has the focus: once after a focus change it is
        // drawn again, when the frame knows the new element.
        let focused = window.focused(cx);
        if self.toolbar_focus_seen != focused {
            self.toolbar_focus_seen = focused;
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        let legacy_header_buttons = self.toolbar_style == crate::settings::ToolbarStyle::Hidden;
        let scroll_key = self.tabs.get(self.active).map(|tab| {
            let width = f32::from(window.viewport_size().width).round() as i32;
            (tab.id, self.tabs.len(), self.active, width)
        });
        if scroll_key.is_some() && scroll_key != self.tabs_scrolled_for {
            self.tabs_scrolled_for = scroll_key;
            self.tabs_scroll_pending = 2;
        }
        if self.tabs_scroll_pending > 0 {
            self.tabs_scroll_pending -= 1;
            self.tabs_scroll.scroll_to_item(self.active);
            if self.tabs_scroll_pending > 0 {
                // GPUI scrolls before it records the strip's new bounds, so after a resize the
                // first request still sees the old width; make sure the next frame comes.
                window.request_animation_frame();
            }
        }
        let mut tabs = div()
            .id("tabs")
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .overflow_x_scroll()
            .track_scroll(&self.tabs_scroll);
        for (index, tab) in self.tabs.iter().enumerate() {
            let active = index == self.active;
            let tab_id = tab.id;
            let drag_label = tab.label.clone();
            let external_mark = self.external_tab_mark(index, cx);
            let dirty = self.tab_has_unsaved_changes(tab, cx);
            tabs = tabs.child(
                div()
                    .id(("document-tab", index))
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(33.))
                    .flex_shrink_0()
                    .px_3()
                    .rounded_t_md()
                    .cursor_pointer()
                    .border_b_2()
                    .border_color(if active { colors.accent } else { colors.chrome })
                    .bg(if active { colors.paper } else { colors.chrome })
                    .text_color(if active {
                        colors.text
                    } else {
                        colors.secondary
                    })
                    .hover(|s| s.bg(colors.gutter))
                    .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                        shell.tab_context_menu = None;
                        if shell.refuse_while_composing(cx) {
                            return;
                        }
                        if let Some(i) = shell.tab_index_by_id(tab_id) {
                            shell.activate_tab(i, window, cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |shell, ev: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            shell.tab_context_menu = Some(diff_panel::TabContextMenuState {
                                tab_id,
                                x: f32::from(ev.position.x),
                                y: f32::from(ev.position.y),
                            });
                            cx.notify();
                        }),
                    )
                    // Phase 8-8-3: drag a tab onto another tab to move it before that tab.
                    .on_drag(DraggedTab { tab_id }, move |_, _, _, cx| {
                        let label = drag_label.clone();
                        cx.new(|_| DraggedTabView { label })
                    })
                    .drag_over::<DraggedTab>(move |style, dragged, _, _| {
                        if dragged.tab_id == tab_id {
                            style
                        } else {
                            style.border_l_2().border_color(colors.accent)
                        }
                    })
                    .on_drop(cx.listener(move |shell, dragged: &DraggedTab, _, cx| {
                        shell.reorder_tab(dragged.tab_id, Some(tab_id), cx);
                    }))
                    .child(if dirty { "●" } else { "" })
                    .children(external_mark.map(|mark| {
                        div()
                            .id(("external-mark", index))
                            .text_color(colors.accent)
                            .tooltip(tooltip_label(
                                if mark == "⚠" {
                                    self.t(
                                        "ファイルが外部で変更されました（要確認）",
                                        "The file was changed externally (please check)",
                                    )
                                } else {
                                    self.t(
                                        "外部の変更を反映しました",
                                        "Updated from the changed file",
                                    )
                                }
                                .into(),
                                colors,
                            ))
                            .child(mark)
                    }))
                    .child(div().max_w(px(180.)).truncate().child(tab.label.clone()))
                    .child(
                        div()
                            .id(("close-tab", index))
                            .px_1()
                            .rounded_sm()
                            .hover(|s| s.bg(colors.selected))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                if let Some(i) = shell.tab_index_by_id(tab_id) {
                                    shell.close_tab(i, window, cx);
                                }
                            }))
                            .child("×"),
                    ),
            );
        }

        // Phase 8-8-3: dropping a dragged tab after the last tab moves it to the end.
        tabs = tabs.child(
            div()
                .id("tabs-end-drop")
                .flex_shrink_0()
                .w(px(48.))
                .h(px(33.))
                .drag_over::<DraggedTab>(move |style, _, _, _| {
                    style.border_l_2().border_color(colors.accent)
                })
                .on_drop(cx.listener(|shell, dragged: &DraggedTab, _, cx| {
                    shell.reorder_tab(dragged.tab_id, None, cx);
                })),
        );

        let editor = self.editor.read(cx);
        let view = editor.view;
        let state = editor.app.view_state(view).ok();
        let position = self.vi_status_position(cx).unwrap_or_else(|| {
            state
                .as_ref()
                .and_then(|s| s.selections.first())
                .map_or(BytePos(0), |s| s.head)
        });
        let (line, column) = editor
            .app
            .snapshot(view)
            .ok()
            .map_or((0, "1".to_owned()), |s| {
                let line = s.byte_to_line(position).unwrap_or(LineIndex(0));
                let column = s
                    .line_range(line, false)
                    .ok()
                    .filter(|r| position.0.saturating_sub(r.start.0) <= 4096)
                    .and_then(|_| s.logical_column(position, self.tab_width).ok())
                    .map_or_else(|| "—".to_owned(), |c| (c.0 + 1).to_string());
                (line.0, column)
            });
        let status = state.as_ref().map_or("", |s| match s.save {
            SaveStatus::InProgress => self.t("保存中", "Saving"),
            SaveStatus::Conflicted => self.t("外部変更・競合", "External change / conflict"),
            SaveStatus::Uncertain => self.t("保存結果を確認できません", "Save outcome uncertain"),
            SaveStatus::Failed => self.t("保存失敗", "Save failed"),
            _ if s.read_only => self.t("読み取り専用", "Read-only"),
            _ if s.dirty => self.t("未保存", "Unsaved"),
            _ => self.t("変更なし", "No changes"),
        });
        let format = self.format_label(cx);
        let selection_label = self.selection_status_label(cx);
        // Phase 8-8-4 B-9.
        let overwrite_label: SharedString = if self.editor.read(cx).overwrite() {
            self.t("上書き", "OVR").into()
        } else {
            self.t("挿入", "INS").into()
        };
        let narrow = window.viewport_size().width < px(820.);
        // Phase 8-8-7: the Vi switch (one click), with the Vi mode and pending keys.
        let vi_label: SharedString = self.vi_status_label(narrow).into();
        let vi_active = self.vi.enabled;
        // Start-up hint about the frozen NAS feature's records (read-only).
        let kept_notice: Option<SharedString> = self.kept_startup_notice.clone();
        let sync_status = self.sync_status(cx);
        let mount_status = self.mount_status(cx);
        let external_status = self.external_status();
        let preview = if self.split {
            editor.app.visible_snapshot(view).ok().map(|snapshot| {
                let first = state
                    .as_ref()
                    .and_then(|state| snapshot.byte_to_line(state.viewport).ok())
                    .unwrap_or(LineIndex(0))
                    .0;
                let mut body = div().flex().flex_col().gap_1();
                for line in first..(first + 32).min(snapshot.line_count()) {
                    if let Ok(range) = snapshot.line_range(LineIndex(line), false) {
                        let mut end = range.end.0.min(range.start.0.saturating_add(512));
                        while end > range.start.0 && snapshot.byte_to_scalar(BytePos(end)).is_err()
                        {
                            end -= 1;
                        }
                        if let Ok(text) = snapshot.text(range.start..BytePos(end)) {
                            body = body.child(div().whitespace_nowrap().truncate().child(
                                if text.is_empty() {
                                    " ".to_owned()
                                } else {
                                    text
                                },
                            ));
                        }
                    }
                }
                div()
                    .w(px(260.))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .border_l_1()
                    .border_color(colors.border)
                    .bg(colors.gutter)
                    .p_3()
                    .child(
                        div()
                            .mb_2()
                            .text_color(colors.secondary)
                            .text_size(px(11.))
                            .child(self.t("分割プレビュー", "Split Preview")),
                    )
                    .child(
                        body.font_family(self.font_family())
                            .text_size(px(self.font_size)),
                    )
            })
        } else {
            None
        };
        let file_type_label = editor
            .app
            .file_type(view)
            .map_or("Plain Text", |ft| ft.label());
        let bookmark_count = editor.app.bookmarks(view).map_or(0, |b| b.len());
        let find_bar = if self.panels.show_find {
            Some(self.render_find_bar(colors, cx))
        } else {
            None
        };
        let goto_bar = if self.panels.show_goto {
            Some(self.render_goto_bar(colors, cx))
        } else {
            None
        };
        let bottom_panel = if self.panels.bottom_tab.is_some() {
            Some(self.render_bottom_panel(colors, cx))
        } else {
            None
        };
        let settings_panel = if self.panels.show_settings {
            Some(
                self.render_settings_panel(colors, cx)
                    .children(self.render_keymap_panel(colors, cx)),
            )
        } else {
            None
        };
        let completion_bar = self.render_completion_bar(colors, cx);
        let fn_key_bar = self.render_function_key_bar(colors, window, cx);
        let shell_key_context = self.shell_key_context();
        #[cfg(feature = "gui-test")]
        if let Some(fixture) = &mut self.fixture {
            let editor = self.editor.read(cx);
            fixture.record(editor, window);
        }
        let shell = function_keys::guard_scoped_actions(div().key_context(shell_key_context))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.paper)
            .text_color(colors.text)
            .capture_key_down(cx.listener(|s, ev: &KeyDownEvent, w, cx| {
                if ev.keystroke.key == "escape" {
                    if s.close_menu_bar() {
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    if s.toolbar_overflow_open {
                        s.toolbar_overflow_open = false;
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    if s.editor_menu.take().is_some() {
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    if s.ai.controller.phase == crate::ai_features::AiPanelPhase::Running
                        || s.ai.controller.phase
                            == crate::ai_features::AiPanelPhase::ResolvingEndpoint
                    {
                        s.ai_cancel_active(cx);
                        cx.stop_propagation();
                        return;
                    }
                    if s.ai.controller.panel_open && s.ai_focused_input(w, cx).is_none() {
                        s.ai.controller.panel_open = false;
                        s.focus_editor(w, cx);
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                }
                if ev.keystroke.key == "escape"
                    && (s.outline.context_menu.is_some() || s.outline.add_menu_open.is_some())
                {
                    s.outline.context_menu = None;
                    s.outline.add_menu_open = None;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                // Any other key works as usual; the menu does not stay over the text.
                if s.editor_menu.take().is_some() {
                    cx.notify();
                }
                if s.handle_completion_key(ev, w, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|s, _: &NewTab, w, cx| {
                if !s.refuse_while_composing(cx) {
                    s.new_tab(w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &OpenFile, w, cx| s.open_dialog(w, cx)))
            .on_action(cx.listener(|s, _: &SaveFile, w, cx| s.save_active(false, w, cx)))
            .on_action(cx.listener(|s, _: &SaveFileAs, w, cx| s.save_active(true, w, cx)))
            .on_action(cx.listener(|s, _: &CloseTab, w, cx| s.close_tab(s.active, w, cx)))
            .on_action(cx.listener(|s, _: &SaveAll, w, cx| s.save_all(w, cx)))
            .on_action(cx.listener(|s, _: &CloseOtherTabs, w, cx| {
                if let Some(id) = s.tabs.get(s.active).map(|t| t.id) {
                    s.close_tab_set(id, tab_ops::CloseSet::Others, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &CloseAllTabs, w, cx| {
                if let Some(id) = s.tabs.get(s.active).map(|t| t.id) {
                    s.close_tab_set(id, tab_ops::CloseSet::All, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &CloseTabsToRight, w, cx| {
                if let Some(id) = s.tabs.get(s.active).map(|t| t.id) {
                    s.close_tab_set(id, tab_ops::CloseSet::Right, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &CloseTabsToLeft, w, cx| {
                if let Some(id) = s.tabs.get(s.active).map(|t| t.id) {
                    s.close_tab_set(id, tab_ops::CloseSet::Left, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &ReloadFromDisk, w, cx| s.reload_from_disk(w, cx)))
            .on_action(cx.listener(|s, _: &NextTab, w, cx| s.activate_next_tab(true, w, cx)))
            .on_action(cx.listener(|s, _: &PreviousTab, w, cx| s.activate_next_tab(false, w, cx)))
            .on_action(cx.listener(|s, _: &ActivateTab1, w, cx| s.activate_tab_ordinal(Some(1), w, cx)))
            .on_action(cx.listener(|s, _: &ActivateTab2, w, cx| s.activate_tab_ordinal(Some(2), w, cx)))
            .on_action(cx.listener(|s, _: &ActivateTab3, w, cx| s.activate_tab_ordinal(Some(3), w, cx)))
            .on_action(cx.listener(|s, _: &ActivateTab4, w, cx| s.activate_tab_ordinal(Some(4), w, cx)))
            .on_action(cx.listener(|s, _: &ActivateTab5, w, cx| s.activate_tab_ordinal(Some(5), w, cx)))
            .on_action(cx.listener(|s, _: &ActivateTab6, w, cx| s.activate_tab_ordinal(Some(6), w, cx)))
            .on_action(cx.listener(|s, _: &ActivateTab7, w, cx| s.activate_tab_ordinal(Some(7), w, cx)))
            .on_action(cx.listener(|s, _: &ActivateTab8, w, cx| s.activate_tab_ordinal(Some(8), w, cx)))
            .on_action(cx.listener(|s, _: &ActivateLastTab, w, cx| s.activate_tab_ordinal(None, w, cx)))
            .on_action(cx.listener(|s, _: &RevealInFinder, _, cx| s.reveal_tab_in_finder(s.active, cx)))
            .on_action(cx.listener(|s, a: &OpenRecentFile, w, cx| {
                if !s.isolated && !s.prompting {
                    s.open_path_dedup(a.path.clone(), w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &ClearRecentFiles, _, cx| s.clear_recent_files(cx)))
            .on_action(cx.listener(|s, _: &Quit, w, cx| s.request_quit(w, cx)))
            .on_action(cx.listener(|s, _: &Undo, w, cx| {
                if let Some(input) = s
                    .outline
                    .focused_rename_input(w, cx)
                    .or_else(|| s.panels.focused_input(w, cx))
                    .or_else(|| s.ai_focused_input(w, cx))
                {
                    input.update(cx, |inp, cx| inp.undo_action(cx));
                } else if text_field_has_focus(w) {
                    // Phase 8-8-5 (review M2): another single-line field (folder compare, sync name…)
                    // has focus: its own key handling runs; the document is never the target.
                    cx.propagate();
                } else {
                    s.route(EditorAction::Undo, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &Redo, w, cx| {
                if let Some(input) = s
                    .outline
                    .focused_rename_input(w, cx)
                    .or_else(|| s.panels.focused_input(w, cx))
                    .or_else(|| s.ai_focused_input(w, cx))
                {
                    input.update(cx, |inp, cx| inp.redo_action(cx));
                } else if text_field_has_focus(w) {
                    // Phase 8-8-5 (review M2): another single-line field (folder compare, sync name…)
                    // has focus: its own key handling runs; the document is never the target.
                    cx.propagate();
                } else {
                    s.route(EditorAction::Redo, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &Cut, w, cx| {
                if !s.isolated {
                    if let Some(input) = s
                        .outline
                        .focused_rename_input(w, cx)
                        .or_else(|| s.panels.focused_input(w, cx))
                        .or_else(|| s.ai_focused_input(w, cx))
                    {
                        input.update(cx, |inp, cx| inp.cut_action(cx));
                    } else if s.outline.tree_focus.is_focused(w) {
                        s.outline_cut_selected(w, cx);
                    } else if text_field_has_focus(w) {
                        // Phase 8-8-5 (review M2): another single-line field (folder compare, sync name…)
                        // has focus: its own key handling runs; the document is never the target.
                        cx.propagate();
                    } else {
                        s.route(EditorAction::Cut, w, cx);
                    }
                }
            }))
            .on_action(cx.listener(|s, _: &Copy, w, cx| {
                if !s.isolated {
                    if s.markdown_cfg
                        .search_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(w)
                    {
                        s.markdown_cfg
                            .search_input
                            .update(cx, |inp, cx| inp.copy_action(cx));
                    } else if let Some(input) = s
                        .outline
                        .focused_rename_input(w, cx)
                        .or_else(|| s.panels.focused_input(w, cx))
                        .or_else(|| s.ai_focused_input(w, cx))
                    {
                        input.update(cx, |inp, cx| inp.copy_action(cx));
                    } else if s.outline.tree_focus.is_focused(w) {
                        s.outline_copy_selected(cx);
                    } else if s.copy_markdown_preview_selection_if_active(w, cx) {
                        // Handled by Markdown preview selection / preview-only mode (B-P6-04 / Phase 6-R2 §6.5)
                    } else if text_field_has_focus(w) {
                        // Phase 8-8-5 (review M2): another single-line field (folder compare, sync name…)
                        // has focus: its own key handling runs; the document is never the target.
                        cx.propagate();
                    } else {
                        s.route(EditorAction::Copy, w, cx);
                    }
                }
            }))
            .on_action(cx.listener(|s, _: &Paste, w, cx| {
                if !s.isolated {
                    if s.markdown_cfg
                        .search_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(w)
                    {
                        s.markdown_cfg
                            .search_input
                            .update(cx, |inp, cx| inp.paste_action(cx));
                    } else if let Some(input) = s
                        .outline
                        .focused_rename_input(w, cx)
                        .or_else(|| s.panels.focused_input(w, cx))
                        .or_else(|| s.ai_focused_input(w, cx))
                    {
                        input.update(cx, |inp, cx| inp.paste_action(cx));
                    } else if s.outline.tree_focus.is_focused(w) {
                        s.outline_paste(false, w, cx);
                    } else if text_field_has_focus(w) {
                        // Phase 8-8-5 (review M2): another single-line field (folder compare, sync name…)
                        // has focus: its own key handling runs; the document is never the target.
                        cx.propagate();
                    } else {
                        s.route(EditorAction::Paste, w, cx);
                    }
                }
            }))
            .on_action(cx.listener(|s, _: &SelectAll, w, cx| {
                if let Some(input) = s
                    .outline
                    .focused_rename_input(w, cx)
                    .or_else(|| s.panels.focused_input(w, cx))
                    .or_else(|| s.ai_focused_input(w, cx))
                {
                    input.update(cx, |inp, cx| inp.select_all_action(cx));
                } else if s.outline.tree_focus.is_focused(w) {
                    // Do not leak SelectAll from focused outline tree into body editor.
                } else if text_field_has_focus(w) {
                    // Phase 8-8-5 (review M2): another single-line field (folder compare, sync name…)
                    // has focus: its own key handling runs; the document is never the target.
                    cx.propagate();
                } else {
                    s.route(EditorAction::SelectAll, w, cx);
                }
            }))
            .on_action(
                cx.listener(|s, _: &SelectLine, w, cx| {
                    if !text_field_has_focus(w) {
                        s.route(EditorAction::SelectLine, w, cx);
                    }
                }),
            )
            // Phase 8-8-6: multiple cursors, rectangles, bulk edit cancellation.
            .on_action(cx.listener(|s, _: &AddCursorAbove, w, cx| {
                s.run_cursor_command(CursorCommand::AddAbove, w, cx)
            }))
            .on_action(cx.listener(|s, _: &AddCursorBelow, w, cx| {
                s.run_cursor_command(CursorCommand::AddBelow, w, cx)
            }))
            .on_action(cx.listener(|s, _: &AddNextOccurrence, w, cx| {
                s.run_cursor_command(CursorCommand::NextOccurrence, w, cx)
            }))
            .on_action(cx.listener(|s, _: &AddPrevOccurrence, w, cx| {
                s.run_cursor_command(CursorCommand::PrevOccurrence, w, cx)
            }))
            .on_action(cx.listener(|s, _: &SkipOccurrence, w, cx| {
                s.run_cursor_command(CursorCommand::SkipOccurrence, w, cx)
            }))
            .on_action(cx.listener(|s, _: &UndoLastCursor, w, cx| {
                s.run_cursor_command(CursorCommand::UndoLast, w, cx)
            }))
            .on_action(cx.listener(|s, _: &SelectAllOccurrences, w, cx| {
                s.run_cursor_command(CursorCommand::AllOccurrences, w, cx)
            }))
            .on_action(cx.listener(|s, _: &SelectMatchesInSelection, w, cx| {
                s.run_cursor_command(CursorCommand::MatchesInSelection, w, cx)
            }))
            .on_action(cx.listener(|s, _: &CursorsAtLineEnds, w, cx| {
                s.run_cursor_command(CursorCommand::LineEnds, w, cx)
            }))
            .on_action(cx.listener(|s, _: &SingleCursor, w, cx| {
                s.run_cursor_command(CursorCommand::Single, w, cx)
            }))
            .on_action(cx.listener(|s, _: &RectExtendUp, w, cx| {
                s.run_cursor_command(CursorCommand::Rect(editor::multicursor::RectDirection::Up), w, cx)
            }))
            .on_action(cx.listener(|s, _: &RectExtendDown, w, cx| {
                s.run_cursor_command(
                    CursorCommand::Rect(editor::multicursor::RectDirection::Down),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &RectExtendLeft, w, cx| {
                s.run_cursor_command(
                    CursorCommand::Rect(editor::multicursor::RectDirection::Left),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &RectExtendRight, w, cx| {
                s.run_cursor_command(
                    CursorCommand::Rect(editor::multicursor::RectDirection::Right),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &RectToCursors, w, cx| {
                s.run_cursor_command(CursorCommand::RectToCursors, w, cx)
            }))
            .on_action(cx.listener(|s, _: &CancelBulkEdit, _, cx| s.cancel_bulk_edit(cx)))
            // Phase 8-8-4: editing commands run through `run_edit_command` (text field /
            // IME / read-only / large view checks before any change).
            .on_action(cx.listener(|s, _: &DuplicateLines, w, cx| {
                s.run_edit_command(CommandId::DuplicateLines, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &MoveLinesUp, w, cx| {
                s.run_edit_command(CommandId::MoveLinesUp, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &MoveLinesDown, w, cx| {
                s.run_edit_command(CommandId::MoveLinesDown, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &DeleteLines, w, cx| {
                s.run_edit_command(CommandId::DeleteLines, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &JoinLines, w, cx| {
                s.run_edit_command(CommandId::JoinLines, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &IndentLines, w, cx| {
                let args = s.indent_args();
                s.run_edit_command(CommandId::Indent, args, w, cx)
            }))
            .on_action(cx.listener(|s, _: &UnindentLines, w, cx| {
                s.run_edit_command(CommandId::Unindent, CommandArgs::TabWidth(s.tab_width), w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToggleLineComment, w, cx| {
                s.toggle_line_comment(w, cx)
            }))
            .on_action(cx.listener(|s, _: &TrimTrailing, w, cx| {
                let command = s.trim_trailing_command(cx);
                s.run_scoped_edit_command(
                    command,
                    CommandArgs::None,
                    ("行末の空白を削除しました", "Trimmed trailing whitespace"),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &TrimLeading, w, cx| {
                s.run_scoped_edit_command(
                    CommandId::TrimLeading,
                    CommandArgs::None,
                    ("行頭の空白を削除しました", "Trimmed leading whitespace"),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &RemoveEmptyLines, w, cx| {
                s.run_scoped_edit_command(
                    CommandId::RemoveEmptyLines,
                    CommandArgs::None,
                    ("空行を削除しました", "Removed empty lines"),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &CollapseBlankLines, w, cx| {
                s.run_scoped_edit_command(
                    CommandId::CollapseBlankLines,
                    CommandArgs::None,
                    ("連続する空行をまとめました", "Collapsed blank lines"),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &SortLinesAsc, w, cx| {
                s.run_scoped_edit_command(
                    CommandId::SortLinesAscending,
                    CommandArgs::None,
                    ("行を昇順に並べ替えました", "Sorted lines ascending"),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &SortLinesDesc, w, cx| {
                s.run_scoped_edit_command(
                    CommandId::SortLinesDescending,
                    CommandArgs::None,
                    ("行を降順に並べ替えました", "Sorted lines descending"),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &DeduplicateLines, w, cx| {
                s.run_scoped_edit_command(
                    CommandId::DeduplicateLines,
                    CommandArgs::None,
                    ("重複行を削除しました", "Removed duplicate lines"),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &DeduplicateLinesIgnoreCase, w, cx| {
                s.run_scoped_edit_command(
                    CommandId::DeduplicateLinesIgnoreCase,
                    CommandArgs::None,
                    (
                        "重複行を削除しました（大文字・小文字を区別しない）",
                        "Removed duplicate lines (ignoring case)",
                    ),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &TabsToSpaces, w, cx| {
                s.run_scoped_edit_command(
                    CommandId::TabsToSpaces,
                    CommandArgs::TabWidth(s.tab_width),
                    ("タブを空白に変換しました", "Converted tabs to spaces"),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &SpacesToTabs, w, cx| {
                s.run_scoped_edit_command(
                    CommandId::SpacesToTabs,
                    CommandArgs::TabWidth(s.tab_width),
                    ("空白をタブに変換しました", "Converted spaces to tabs"),
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(|s, _: &ToUpper, w, cx| {
                s.run_edit_command(CommandId::TransformUppercase, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToLower, w, cx| {
                s.run_edit_command(CommandId::TransformLowercase, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToHalfwidth, w, cx| {
                s.run_edit_command(CommandId::TransformHalfwidth, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToFullwidth, w, cx| {
                s.run_edit_command(CommandId::TransformFullwidth, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToHiragana, w, cx| {
                s.run_edit_command(CommandId::TransformHiragana, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToKatakana, w, cx| {
                s.run_edit_command(CommandId::TransformKatakana, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &AlnumToHalfwidth, w, cx| {
                s.run_edit_command(CommandId::TransformAlnumHalfwidth, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &AlnumToFullwidth, w, cx| {
                s.run_edit_command(CommandId::TransformAlnumFullwidth, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &KanaToHalfwidth, w, cx| {
                s.run_edit_command(CommandId::TransformKanaHalfwidth, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &KanaToFullwidth, w, cx| {
                s.run_edit_command(CommandId::TransformKanaFullwidth, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &SpaceToHalfwidth, w, cx| {
                s.run_edit_command(CommandId::TransformSpaceHalfwidth, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &SpaceToFullwidth, w, cx| {
                s.run_edit_command(CommandId::TransformSpaceFullwidth, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &CopyLines, w, cx| {
                if !text_field_has_focus(w) && !s.outline.tree_focus.is_focused(w) {
                    s.route(EditorAction::CopyLines, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &CutLines, w, cx| {
                if !text_field_has_focus(w) && !s.outline.tree_focus.is_focused(w) {
                    s.route(EditorAction::CutLines, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &SelectWord, w, cx| {
                if !text_field_has_focus(w) && !s.outline.tree_focus.is_focused(w) {
                    s.route(EditorAction::SelectWord, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &Deselect, w, cx| {
                if !text_field_has_focus(w) && !s.outline.tree_focus.is_focused(w) {
                    s.route(EditorAction::Deselect, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &ToggleOverwrite, _, cx| {
                s.clear_chord_cmd_k();
                let on = !s.editor.read(cx).overwrite();
                s.editor.update(cx, |ed, cx| ed.set_overwrite(on, cx));
                s.notice = Some(
                    if on {
                        s.t("上書きモード", "Overwrite mode")
                    } else {
                        s.t("挿入モード", "Insert mode")
                    }
                    .into(),
                );
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &ToggleViMode, _, cx| s.toggle_vi_mode(cx)))
            .on_action(cx.listener(|s, _: &ToggleAutoIndent, w, cx| {
                s.panels.auto_indent = !s.panels.auto_indent;
                s.notice = Some(
                    if s.panels.auto_indent {
                        s.t("自動インデント: オン", "Auto indent: on")
                    } else {
                        s.t("自動インデント: オフ", "Auto indent: off")
                    }
                    .into(),
                );
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            // Phase 9: the same checks as the Replace button (not in a view that cannot change).
            .on_action(cx.listener(|s, _: &ShowReplace, w, cx| {
                s.run_toolbar_op(toolbar::Op::Replace, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToggleFind, w, cx| {
                if s.active_view_mode() == outline_panel::TabViewMode::MarkdownPreview
                    || (s.active_view_mode() == outline_panel::TabViewMode::MarkdownSplit
                        && s.tabs.get(s.active).is_some_and(|t| t.markdown.search_open))
                {
                    s.open_preview_search(w, cx);
                } else {
                    s.toggle_find(w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &FindNextAction, w, cx| s.do_find(true, w, cx)))
            .on_action(cx.listener(|s, _: &FindPrevAction, w, cx| s.do_find(false, w, cx)))
            .on_action(cx.listener(|s, _: &ExtractMatchingAction, w, cx| {
                s.start_simple_grep(momiji_core::ExtractMode::MatchingLines, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ExtractNonMatchingAction, w, cx| {
                s.start_simple_grep(momiji_core::ExtractMode::NonMatchingLines, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToggleGrep, w, cx| s.toggle_grep(w, cx)))
            .on_action(cx.listener(|s, _: &GotoLineAction, w, cx| s.toggle_goto(w, cx)))
            .on_action(cx.listener(|s, _: &MatchBracketAction, w, cx| {
                s.run_phase4_command(CommandId::MatchingBracket, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &JumpBackAction, w, cx| {
                s.run_phase4_command(CommandId::JumpBack, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &JumpForwardAction, w, cx| {
                s.run_phase4_command(CommandId::JumpForward, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &NextModifiedAction, w, cx| {
                s.run_phase4_command(CommandId::NextModifiedLine, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &PrevModifiedAction, w, cx| {
                s.run_phase4_command(CommandId::PreviousModifiedLine, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToggleBookmarkAction, w, cx| {
                if s.outline.tree_focus.is_focused(w)
                    && let Some(sel) = s.outline.selected_id
                {
                    s.start_outline_rename(sel, w, cx);
                } else {
                    s.run_phase4_command(CommandId::ToggleBookmark, CommandArgs::None, w, cx)
                }
            }))
            .on_action(cx.listener(|s, _: &NextBookmarkAction, w, cx| {
                if text_field_has_focus(w) {
                    return;
                }
                s.run_phase4_command(CommandId::NextBookmark, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &PrevBookmarkAction, w, cx| {
                if text_field_has_focus(w) {
                    return;
                }
                s.run_phase4_command(CommandId::PreviousBookmark, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ShowBookmarksAction, _, cx| s.open_bookmarks_panel(cx)))
            .on_action(cx.listener(|s, _: &ShowOutlineAction, _, cx| s.open_outline_panel(cx)))
            .on_action(cx.listener(|s, _: &ShowDiffAction, _, cx| s.open_diff_panel(cx)))
            .on_action(cx.listener(|s, _: &ShowFolderCompareAction, w, cx| {
                s.open_folder_compare_dialog(w, cx)
            }))
            .on_action(
                cx.listener(|s, _: &OpenCompareDialogAction, _, cx| s.open_compare_dialog(cx)),
            )
            .on_action(cx.listener(|s, _: &CompareWithFileAction, w, cx| {
                s.compare_active_with_file_dialog(w, cx)
            }))
            .on_action(cx.listener(|s, _: &CompareWithSavedOriginalAction, w, cx| {
                let idx = s.active;
                s.compare_tab_with_saved_original(idx, w, cx)
            }))
            .on_action(cx.listener(|s, _: &CompareWithClipboardAction, w, cx| {
                let idx = s.active;
                s.compare_tab_with_clipboard(idx, w, cx)
            }))
            .on_action(cx.listener(|s, _: &DiffFirstHunkAction, _, cx| {
                s.navigate_active_diff(diff_panel::DiffNavAction::First, cx)
            }))
            .on_action(cx.listener(|s, _: &DiffPrevHunkAction, _, cx| {
                s.navigate_active_diff(diff_panel::DiffNavAction::Prev, cx)
            }))
            .on_action(cx.listener(|s, _: &DiffNextHunkAction, _, cx| {
                s.navigate_active_diff(diff_panel::DiffNavAction::Next, cx)
            }))
            .on_action(cx.listener(|s, _: &DiffLastHunkAction, _, cx| {
                s.navigate_active_diff(diff_panel::DiffNavAction::Last, cx)
            }))
            .on_action(cx.listener(|s, _: &DiffMergeLeftToRightAction, w, cx| {
                s.request_current_hunk_merge(momiji_core::diff::MergeDirection::LeftToRight, w, cx)
            }))
            .on_action(cx.listener(|s, _: &DiffMergeRightToLeftAction, w, cx| {
                s.request_current_hunk_merge(momiji_core::diff::MergeDirection::RightToLeft, w, cx)
            }))
            .on_action(cx.listener(|s, _: &DiffRecompareAction, w, cx| {
                if let Some(id) = s.active_diff_tab_id() {
                    s.trigger_diff_recompare(id, w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &DiffCancelAction, _, cx| s.cancel_active_diff(cx)))
            .on_action(cx.listener(|s, _: &DiffToggleSyncScrollAction, _, cx| {
                if let Some(id) = s.active_diff_tab_id()
                    && let Some(d) = s.diff_tabs.get_mut(&id)
                {
                    d.scroll.toggle_sync();
                    cx.notify();
                }
            }))
            .on_action(
                cx.listener(|s, _: &DiffSwapSidesAction, w, cx| s.swap_active_diff_sides(w, cx)),
            )
            .on_action(
                cx.listener(|s, _: &OpenCompanionCppAction, w, cx| s.open_companion_cpp(w, cx)),
            )
            .on_action(cx.listener(|s, _: &CopyWithLineNumbersAction, _, cx| {
                s.copy_formatted_to_clipboard(crate::CopyFormat::WithLineNumbers, cx)
            }))
            .on_action(cx.listener(|s, _: &CopyQuotedAction, _, cx| {
                s.copy_formatted_to_clipboard(crate::CopyFormat::Quoted, cx)
            }))
            .on_action(cx.listener(|s, _: &CopyColoredHtmlAction, _, cx| {
                s.copy_formatted_to_clipboard(crate::CopyFormat::ColoredHtml, cx)
            }))
            .on_action(cx.listener(|s, _: &InsertTimestampAction, w, cx| {
                if !s.lan_refuses_document_command(w, cx) {
                    s.insert_timestamp(w, cx)
                }
            }))
            .on_action(
                cx.listener(|s, _: &InsertControlCharAction, _, cx| s.open_control_chars_panel(cx)),
            )
            .on_action(cx.listener(|s, _: &InsertFileAction, w, cx| {
                if !s.lan_refuses_document_command(w, cx) {
                    s.insert_file_dialog(w, cx)
                }
            }))
            .on_action(
                cx.listener(|s, _: &TriggerCompletionAction, _, cx| s.trigger_completion(cx)),
            )
            .on_action(
                cx.listener(|s, _: &LoadDictionaryAction, w, cx| s.load_dictionary_dialog(w, cx)),
            )
            .on_action(
                cx.listener(|s, _: &ShowKeywordHelpAction, _, cx| s.show_keyword_help_at_caret(cx)),
            )
            .on_action(cx.listener(|s, _: &OpenSafeReferenceAction, w, cx| {
                s.open_safe_reference_at_caret(w, cx)
            }))
            .on_action(cx.listener(|s, _: &ShowRecentFavoritesAction, _, cx| {
                s.open_recent_favorites_panel(cx)
            }))
            .on_action(
                cx.listener(|s, _: &ToggleFavoriteAction, _, cx| s.toggle_current_favorite(cx)),
            )
            .on_action(cx.listener(|s, _: &CopyFullPathAction, _, cx| s.copy_current_path(0, cx)))
            .on_action(cx.listener(|s, _: &CopyFileNameAction, _, cx| s.copy_current_path(1, cx)))
            .on_action(cx.listener(|s, _: &ToggleFunctionKeysAction, _, cx| {
                s.panels.show_function_keys = !s.panels.show_function_keys;
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &ExportKeymapAction, w, cx| s.export_keymap_tab(w, cx)))
            .on_action(cx.listener(|s, _: &ShowHelpAction, w, cx| s.open_help_tab(w, cx)))
            .on_action(cx.listener(|s, _: &AboutAction, _, cx| s.open_about(cx)))
            .on_action(cx.listener(|s, _: &SyncOpenFolderAction, _, cx| s.open_sync_folder(cx)))
            .on_action(cx.listener(|s, _: &SyncSettingsAction, _, cx| {
                s.panels.show_settings = true;
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &SyncRecheckAction, w, cx| s.recheck_sync_roots(w, cx)))
            .on_action(cx.listener(|s, _: &NasKeptFilesAction, w, cx| s.show_kept_files(w, cx)))
            .on_action(cx.listener(|s, _: &SyncConflictCandidatesAction, w, cx| {
                s.check_conflict_candidates(w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToggleWhitespace, w, cx| {
                s.toggle_all_whitespace(w, cx);
            }))
            .on_action(cx.listener(|s, _: &ToggleRuler, w, cx| {
                s.active_display_mut().show_ruler = !s.active_display().show_ruler;
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            .on_action(cx.listener(|s, _: &ToggleLineNumbers, w, cx| {
                s.active_display_mut().show_line_numbers = !s.active_display().show_line_numbers;
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            .on_action(cx.listener(|s, _: &ToggleSpaces, w, cx| {
                s.active_display_mut().show_spaces = !s.active_display().show_spaces;
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            .on_action(cx.listener(|s, _: &ToggleFullwidthSpaces, w, cx| {
                s.active_display_mut().show_fullwidth_spaces =
                    !s.active_display().show_fullwidth_spaces;
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            .on_action(cx.listener(|s, _: &ToggleTabs, w, cx| {
                s.active_display_mut().show_tabs = !s.active_display().show_tabs;
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            .on_action(cx.listener(|s, _: &ToggleNewlines, w, cx| {
                s.active_display_mut().show_newlines = !s.active_display().show_newlines;
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            .on_action(cx.listener(|s, _: &ToggleEof, w, cx| {
                s.active_display_mut().show_eof = !s.active_display().show_eof;
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            .on_action(cx.listener(|s, _: &CycleFileType, w, cx| {
                s.run_phase4_command(CommandId::CycleFileType, CommandArgs::None, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToggleSettings, w, cx| {
                s.panels.show_settings = !s.panels.show_settings;
                if !s.panels.show_settings {
                    s.cancel_key_capture_in(w, cx);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &ToggleWrap, w, cx| {
                s.wrap = !s.wrap;
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            .on_action(cx.listener(|s, _: &IncreaseFont, w, cx| {
                s.adjust_font_size(1.0, false, w, cx);
            }))
            .on_action(cx.listener(|s, _: &DecreaseFont, w, cx| {
                s.adjust_font_size(-1.0, false, w, cx);
            }))
            .on_action(cx.listener(|s, _: &ResetFont, w, cx| {
                if s.is_markdown_preview_zoom_target(w) {
                    s.reset_markdown_preview_font_size(cx);
                } else {
                    s.reset_font_size(w, cx);
                }
            }))
            .on_action(cx.listener(|s, _: &CycleFont, w, cx| {
                s.alternative_font = !s.alternative_font;
                s.apply_style(w, cx);
            }))
            .on_action(cx.listener(|s, _: &ToggleSplit, _, cx| {
                s.split = !s.split;
                cx.notify()
            }))
            .on_action(cx.listener(|s, _: &ToggleOutlineMode, w, cx| s.toggle_outline_mode(w, cx)))
            .on_action(cx.listener(|s, _: &ToggleOutlinePane, w, cx| s.toggle_outline_pane(w, cx)))
            .on_action(cx.listener(|s, _: &ToggleFileTree, w, cx| s.toggle_file_tree_pane(w, cx)))
            .on_action(
                cx.listener(|s, _: &OpenFileTreeFolder, w, cx| {
                    s.file_tree_open_folder_dialog(w, cx)
                }),
            )
            .on_action(cx.listener(|s, _: &OutlineModeText, w, cx| {
                s.clear_chord_cmd_k();
                s.set_tab_view_mode(outline_panel::TabViewMode::Text, w, cx)
            }))
            .on_action(cx.listener(|s, _: &OutlineModeOutline, w, cx| {
                s.clear_chord_cmd_k();
                s.set_tab_view_mode(outline_panel::TabViewMode::Outline, w, cx)
            }))
            .on_action(cx.listener(|s, _: &OutlineModeMarkdown, w, cx| {
                s.clear_chord_cmd_k();
                s.set_tab_view_mode(outline_panel::TabViewMode::MarkdownEdit, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ModeMarkdownSplit, w, cx| {
                s.clear_chord_cmd_k();
                s.set_tab_view_mode(outline_panel::TabViewMode::MarkdownSplit, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ModeMarkdownPreview, w, cx| {
                s.clear_chord_cmd_k();
                s.set_tab_view_mode(outline_panel::TabViewMode::MarkdownPreview, w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToggleMarkdownPreview, w, cx| {
                s.clear_chord_cmd_k();
                s.toggle_markdown_preview(w, cx)
            }))
            .on_action(cx.listener(|s, _: &ToggleMarkdownSplit, w, cx| {
                s.clear_chord_cmd_k();
                s.toggle_markdown_split(w, cx)
            }))
            .on_action(cx.listener(|s, _: &ChordCmdK, _, cx| {
                s.pending_chord_cmd_k = true;
                s.pending_chord_generation = s.pending_chord_generation.wrapping_add(1);
                let chord_gen = s.pending_chord_generation;
                s.notice = Some(
                    s.t(
                        concat!(crate::os_words::main_key!(), "K 入力待ち: V で Markdown 分割プレビュー切替（Esc で取消）"),
                        concat!(crate::os_words::main_key!(), "K chord: press V to toggle Markdown Split Preview (Esc to cancel)"),
                    )
                    .into(),
                );
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(5))
                        .await;
                    let _ = this.update(cx, |shell, cx| {
                        if shell.pending_chord_cmd_k && shell.pending_chord_generation == chord_gen
                        {
                            shell.clear_chord_cmd_k();
                            cx.notify();
                        }
                    });
                })
                .detach();
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &MarkdownSyncToggle, _, cx| s.toggle_markdown_sync(cx)))
            .on_action(cx.listener(|s, _: &MarkdownBold, w, cx| {
                s.markdown_toggle_inline("**", w, cx)
            }))
            .on_action(cx.listener(|s, _: &MarkdownItalic, w, cx| {
                s.markdown_toggle_inline("*", w, cx)
            }))
            .on_action(cx.listener(|s, _: &MarkdownInlineCode, w, cx| {
                s.markdown_toggle_inline("`", w, cx)
            }))
            .on_action(cx.listener(|s, _: &MarkdownPreviewThemeCycle, _, cx| {
                s.cycle_markdown_preview_theme(cx)
            }))
            .on_action(
                cx.listener(|s, _: &MarkdownExportHtml, w, cx| {
                    s.export_markdown_html_action(w, cx)
                }),
            )
            .on_action(
                cx.listener(|s, _: &MarkdownExportPdf, w, cx| s.export_markdown_pdf_action(w, cx)),
            )
            .on_action(cx.listener(|s, _: &MarkdownPrint, w, cx| s.print_markdown_action(w, cx)))
            .on_key_down(cx.listener(|s, ev: &KeyDownEvent, w, cx| {
                if ev.keystroke.key == "escape" {
                    // Phase 8-8-3: Escape cancels a tab drag (the order stays unchanged).
                    if cx.has_active_drag() {
                        cx.stop_active_drag(w);
                        cx.notify();
                        cx.stop_propagation();
                        return;
                    }
                    if s.compare_dialog.is_some() {
                        s.compare_dialog = None;
                        cx.notify();
                        cx.stop_propagation();
                        return;
                    }
                    if s.tab_context_menu.is_some() {
                        s.tab_context_menu = None;
                        cx.notify();
                        cx.stop_propagation();
                        return;
                    }
                    if s.is_active_diff_tab() {
                        s.cancel_active_diff(cx);
                    }
                }
                if s.pending_chord_cmd_k {
                    s.clear_chord_cmd_k();
                    let key = ev.keystroke.key.to_ascii_lowercase();
                    if key == "v"
                        && !ev.keystroke.modifiers.platform
                        && !ev.keystroke.modifiers.control
                        && !ev.keystroke.modifiers.alt
                    {
                        s.toggle_markdown_split(w, cx);
                        cx.stop_propagation();
                    } else {
                        cx.notify();
                    }
                }
            }))
            .on_drop(cx.listener(|s, paths: &gpui::ExternalPaths, w, cx| {
                s.handle_external_paths_drop(paths, w, cx);
            }))
            .on_mouse_move(cx.listener(|s, ev: &MouseMoveEvent, w, cx| {
                s.outline_resize_to(
                    f32::from(ev.position.x),
                    ev.pressed_button == Some(MouseButton::Left),
                    cx,
                );
                s.outline_root_pointer_moved(ev.position);
                if s.markdown_cfg.scrollbar_grab.is_some() {
                    s.preview_scrollbar_drag(f32::from(ev.position.y), cx);
                }
                if s.markdown_cfg.dragging_split {
                    let win_w = f32::from(w.viewport_size().width).max(320.0);
                    let ratio = f32::from(ev.position.x) / win_w;
                    s.set_markdown_split_ratio(ratio, false);
                    cx.notify();
                }
                if let Some(id) = s.active_diff_tab_id()
                    && let Some(d) = s.diff_tabs.get_mut(&id)
                    && d.dragging_split
                {
                    let win_w = f32::from(w.viewport_size().width).max(320.0);
                    d.split_ratio = (f32::from(ev.position.x) / win_w).clamp(0.20, 0.80);
                    d.scroll.clamp_to_rows(d.visual_index.total_rows());
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|s, _: &MouseUpEvent, _, cx| {
                    s.outline_resize_end(cx);
                    if s.markdown_cfg.scrollbar_grab.take().is_some() {
                        cx.notify();
                    }
                    if s.markdown_cfg.dragging_split {
                        s.markdown_cfg.dragging_split = false;
                        let r = s.markdown_cfg.split_ratio;
                        s.set_markdown_split_ratio(r, true);
                        cx.notify();
                    }
                    if let Some(id) = s.active_diff_tab_id()
                        && let Some(d) = s.diff_tabs.get_mut(&id)
                        && d.dragging_split
                    {
                        d.dragging_split = false;
                        cx.notify();
                    }
                }),
            )
            .on_action(cx.listener(|s, _: &OutlineAddItem, w, cx| {
                if s.lan_refuses_document_command(w, cx) {
                    return;
                }
                if s.active_view_mode() != outline_panel::TabViewMode::Outline {
                    s.set_tab_view_mode(outline_panel::TabViewMode::Outline, w, cx);
                    if s.active_view_mode() != outline_panel::TabViewMode::Outline {
                        return;
                    }
                }
                s.outline_add_sibling(w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineAddChildItem, w, cx| {
                if s.lan_refuses_document_command(w, cx) {
                    return;
                }
                if s.active_view_mode() != outline_panel::TabViewMode::Outline {
                    s.set_tab_view_mode(outline_panel::TabViewMode::Outline, w, cx);
                    if s.active_view_mode() != outline_panel::TabViewMode::Outline {
                        return;
                    }
                }
                s.outline_add_child(w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineExpandAll, _, cx| {
                s.expand_all_outline(None, cx);
            }))
            // Phase 8-9-2: tree-only commands (the keymap scope guard admits them only while
            // the tree has the focus) and the tree / body switch.
            .on_action(cx.listener(|s, _: &OutlineTreeAddSibling, w, cx| {
                s.outline_add_sibling(w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineTreeAddChild, w, cx| {
                s.outline_add_child(w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineExpandSubtree, _, cx| {
                if let Some(id) = s.outline.selected_id {
                    s.expand_all_outline(Some(id), cx);
                }
            }))
            .on_action(cx.listener(|s, _: &OutlineCollapseSubtree, _, cx| {
                if let Some(id) = s.outline.selected_id {
                    s.collapse_all_outline(Some(id), cx);
                }
            }))
            .on_action(cx.listener(|s, _: &OutlinePasteChild, w, cx| {
                s.outline_paste(true, w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineToggleFocus, w, cx| {
                if !s.outline_toggle_focus(w, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|s, _: &OutlineRevealCurrent, w, cx| {
                if !s.outline_reveal_current(w, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|s, _: &OutlineCollapseAll, _, cx| {
                s.collapse_all_outline(None, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineParseAuto, w, cx| {
                s.set_outline_parse_mode(momiji_core::outline::OutlineParseMode::Auto, w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineParseMarkdown, w, cx| {
                s.set_outline_parse_mode(
                    momiji_core::outline::OutlineParseMode::MarkdownHeadings,
                    w,
                    cx,
                );
            }))
            .on_action(cx.listener(|s, _: &OutlineParsePlainText, w, cx| {
                s.set_outline_parse_mode(
                    momiji_core::outline::OutlineParseMode::PlainTextHierarchy,
                    w,
                    cx,
                );
            }))
            .on_action(cx.listener(|s, _: &OutlineParseDisabled, w, cx| {
                s.set_outline_parse_mode(momiji_core::outline::OutlineParseMode::Disabled, w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineSaveSidecar, w, cx| {
                s.outline_save_sidecar_now(w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineJumpLink, w, cx| {
                s.outline_jump_to_link_from_clipboard(w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineExportMarkdown, w, cx| {
                s.outline_export_to_new_tab(
                    momiji_core::outline::OutlineExportFormat::Markdown,
                    w,
                    cx,
                );
            }))
            .on_action(cx.listener(|s, _: &OutlineExportTitles, w, cx| {
                s.outline_export_to_new_tab(
                    momiji_core::outline::OutlineExportFormat::IndentedTitles,
                    w,
                    cx,
                );
            }))
            .on_action(cx.listener(|s, _: &OutlineImportPortable, w, cx| {
                s.outline_import_portable_dialog(w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineExportPortable, w, cx| {
                s.outline_export_portable_tab(w, cx);
            }))
            .on_action(cx.listener(|s, _: &OutlineToggleFullDocument, _, cx| {
                let next = !s.outline.focus_selected_node;
                s.set_outline_focus_selected_node(next, cx);
            }))
            .on_action(cx.listener(|s, _: &CycleTheme, w, cx| {
                s.theme = match s.theme {
                    Theme::System => Theme::Sakura,
                    Theme::Sakura => Theme::Light,
                    Theme::Light => Theme::Dark,
                    Theme::Dark => Theme::System,
                };
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
            }))
            .on_action(cx.listener(|s, _: &ToggleLanguage, _, cx| {
                s.language = match s.language {
                    Language::Japanese => Language::English,
                    Language::English => Language::Japanese,
                };
                install_menus_with_ai(cx, s.language, s.ai.settings.enabled);
                // Phase 8-9-2 (R1-IA-05): tabs still named "untitled" in the other language
                // (no file) follow the new UI language.
                s.relabel_untitled_tabs(cx);
                // Phase 8-6-L1-R1: align standard-dialog language for the next
                // launch and tell the user a restart is required for OS dialogs
                // (in-app UI switches immediately; AppKit reads AppleLanguages
                // at process start). On sync failure, say so in the same status
                // notice (never a modal, never blocks saving).
                match bundle_language::sync_bundle_apple_languages(s.language) {
                    bundle_language::BundleLanguageSync::Failed
                    | bundle_language::BundleLanguageSync::Aborted => {
                        s.notice = Some(SharedString::from(s.t(
                            "OS標準ダイアログの言語を同期できませんでした（OSの言語設定に従います）",
                            "Could not sync OS dialog language (following OS language)",
                        )));
                    }
                    _ => {
                        s.notice = Some(SharedString::from(s.t(
                            "OS標準ダイアログの言語は再起動後に反映されます",
                            "OS dialog language takes effect after restart",
                        )));
                    }
                }
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &EncodingMenu, w, cx| s.choose_encoding(w, cx)))
            .on_action(cx.listener(|s, _: &NewlineMenu, w, cx| s.choose_newline(w, cx)))
            .on_action(cx.listener(|s, _: &SaveWithEncodingMenu, w, cx| {
                s.choose_save_encoding(w, cx)
            }))
            .on_action(cx.listener(|s, _: &LegacyJapanesePreferenceMenu, w, cx| {
                s.choose_legacy_japanese_preference(w, cx)
            }))
            .on_action(cx.listener(|s, _: &EnableAiFromMenu, _, cx| {
                s.panels.show_settings = true;
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &ToggleLanPanel, w, cx| s.toggle_lan_panel(w, cx)))
            .on_action(cx.listener(|s, _: &ToggleAiPanel, w, cx| {
                if !s.ai.settings.enabled {
                    s.panels.show_settings = true;
                } else {
                    s.ai.controller.panel_open = !s.ai.controller.panel_open;
                    if !s.ai.controller.panel_open {
                        s.focus_editor(w, cx);
                    }
                }
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &AiSummarize, w, cx| {
                s.ai_open_feature(crate::ai_features::AiFeatureKind::Summarize, w, cx);
            }))
            .on_action(cx.listener(|s, _: &AiTranslate, w, cx| {
                s.ai_open_feature(crate::ai_features::AiFeatureKind::Translate, w, cx);
            }))
            .on_action(cx.listener(|s, _: &AiProofread, w, cx| {
                s.ai_open_feature(crate::ai_features::AiFeatureKind::Proofread, w, cx);
            }))
            .on_action(cx.listener(|s, _: &AiRewrite, w, cx| {
                s.ai_open_feature(crate::ai_features::AiFeatureKind::Rewrite, w, cx);
            }))
            .on_action(cx.listener(|s, _: &AiFormatMarkdown, w, cx| {
                s.ai_open_feature(crate::ai_features::AiFeatureKind::FormatMarkdown, w, cx);
            }))
            .on_action(cx.listener(|s, _: &AiExplainCode, w, cx| {
                s.ai_open_feature(
                    crate::ai_features::AiFeatureKind::ExplainCodeOrConfig,
                    w,
                    cx,
                );
            }))
            .on_action(cx.listener(|s, _: &AiGenerateOutline, w, cx| {
                s.ai_open_feature(crate::ai_features::AiFeatureKind::GenerateOutline, w, cx);
            }))
            .on_action(cx.listener(|s, _: &AiCustomInstruction, w, cx| {
                s.ai_open_feature(crate::ai_features::AiFeatureKind::CustomInstruction, w, cx);
            }))
            .children(menu_bar)
            .children(main_toolbar)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(43.))
                    .px_3()
                    .bg(colors.chrome)
                    .border_b_1()
                    .border_color(colors.border)
                    // Phase 8-8-5 (IA-06): the tab strip always keeps room (it takes the free
                    // width and never shrinks below `TAB_STRIP_MIN_WIDTH`); the toolbar buttons
                    // give way instead (clipped at the right; each is also in the menus and on
                    // keys).
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w(px(TAB_STRIP_MIN_WIDTH))
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .child(
                                svg()
                                    .path(brand_mark_path())
                                    .w(px(18.))
                                    .h(px(18.))
                                    .flex_shrink_0()
                                    .text_color(colors.accent),
                            )
                            .child(tabs)
                            .child(toolbar_button(
                                "+",
                                colors,
                                cx.listener(|s, _, w, cx| {
                                    if !s.refuse_while_composing(cx) {
                                        s.new_tab(w, cx);
                                    }
                                }),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .ml_2()
                            .min_w_0()
                            .flex_shrink()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            // Phase 8-9-2-R1 (P892-IA-06): Open and Save come first, so a narrow
                            // window clips the view buttons (also in the View menu, on keys and,
                            // for Markdown, in the mode bar) and Compare, not these two.
                            // Phase 8-11-1: Open, Save and the view modes are on the main toolbar;
                            // these text buttons are shown only while it is hidden.
                            .when(legacy_header_buttons, |d| {
                                d.child(toolbar_button(
                                    self.t("開く…", "Open…"),
                                    colors,
                                    cx.listener(|s, _, w, cx| s.open_dialog(w, cx)),
                                ))
                                .child(toolbar_button(
                                    self.t("保存", "Save"),
                                    colors,
                                    cx.listener(|s, _, w, cx| s.save_active(false, w, cx)),
                                ))
                                .child(
                                    div()
                                        .id("mode-text-btn")
                                        .px_2()
                                        .py(px(3.))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .text_size(px(11.))
                                        .bg(if active_mode == outline_panel::TabViewMode::Text {
                                            colors.selected
                                        } else {
                                            colors.chrome
                                        })
                                        .on_click(cx.listener(|s, _, w, cx| {
                                            s.set_tab_view_mode(outline_panel::TabViewMode::Text, w, cx)
                                        }))
                                        .child(self.t("テキスト", "Text")),
                                )
                                .child(
                                    div()
                                        .id("mode-outline-btn")
                                        .px_2()
                                        .py(px(3.))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .text_size(px(11.))
                                        .bg(if active_mode == outline_panel::TabViewMode::Outline {
                                            colors.selected
                                        } else {
                                            colors.chrome
                                        })
                                        .on_click(cx.listener(|s, _, w, cx| {
                                            s.set_tab_view_mode(
                                                outline_panel::TabViewMode::Outline,
                                                w,
                                                cx,
                                            )
                                        }))
                                        .child(self.t("アウトライン", "Outline")),
                                )
                                .child(
                                    div()
                                        .id("mode-md-edit-btn")
                                        .px_2()
                                        .py(px(3.))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .text_size(px(11.))
                                        .bg(
                                            if active_mode == outline_panel::TabViewMode::MarkdownEdit {
                                                colors.selected
                                            } else {
                                                colors.chrome
                                            },
                                        )
                                        .on_click(cx.listener(|s, _, w, cx| {
                                            s.set_tab_view_mode(
                                                outline_panel::TabViewMode::MarkdownEdit,
                                                w,
                                                cx,
                                            )
                                        }))
                                        .child(self.t("MD編集", "MD Edit")),
                                )
                                .child(
                                    div()
                                        .id("mode-md-split-btn")
                                        .px_2()
                                        .py(px(3.))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .text_size(px(11.))
                                        .bg(
                                            if active_mode == outline_panel::TabViewMode::MarkdownSplit
                                            {
                                                colors.selected
                                            } else {
                                                colors.chrome
                                            },
                                        )
                                        .on_click(cx.listener(|s, _, w, cx| {
                                            s.set_tab_view_mode(
                                                outline_panel::TabViewMode::MarkdownSplit,
                                                w,
                                                cx,
                                            )
                                        }))
                                        .child(self.t("分割", "Split")),
                                )
                                .child(
                                    div()
                                        .id("mode-md-preview-btn")
                                        .px_2()
                                        .py(px(3.))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .text_size(px(11.))
                                        .bg(
                                            if active_mode
                                                == outline_panel::TabViewMode::MarkdownPreview
                                            {
                                                colors.selected
                                            } else {
                                                colors.chrome
                                            },
                                        )
                                        .on_click(cx.listener(|s, _, w, cx| {
                                            s.set_tab_view_mode(
                                                outline_panel::TabViewMode::MarkdownPreview,
                                                w,
                                                cx,
                                            )
                                        }))
                                        .child(self.t("プレビュー", "Preview")),
                                )
                            })
                            .child(toolbar_button(
                                self.t("比較", "Compare"),
                                colors,
                                cx.listener(|s, _, _, cx| s.open_compare_dialog(cx)),
                            ))
                            .child(toolbar_button(
                                self.t("LAN 共有", "LAN"),
                                colors,
                                cx.listener(|s, _, w, cx| s.toggle_lan_panel(w, cx)),
                            )),
                    ),
            )
            .children(self.render_recovery_banner(cx))
            .children(self.render_external_conflict_banner(colors, cx))
            .children(find_bar)
            .children(goto_bar)
            .children(completion_bar)
            .children(self.render_markdown_mode_switch(colors, cx))
            .child({
                let diff_view_el = self.render_diff_tab_view(colors, window, cx);
                let folder_view_el = if diff_view_el.is_some() {
                    None
                } else {
                    self.render_folder_compare_tab_view(colors, window, cx)
                };
                let has_diff_view = diff_view_el.is_some() || folder_view_el.is_some();
                let large_view_el = if has_diff_view {
                    None
                } else {
                    self.render_large_file_view(cx)
                };
                let has_large_view = large_view_el.is_some();
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .children(file_tree_pane)
                    .children(if has_diff_view { None } else { outline_pane })
                    .children(diff_view_el)
                    .children(folder_view_el)
                    .children(large_view_el)
                    .when(
                        !has_diff_view
                            && !has_large_view
                            && active_mode == outline_panel::TabViewMode::MarkdownPreview,
                        |d| {
                            d.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .child(self.markdown_preview_element(window, cx)),
                            )
                        },
                    )
                    .when(
                        !has_diff_view
                            && !has_large_view
                            && active_mode == outline_panel::TabViewMode::MarkdownSplit,
                        |d| {
                            let split_ratio = self
                                .tabs
                                .get(self.active)
                                .and_then(|t| t.markdown_split_ratio)
                                .unwrap_or(self.markdown_cfg.split_ratio);
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .w(relative(split_ratio))
                                    .min_w(px(180.0))
                                    .min_h_0()
                                    .overflow_hidden()
                                    .capture_any_mouse_down(
                                        cx.listener(Self::keep_composition_on_right_press),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(|s, ev: &gpui::MouseDownEvent, w, cx| {
                                            s.open_editor_menu(ev, w, cx);
                                        }),
                                    )
                                    .child(self.editor.clone()),
                            )
                            .child(
                                div()
                                    .id("md-split-divider")
                                    .w(px(6.0))
                                    .h_full()
                                    .bg(colors.border)
                                    .cursor_col_resize()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|s, _, _, cx| {
                                            s.markdown_cfg.dragging_split = true;
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .child(self.markdown_preview_element(window, cx)),
                            )
                        },
                    )
                    .when(
                        !has_diff_view
                            && !has_large_view
                            && !matches!(
                                active_mode,
                                outline_panel::TabViewMode::MarkdownPreview
                                    | outline_panel::TabViewMode::MarkdownSplit
                            ),
                        |d| {
                            d.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .capture_any_mouse_down(
                                        cx.listener(Self::keep_composition_on_right_press),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(|s, ev: &gpui::MouseDownEvent, w, cx| {
                                            s.open_editor_menu(ev, w, cx);
                                        }),
                                    )
                                    .child(self.editor.clone()),
                            )
                        },
                    )
                    .children(if has_diff_view { None } else { preview })
                    .children(settings_panel)
                    .children(self.render_ai_side_panel(colors, window, cx))
                    .children(self.render_lan_panel(window, cx))
            })
            .children(bottom_panel)
            .children(fn_key_bar)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(27.))
                    .px_3()
                    .border_t_1()
                    .border_color(colors.border)
                    .bg(colors.chrome)
                    .text_size(px(11.))
                    .text_color(colors.secondary)
                    // Phase 8-8-2: the save state (unsaved, read-only, ...) is always
                    // shown, a notice follows it and takes only the width that is
                    // left, cut short with an ellipsis (click it for the full text),
                    // and the right-hand essentials (mount and sync warnings, position,
                    // selection, encoding, BOM and line ending) never shrink. The startup hint about files
                    // left in place may be cut short too.
                    .child(div().id("status-save").flex_shrink_0().child(status))
                    .children(self.notice.clone().map(|notice| {
                        div()
                            .id("status-notice")
                            .flex_1()
                            // Basis 0: the notice only takes the width the right-hand
                            // side leaves, it never makes that side shrink (MEDIUM-3).
                            .flex_basis(px(0.))
                            .min_w_0()
                            .ml_2()
                            .mr_3()
                            .truncate()
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, w, cx| s.show_notice_detail(w, cx)))
                            .child(if status.is_empty() {
                                notice
                            } else {
                                SharedString::from(format!("/ {notice}"))
                            })
                    }))
                    .children(kept_notice.as_ref().map(|kept| {
                        div()
                            .flex_1()
                            .flex_basis(px(0.))
                            .min_w_0()
                            .ml_1()
                            .mr_3()
                            .truncate()
                            .child(if self.notice.is_some() || !status.is_empty() {
                                SharedString::from(format!("/ {kept}"))
                            } else {
                                kept.clone()
                            })
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_3()
                            .flex_shrink()
                            .min_w_0()
                            .overflow_hidden()
                            .when(!narrow, |d| {
                                d.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_3()
                                        .flex_shrink()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(format!("BM:{bookmark_count}"))
                                        .child(
                                            div()
                                                .id("status-font-size")
                                                .px_2()
                                                .py(px(1.))
                                                .rounded_sm()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.selected))
                                                .on_click(
                                                    cx.listener(|s, _, w, cx| s.reset_font_size(w, cx)),
                                                )
                                                .child(format!("{:.0}pt", self.font_size)),
                                        )
                                        .child(toolbar_button(
                                            file_type_label,
                                            colors,
                                            cx.listener(|s, _, w, cx| {
                                                s.run_phase4_command(
                                                    CommandId::CycleFileType,
                                                    CommandArgs::None,
                                                    w,
                                                    cx,
                                                )
                                            }),
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .id("status-essentials")
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .flex_shrink_0()
                                    .children(self.render_lan_status(colors, cx))
                                    // Network / unverified mount and sync warnings are
                                    // safety information: always shown (MEDIUM-3).
                                    // Phase 8-10-1: changes other programs made to open files.
                                    .children(external_status.map(|(label, to_check)| {
                                        div()
                                            .id("external-status")
                                            .cursor_pointer()
                                            .when(to_check, |d| d.text_color(colors.accent))
                                            .hover(|s| s.bg(colors.selected))
                                            .on_click(cx.listener(|s, _, w, cx| {
                                                s.external_show_next(w, cx);
                                            }))
                                            .child(label)
                                    }))
                                    .children(mount_status.map(|(label, color)| {
                                        div().id("mount-status").text_color(color).child(label)
                                    }))
                                    .children(sync_status.map(|(label, color)| {
                                        div().id("sync-status").text_color(color).child(label)
                                    }))
                                    .child(format!(
                                        "{} {} : {}",
                                        self.t("行・列", "Ln · Col"),
                                        line + 1,
                                        column
                                    ))
                                    .children(selection_label)
                                    .child(
                                        div()
                                            .id("status-vi-mode")
                                            .px_1()
                                            .py(px(1.))
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .when(vi_active, |d| d.text_color(colors.accent))
                                            .hover(|s| s.bg(colors.selected))
                                            .on_click(cx.listener(|s, _, _, cx| s.toggle_vi_mode(cx)))
                                            .child(vi_label),
                                    )
                                    .child(overwrite_label)
                                    .child(toolbar_button(
                                        self.t("形式", "Format"),
                                        colors,
                                        cx.listener(|s, _, w, cx| s.choose_format_action(w, cx)),
                                    ))
                                    .child(format),
                            ),
                    ),
            )
            .children(outline_popup_overlay)
            .child(div().absolute().size_0().track_focus(&self.shell_focus))
            .children(self.render_compare_dialog_overlay(colors, cx))
            .children(self.render_tab_context_menu_overlay(colors, cx))
            .children(self.render_editor_menu(colors, window, cx))
            .children(self.render_about_overlay(colors, cx));
        self.with_recovery_confirm(shell, colors, window, cx)
    }
}

/// The settings file handle and the generation of the last settings written to it (Phase
/// 8-8-5, background settings save).
pub(super) struct SettingsSaveState {
    handle: Option<SettingsFileHandle>,
    written_generation: u64,
}

/// Writes `layer` (taken at `generation`) unless a newer generation was already written.
/// `None`: nothing written (no settings path, or newer settings already on disk).
fn write_user_settings(
    state: &std::sync::Mutex<SettingsSaveState>,
    layer: &SettingsLayer,
    path: Option<std::path::PathBuf>,
    generation: u64,
) -> Option<Result<(), crate::settings::SettingsFileError>> {
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.written_generation > generation {
        return None;
    }
    if state.handle.is_none() {
        state.handle = Some(SettingsFileHandle::Missing(path?));
    }
    let handle = state.handle.as_mut()?;
    let result = layer.save_checked(handle);
    // Even a failed write ends the turn of older settings: they must not land after it.
    state.written_generation = generation;
    Some(result)
}

#[cfg(test)]
mod settings_save_tests {
    use super::{SettingsSaveState, write_user_settings};
    use crate::settings::{SETTINGS_SCHEMA_VERSION, SettingsLayer};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    fn layer(value: &str) -> SettingsLayer {
        let mut entries = BTreeMap::new();
        entries.insert("ui.theme".to_owned(), value.to_owned());
        SettingsLayer::new(SETTINGS_SCHEMA_VERSION, entries).expect("schema version")
    }

    /// Phase 8-8-5: an older background write that gets the lock after a newer write never
    /// puts the older settings on disk.
    #[test]
    fn an_older_settings_write_never_replaces_a_newer_one() {
        let dir = std::env::temp_dir().join(format!("momiji-p885-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.toml");
        let state = Mutex::new(SettingsSaveState {
            handle: None,
            written_generation: 0,
        });
        assert!(matches!(
            write_user_settings(&state, &layer("dark"), Some(path.clone()), 2),
            Some(Ok(()))
        ));
        assert!(write_user_settings(&state, &layer("light"), Some(path.clone()), 1).is_none());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("dark") && !text.contains("light"), "{text}");
        assert!(matches!(
            write_user_settings(&state, &layer("sakura"), Some(path.clone()), 3),
            Some(Ok(()))
        ));
        assert!(std::fs::read_to_string(&path).unwrap().contains("sakura"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 10-4: the settings of a quit are written only when they differ from the file.
    #[test]
    fn unchanged_settings_are_not_written_again() {
        let dir = std::env::temp_dir().join(format!("momiji-p104-same-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.toml");
        let state = Mutex::new(SettingsSaveState {
            handle: None,
            written_generation: 0,
        });
        let save = |value: &str, n| write_user_settings(&state, &layer(value), None, n).unwrap();
        write_user_settings(&state, &layer("dark"), Some(path.clone()), 1)
            .unwrap()
            .unwrap();
        let written = || std::fs::metadata(&path).unwrap().modified().unwrap();
        let first = written();
        std::thread::sleep(std::time::Duration::from_millis(30));
        save("dark", 2).unwrap();
        assert_eq!(written(), first, "the same settings were written again");
        save("light", 3).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("light"));
        // A file somebody else changed is still a conflict, also with the settings unchanged.
        std::fs::write(&path, "version = 1\n# by hand\n").unwrap();
        assert!(save("light", 4).is_err());
        assert!(std::fs::read_to_string(&path).unwrap().contains("by hand"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P92-IA-05: a write that takes long holds the lock; the write of quitting waits for it and
    /// comes last. A write that fails does not keep the next one from writing.
    #[test]
    fn a_slow_or_failed_settings_write_does_not_lose_the_next_one() {
        let dir = std::env::temp_dir().join(format!("momiji-p92r1-slow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.toml");
        let state = Mutex::new(SettingsSaveState {
            handle: None,
            written_generation: 0,
        });
        let slow = std::time::Duration::from_millis(400);
        let held = state.lock().unwrap();
        let begun = std::time::Instant::now();
        std::thread::scope(|scope| {
            let quit =
                scope.spawn(|| write_user_settings(&state, &layer("quit"), Some(path.clone()), 2));
            std::thread::sleep(slow);
            drop(held);
            assert!(matches!(quit.join().unwrap(), Some(Ok(()))));
        });
        assert!(begun.elapsed() >= slow);
        assert!(write_user_settings(&state, &layer("old"), Some(path.clone()), 1).is_none());
        assert!(std::fs::read_to_string(&path).unwrap().contains("quit"));

        let blocked = dir.join("file");
        std::fs::write(&blocked, b"not a folder").unwrap();
        let state = Mutex::new(SettingsSaveState {
            handle: None,
            written_generation: 0,
        });
        let path = blocked.join("settings.toml");
        assert!(matches!(
            write_user_settings(&state, &layer("first"), Some(path.clone()), 1),
            Some(Err(_))
        ));
        std::fs::remove_file(&blocked).unwrap(); // The place can be used again.
        let next = write_user_settings(&state, &layer("second"), Some(path.clone()), 2);
        assert!(matches!(next, Some(Ok(()))), "{next:?}");
        assert!(std::fs::read_to_string(&path).unwrap().contains("second"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P92-IA-05: many changes in a row with their background writes in any order, then the
    /// write of quitting at once: it waits for a write that is running, and the last settings
    /// are what is on disk, also after the older writes had their turn.
    #[test]
    fn quitting_right_after_many_changes_keeps_the_last_settings() {
        let dir = std::env::temp_dir().join(format!("momiji-p92r1-quit-{}", std::process::id()));
        for round in 0..5 {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("settings.toml");
            let state = Mutex::new(SettingsSaveState {
                handle: None,
                written_generation: 0,
            });
            let begun = std::sync::Barrier::new(13);
            std::thread::scope(|scope| {
                for generation in 1..=12 {
                    let (state, path, begun) = (&state, path.clone(), &begun);
                    scope.spawn(move || {
                        let layer = layer(&format!("theme{generation}"));
                        begun.wait();
                        write_user_settings(state, &layer, Some(path), generation)
                    });
                }
                begun.wait();
                let quit = write_user_settings(&state, &layer("last"), Some(path.clone()), 13);
                assert!(matches!(quit, Some(Ok(()))), "round {round}");
                assert!(std::fs::read_to_string(&path).unwrap().contains("last"));
            });
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("last") && !text.contains("theme1"), "{text}");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
