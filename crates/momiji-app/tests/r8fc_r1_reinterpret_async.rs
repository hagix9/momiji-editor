// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2C-S2-R8-Final-Closure-R1 (R1-02): a reinterpretation computed
//! off the GUI thread is applied only to exactly the generation it was
//! computed from. Saves, edits, Save As and external changes made while it
//! ran make it refused, leaving the document as it is.

use std::path::PathBuf;

use momiji_app::{
    App, AppError, CommandArgs, CommandId, CommandResult, Mode, OpenDocument, ViewId,
};
use momiji_core::BytePos;
use momiji_storage::{Encoding, encode};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "momiji-r8fc-r1-reinterpret-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn view_text(app: &App, view: ViewId) -> String {
    let snap = app.snapshot(view).unwrap();
    snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap()
}

fn open(app: &mut App, path: &std::path::Path, enc: Option<Encoding>) -> ViewId {
    let opened = OpenDocument::load(path, enc).unwrap();
    let document = app.attach_opened(opened).unwrap();
    app.add_view(document, Mode::Text).unwrap()
}

fn save(app: &mut App, view: ViewId) {
    let CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected save job");
    };
    app.complete_save(job.run()).unwrap();
}

#[test]
fn r1_02_same_generation_applies_for_each_encoding_and_keeps_line_endings() {
    let dir = unique_temp_dir("apply");
    let text = "日本語テキスト①\r\n二行目\r\n";
    for (enc, bom) in [
        (Encoding::Utf8, false),
        (Encoding::ShiftJis, false),
        (Encoding::Cp932, false),
        (Encoding::Utf16Le, true),
    ] {
        let path = dir.join(format!("{enc:?}.txt"));
        let bytes = match encode(text, enc, bom, None) {
            Ok(b) => b,
            // ① is not in plain Shift_JIS: use the common subset.
            Err(_) => encode("日本語テキスト\r\n二行目\r\n", enc, bom, None).unwrap(),
        };
        std::fs::write(&path, &bytes).unwrap();
        let mut app = App::new();
        let view = open(&mut app, &path, Some(Encoding::Utf8));
        let before = app.view_state(view).unwrap();
        let base = app.document_loaded_file(view).unwrap().unwrap();
        let loaded = OpenDocument::reinterpret_from(&base, Some(enc)).unwrap();
        app.reload_reinterpreted(view, before.revision, &base, loaded)
            .unwrap_or_else(|e| panic!("{enc:?}: {e}"));
        let info = app.file_info(view).unwrap();
        assert_eq!(info.encoding, enc);
        assert!(view_text(&app, view).contains("二行目\r\n"), "{enc:?}");
        // The file itself is untouched.
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r1_02_stale_results_are_refused_and_the_document_is_kept() {
    let dir = unique_temp_dir("stale");
    // 1. Edit made while the reinterpretation ran.
    {
        let path = dir.join("edited.txt");
        std::fs::write(&path, "abc\n").unwrap();
        let mut app = App::new();
        let view = open(&mut app, &path, None);
        let before = app.view_state(view).unwrap();
        let base = app.document_loaded_file(view).unwrap().unwrap();
        let loaded = OpenDocument::reinterpret_from(&base, Some(Encoding::ShiftJis)).unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("X".into()),
        )
        .unwrap();
        let err = app
            .reload_reinterpreted(view, before.revision, &base, loaded)
            .unwrap_err();
        assert!(
            matches!(err, AppError::ReloadWouldDiscardChanges),
            "{err:?}"
        );
        assert!(view_text(&app, view).starts_with('X'));
    }
    // 2. Saved (new generation) while it ran, even with the same revision
    //    afterwards: the old generation is never re-applied.
    {
        let path = dir.join("saved.txt");
        std::fs::write(&path, "abc\n").unwrap();
        let mut app = App::new();
        let view = open(&mut app, &path, None);
        let base = app.document_loaded_file(view).unwrap().unwrap();
        let loaded = OpenDocument::reinterpret_from(&base, Some(Encoding::ShiftJis)).unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("Y".into()),
        )
        .unwrap();
        save(&mut app, view);
        let now = app.view_state(view).unwrap();
        let err = app
            .reload_reinterpreted(view, now.revision, &base, loaded)
            .unwrap_err();
        assert!(matches!(err, AppError::ReloadTargetMismatch), "{err:?}");
        assert!(view_text(&app, view).starts_with('Y'));
        assert_eq!(std::fs::read(&path).unwrap(), b"Yabc\n");
    }
    // 3. Saved As to another path while it ran.
    {
        let path = dir.join("orig.txt");
        let other = dir.join("other.txt");
        std::fs::write(&path, "abc\n").unwrap();
        let mut app = App::new();
        let view = open(&mut app, &path, None);
        let base = app.document_loaded_file(view).unwrap().unwrap();
        let loaded = OpenDocument::reinterpret_from(&base, Some(Encoding::ShiftJis)).unwrap();
        let CommandResult::SaveRequested(job) = app
            .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(other.clone()))
            .unwrap()
        else {
            panic!("expected save job");
        };
        app.complete_save(job.run_streaming()).unwrap();
        let now = app.view_state(view).unwrap();
        let err = app
            .reload_reinterpreted(view, now.revision, &base, loaded)
            .unwrap_err();
        assert!(matches!(err, AppError::ReloadTargetMismatch), "{err:?}");
        assert_eq!(
            app.file_info(view).unwrap().path.as_deref(),
            Some(other.as_path())
        );
    }
    // 4. A result computed for one document is never applied to another.
    {
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "aaa\n").unwrap();
        std::fs::write(&b, "bbb\n").unwrap();
        let mut app = App::new();
        let va = open(&mut app, &a, None);
        let vb = open(&mut app, &b, None);
        let base_a = app.document_loaded_file(va).unwrap().unwrap();
        let loaded = OpenDocument::reinterpret_from(&base_a, Some(Encoding::ShiftJis)).unwrap();
        let rb = app.view_state(vb).unwrap().revision;
        assert!(app.reload_reinterpreted(vb, rb, &base_a, loaded).is_err());
        assert_eq!(view_text(&app, vb), "bbb\n");
    }
    // 5. External change: the background step itself fails closed and the
    //    document keeps its state.
    {
        let path = dir.join("external.txt");
        std::fs::write(&path, "abc\n").unwrap();
        let mut app = App::new();
        let view = open(&mut app, &path, None);
        let base = app.document_loaded_file(view).unwrap().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, "changed by someone else\n").unwrap();
        assert!(OpenDocument::reinterpret_from(&base, Some(Encoding::ShiftJis)).is_err());
        assert_eq!(view_text(&app, view), "abc\n");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r1_02_large_file_reinterpret_reuses_the_verified_generation() {
    let dir = unique_temp_dir("large");
    let path = dir.join("large.txt");
    let line = "ASCII line for a large reinterpretation test 0123456789\n";
    let body = line.repeat((8 * 1024 * 1024) / line.len());
    std::fs::write(&path, body.as_bytes()).unwrap();
    let mut app = App::new();
    let view = open(&mut app, &path, None);
    let before = app.view_state(view).unwrap();
    let base = app.document_loaded_file(view).unwrap().unwrap();
    let loaded = OpenDocument::reinterpret_from(&base, Some(Encoding::ShiftJis)).unwrap();
    app.reload_reinterpreted(view, before.revision, &base, loaded)
        .unwrap();
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::ShiftJis);
    assert_eq!(app.snapshot(view).unwrap().byte_len(), body.len());
    let _ = std::fs::remove_dir_all(&dir);
}
