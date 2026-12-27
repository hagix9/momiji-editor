// SPDX-License-Identifier: Apache-2.0
//! Phase 10-3: a discard removes the record the user saw, and nothing else. Only synthetic texts.

use momiji_storage::{
    Encoding, LineEnding, RecoveryCandidate, RecoveryCandidateStatus, RecoveryStore,
};
use std::fs;
use std::path::PathBuf;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> (Self, RecoveryStore) {
        let base = std::env::temp_dir();
        let dir = fs::canonicalize(&base)
            .unwrap_or(base)
            .join(format!("momiji-p103-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("test dir");
        let store = RecoveryStore::open(dir.join("private")).expect("store");
        (Self(dir), store)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(store: &RecoveryStore, doc: &str, generation: u64, text: &str) {
    store
        .write_autosave_detailed(
            doc,
            generation,
            None,
            None,
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            generation,
            text.as_bytes(),
        )
        .expect("draft");
}

fn found(store: &RecoveryStore) -> Vec<(String, u64)> {
    let all = store.scan_recovery_candidates().expect("scan");
    all.into_iter()
        .filter_map(|c| c.meta)
        .map(|m| (m.doc_id, m.generation))
        .collect()
}

fn first(store: &RecoveryStore) -> RecoveryCandidate {
    store.scan_recovery_candidates().expect("scan").remove(0)
}

fn set_time(candidate: &RecoveryCandidate, secs: u64) {
    let raw = fs::read_to_string(&candidate.meta_path).expect("meta");
    let was = candidate.meta.as_ref().expect("meta").saved_unix_secs;
    let raw = raw.replace(
        &format!("saved_unix_secs={was}\n"),
        &format!("saved_unix_secs={secs}\n"),
    );
    fs::write(&candidate.meta_path, raw).expect("meta");
}

#[test]
fn only_the_confirmed_record_goes() {
    let (_dir, store) = Dir::new("only");
    write(&store, "d_1_1_1", 1, "older");
    write(&store, "d_1_1_1", 2, "newer");
    write(&store, "d_2_2_2", 1, "another document");
    let seen = first(&store);
    assert_eq!(seen.meta.as_ref().unwrap().generation, 2);
    assert!(store.discard_confirmed(&seen).expect("discard"));
    let left = [("d_1_1_1".to_owned(), 1), ("d_2_2_2".to_owned(), 1)];
    assert_eq!(found(&store), left);
    // The same confirmation once more finds nothing to remove.
    assert!(store.discard_confirmed(&seen).expect("again"));
    assert_eq!(found(&store), left);
}

#[test]
fn a_record_that_changed_after_the_question_stays() {
    let (_dir, store) = Dir::new("changed");
    write(&store, "d_1_1_1", 1, "what the user saw");
    let seen = first(&store);
    // Another text under the same name.
    fs::remove_file(&seen.meta_path).unwrap();
    fs::remove_file(&seen.content_path).unwrap();
    write(&store, "d_1_1_1", 1, "what the user did not see");
    assert!(!store.discard_confirmed(&seen).expect("answer"));
    assert_eq!(
        first(&store).recovered_content.as_deref(),
        Some(&b"what the user did not see"[..])
    );
    // Only the text changed.
    let seen = first(&store);
    fs::write(&seen.content_path, "damaged later").unwrap();
    assert!(!store.discard_confirmed(&seen).expect("answer"));
    assert!(seen.meta_path.exists() && seen.content_path.exists());
    // Shown as damaged, whole again when the answer comes.
    let damaged = first(&store);
    assert_eq!(damaged.status, RecoveryCandidateStatus::CorruptOrPartial);
    fs::write(&seen.content_path, "what the user did not see").unwrap();
    assert!(!store.discard_confirmed(&damaged).expect("answer"));
    assert_eq!(found(&store).len(), 1);
}

#[test]
fn an_unreadable_record_always_stays() {
    let (_dir, store) = Dir::new("unreadable");
    write(&store, "d_1_1_1", 1, "text");
    fs::write(first(&store).meta_path, "not a record").unwrap();
    let seen = first(&store);
    assert!(seen.meta.is_none());
    assert!(!store.discard_confirmed(&seen).expect("answer"));
    assert!(seen.meta_path.exists() && seen.content_path.exists());
}

#[test]
fn a_failed_removal_is_an_error_and_can_be_tried_again() {
    let (_dir, store) = Dir::new("failed");
    write(&store, "d_1_1_1", 1, "text");
    let seen = first(&store);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let folder = seen.meta_path.parent().unwrap();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(store.discard_confirmed(&seen).is_err());
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(found(&store).len(), 1);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Readable by others, not removable: the text stays although its `.meta` went.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&seen.content_path)
            .unwrap();
        assert!(store.discard_confirmed(&seen).is_err());
        assert!(seen.content_path.exists());
        drop(held);
    }
    assert!(store.discard_confirmed(&seen).expect("now"));
    assert!(!seen.meta_path.exists() && !seen.content_path.exists());
}

#[test]
fn the_newest_candidate_of_a_document_comes_first() {
    let (_dir, store) = Dir::new("order");
    for generation in 1..=3 {
        write(&store, "d_1_1_1", generation, &format!("{generation}"));
    }
    write(&store, "d_0_0_0", 9, "another document");
    // An earlier version could give a later text a lower generation: the time decides.
    for c in store.scan_recovery_candidates().unwrap() {
        let m = c.meta.as_ref().unwrap();
        if m.doc_id == "d_1_1_1" {
            set_time(&c, [0, 5_000, 9_000, 7_000][m.generation as usize]);
        }
    }
    let order: Vec<u64> = found(&store).into_iter().map(|(_, g)| g).collect();
    assert_eq!(order, [9, 2, 3, 1]);
}

#[test]
fn a_copy_under_another_name_does_not_remove_the_record() {
    let (_dir, store) = Dir::new("copy");
    write(&store, "d_1_1_1", 1, "kept");
    let mut seen = first(&store);
    let copy = seen.meta_path.with_file_name("copy.meta");
    fs::copy(&seen.meta_path, &copy).expect("copy");
    seen.meta_path.clone_from(&copy);
    assert!(!store.discard_confirmed(&seen).expect("no error"));
    fs::remove_file(&copy).expect("copy");
    assert_eq!(
        first(&store).recovered_content.as_deref(),
        Some(&b"kept"[..])
    );
}

/// A new start that restores the older of two texts numbers its records after both.
#[test]
fn restoring_the_older_text_never_reuses_the_number_of_the_newer() {
    let (dir, earlier) = Dir::new("numbers");
    write(&earlier, "d_1_1_1", 1, "older");
    write(&earlier, "d_1_1_1", 2, "newer");
    drop(earlier);
    let store = RecoveryStore::open(dir.0.join("private")).expect("store");
    let all = store.scan_recovery_candidates().expect("scan");
    let older = all.into_iter().filter_map(|c| c.meta);
    let older: Vec<_> = older.filter(|m| m.generation == 1).collect();
    store.note_restored("d_1_1_1", &older);
    assert_eq!(store.reserve_generation("d_1_1_1").expect("number"), 3);
}
