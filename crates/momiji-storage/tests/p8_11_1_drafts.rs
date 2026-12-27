// SPDX-License-Identifier: Apache-2.0
//! Phase 8-11-1: `RecoveryStore::discard_document_drafts` removes only the
//! `Draft` generations of one document. An in-flight save's `PendingCommit`
//! journal, another document's drafts and an unreadable record stay.

use momiji_storage::recovery::RecoveryStore;
use momiji_storage::{Encoding, LineEnding};
use std::path::{Path, PathBuf};

fn fresh_store(tag: &str) -> (PathBuf, RecoveryStore) {
    let root = std::env::temp_dir().join(format!(
        "momiji-p8111-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let store = RecoveryStore::open(&root).expect("open store");
    (root, store)
}

fn draft(store: &RecoveryStore, doc: &str, generation: u64, rev: u64) {
    store
        .write_autosave_detailed(
            doc,
            generation,
            Some(Path::new("/tmp/p8111-source.txt")),
            None,
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            rev,
            b"draft\n",
        )
        .expect("write draft");
}

fn names(store: &RecoveryStore) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(store.autosave_dir())
        .expect("read dir")
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    v
}

#[test]
fn p8111_discards_only_this_documents_drafts() {
    let (root, store) = fresh_store("drafts");
    draft(&store, "doc-a", 1, 3);
    draft(&store, "doc-a", 2, 4);
    draft(&store, "doc-b", 1, 9);
    let removed = store
        .discard_document_drafts("doc-a", u64::MAX)
        .expect("discard");
    assert_eq!(removed, 2);
    let left = names(&store);
    assert!(left.iter().all(|n| !n.starts_with("doc-a.")), "{left:?}");
    assert!(left.iter().any(|n| n.starts_with("doc-b.")), "{left:?}");
    assert!(store.has_valid_draft("doc-b", 9));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p8111_a_save_not_settled_keeps_every_record() {
    let (root, store) = fresh_store("pending");
    draft(&store, "doc-a", 1, 3);
    store
        .begin_normal_save_commit(
            "doc-a",
            2,
            Path::new("/tmp/p8111-source.txt"),
            "00",
            "11",
            Encoding::Utf8,
            LineEnding::Lf,
            b"saving\n",
        )
        .expect("pending commit");
    // A PendingCommit (a save whose outcome is not settled): nothing goes, the draft stays.
    let removed = store
        .discard_document_drafts("doc-a", u64::MAX)
        .expect("discard");
    assert_eq!(removed, 0);
    assert!(store.has_valid_draft("doc-a", 3));
    let left = names(&store);
    assert!(left.iter().any(|n| n == "doc-a.gen000002.meta"), "{left:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p8111_an_unreadable_record_keeps_every_record() {
    let (root, store) = fresh_store("garbage");
    draft(&store, "doc-a", 1, 3);
    std::fs::write(
        store.autosave_dir().join("doc-a.gen000003.meta"),
        b"garbage",
    )
    .expect("write garbage meta");
    let removed = store
        .discard_document_drafts("doc-a", u64::MAX)
        .expect("discard");
    assert_eq!(removed, 0);
    assert!(store.has_valid_draft("doc-a", 3));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p8111_rejects_an_unsafe_document_id() {
    let (root, store) = fresh_store("id");
    assert!(store.discard_document_drafts("../x", u64::MAX).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p8111_keeps_a_draft_newer_than_the_decision() {
    let (root, store) = fresh_store("newer");
    draft(&store, "doc-a", 1, 5);
    // Written after the caller saw the document clean at revision 5 (a new edit).
    draft(&store, "doc-a", 2, 6);
    let removed = store.discard_document_drafts("doc-a", 5).expect("discard");
    assert_eq!(removed, 1);
    assert!(store.has_valid_draft("doc-a", 6));
    assert!(!store.has_valid_draft("doc-a", 5));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p8111_keeps_a_committed_record_and_removes_the_drafts() {
    let (root, store) = fresh_store("committed");
    draft(&store, "doc-a", 1, 3);
    draft(&store, "doc-a", 2, 4);
    // A `Committed` record (written as a draft, then its stage line changed): it is not a
    // reason to keep the drafts, and it is never removed itself.
    let meta = store.autosave_dir().join("doc-a.gen000001.meta");
    let raw = std::fs::read_to_string(&meta).expect("read meta");
    assert!(raw.contains("stage=draft\n"), "{raw}");
    std::fs::write(&meta, raw.replace("stage=draft\n", "stage=committed\n")).expect("rewrite meta");
    let removed = store
        .discard_document_drafts("doc-a", u64::MAX)
        .expect("discard");
    assert_eq!(removed, 1);
    let left = names(&store);
    assert!(left.iter().any(|n| n == "doc-a.gen000001.meta"), "{left:?}");
    assert!(
        !left.iter().any(|n| n.starts_with("doc-a.gen000002")),
        "{left:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Phase 8-11-1-R1: when a draft cannot be removed, the call reports an error, the draft
/// stays restorable and the user's own file is not touched.
#[cfg(unix)]
#[test]
fn p8111_a_failed_removal_leaves_the_draft_and_the_users_file() {
    use std::os::unix::fs::PermissionsExt;
    let (root, store) = fresh_store("denied");
    let user_file = root.join("user.txt");
    std::fs::write(&user_file, b"saved content\n").expect("write user file");
    store
        .write_autosave_detailed(
            "doc-a",
            1,
            Some(&user_file),
            None,
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            3,
            b"draft\n",
        )
        .expect("write draft");
    let dir = store.autosave_dir().to_path_buf();
    let before = std::fs::metadata(&dir).expect("metadata").permissions();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).expect("deny writes");
    let result = store.discard_document_drafts("doc-a", u64::MAX);
    std::fs::set_permissions(&dir, before).expect("restore mode");
    assert!(result.is_err());
    assert!(store.has_valid_draft("doc-a", 3));
    assert_eq!(
        std::fs::read(&user_file).expect("read user file"),
        b"saved content\n"
    );
    let _ = std::fs::remove_dir_all(&root);
}
