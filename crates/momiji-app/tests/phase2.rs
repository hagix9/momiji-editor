// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::ops::Range;

use momiji_app::{
    App, AppError, CommandArgs, CommandId, CommandResult, Mode, ViewId,
    settings::{
        CompatibilityProfile, CompatibilityStatus, Issue, Language, OperatingSystem,
        ResolvedSettings, SETTINGS_SCHEMA_VERSION, SettingsLayer, SettingsLayers, Source, Theme,
    },
};
use momiji_core::{BytePos, Selection, Utf16Pos};

fn new_view(text: &str) -> (App, ViewId) {
    let mut app = App::new();
    let id = app.create_document(text).unwrap();
    let view = app.add_view(id, Mode::Text).unwrap();
    app.focus(view).unwrap();
    (app, view)
}

fn select(app: &mut App, view: ViewId, anchor: usize, head: usize) {
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(anchor),
            head: BytePos(head),
        }]),
    )
    .unwrap();
}

fn body(app: &App, view: ViewId) -> String {
    app.snapshot(view).unwrap().chunks().collect()
}

fn visible(app: &App, view: ViewId) -> String {
    app.visible_snapshot(view).unwrap().chunks().collect()
}

fn utf16(range: Range<usize>) -> Range<Utf16Pos> {
    Utf16Pos(range.start)..Utf16Pos(range.end)
}

fn layer(entries: &[(&str, &str)]) -> SettingsLayer {
    SettingsLayer::new(
        SETTINGS_SCHEMA_VERSION,
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
    )
    .unwrap()
}

#[test]
fn schema_precedence_origin_unknown_and_policy_are_separate() {
    assert!(SettingsLayer::new(SETTINGS_SCHEMA_VERSION + 1, BTreeMap::new()).is_err());
    let user = layer(&[
        ("editor.tab_width", "5"),
        ("ui.theme", "dark"),
        ("ui.language", "en"),
    ]);
    let file_type = layer(&[("editor.tab_width", "6")]);
    let workspace = layer(&[
        ("editor.tab_width", "255"),
        ("permissions.external_commands", "true"),
        ("permissions.network", "true"),
        ("future.opaque", "  preserved  "),
    ]);
    let document = layer(&[("editor.tab_width", "7")]);
    let view = layer(&[("editor.soft_wrap", "true")]);
    let result = ResolvedSettings::resolve(
        OperatingSystem::Windows,
        CompatibilityProfile::Sakura,
        SettingsLayers {
            user: Some(&user),
            file_type: Some(&file_type),
            workspace: Some(&workspace),
            document: Some(&document),
            view: Some(&view),
        },
    );
    assert_eq!(result.compatibility, CompatibilityStatus::Unmeasured);
    assert_eq!(result.tab_width.value, 7);
    assert_eq!(result.tab_width.source, Source::Document);
    assert_eq!(result.language.value, Language::English);
    assert_eq!(result.theme.value, Theme::Dark);
    assert!(result.soft_wrap.value);
    assert_eq!(result.soft_wrap.source, Source::View);
    assert_eq!(
        result.shortcuts[&CommandId::Redo].value.as_deref(),
        Some("Ctrl+Y")
    );
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|d| d.issue == Issue::PolicySetting)
            .count(),
        2
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.issue == Issue::InvalidValue)
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.issue == Issue::UnknownKey)
    );
    assert_eq!(workspace.entries()["future.opaque"], "  preserved  ");
}

#[test]
fn shortcuts_reject_reservations_and_collisions_but_allow_swaps() {
    let user = layer(&[
        ("keys.edit.undo", "cmd+s"),
        ("keys.file.save", "Cmd+Z"),
        ("keys.file.save_as", "Alt+Cmd+Esc"),
    ]);
    let workspace = layer(&[("keys.edit.redo", "CMD+S")]);
    let result = ResolvedSettings::resolve(
        OperatingSystem::MacOs,
        CompatibilityProfile::Momiji,
        SettingsLayers {
            user: Some(&user),
            workspace: Some(&workspace),
            ..Default::default()
        },
    );
    assert_eq!(
        result.shortcuts[&CommandId::Undo].value.as_deref(),
        Some("Cmd+S")
    );
    assert_eq!(
        result.shortcuts[&CommandId::Save].value.as_deref(),
        Some("Cmd+Z")
    );
    assert_eq!(
        result.shortcuts[&CommandId::Redo].value.as_deref(),
        Some("Cmd+Shift+Z")
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.issue == Issue::ReservedShortcut)
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.issue == Issue::ConflictingShortcut)
    );
    let linux = ResolvedSettings::resolve(
        OperatingSystem::Linux,
        CompatibilityProfile::Momiji,
        SettingsLayers::default(),
    );
    assert_eq!(
        linux.shortcuts[&CommandId::Redo].source,
        Source::OsStandard(OperatingSystem::Linux)
    );
}

#[test]
fn viewport_anchor_follows_edits_and_is_independent_of_view_mode() {
    let (mut app, primary) = new_view("前😀後");
    let id = app.view_state(primary).unwrap().document;
    let side = app.add_view(id, Mode::Outline).unwrap();
    app.set_viewport(side, BytePos(7)).unwrap();
    select(&mut app, primary, 3, 7);
    app.dispatch(
        primary,
        CommandId::ReplaceSelection,
        CommandArgs::Text("東京".into()),
    )
    .unwrap();
    assert_eq!(app.view_state(side).unwrap().viewport, BytePos(9));
    assert_eq!(app.view_state(primary).unwrap().viewport, BytePos(0));
    app.dispatch(side, CommandId::SetMode, CommandArgs::Mode(Mode::Markdown))
        .unwrap();
    assert_eq!(app.view_state(side).unwrap().viewport, BytePos(9));
    app.dispatch(side, CommandId::Undo, CommandArgs::None)
        .unwrap();
    assert_eq!(app.view_state(side).unwrap().viewport, BytePos(7));
}

#[test]
fn stable_command_ids_and_argument_errors_preserve_state() {
    for id in CommandId::ALL {
        assert_eq!(CommandId::from_key(id.key()), Some(id));
    }
    let (mut app, view) = new_view("前😀後");
    assert!(matches!(
        app.dispatch(view, CommandId::Undo, CommandArgs::Text("unused".into())),
        Err(AppError::CommandArgumentMismatch)
    ));
    assert_eq!(body(&app, view), "前😀後");
    assert_eq!(app.view_state(view).unwrap().undo_depth, 0);
}

#[test]
fn regular_edits_put_caret_after_a_new_crlf() {
    let (mut app, view) = new_view("A\nB");
    select(&mut app, view, 1, 1);
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("\r".into()),
    )
    .unwrap();
    assert_eq!(body(&app, view), "A\r\nB");
    assert_eq!(
        app.view_state(view).unwrap().selections,
        vec![Selection::caret(BytePos(3))]
    );
    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    app.dispatch(view, CommandId::Redo, CommandArgs::None)
        .unwrap();
    assert_eq!(
        app.view_state(view).unwrap().selections,
        vec![Selection::caret(BytePos(3))]
    );

    let (mut app, view) = new_view("A\rxz\nB");
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![
            Selection {
                anchor: BytePos(2),
                head: BytePos(3),
            },
            Selection {
                anchor: BytePos(3),
                head: BytePos(4),
            },
        ]),
    )
    .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text(String::new()),
    )
    .unwrap();
    assert_eq!(body(&app, view), "A\r\nB");
    assert_eq!(
        app.view_state(view).unwrap().selections,
        vec![Selection::caret(BytePos(3))]
    );
}

#[test]
fn ime_selected_emoji_updates_caret_and_commits_once() {
    let (mut app, view) = new_view("前😀後");
    select(&mut app, view, 7, 3);
    assert!(app.ime_state(view).unwrap().selection_reversed);
    assert_eq!(app.ime_state(view).unwrap().selected, utf16(1..3));
    for (text, caret) in [("と", 1), ("とうきょう", 5), ("とうきょう", 4)] {
        app.ime_set_marked(view, None, text, Some(utf16(caret..caret)))
            .unwrap();
        assert_eq!(
            app.ime_state(view).unwrap().selected,
            utf16(1 + caret..1 + caret)
        );
        assert!(!app.ime_state(view).unwrap().selection_reversed);
        assert_eq!(body(&app, view), "前😀後");
        assert!(!app.view_state(view).unwrap().dirty);
    }
    assert_eq!(app.ime_state(view).unwrap().marked, Some(utf16(1..6)));
    assert_eq!(visible(&app, view), "前とうきょう後");
    app.ime_commit(view, None, "東京").unwrap();
    assert_eq!(body(&app, view), "前東京後");
    assert_eq!(app.ime_state(view).unwrap().marked, None);
    assert_eq!(app.ime_state(view).unwrap().selected, utf16(3..3));
    assert_eq!(app.view_state(view).unwrap().undo_depth, 1);
    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    assert_eq!(body(&app, view), "前😀後");
    assert!(app.ime_state(view).unwrap().selection_reversed);
    assert_eq!(app.ime_state(view).unwrap().selected, utf16(1..3));
    app.dispatch(view, CommandId::Redo, CommandArgs::None)
        .unwrap();
    assert_eq!(body(&app, view), "前東京後");
}

#[test]
fn ime_explicit_coordinates_are_relative_to_inserted_text() {
    let (mut app, view) = new_view("A🙂Z");
    app.ime_set_marked(view, Some(utf16(1..3)), "é🙂", Some(utf16(1..3)))
        .unwrap();
    assert_eq!(visible(&app, view), "Aé🙂Z");
    assert_eq!(app.ime_state(view).unwrap().marked, Some(utf16(1..4)));
    assert_eq!(app.ime_state(view).unwrap().selected, utf16(2..4));
    let queried = app.ime_text(view, utf16(2..4)).unwrap();
    assert_eq!(queried.text, "🙂");
    assert_eq!(queried.actual, utf16(2..4));
}

#[test]
fn ime_combining_zwj_and_out_of_range_are_safe() {
    let (mut app, view) = new_view("前後");
    app.ime_set_marked(view, Some(utf16(1..1)), "か\u{3099}👩‍💻", Some(utf16(2..7)))
        .unwrap();
    assert_eq!(
        app.ime_text(view, app.ime_state(view).unwrap().selected)
            .unwrap()
            .text,
        "👩‍💻"
    );
    app.ime_set_marked(view, None, "仮", Some(utf16(99..usize::MAX)))
        .unwrap();
    assert_eq!(app.ime_state(view).unwrap().selected, utf16(2..2));
    let queried = app.ime_text(view, utf16(2..99)).unwrap();
    assert_eq!(queried.text, "後");
    assert_eq!(queried.actual, utf16(2..3));
}

#[test]
fn ime_cancellation_and_focus_never_publish_draft_state() {
    let (mut app, view) = new_view("前😀後");
    let other = app
        .add_view(app.view_state(view).unwrap().document, Mode::Markdown)
        .unwrap();
    select(&mut app, view, 7, 3);
    let before = app.view_state(view).unwrap();
    app.ime_set_marked(view, None, "東京", None).unwrap();
    assert_eq!(visible(&app, other), "前😀後");
    assert!(matches!(
        app.dispatch(other, CommandId::Undo, CommandArgs::None),
        Err(AppError::CompositionInProgress)
    ));
    app.ime_cancel(view).unwrap();
    assert_eq!(app.view_state(view).unwrap(), before);
    assert_eq!(visible(&app, view), "前😀後");
    app.ime_set_marked(view, None, "東京", None).unwrap();
    app.focus(other).unwrap();
    assert!(matches!(
        app.ime_commit(view, None, "東京"),
        Err(AppError::InputNotFocused)
    ));
    assert_eq!(app.view_state(view).unwrap(), before);
}

#[test]
fn ime_disjoint_explicit_replacements_preserve_intervening_text() {
    let (mut app, view) = new_view("前😀なか🙂後");
    app.ime_set_marked(view, Some(utf16(1..3)), "東京", None)
        .unwrap();
    app.ime_set_marked(view, Some(utf16(5..7)), "漢字", None)
        .unwrap();
    assert_eq!(app.ime_state(view).unwrap().marked, Some(utf16(5..7)));
    assert_eq!(visible(&app, view), "前東京なか漢字後");
    app.ime_unmark(view).unwrap();
    assert_eq!(body(&app, view), "前東京なか漢字後");
    assert_eq!(app.view_state(view).unwrap().undo_depth, 1);
    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    assert_eq!(body(&app, view), "前😀なか🙂後");
}

#[test]
fn ime_empty_composition_has_no_history() {
    let (mut app, view) = new_view("");
    app.ime_set_marked(view, None, "仮", None).unwrap();
    app.ime_set_marked(view, None, "", Some(utf16(99..99)))
        .unwrap();
    assert_eq!(app.ime_state(view).unwrap().marked, None);
    assert_eq!(app.ime_state(view).unwrap().selected, utf16(0..0));
    app.ime_unmark(view).unwrap();
    assert!(!app.view_state(view).unwrap().dirty);
    assert_eq!(app.view_state(view).unwrap().undo_depth, 0);
}

#[test]
fn ime_empty_marked_text_cancels_overlay_and_restores_selected_emoji() {
    let (mut app, view) = new_view("前😀後");
    select(&mut app, view, 3, 7);
    let before = app.view_state(view).unwrap();
    app.ime_set_marked(view, None, "とうきょう", Some(utf16(5..5)))
        .unwrap();
    assert_eq!(visible(&app, view), "前とうきょう後");
    app.ime_set_marked(view, None, "とうきょう", Some(utf16(4..4)))
        .unwrap();
    assert_eq!(app.ime_state(view).unwrap().selected, utf16(5..5));
    // OS IME Escape sends an empty marked text update to clear preedit.
    app.ime_set_marked(view, None, "", Some(utf16(0..0)))
        .unwrap();
    assert_eq!(body(&app, view), "前😀後");
    assert_eq!(visible(&app, view), "前😀後");
    assert_eq!(app.ime_state(view).unwrap().marked, None);
    assert_eq!(app.ime_state(view).unwrap().selected, utf16(1..3));
    assert_eq!(app.view_state(view).unwrap(), before);
    app.ime_unmark(view).unwrap();
    assert_eq!(body(&app, view), "前😀後");
    assert_eq!(visible(&app, view), "前😀後");
    assert!(!app.view_state(view).unwrap().dirty);
    assert_eq!(app.view_state(view).unwrap().undo_depth, 0);
}

#[test]
fn ime_invalid_ranges_leave_existing_draft_untouched() {
    let (mut app, view) = new_view("前後");
    app.ime_set_marked(view, Some(utf16(1..1)), "仮", None)
        .unwrap();
    let before = app.ime_state(view).unwrap();
    assert!(
        app.ime_set_marked(view, None, "東京", Some(utf16((2..3).end..(0..1).start)))
            .is_err()
    );
    assert_eq!(app.ime_state(view).unwrap(), before);
    assert_eq!(visible(&app, view), "前仮後");
}

#[test]
fn ime_repairs_surrogate_offsets_and_preserves_crlf() {
    let (mut app, view) = new_view("A😀\r\nZ");
    // The UTF-16 offset inside the surrogate is repaired to the end of the emoji.
    let repaired = app.ime_text(view, utf16(1..2)).unwrap();
    assert_eq!(repaired.text, "😀");
    assert_eq!(repaired.actual, utf16(1..3));
    app.ime_commit(view, Some(utf16(4..4)), "仮").unwrap();
    assert_eq!(body(&app, view), "A😀\r\n仮Z");
    assert_eq!(app.ime_state(view).unwrap().selected, utf16(6..6));
}

#[test]
fn newline_status_tracks_multi_selection_and_history_across_crlf_boundaries() {
    use momiji_storage::{LineEnding, LineEndings};

    let original = "前\rX\n後\rQ\n末\r\n";
    let (mut app, view) = new_view(original);
    assert_eq!(
        app.line_endings(view).unwrap(),
        LineEndings::count(original)
    );
    let selections = ["X", "Q"]
        .map(|letter| {
            let at = original.find(letter).unwrap();
            Selection {
                anchor: BytePos(at),
                head: BytePos(at + 1),
            }
        })
        .to_vec();
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(selections),
    )
    .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("".into()),
    )
    .unwrap();
    assert_eq!(body(&app, view), "前\r\n後\r\n末\r\n");
    assert_eq!(
        app.line_endings(view).unwrap(),
        LineEndings {
            lf: 0,
            crlf: 3,
            cr: 0
        }
    );
    app.convert_line_endings(view, LineEnding::Lf).unwrap();
    assert_eq!(body(&app, view), "前\n後\n末\n");
    assert_eq!(
        app.line_endings(view).unwrap(),
        LineEndings {
            lf: 3,
            crlf: 0,
            cr: 0
        }
    );
    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    assert_eq!(app.line_endings(view).unwrap().crlf, 3);
    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    assert_eq!(body(&app, view), original);
    assert_eq!(
        app.line_endings(view).unwrap(),
        LineEndings::count(original)
    );
    app.dispatch(view, CommandId::Redo, CommandArgs::None)
        .unwrap();
    assert_eq!(app.line_endings(view).unwrap().crlf, 3);
}

#[cfg(any(target_os = "macos", windows))]
mod storage_integration {
    use super::*;
    use momiji_app::{OpenDocument, SaveJob, SaveStatus};
    use momiji_storage::{Conflict, Encoding, FileError, LineEnding};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let temp = std::env::temp_dir();
            let path = temp.join(format!(
                "momiji-app-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn case(&self, label: &str) -> PathBuf {
            self.0.join(label)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn opened(path: &Path, encoding: Encoding) -> (App, ViewId) {
        let mut app = App::new();
        let loaded = OpenDocument::load(path, Some(encoding)).unwrap();
        let document = app.attach_opened(loaded).unwrap();
        let view = app.add_view(document, Mode::Text).unwrap();
        (app, view)
    }

    fn replace(app: &mut App, view: ViewId, range: Range<usize>, text: &str) {
        select(app, view, range.start, range.end);
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(text.into()),
        )
        .unwrap();
    }

    fn job(app: &mut App, view: ViewId, target: Option<PathBuf>) -> SaveJob {
        let (command, arg) = match target {
            Some(path) => (CommandId::SaveAs, CommandArgs::SaveAs(path)),
            None => (CommandId::Save, CommandArgs::None),
        };
        let CommandResult::SaveRequested(job) = app.dispatch(view, command, arg).unwrap() else {
            panic!("save request should produce a job");
        };
        job
    }

    #[test]
    fn explicit_encoding_reload_and_probe_preserve_unsaved_changes_and_save_baseline() {
        let dir = Temp::new();
        let path = dir.case("synthetic.txt");
        std::fs::write(&path, b"a\x81\x60z\r\n").unwrap();
        let (mut app, view) = opened(&path, Encoding::Cp932);
        assert_eq!(body(&app, view), "a～z\r\n");
        let before = app.view_state(view).unwrap().revision;
        let reinterpreted = OpenDocument::load(&path, Some(Encoding::ShiftJis)).unwrap();
        app.reload_opened(view, before, reinterpreted).unwrap();
        assert_eq!(body(&app, view), "a〜z\r\n");
        assert_eq!(app.file_info(view).unwrap().encoding, Encoding::ShiftJis);
        assert!(app.external_check(view).unwrap().unwrap().run().is_ok());

        let before = app.view_state(view).unwrap().revision;
        let premature_reload = OpenDocument::load(&path, Some(Encoding::Cp932)).unwrap();
        replace(&mut app, view, 0..1, "b");
        assert!(matches!(
            app.reload_opened(view, before, premature_reload),
            Err(AppError::ReloadWouldDiscardChanges)
        ));
        assert_eq!(body(&app, view), "b〜z\r\n");
        std::fs::write(&path, b"c\x81\x60z\r\n").unwrap();
        assert!(matches!(
            app.external_check(view).unwrap().unwrap().run(),
            Err(AppError::Storage(FileError::Conflict(
                Conflict::FileChanged
            )))
        ));
        let save = job(&mut app, view, None);
        assert!(app.complete_save(save.run()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"c\x81\x60z\r\n");
        assert_eq!(body(&app, view), "b〜z\r\n");
        assert!(app.view_state(view).unwrap().dirty);
    }

    #[test]
    fn newline_conversion_keeps_noncanonical_source_bytes() {
        let dir = Temp::new();
        let path = dir.case("synthetic.txt");
        let raw = b"a\x87\x90z\r\n\r\n";
        std::fs::write(&path, raw).unwrap();
        let (mut app, view) = opened(&path, Encoding::Cp932);
        app.convert_line_endings(view, LineEnding::Lf).unwrap();
        assert_eq!(app.line_endings(view).unwrap().lf, 2);
        let save = job(&mut app, view, None);
        app.complete_save(save.run()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"a\x87\x90z\n\n");
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(app.line_endings(view).unwrap().crlf, 2);
        let save = job(&mut app, view, None);
        app.complete_save(save.run()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), raw);
    }

    #[test]
    fn save_preserves_noncanonical_cp932_across_disjoint_edits_undo_and_redo() {
        // This CP932 byte pair decodes to the same scalar as canonical 0x81E0.
        let dir = Temp::new();
        let path = dir.case("cp932.txt");
        let raw = b"a\x87\x90z\r\n";
        std::fs::write(&path, raw).unwrap();
        let (mut app, view) = opened(&path, Encoding::Cp932);
        assert_eq!(body(&app, view), "a≒z\r\n");
        replace(&mut app, view, 0..1, "b");
        replace(&mut app, view, 4..5, "y");
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        let save = job(&mut app, view, None);
        app.complete_save(save.run()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"b\x87\x90z\r\n");
        app.dispatch(view, CommandId::Redo, CommandArgs::None)
            .unwrap();
        let save = job(&mut app, view, None);
        app.complete_save(save.run()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"b\x87\x90y\r\n");
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        replace(&mut app, view, 1..4, "*");
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        let save = job(&mut app, view, None);
        app.complete_save(save.run()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"b\x87\x90z\r\n");
    }

    #[test]
    fn saving_snapshot_does_not_mark_later_edits_clean() {
        let dir = Temp::new();
        let path = dir.case("normal.txt");
        std::fs::write(&path, "前😀後").unwrap();
        let (mut app, view) = opened(&path, Encoding::Utf8);
        replace(&mut app, view, 3..7, "東京");
        let saved = app.view_state(view).unwrap().revision;
        let save = job(&mut app, view, None);
        assert_eq!(app.view_state(view).unwrap().save, SaveStatus::InProgress);
        assert!(matches!(
            app.dispatch(view, CommandId::Save, CommandArgs::None),
            Err(AppError::SaveInProgress)
        ));
        replace(&mut app, view, 9..12, "駅");
        app.complete_save(save.run()).unwrap();
        let state = app.view_state(view).unwrap();
        assert!(state.dirty);
        assert_eq!(state.saved_revision, saved);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "前東京後");
        assert_eq!(body(&app, view), "前東京駅");
        let save = job(&mut app, view, None);
        app.complete_save(save.run()).unwrap();
        assert!(!app.view_state(view).unwrap().dirty);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "前東京駅");
    }

    #[test]
    fn save_conflict_keeps_disk_and_edit_and_save_as_is_exclusive() {
        let dir = Temp::new();
        let path = dir.case("normal.txt");
        let alternate = dir.case("alternate.txt");
        std::fs::write(&path, "before").unwrap();
        let (mut app, view) = opened(&path, Encoding::Utf8);
        replace(&mut app, view, 0..6, "editor");
        std::fs::write(&path, "remote").unwrap();
        let save = job(&mut app, view, None);
        assert!(app.complete_save(save.run()).is_err());
        assert_eq!(app.view_state(view).unwrap().save, SaveStatus::Conflicted);
        assert!(app.view_state(view).unwrap().dirty);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "remote");
        assert_eq!(body(&app, view), "editor");
        let save = job(&mut app, view, Some(path.clone()));
        assert!(app.complete_save(save.run()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "remote");
        let save = job(&mut app, view, Some(alternate.clone()));
        app.complete_save(save.run()).unwrap();
        assert_eq!(std::fs::read_to_string(&alternate).unwrap(), "editor");
        replace(&mut app, view, 0..6, "edited");
        let save = job(&mut app, view, None);
        app.complete_save(save.run()).unwrap();
        assert_eq!(std::fs::read_to_string(&alternate).unwrap(), "edited");
    }

    #[test]
    fn invalid_opened_bytes_remain_read_only_and_can_be_copied() {
        let dir = Temp::new();
        let path = dir.case("invalid.txt");
        let alternate = dir.case("copy.txt");
        std::fs::write(&path, [b'a', 0xff, b'z']).unwrap();
        let (mut app, view) = opened(&path, Encoding::Utf8);
        app.focus(view).unwrap();
        assert!(app.view_state(view).unwrap().read_only);
        assert!(matches!(
            app.ime_set_marked(view, None, "仮", None),
            Err(AppError::Edit(momiji_core::EditError::ReadOnly))
        ));
        let save = job(&mut app, view, Some(alternate.clone()));
        app.complete_save(save.run()).unwrap();
        assert_eq!(std::fs::read(&alternate).unwrap(), [b'a', 0xff, b'z']);
        assert_eq!(std::fs::read(&path).unwrap(), [b'a', 0xff, b'z']);
    }

    #[test]
    fn dropped_save_is_recoverable_and_completion_is_app_bound() {
        let dir = Temp::new();
        let (mut app, view) = new_view("");
        let (mut other, other_view) = new_view("");
        replace(&mut app, view, 0..0, "draft");
        let dropped = job(&mut app, view, Some(dir.case("dropped.txt")));
        drop(dropped);
        assert_eq!(app.view_state(view).unwrap().save, SaveStatus::Unnamed);
        let other_job = job(&mut other, other_view, Some(dir.case("other.txt")));
        let save = job(&mut app, view, Some(dir.case("saved.txt")));
        assert!(matches!(
            app.complete_save(other_job.run()),
            Err(AppError::StaleSave)
        ));
        assert!(app.view_state(view).unwrap().dirty);
        app.complete_save(save.run()).unwrap();
        assert!(!app.view_state(view).unwrap().dirty);
    }

    #[cfg(unix)]
    #[test]
    fn permission_denied_save_preserves_edits_and_allows_reselecting_target() {
        use std::os::unix::fs::PermissionsExt;

        let dir = Temp::new();
        let locked = dir.case("locked-dir");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

        let (mut app, view) = new_view("");
        replace(&mut app, view, 0..0, "外付けボリューム保全確認");
        let denied_target = locked.join("denied.txt");
        let save = job(&mut app, view, Some(denied_target.clone()));
        let err = app.complete_save(save.run()).unwrap_err();
        assert!(matches!(
            err,
            AppError::Save(momiji_storage::SaveError::Failed { ref error, .. })
                if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
        assert_eq!(app.view_state(view).unwrap().save, SaveStatus::Failed);
        assert!(app.view_state(view).unwrap().dirty);
        assert_eq!(body(&app, view), "外付けボリューム保全確認");
        assert!(!denied_target.exists());

        // Reselect a writable destination on the external volume and verify save succeeds.
        let fallback = dir.case("reselected.txt");
        let retry = job(&mut app, view, Some(fallback.clone()));
        app.complete_save(retry.run()).unwrap();
        assert!(!app.view_state(view).unwrap().dirty);
        assert_eq!(
            std::fs::read_to_string(&fallback).unwrap(),
            "外付けボリューム保全確認"
        );

        #[cfg(unix)]
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
