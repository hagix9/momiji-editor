// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-2 Stage F: a Shift_JIS document whose characters CP932 reads the same way
//! opens editable (default preference CP932), can be edited and saved, and still reads
//! the same after reopening; unedited bytes stay as they were on disk. Documents with a
//! character the two read differently keep asking for a choice. The process-wide
//! preference is not changed in this binary.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use momiji_app::{
    App, CommandArgs, CommandId, CommandResult, Mode, OpenDocument, SaveEncoding, SaveJob, ViewId,
};
use momiji_core::{BytePos, Selection};
use momiji_storage::{Encoding, encode};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "momiji-p882-{}-{}",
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

fn opened(path: &Path, encoding: Option<Encoding>) -> (App, ViewId) {
    let mut app = App::new();
    let loaded = OpenDocument::load(path, encoding).unwrap();
    let document = app.attach_opened(loaded).unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    (app, view)
}

fn replace(app: &mut App, view: ViewId, range: Range<usize>, text: &str) {
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(range.start),
            head: BytePos(range.end),
        }]),
    )
    .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text(text.into()),
    )
    .unwrap();
}

fn append(app: &mut App, view: ViewId, text: &str) {
    let end = body(app, view).len();
    replace(app, view, end..end, text);
}

fn body(app: &App, view: ViewId) -> String {
    app.snapshot(view).unwrap().chunks().collect()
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

fn dirty(app: &App, view: ViewId) -> bool {
    app.view_state(view).unwrap().dirty
}

const TEXT: &str = "日本語のテキスト、カタカナ。\r\n半角ｶﾅ abc 123\n二行目\r三行目";

fn read_only(app: &App, view: ViewId) -> bool {
    app.view_state(view).unwrap().read_only
}

#[test]
fn shift_jis_file_opens_editable_saves_and_reopens() {
    let temp = Temp::new();
    let path = temp.case("sjis.txt");
    let original = encode(TEXT, Encoding::ShiftJis, false, None).unwrap();
    std::fs::write(&path, &original).unwrap();
    // Open (as after a restart: no explicit encoding).
    let (mut app, view) = opened(&path, None);
    assert!(!read_only(&app, view));
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::Cp932);
    assert_eq!(body(&app, view), TEXT);
    // Edit at the end and save normally.
    append(&mut app, view, "\r\n追記した行");
    assert!(dirty(&app, view));
    let request = job(&mut app, view, None);
    app.complete_save(request.run_streaming()).unwrap();
    assert!(!dirty(&app, view));
    let saved = std::fs::read(&path).unwrap();
    // The unedited part keeps its original bytes; only the appended text is new.
    assert_eq!(&saved[..original.len()], &original[..]);
    assert_eq!(
        &saved[original.len()..],
        &encode("\r\n追記した行", Encoding::Cp932, false, None).unwrap()[..]
    );
    // Reopen, edit again, save again.
    let (mut app, view) = opened(&path, None);
    assert!(!read_only(&app, view));
    assert_eq!(body(&app, view), format!("{TEXT}\r\n追記した行"));
    replace(&mut app, view, 0..0, "先頭");
    let request = job(&mut app, view, None);
    app.complete_save(request.run_streaming()).unwrap();
    let again = std::fs::read(&path).unwrap();
    assert_eq!(
        &again[..4],
        &encode("先頭", Encoding::ShiftJis, false, None).unwrap()[..]
    );
    assert_eq!(&again[4..], &saved[..]);
    // The file still reads as the same text in Shift_JIS (for other editors).
    assert_eq!(
        momiji_storage::DecodedText::decode(again, Some(Encoding::ShiftJis)).text(),
        format!("先頭{TEXT}\r\n追記した行")
    );
}

#[test]
fn explicit_shift_jis_is_kept_and_saved_as_shift_jis() {
    let temp = Temp::new();
    let path = temp.case("explicit.txt");
    std::fs::write(
        &path,
        encode(TEXT, Encoding::ShiftJis, false, None).unwrap(),
    )
    .unwrap();
    let (mut app, view) = opened(&path, Some(Encoding::ShiftJis));
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::ShiftJis);
    assert!(!read_only(&app, view));
    // Save with an explicitly chosen encoding still works from here.
    let request =
        job(&mut app, view, None).with_encoding(SaveEncoding::new(Encoding::ShiftJis, false));
    app.complete_save(request.run_streaming()).unwrap();
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::ShiftJis);
}

#[test]
fn a_character_read_differently_keeps_the_document_read_only() {
    let temp = Temp::new();
    let path = temp.case("wave.txt");
    // U+301C WAVE DASH: 0x8160 in Shift_JIS, which CP932 reads as U+FF5E.
    std::fs::write(
        &path,
        encode("波〜です\r\n", Encoding::ShiftJis, false, None).unwrap(),
    )
    .unwrap();
    let (mut app, view) = opened(&path, None);
    assert!(read_only(&app, view));
    let error = app
        .dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("x".into()),
        )
        .err();
    assert!(
        error.is_some(),
        "editing must be refused until an encoding is chosen"
    );
    // Choosing Shift_JIS explicitly makes it editable with the original text.
    let (app2, view2) = opened(&path, Some(Encoding::ShiftJis));
    assert!(!read_only(&app2, view2));
    assert_eq!(body(&app2, view2), "波〜です\r\n");
}

#[test]
fn cp932_only_characters_open_as_cp932() {
    let temp = Temp::new();
    let path = temp.case("nec.txt");
    std::fs::write(
        &path,
        encode("①②③と髙\n", Encoding::Cp932, false, None).unwrap(),
    )
    .unwrap();
    let (app, view) = opened(&path, None);
    assert!(!read_only(&app, view));
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::Cp932);
    assert_eq!(body(&app, view), "①②③と髙\n");
}

/// Review cycle 2 MEDIUM-B: reloading after an external change keeps the document's
/// current Shift_JIS / CP932 encoding; a change the current encoding cannot read stays a
/// conflict instead of silently switching to the other encoding.
#[test]
fn conflict_reload_keeps_the_current_legacy_encoding() {
    use momiji_app::diff_session::DEFAULT_MAX_COMPARE_LOAD_BYTES;
    use momiji_storage::{FileFingerprint, LoadedFile};
    let temp = Temp::new();
    let path = temp.case("doc.txt");
    // Common characters, odd length (no UTF-16 reading): the automatic reading is CP932.
    let common =
        momiji_storage::encode("日本語のテキスト\r\na", Encoding::ShiftJis, false, None).unwrap();
    std::fs::write(&path, &common).unwrap();
    let fp = FileFingerprint::capture(&path, u64::MAX).unwrap();
    let loaded = LoadedFile::open_limited_matching_fingerprint(
        &path,
        Some(Encoding::ShiftJis),
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        &fp,
    )
    .unwrap();
    assert_eq!(loaded.decoded().encoding(), Encoding::ShiftJis);
    // Without a current encoding the automatic reading (the preference) applies.
    let auto = LoadedFile::open_limited_matching_fingerprint(
        &path,
        None,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        &fp,
    )
    .unwrap();
    assert_eq!(auto.decoded().encoding(), Encoding::Cp932);
    // Changed to CP932-only characters while the document is Shift_JIS: a conflict.
    let cp932_only = momiji_storage::encode("①髙\r\n", Encoding::Cp932, false, None).unwrap();
    std::fs::write(&path, &cp932_only).unwrap();
    let fp2 = FileFingerprint::capture(&path, u64::MAX).unwrap();
    assert!(
        LoadedFile::open_limited_matching_fingerprint(
            &path,
            Some(Encoding::ShiftJis),
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            &fp2,
        )
        .is_err()
    );
}
