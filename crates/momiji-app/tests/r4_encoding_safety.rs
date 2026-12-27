// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R4 E-04 regression: the production encoding reinterpretation path must fail closed
//! on external change/replacement/mount change and must never fall back to a fresh disk load that
//! bypasses external-change approval.

use std::path::PathBuf;

use momiji_app::{App, Mode, OpenDocument};
use momiji_storage::{Encoding, LoadedFile, MountIdentity, MountKind, MountProbe, OsMountProbe};

// Phase 8-8-1 (DEF-2): the earlier fixture ("日本語😀…") was ambiguous only
// between UTF-8 and BOM-less UTF-16, which now opens as UTF-8 (Utf8Structure).
// This text is valid UTF-8 and valid CP932, so it still opens read-only and
// still needs an explicit encoding choice.
const AMBIGUOUS: &str = "一行目abcdefghij\t一行目\r\n一行目abcdefghij\t一行目\r\n";

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "momiji-r4-encoding-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct ForeignMountProbe;

impl MountProbe for ForeignMountProbe {
    fn probe_path(&self, _path: &std::path::Path) -> std::io::Result<MountIdentity> {
        Ok(MountIdentity::new(
            MountKind::Local,
            "apfs",
            PathBuf::from("/"),
            "/dev/disk-foreign",
            [9, 9],
            0,
        ))
    }
}

#[test]
fn r4_reinterpret_external_change_does_not_replace_document() {
    let dir = temp_dir("change");
    let path = dir.join("doc.txt");
    std::fs::write(&path, AMBIGUOUS).unwrap();
    let mut app = App::new();
    let opened = OpenDocument::load(&path, None).unwrap();
    let document = app.attach_opened(opened).unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    let before = app.view_state(view).unwrap();
    let existing = app.document_loaded_file(view).unwrap().unwrap();
    std::fs::write(&path, format!("{AMBIGUOUS}CHANGED")).unwrap();
    let error = match OpenDocument::reinterpret_from(&existing, Some(Encoding::Utf8)) {
        Ok(_) => panic!("external change must fail"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        momiji_app::AppError::Storage(momiji_storage::FileError::Conflict(
            momiji_storage::Conflict::FileChanged
        ))
    ));
    assert_eq!(
        app.snapshot(view).unwrap().chunks().collect::<String>(),
        AMBIGUOUS
    );
    assert_eq!(app.view_state(view).unwrap().revision, before.revision);
    assert!(app.view_state(view).unwrap().read_only);
}

#[test]
fn r4_reinterpret_file_replacement_does_not_replace_document() {
    let dir = temp_dir("replace");
    let path = dir.join("doc.txt");
    let other = dir.join("other.txt");
    std::fs::write(&path, AMBIGUOUS).unwrap();
    let loaded = LoadedFile::open(&path, None).unwrap();
    std::fs::write(&other, AMBIGUOUS).unwrap();
    std::fs::rename(&other, &path).unwrap();
    assert!(
        loaded
            .reinterpret_encoding(Some(Encoding::Utf8), &OsMountProbe)
            .is_err()
    );
}

#[test]
fn r4_reinterpret_mount_change_fails_closed() {
    let dir = temp_dir("mount");
    let path = dir.join("doc.txt");
    std::fs::write(&path, AMBIGUOUS).unwrap();
    let loaded = LoadedFile::open(&path, None).unwrap();
    assert!(
        loaded
            .reinterpret_encoding(Some(Encoding::Utf8), &ForeignMountProbe)
            .is_err()
    );
}

#[test]
fn r4_different_encoding_reinterpretation_keeps_bom_and_text() {
    let dir = temp_dir("different");
    let path = dir.join("doc.txt");
    let _original = "先頭\r\n中間 ASCII\n末尾\n";
    let raw = momiji_storage::encode(_original, Encoding::Utf8Bom, true, None).unwrap();
    std::fs::write(&path, &raw).unwrap();
    let loaded = LoadedFile::open(&path, Some(Encoding::Utf8Bom)).unwrap();
    let reinterpreted = loaded
        .reinterpret_encoding(Some(Encoding::ShiftJis), &OsMountProbe)
        .unwrap();
    assert_eq!(reinterpreted.decoded().encoding(), Encoding::ShiftJis);
    assert_eq!(reinterpreted.decoded().original_bytes(), raw.as_slice());
    assert!(loaded.shares_original_with(&reinterpreted));
}
