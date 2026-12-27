// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-1 Stage C: save a document in a user-chosen encoding through the
//! ordinary save pipeline (`SaveJob::with_encoding` + `run_streaming`).
//! Checks the bytes on disk, what the document reports afterwards, and that
//! refused or conflicting saves leave both the file and the edits untouched.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use momiji_app::{
    App, AppError, CommandArgs, CommandId, CommandResult, Mode, OpenDocument, SaveEncoding,
    SaveJob, ViewId,
};
use momiji_core::{BytePos, Selection};
use momiji_storage::{CodecError, Conflict, DecodedText, Encoding, SaveError, encode};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "momiji-p881-{}-{}",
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

fn new_document(text: &str) -> (App, ViewId) {
    let mut app = App::new();
    let document = app.create_document(text).unwrap();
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

fn save_in(
    app: &mut App,
    view: ViewId,
    target: Option<PathBuf>,
    encoding: Encoding,
    bom: bool,
) -> Result<(), AppError> {
    let job = job(app, view, target).with_encoding(SaveEncoding::new(encoding, bom));
    app.complete_save(job.run_streaming())
}

fn dirty(app: &App, view: ViewId) -> bool {
    app.view_state(view).unwrap().dirty
}

const TEXT: &str = "日本語のテキスト、カタカナ。\r\n半角ｶﾅ abc 123\n二行目\r";

const TARGETS: [(Encoding, bool); 11] = [
    (Encoding::Utf8, false),
    (Encoding::Utf8Bom, true),
    (Encoding::Utf16Le, true),
    (Encoding::Utf16Le, false),
    (Encoding::Utf16Be, true),
    (Encoding::Utf16Be, false),
    (Encoding::ShiftJis, false),
    (Encoding::Cp932, false),
    (Encoding::EucJp, false),
    (Encoding::Iso2022Jp, false),
    (Encoding::Ascii, false),
];

#[test]
fn every_source_to_every_target_in_place() {
    let temp = Temp::new();
    for (source, source_bom) in TARGETS {
        if source == Encoding::Ascii {
            continue;
        }
        for (target, target_bom) in TARGETS {
            let text = if target == Encoding::Ascii {
                "plain ascii\r\nline\n"
            } else {
                TEXT
            };
            let path = temp.case(&format!(
                "{source:?}-{source_bom}-{target:?}-{target_bom}.txt"
            ));
            std::fs::write(&path, encode(text, source, source_bom, None).unwrap()).unwrap();
            let (mut app, view) = opened(&path, Some(source));
            assert_eq!(body(&app, view), text);
            save_in(&mut app, view, None, target, target_bom)
                .unwrap_or_else(|e| panic!("{source:?}->{target:?}: {e}"));
            let expected = encode(text, target, target_bom, None).unwrap();
            assert_eq!(
                std::fs::read(&path).unwrap(),
                expected,
                "{source:?}->{target:?}"
            );
            let info = app.file_info(view).unwrap();
            assert_eq!(info.encoding, target, "{source:?}->{target:?}");
            assert_eq!(info.has_bom, target_bom, "{source:?}->{target:?}");
            assert!(!dirty(&app, view));
            // Explicit reopen reads the same text back (line endings untouched).
            let reopened = DecodedText::decode(std::fs::read(&path).unwrap(), Some(target));
            assert_eq!(reopened.text(), text, "{source:?}->{target:?}");
        }
    }
}

#[test]
fn later_ordinary_saves_keep_the_new_encoding() {
    let temp = Temp::new();
    let path = temp.case("doc.txt");
    std::fs::write(&path, TEXT.as_bytes()).unwrap();
    let (mut app, view) = opened(&path, None);
    save_in(&mut app, view, None, Encoding::ShiftJis, false).unwrap();
    append(&mut app, view, "追記\n");
    let save = job(&mut app, view, None);
    app.complete_save(save.run_streaming()).unwrap();
    let expected = encode(&format!("{TEXT}追記\n"), Encoding::ShiftJis, false, None).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), expected);
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::ShiftJis);
}

#[test]
fn edits_made_while_the_conversion_runs_are_saved_in_the_new_encoding_later() {
    let temp = Temp::new();
    let path = temp.case("doc.txt");
    std::fs::write(&path, TEXT.as_bytes()).unwrap();
    let (mut app, view) = opened(&path, None);
    let convert =
        job(&mut app, view, None).with_encoding(SaveEncoding::new(Encoding::EucJp, false));
    // The user keeps typing before the background save completes.
    append(&mut app, view, "途中の編集\n");
    app.complete_save(convert.run_streaming()).unwrap();
    assert!(dirty(&app, view));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        encode(TEXT, Encoding::EucJp, false, None).unwrap()
    );
    let save = job(&mut app, view, None);
    app.complete_save(save.run_streaming()).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        encode(&format!("{TEXT}途中の編集\n"), Encoding::EucJp, false, None).unwrap()
    );
}

#[test]
fn unrepresentable_text_is_refused_and_nothing_changes() {
    let temp = Temp::new();
    let path = temp.case("emoji.txt");
    std::fs::write(&path, "前文\n".as_bytes()).unwrap();
    // "前文\n" is also valid Shift_JIS (opened read-only when detected), so
    // choose UTF-8 explicitly.
    let (mut app, view) = opened(&path, Some(Encoding::Utf8));
    append(&mut app, view, "絵文字😀\n");
    for target in [
        Encoding::ShiftJis,
        Encoding::Cp932,
        Encoding::EucJp,
        Encoding::Iso2022Jp,
        Encoding::Ascii,
    ] {
        let result = save_in(&mut app, view, None, target, false);
        match result {
            Err(AppError::Codec(CodecError::Unrepresentable {
                byte, character, ..
            })) => {
                if target == Encoding::Ascii {
                    assert_eq!((byte, character), (0, '前'));
                } else {
                    assert_eq!(character, '😀', "{target:?}");
                    assert_eq!(byte, "前文\n絵文字".len(), "{target:?}");
                }
            }
            other => panic!("{target:?}: {other:?}"),
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            "前文\n".as_bytes(),
            "{target:?}"
        );
        assert!(dirty(&app, view));
        assert_eq!(body(&app, view), "前文\n絵文字😀\n");
        assert_eq!(app.file_info(view).unwrap().encoding, Encoding::Utf8);
    }
    // No temporary file is left next to the document.
    let names: Vec<_> = std::fs::read_dir(&temp.0)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("emoji.txt")]);
    // The ordinary save still works afterwards.
    let save = job(&mut app, view, None);
    app.complete_save(save.run_streaming()).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), "前文\n絵文字😀\n".as_bytes());
}

#[test]
fn leading_feff_without_a_bom_is_refused() {
    let temp = Temp::new();
    let path = temp.case("feff.txt");
    std::fs::write(&path, "\u{feff}本文\n".as_bytes()).unwrap();
    // Auto-detection takes the leading bytes as a BOM; select UTF-8 explicitly.
    let (mut app, view) = opened(&path, Some(Encoding::Utf8));
    assert!(body(&app, view).starts_with('\u{feff}'));
    let result = save_in(&mut app, view, None, Encoding::Utf16Le, false);
    assert!(matches!(
        result,
        Err(AppError::Codec(CodecError::RoundTripMismatch {
            byte: 0,
            ..
        }))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), "\u{feff}本文\n".as_bytes());
    save_in(&mut app, view, None, Encoding::Utf16Le, true).unwrap();
}

#[test]
fn external_change_blocks_the_conversion() {
    let temp = Temp::new();
    let path = temp.case("doc.txt");
    std::fs::write(&path, TEXT.as_bytes()).unwrap();
    let (mut app, view) = opened(&path, None);
    append(&mut app, view, "自分の編集\n");
    let convert =
        job(&mut app, view, None).with_encoding(SaveEncoding::new(Encoding::ShiftJis, false));
    std::fs::write(&path, "外部の変更\n".as_bytes()).unwrap();
    let result = app.complete_save(convert.run_streaming());
    assert!(
        matches!(
            result,
            Err(AppError::Save(SaveError::Conflict(Conflict::FileChanged)))
        ),
        "{result:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), "外部の変更\n".as_bytes());
    assert!(dirty(&app, view));
    assert_eq!(body(&app, view), format!("{TEXT}自分の編集\n"));
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::Utf8);
}

#[test]
fn save_as_with_encoding_leaves_the_original_untouched() {
    let temp = Temp::new();
    let path = temp.case("source.txt");
    std::fs::write(&path, TEXT.as_bytes()).unwrap();
    let (mut app, view) = opened(&path, None);
    let copy = temp.case("copy-sjis.txt");
    save_in(
        &mut app,
        view,
        Some(copy.clone()),
        Encoding::ShiftJis,
        false,
    )
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), TEXT.as_bytes());
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        encode(TEXT, Encoding::ShiftJis, false, None).unwrap()
    );
    let info = app.file_info(view).unwrap();
    assert_eq!(info.path.as_deref(), Some(copy.as_path()));
    assert_eq!(info.encoding, Encoding::ShiftJis);
}

/// Review cycle 1 (H-1): Save As keeps no BOM of its own and the tracked
/// source would copy the original file's BOM, so an explicit BOM choice for
/// Save As must be written as chosen, for the same encoding as the source too.
#[test]
fn save_as_writes_the_chosen_bom_for_the_same_encoding() {
    let temp = Temp::new();
    for (encoding, from_bom, to_bom) in [
        (Encoding::Utf16Le, true, false),
        (Encoding::Utf16Le, false, true),
        (Encoding::Utf16Be, true, false),
        (Encoding::Utf16Be, false, true),
        (Encoding::Utf16Le, true, true),
        (Encoding::Utf8, false, false),
    ] {
        let path = temp.case(&format!("src-{encoding:?}-{from_bom}.txt"));
        let original = encode(TEXT, encoding, from_bom, None).unwrap();
        std::fs::write(&path, &original).unwrap();
        let (mut app, view) = opened(&path, Some(encoding));
        let copy = temp.case(&format!("copy-{encoding:?}-{from_bom}-{to_bom}.txt"));
        save_in(&mut app, view, Some(copy.clone()), encoding, to_bom).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "original untouched"
        );
        assert_eq!(
            std::fs::read(&copy).unwrap(),
            encode(TEXT, encoding, to_bom, None).unwrap(),
            "{encoding:?} bom {from_bom} -> {to_bom}"
        );
        let info = app.file_info(view).unwrap();
        assert_eq!((info.encoding, info.has_bom), (encoding, to_bom));
        let reopened = DecodedText::decode(std::fs::read(&copy).unwrap(), Some(encoding));
        assert_eq!(reopened.text(), TEXT);
    }
}

/// Review cycle 1 (L-5): a read-only document may hold substitutions for
/// undecodable bytes. Converting it would write those substitutions, so the
/// conversion is refused; an ordinary Save As still copies the original bytes.
#[test]
fn read_only_document_is_not_converted() {
    let temp = Temp::new();
    let path = temp.case("undecodable.txt");
    let mut original = "日本語".as_bytes().to_vec();
    original.extend_from_slice(&[0xff, 0x0a, 0x61]);
    std::fs::write(&path, &original).unwrap();
    let (mut app, view) = opened(&path, None);
    assert!(
        app.view_state(view).unwrap().read_only,
        "fixture must open read-only"
    );
    let info = app.file_info(view).unwrap();
    let own = (info.encoding, info.has_bom);
    for (encoding, bom) in [
        (Encoding::Utf8, false),
        (Encoding::Utf16Le, true),
        (Encoding::ShiftJis, false),
        (Encoding::Utf8Bom, true),
    ]
    .into_iter()
    .filter(|choice| *choice != own)
    {
        let copy = temp.case(&format!("converted-{encoding:?}.txt"));
        let result = save_in(&mut app, view, Some(copy.clone()), encoding, bom);
        assert!(
            matches!(
                result,
                Err(AppError::Codec(CodecError::EncodingNeedsSelection))
            ),
            "{encoding:?}: {result:?}"
        );
        assert!(!copy.exists(), "{encoding:?}: nothing may be written");
    }
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let copy = temp.case("copied.txt");
    let ordinary = job(&mut app, view, Some(copy.clone()));
    app.complete_save(ordinary.run_streaming()).unwrap();
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        original,
        "ordinary Save As is byte-exact"
    );
    // Review cycle 2 (LOW-1): choosing the file's own encoding and BOM is an
    // ordinary Save As, which copies the original bytes.
    let same = temp.case("same-encoding.txt");
    save_in(&mut app, view, Some(same.clone()), own.0, own.1).unwrap();
    assert_eq!(
        std::fs::read(&same).unwrap(),
        original,
        "same-encoding Save As is byte-exact ({own:?})"
    );
}

#[test]
fn new_document_first_save_with_encoding() {
    let temp = Temp::new();
    for (encoding, bom) in [
        (Encoding::ShiftJis, false),
        (Encoding::Utf16Be, true),
        (Encoding::Utf8Bom, true),
    ] {
        let (mut app, view) = new_document("新規文書\n2行目\n");
        let path = temp.case(&format!("new-{encoding:?}.txt"));
        save_in(&mut app, view, Some(path.clone()), encoding, bom).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            encode("新規文書\n2行目\n", encoding, bom, None).unwrap(),
            "{encoding:?}"
        );
        assert_eq!(app.file_info(view).unwrap().encoding, encoding);
        // A later in-place save stays in the chosen encoding.
        append(&mut app, view, "追記\n");
        let save = job(&mut app, view, None);
        app.complete_save(save.run_streaming()).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            encode("新規文書\n2行目\n追記\n", encoding, bom, None).unwrap(),
            "{encoding:?}"
        );
    }
}

#[test]
fn same_encoding_is_an_ordinary_save() {
    let temp = Temp::new();
    let path = temp.case("doc.txt");
    // Non-canonical byte provenance (mixed line endings) is preserved by the
    // ordinary save path, which choosing the current encoding must keep using.
    let bytes = encode(TEXT, Encoding::ShiftJis, false, None).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let (mut app, view) = opened(&path, Some(Encoding::ShiftJis));
    let job = job(&mut app, view, None).with_encoding(SaveEncoding::new(Encoding::ShiftJis, false));
    assert!(job.encoding_override().is_none());
    app.complete_save(job.run_streaming()).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn bom_is_added_and_removed() {
    let temp = Temp::new();
    let path = temp.case("doc.txt");
    std::fs::write(&path, "本文\n".as_bytes()).unwrap();
    let (mut app, view) = opened(&path, None);
    save_in(&mut app, view, None, Encoding::Utf8Bom, true).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"\xef\xbb\xbf\xe6\x9c\xac\xe6\x96\x87\n"
    );
    assert!(app.file_info(view).unwrap().has_bom);
    save_in(&mut app, view, None, Encoding::Utf8, false).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), "本文\n".as_bytes());
    assert!(!app.file_info(view).unwrap().has_bom);
    // Reopen by automatic detection: plain UTF-8 again.
    let (app2, view2) = opened(&path, None);
    assert_eq!(app2.file_info(view2).unwrap().encoding, Encoding::Utf8);
}

#[test]
fn large_document_converts_in_place() {
    let temp = Temp::new();
    let path = temp.case("large.txt");
    let text = "日本語のテキスト行です。\r\n".repeat(50_000); // about 1.9 MB
    std::fs::write(&path, text.as_bytes()).unwrap();
    let (mut app, view) = opened(&path, None);
    save_in(&mut app, view, None, Encoding::Cp932, false).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        encode(&text, Encoding::Cp932, false, None).unwrap()
    );
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::Cp932);
}

#[test]
fn real_save_failure_keeps_edits_file_and_encoding() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let temp = Temp::new();
    let dir = temp.case("locked");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("doc.txt");
    std::fs::write(&path, TEXT.as_bytes()).unwrap();
    let (mut app, view) = opened(&path, None);
    append(&mut app, view, "保存前の編集\n");
    // A real failure: the folder does not allow creating the temporary file. On Windows another
    // program holds the file and does not let it be replaced.
    #[cfg(unix)]
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    #[cfg(windows)]
    let holder = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap()
    };
    let ordinary = job(&mut app, view, None);
    let first = app.complete_save(ordinary.run_streaming());
    let converted = save_in(&mut app, view, None, Encoding::ShiftJis, false);
    #[cfg(unix)]
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    #[cfg(windows)]
    drop(holder);
    for result in [first, converted] {
        assert!(
            matches!(result, Err(AppError::Save(SaveError::Failed { .. }))),
            "{result:?}"
        );
    }
    assert_eq!(std::fs::read(&path).unwrap(), TEXT.as_bytes());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    assert!(dirty(&app, view));
    assert_eq!(body(&app, view), format!("{TEXT}保存前の編集\n"));
    assert_eq!(app.file_info(view).unwrap().encoding, Encoding::Utf8);
    // Retry after the cause is gone.
    save_in(&mut app, view, None, Encoding::ShiftJis, false).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        encode(
            &format!("{TEXT}保存前の編集\n"),
            Encoding::ShiftJis,
            false,
            None
        )
        .unwrap()
    );
    assert!(!dirty(&app, view));
}
