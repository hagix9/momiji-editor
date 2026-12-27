// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R3E Work B/D regression: every Save As / new / recovered save target is bounded,
//! and an explicit encoding reinterpretation reuses the observed original bytes and (when the text
//! is identical) the existing Rope.

use std::path::PathBuf;

use momiji_app::{App, CommandArgs, CommandId, Mode, OpenDocument, SaveStatus};
use momiji_storage::{Encoding, LoadedFile, OsMountProbe, encode};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "momiji-p8-6-2b-r3e-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

#[test]
fn r3e_new_untracked_save_as_is_bounded_and_exact() {
    let dir = unique_temp_dir("new");
    let target = dir.join("new_utf8.txt");
    let text = "新規文書😀\n二行目\r\n末尾\n";
    let mut app = App::new();
    let document = app.create_document(text).unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(target.clone()))
        .expect("prepare Save As")
    else {
        panic!("expected save job");
    };
    // The untracked product path must not materialize the whole save as a Vec.
    app.complete_save(job.run_streaming()).expect("save");
    assert_eq!(std::fs::read(&target).unwrap(), text.as_bytes());
    let state = app.view_state(view).unwrap();
    assert_eq!(state.save, SaveStatus::Saved);
    assert!(!state.dirty);
}

#[test]
fn r3e_recovered_shift_jis_save_as_and_normal_save_are_byte_exact() {
    let dir = unique_temp_dir("sjis");
    let target = dir.join("recovered_sjis.txt");
    let text = "日本語テキスト\r\nASCII line\n末尾\n";
    let mut app = App::new();
    let document = app
        .attach_recovered(text, Encoding::ShiftJis, false, None)
        .unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(target.clone()))
        .expect("prepare Save As")
    else {
        panic!("expected save job");
    };
    app.complete_save(job.run_streaming()).expect("save as");
    assert_eq!(
        std::fs::read(&target).unwrap(),
        encode(text, Encoding::ShiftJis, false, None).unwrap()
    );
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::ShiftJis);

    // A later edit must use the ordinary tracked path and stay byte-exact.
    let edited = format!("[E] {text}");
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("[E] ".into()),
    )
    .unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .expect("prepare save")
    else {
        panic!("expected save job");
    };
    app.complete_save(job.run_streaming()).expect("save");
    assert_eq!(
        std::fs::read(&target).unwrap(),
        encode(&edited, Encoding::ShiftJis, false, None).unwrap()
    );
}

#[test]
fn r3e_recovered_utf16_bom_save_as_is_byte_exact() {
    let dir = unique_temp_dir("utf16");
    let target = dir.join("recovered_utf16le.txt");
    let text = "先頭😀\r\n中間\n末尾𠮷";
    let mut app = App::new();
    let document = app
        .attach_recovered(text, Encoding::Utf16Le, true, None)
        .unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(target.clone()))
        .expect("prepare Save As")
    else {
        panic!("expected save job");
    };
    app.complete_save(job.run_streaming()).expect("save as");
    assert_eq!(
        std::fs::read(&target).unwrap(),
        encode(text, Encoding::Utf16Le, true, None).unwrap()
    );
}

#[test]
fn r3e_unrepresentable_save_as_fails_closed_without_publishing() {
    let dir = unique_temp_dir("unrepresentable");
    let target = dir.join("shift_jis_emoji.txt");
    let mut app = App::new();
    let document = app
        .attach_recovered("日本語", Encoding::ShiftJis, false, None)
        .unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("😀".into()),
    )
    .unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(target.clone()))
        .expect("prepare Save As")
    else {
        panic!("expected save job");
    };
    assert!(
        app.complete_save(job.run_streaming()).is_err(),
        "save must fail closed"
    );
    assert!(!target.exists(), "no partial file may be published");
}

#[test]
fn r3e_save_as_never_overwrites_existing_target() {
    let dir = unique_temp_dir("no_clobber");
    let target = dir.join("existing.txt");
    std::fs::write(&target, b"ORIGINAL\n").unwrap();
    let mut app = App::new();
    let document = app.create_document("NEW CONTENT\n").unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(target.clone()))
        .expect("prepare Save As")
    else {
        panic!("expected save job");
    };
    let err = app
        .complete_save(job.run_streaming())
        .expect_err("must refuse overwrite");
    assert!(matches!(
        err,
        momiji_app::AppError::Save(momiji_storage::SaveError::Conflict(
            momiji_storage::Conflict::ExistingTarget
        ))
    ));
    assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL\n");
}

#[test]
fn r3e_additional_edits_during_save_are_not_lost_or_mixed() {
    let dir = unique_temp_dir("concurrent-edit");
    let path = dir.join("doc.txt");
    std::fs::write(&path, "BASE\n").unwrap();
    let mut app = App::new();
    let opened = OpenDocument::load(&path, None).unwrap();
    let document = app.attach_opened(opened).unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();

    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("ONE ".into()),
    )
    .unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .expect("prepare save")
    else {
        panic!("expected save job");
    };

    // Edit AFTER the immutable save snapshot was captured.
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![momiji_core::Selection::caret(momiji_core::BytePos(0))]),
    )
    .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("TWO ".into()),
    )
    .unwrap();

    app.complete_save(job.run_streaming()).expect("first save");
    assert_eq!(std::fs::read(&path).unwrap(), b"ONE BASE\n");
    let state = app.view_state(view).unwrap();
    assert!(state.dirty, "the later edit must remain unsaved");
    assert_eq!(state.save, SaveStatus::Saved);
    assert_eq!(
        app.snapshot(view).unwrap().chunks().collect::<String>(),
        "TWO ONE BASE\n"
    );

    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .expect("prepare re-save")
    else {
        panic!("expected save job");
    };
    app.complete_save(job.run_streaming()).expect("second save");
    assert_eq!(std::fs::read(&path).unwrap(), b"TWO ONE BASE\n");
    assert!(!app.view_state(view).unwrap().dirty);
}

// Phase 8-8-1 (DEF-2): the earlier fixture ("日本語😀…") was ambiguous only
// between UTF-8 and BOM-less UTF-16, which now opens as UTF-8 (Utf8Structure).
// This text is valid UTF-8 and valid CP932, so it still opens read-only and
// still needs an explicit encoding choice.
const AMBIGUOUS: &str = "一行目abcdefghij\t一行目\r\n一行目abcdefghij\t一行目\r\n";
#[test]
fn r3e_same_interpretation_reuses_original_bytes_and_rope() {
    let dir = unique_temp_dir("reuse");
    let path = dir.join("ambiguous_utf8.txt");
    std::fs::write(&path, AMBIGUOUS).unwrap();
    let mut app = App::new();
    let opened = OpenDocument::load(&path, None).unwrap();
    let document = app.attach_opened(opened).unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    let before = app.view_state(view).unwrap();
    if !before.read_only {
        // The fixture is designed to be ambiguous; if detection changes, do not silently pass.
        panic!("fixture must be read-only before explicit selection");
    }
    let existing = app.document_loaded_file(view).unwrap().unwrap();
    let reloaded = OpenDocument::reinterpret_from(&existing, Some(Encoding::Utf8)).unwrap();
    app.reload_opened(view, before.revision, reloaded).unwrap();
    let after = app.view_state(view).unwrap();
    assert!(!after.read_only, "explicit UTF-8 must make it editable");
    assert_eq!(
        after.revision.document_id(),
        before.revision.document_id(),
        "Rope/document generation must be reused"
    );
    assert_eq!(after.revision.generation(), before.revision.generation());
    let current = app.document_loaded_file(view).unwrap().unwrap();
    assert!(
        existing.shares_original_with(&current),
        "OriginalBytes must be shared, not re-read"
    );
    assert_eq!(
        app.snapshot(view).unwrap().chunks().collect::<String>(),
        AMBIGUOUS
    );
}

#[test]
fn r3e_reinterpretation_rejects_external_change() {
    let dir = unique_temp_dir("external");
    let path = dir.join("changed.txt");
    std::fs::write(&path, AMBIGUOUS).unwrap();
    let loaded = LoadedFile::open(&path, None).unwrap();
    std::fs::write(&path, format!("{AMBIGUOUS}追記")).unwrap();
    assert!(
        loaded
            .reinterpret_encoding(Some(Encoding::Utf8), &OsMountProbe)
            .is_err(),
        "external change must fail closed"
    );
}

fn representable(encoding: Encoding) -> &'static str {
    match encoding {
        Encoding::Ascii => "ascii head\nmiddle\nend\n",
        Encoding::Iso2022Jp => "先頭の日本語\r\n中間 ASCII 行\n末尾 日本語\n",
        Encoding::ShiftJis | Encoding::Cp932 | Encoding::EucJp => {
            "先頭の日本語\r\n中間 ASCII 行\nカタカナ アイウエオ\r末尾 日本語\n"
        }
        _ => "先頭の日本語😀\r\n中間 ASCII 行\nカタカナ アイウエオ\r末尾 日本語\n",
    }
}

#[test]
fn r3e_save_as_streams_all_nine_encodings_and_edit_shapes() {
    let all = [
        Encoding::Ascii,
        Encoding::Utf8,
        Encoding::Utf8Bom,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::ShiftJis,
        Encoding::Cp932,
        Encoding::EucJp,
        Encoding::Iso2022Jp,
    ];
    for encoding in all {
        let text = representable(encoding);
        let bom = matches!(
            encoding,
            Encoding::Utf8Bom | Encoding::Utf16Le | Encoding::Utf16Be
        );
        let dir = unique_temp_dir(&format!("all-{encoding:?}"));
        let target = dir.join("out.txt");
        let mut app = App::new();
        let document = app.attach_recovered(text, encoding, bom, None).unwrap();
        let view = app.add_view(document, Mode::Text).unwrap();

        // Insert at start.
        app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![momiji_core::Selection::caret(momiji_core::BytePos(0))]),
        )
        .unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("[A] ".into()),
        )
        .unwrap();
        // Insert at end.
        let end = app.snapshot(view).unwrap().byte_len();
        app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![momiji_core::Selection::caret(momiji_core::BytePos(
                end,
            ))]),
        )
        .unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(" [Z]".into()),
        )
        .unwrap();
        let expected_text = format!("[A] {text} [Z]");

        let momiji_app::CommandResult::SaveRequested(job) = app
            .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(target.clone()))
            .expect("prepare Save As")
        else {
            panic!("expected save job");
        };
        app.complete_save(job.run_streaming())
            .unwrap_or_else(|error| panic!("{encoding:?} Save As failed: {error}"));
        assert_eq!(
            std::fs::read(&target).unwrap(),
            encode(&expected_text, encoding, bom, None).unwrap(),
            "{encoding:?} Save As bytes"
        );

        // A subsequent ordinary save must stay exact as well (tracked path).
        let end = app.snapshot(view).unwrap().byte_len();
        app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![momiji_core::Selection::caret(momiji_core::BytePos(
                end,
            ))]),
        )
        .unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("!".into()),
        )
        .unwrap();
        let expected_text = format!("{expected_text}!");
        let momiji_app::CommandResult::SaveRequested(job) = app
            .dispatch(view, CommandId::Save, CommandArgs::None)
            .expect("prepare save")
        else {
            panic!("expected save job");
        };
        app.complete_save(job.run_streaming())
            .unwrap_or_else(|error| panic!("{encoding:?} normal save failed: {error}"));
        assert_eq!(
            std::fs::read(&target).unwrap(),
            encode(&expected_text, encoding, bom, None).unwrap(),
            "{encoding:?} normal save bytes"
        );
    }
}
