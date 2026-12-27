// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R4 E-01 regression: an approved conflict overwrite must verify the approved
//! fingerprint on the streaming path, never silently fall back to the older document baseline.

use std::path::PathBuf;

use momiji_core::Document;
use momiji_storage::{Encoding, FileFingerprint, LoadedFile, OsMountProbe, SnapshotSaveSource};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "momiji-r4-approved-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn save_approved(
    loaded: &mut LoadedFile,
    text: &str,
    approved: &FileFingerprint,
) -> Result<(), momiji_storage::SaveError> {
    let document = Document::new(text);
    let source = SnapshotSaveSource::new(document.snapshot(), Encoding::Utf8, false);
    loaded.save_stream_with_approved_disk_fingerprint_and_steps(
        &source,
        approved,
        &OsMountProbe,
        &mut (),
    )
}

#[test]
fn r4_approved_streaming_matches_fingerprint_and_writes_new_bytes() {
    let dir = temp_dir("ok");
    let path = dir.join("doc.txt");
    std::fs::write(&path, b"OLD\n").unwrap();
    let mut loaded = LoadedFile::open(&path, Some(Encoding::Utf8)).unwrap();
    let approved = FileFingerprint::capture(&path, u64::MAX).unwrap();
    save_approved(&mut loaded, "NEW\n", &approved).expect("approved overwrite");
    assert_eq!(std::fs::read(&path).unwrap(), b"NEW\n");
}

#[test]
fn r4_approved_streaming_rejects_change_before_save() {
    let dir = temp_dir("changed");
    let path = dir.join("doc.txt");
    std::fs::write(&path, b"OLD\n").unwrap();
    let mut loaded = LoadedFile::open(&path, Some(Encoding::Utf8)).unwrap();
    let approved = FileFingerprint::capture(&path, u64::MAX).unwrap();
    std::fs::write(&path, b"CHANGED LONGER\n").unwrap();
    assert!(save_approved(&mut loaded, "NEW\n", &approved).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"CHANGED LONGER\n");
}

#[test]
fn r4_approved_streaming_rejects_same_size_change() {
    let dir = temp_dir("same-size");
    let path = dir.join("doc.txt");
    std::fs::write(&path, b"AAAAAAAA").unwrap();
    let mut loaded = LoadedFile::open(&path, Some(Encoding::Utf8)).unwrap();
    let approved = FileFingerprint::capture(&path, u64::MAX).unwrap();
    std::fs::write(&path, b"BBBBBBBB").unwrap();
    assert!(save_approved(&mut loaded, "NEW\n", &approved).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"BBBBBBBB");
}

#[test]
fn r4_approved_streaming_rejects_wrong_approval() {
    let dir = temp_dir("wrong");
    let path = dir.join("doc.txt");
    let other = dir.join("other.txt");
    std::fs::write(&path, b"OLD\n").unwrap();
    std::fs::write(&other, b"OLD\n").unwrap();
    let mut loaded = LoadedFile::open(&path, Some(Encoding::Utf8)).unwrap();
    let wrong = FileFingerprint::capture(&other, u64::MAX).unwrap();
    assert!(save_approved(&mut loaded, "NEW\n", &wrong).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"OLD\n");
}

#[cfg(unix)]
#[test]
fn r4_approved_streaming_rejects_symlink_target() {
    let dir = temp_dir("symlink");
    let real = dir.join("real.txt");
    let link = dir.join("link.txt");
    std::fs::write(&real, b"OLD\n").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let approved = FileFingerprint::capture(&link, u64::MAX).unwrap();
    assert!(approved.is_symlink);
    let mut loaded = LoadedFile::open(&real, Some(Encoding::Utf8)).unwrap();
    assert!(save_approved(&mut loaded, "NEW\n", &approved).is_err());
    assert_eq!(std::fs::read(&real).unwrap(), b"OLD\n");
}
