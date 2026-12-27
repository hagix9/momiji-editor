// SPDX-License-Identifier: Apache-2.0
//! Phase 8-6-2B Final Closure V01: quit-time draft-preservation predicate.
//!
//! `RecoveryStore::has_valid_draft` is the ONLY basis on which quit-time
//! preservation may be skipped (R6-02). Revision equality in memory alone
//! must never skip preservation. These tests pin every invalid-draft shape:
//! missing content / corrupt content (SHA mismatch) / corrupt metadata /
//! revision mismatch / non-Draft stage, plus the valid positive case and
//! the unavailable-store (nothing on disk) case.

use momiji_storage::recovery::RecoveryStore;
use momiji_storage::{Encoding, LineEnding};
use std::path::PathBuf;

fn fresh_store(tag: &str) -> (PathBuf, RecoveryStore) {
    let root = std::env::temp_dir().join(format!(
        "momiji-v01-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let store = RecoveryStore::open(&root).expect("open store");
    (root, store)
}

fn write_draft(store: &RecoveryStore, doc: &str, generation: u64, rev: u64, content: &[u8]) {
    store
        .write_autosave_detailed(
            doc,
            generation,
            Some(std::path::Path::new("/tmp/v01-source.txt")),
            None,
            Encoding::ShiftJis,
            false,
            LineEnding::Lf,
            rev,
            content,
        )
        .expect("write draft");
}

#[test]
fn v01_valid_same_revision_draft_allows_skip() {
    let (root, store) = fresh_store("valid");
    write_draft(&store, "doc-v01", 1, 7, b"hello-draft\n");
    assert!(store.has_valid_draft("doc-v01", 7));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v01_revision_mismatch_never_allows_skip() {
    let (root, store) = fresh_store("rev");
    write_draft(&store, "doc-v01", 1, 7, b"hello-draft\n");
    assert!(!store.has_valid_draft("doc-v01", 8));
    assert!(!store.has_valid_draft("doc-v01", 6));
    assert!(!store.has_valid_draft("doc-other", 7));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v01_missing_or_corrupt_content_never_allows_skip() {
    let (root, store) = fresh_store("content");
    write_draft(&store, "doc-v01", 1, 7, b"hello-draft\n");
    let content = store.autosave_dir().join("doc-v01.gen000001.bin");
    // Body missing (metadata present): must not allow skip.
    std::fs::remove_file(&content).expect("remove content");
    assert!(!store.has_valid_draft("doc-v01", 7));
    // Body present but corrupt (SHA-256 mismatch): must not allow skip.
    std::fs::write(&content, b"tampered\n").expect("rewrite content");
    assert!(!store.has_valid_draft("doc-v01", 7));
    // Exact content restored: valid again (predicate is purely disk-based).
    std::fs::write(&content, b"hello-draft\n").expect("restore content");
    assert!(store.has_valid_draft("doc-v01", 7));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v01_corrupt_or_missing_metadata_never_allows_skip() {
    let (root, store) = fresh_store("meta");
    write_draft(&store, "doc-v01", 1, 7, b"hello-draft\n");
    let meta = store.autosave_dir().join("doc-v01.gen000001.meta");
    std::fs::write(&meta, "not-a-recovery-meta\n").expect("corrupt meta");
    assert!(!store.has_valid_draft("doc-v01", 7));
    std::fs::remove_file(&meta).expect("remove meta");
    assert!(!store.has_valid_draft("doc-v01", 7));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v01_non_draft_stage_never_allows_skip_and_is_preserved() {
    let (root, store) = fresh_store("stage");
    write_draft(&store, "doc-v01", 1, 7, b"hello-draft\n");
    let meta_path = store.autosave_dir().join("doc-v01.gen000001.meta");
    let raw = std::fs::read_to_string(&meta_path).expect("read meta");
    // PendingCommit (e.g. an interrupted normal save) is a state to be
    // re-judged from recovery data, never a preservation proof; the quit
    // path must leave those files untouched (no destruction, no resave).
    std::fs::write(
        &meta_path,
        raw.replace("stage=draft", "stage=pending_commit"),
    )
    .expect("pending meta");
    assert!(!store.has_valid_draft("doc-v01", 7));
    assert!(meta_path.exists());
    std::fs::write(&meta_path, raw.replace("stage=draft", "stage=committed"))
        .expect("committed meta");
    assert!(!store.has_valid_draft("doc-v01", 7));
    assert!(meta_path.exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v01_unavailable_or_empty_store_never_allows_skip() {
    let (root, store) = fresh_store("empty");
    assert!(!store.has_valid_draft("doc-v01", 7));
    assert!(!store.has_valid_draft("bad/id", 7));
    assert!(!store.has_valid_draft("", 7));
    let _ = std::fs::remove_dir_all(&root);
}
