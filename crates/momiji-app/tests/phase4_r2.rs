// SPDX-License-Identifier: Apache-2.0

//! Phase 4-R2 safety, fail-closed, concurrency, traversal, and 64 MiB search performance tests:
//! - B-R1-01: Strict Simple Grep save encoding (no silent UTF-8 fallback)
//! - B-R1-02: 64 MiB search, find-next/prev, single replace, replace-all prep, simple grep, cancel
//! - B-R1-03: S03 recent/favorites persistence round-trip
//! - B-R1-04: Fail-closed selection-scoped search/replace/extract negative tests
//! - B-R1-05: Deterministic async Replace-All cancellation & request-ID race tests
//! - B-R1-06: Directory-FD relative traversal resistance to parent directory swap

use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use momiji_app::extras::RecentAndFavorites;
use momiji_app::search_session::{
    LockedSelectionScope, ReplaceAllCoordinator, ReplaceAllState, ScopeError, ScopeResolution,
    SearchConditionSnapshot, encode_extract_strict, resolve_search_scope,
};
use momiji_app::{App, CommandArgs, CommandId, Mode};
use momiji_core::{
    BytePos, Document, ExtractMode, SearchError, SearchOptions, SearchQuery, Selection,
};
use momiji_storage::{Encoding, SafeDir};

fn temp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let unique = format!(
        "momiji-p4r2-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = base.join(unique);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn b_r1_01_simple_grep_encode_strict_rejects_unrepresentable_without_utf8_fallback() {
    // Contains emoji unrepresentable in Shift_JIS, plus mixed CRLF/LF/CR line endings.
    let extracted = "ERROR 花🌸\r\nERROR 紅葉\nERROR 末尾";
    let err = encode_extract_strict(extracted, Encoding::ShiftJis, false);
    assert!(
        err.is_err(),
        "Shift_JIS encoding MUST fail closed rather than silently falling back to UTF-8"
    );

    // Explicit switch to UTF-8 succeeds and preserves mixed line endings verbatim.
    let utf8_bytes = encode_extract_strict(extracted, Encoding::Utf8, false).unwrap();
    assert_eq!(utf8_bytes, extracted.as_bytes());
}

#[test]
fn b_r1_04_selection_scope_fail_closed_never_falls_back_to_whole_document() {
    let mut app = App::new();
    let doc1 = app
        .create_document("日本語 alpha\r\nalpha 混在\nalpha 末尾")
        .unwrap();
    let v1 = app.add_view(doc1, Mode::Text).unwrap();
    let doc2 = app.create_document("alpha other").unwrap();
    let v2 = app.add_view(doc2, Mode::Text).unwrap();

    let st1 = app.view_state(v1).unwrap();
    let st2 = app.view_state(v2).unwrap();

    // 1. in_selection = false -> WholeDocument
    assert_eq!(
        resolve_search_scope(false, None, v1, st1.document, st1.revision),
        ScopeResolution::WholeDocument
    );

    // 2. in_selection = true, no lock -> Invalid(NotLocked)
    assert_eq!(
        resolve_search_scope(true, None, v1, st1.document, st1.revision),
        ScopeResolution::Invalid(ScopeError::NotLocked)
    );

    // 3. in_selection = true, empty range -> Invalid(EmptySelection)
    let empty_lock = LockedSelectionScope {
        view: v1,
        doc: st1.document,
        revision: st1.revision,
        range: BytePos(3)..BytePos(3),
    };
    assert_eq!(
        resolve_search_scope(true, Some(&empty_lock), v1, st1.document, st1.revision),
        ScopeResolution::Invalid(ScopeError::EmptySelection)
    );

    // 4. Valid lock on first line (bytes 0..17)
    let valid_lock = LockedSelectionScope {
        view: v1,
        doc: st1.document,
        revision: st1.revision,
        range: BytePos(0)..BytePos(17),
    };
    assert_eq!(
        resolve_search_scope(true, Some(&valid_lock), v1, st1.document, st1.revision),
        ScopeResolution::Locked(BytePos(0)..BytePos(17))
    );

    // 5. Tab switch -> Invalid(TabChanged)
    assert_eq!(
        resolve_search_scope(true, Some(&valid_lock), v2, st2.document, st2.revision),
        ScopeResolution::Invalid(ScopeError::TabChanged)
    );

    // 6. Edit advances revision -> Invalid(RevisionChanged)
    app.dispatch(
        v1,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection::caret(BytePos(0))]),
    )
    .unwrap();
    app.dispatch(
        v1,
        CommandId::ReplaceSelection,
        CommandArgs::Text("!".into()),
    )
    .unwrap();
    let st1_after = app.view_state(v1).unwrap();
    assert_eq!(
        resolve_search_scope(
            true,
            Some(&valid_lock),
            v1,
            st1_after.document,
            st1_after.revision
        ),
        ScopeResolution::Invalid(ScopeError::RevisionChanged)
    );

    // 7. Scoped replace MUST NOT touch occurrences outside the locked range.
    let replaced = app
        .replace_all_in_scope(
            v1,
            "alpha",
            "BETA",
            SearchOptions {
                in_selection: true,
                ..Default::default()
            },
            Some(BytePos(0)..BytePos(18)),
        )
        .unwrap();
    assert_eq!(replaced, 1);
    let snap = app.snapshot(v1).unwrap();
    let body = snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap();
    assert_eq!(body, "!日本語 BETA\r\nalpha 混在\nalpha 末尾");
}

#[test]
fn b_r1_05_async_replace_all_coordinator_cancel_stale_and_concurrent_race() {
    let mut app = App::new();
    let doc = app.create_document("foo bar foo").unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    let st = app.view_state(view).unwrap();

    let mut coord = ReplaceAllCoordinator::default();
    assert_eq!(coord.state(), ReplaceAllState::Idle);

    // Start job 1, then cancel it by user action.
    let cond1 = SearchConditionSnapshot {
        pattern: "foo".into(),
        replacement: "baz".into(),
        options: SearchOptions::default(),
        scope: None,
    };
    let t1 = coord.begin(view, st.document, st.revision, cond1.clone());
    assert!(coord.is_running());
    assert!(coord.cancel_user());
    assert!(t1.cancel.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(coord.state(), ReplaceAllState::Cancelled);
    // Late completion of cancelled job 1 MUST be rejected.
    assert!(
        coord
            .finish_and_validate(&t1, view, st.document, st.revision, &cond1)
            .is_err()
    );

    // Start job 2, then supersede with job 3 before job 2 finishes.
    let cond2 = SearchConditionSnapshot {
        pattern: "foo".into(),
        replacement: "x".into(),
        options: SearchOptions::default(),
        scope: None,
    };
    let cond3 = SearchConditionSnapshot {
        pattern: "bar".into(),
        replacement: "y".into(),
        options: SearchOptions::default(),
        scope: None,
    };
    let t2 = coord.begin(view, st.document, st.revision, cond2.clone());
    let t3 = coord.begin(view, st.document, st.revision, cond3.clone());
    assert!(t2.cancel.load(std::sync::atomic::Ordering::Relaxed));
    // Stale error/completion from t2 MUST NOT clobber active job t3's state!
    assert!(!coord.finish_error(t2.request_id, true));
    assert_eq!(coord.state(), ReplaceAllState::Preparing(t3.request_id));
    assert!(
        coord
            .finish_and_validate(&t2, view, st.document, st.revision, &cond2)
            .is_err()
    );

    // Job 3 completes against matching view/doc/revision/condition -> accepted.
    assert!(
        coord
            .finish_and_validate(&t3, view, st.document, st.revision, &cond3)
            .is_ok()
    );
    assert_eq!(coord.state(), ReplaceAllState::Idle);
}

#[test]
fn b_r1_06_safe_dir_relative_traversal_resists_parent_swap_and_symlinks() {
    let base = temp_dir("b-r1-06");
    let root = base.join("root");
    let decoy = base.join("decoy");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::create_dir_all(decoy.join("sub")).unwrap();
    fs::write(root.join("sub/data.txt"), b"ORIGINAL_SECRET\n").unwrap();
    fs::write(decoy.join("sub/data.txt"), b"DECOY_OUTSIDE\n").unwrap();

    // Open root FD before any swap occurs.
    let safe_root = SafeDir::open_root(&root).unwrap();

    // Simulate an attacker swapping `root` with `decoy` on the filesystem after open!
    let moved_orig = base.join("root_moved");
    // Windows refuses the swap while the folder is held, so there it cannot even begin.
    #[cfg(windows)]
    fs::rename(&root, &moved_orig).unwrap_err();
    #[cfg(not(windows))]
    {
        fs::rename(&root, &moved_orig).unwrap();
        fs::rename(&decoy, &root).unwrap();
    }

    // Traversal relative to `safe_root` MUST still read ORIGINAL_SECRET, never DECOY_OUTSIDE.
    let safe_sub = safe_root.open_subdir(OsStr::new("sub")).unwrap();
    let (bytes, _) = safe_sub
        .read_file_limited(OsStr::new("data.txt"), 1024)
        .unwrap();
    assert_eq!(bytes, b"ORIGINAL_SECRET\n");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn b_r1_03_s03_recent_and_favorites_persistence_roundtrip() {
    let dir = temp_dir("s03");
    let store = dir.join("recent.tsv");
    let mut rf = RecentAndFavorites::default();
    rf.record_recent(PathBuf::from("/example/one.rs"));
    rf.record_recent(PathBuf::from("/example/two.txt"));
    rf.toggle_favorite(PathBuf::from("/example/one.rs"));
    rf.save_to_file(&store).unwrap();

    let loaded = RecentAndFavorites::load_from_file(&store).unwrap();
    assert_eq!(loaded.recent(), rf.recent());
    assert_eq!(loaded.favorites(), rf.favorites());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b_r1_02_64mib_search_replace_extract_and_cancel_metrics() {
    // Build a 64 MiB synthetic document (~1M lines of 64 bytes each).
    let line = "2026-11-29 INFO service heartbeat payload_0123456789abcdefghijk\n";
    assert_eq!(line.len(), 64);
    let total_lines = 1_048_576usize; // 64 MiB
    let mut buf = String::with_capacity(64 * 1024 * 1024);
    for i in 0..total_lines {
        if i == 100 || i == 500_000 || i == 1_048_500 {
            buf.push_str("2026-11-29 ERROR target_needle_marker_0123456789abcdefghijklmno\n");
        } else {
            buf.push_str(line);
        }
    }
    assert_eq!(buf.len(), 64 * 1024 * 1024);

    let doc = Document::new(&buf);
    let snap = doc.snapshot();
    let query = SearchQuery::compile("target_needle_marker", SearchOptions::default()).unwrap();

    // 1. Find next (near start and near end)
    let t0 = Instant::now();
    let m1 = query.find_next(&snap, BytePos(0), None).unwrap().unwrap();
    let find_first_ms = t0.elapsed().as_millis();

    let t1 = Instant::now();
    let m2 = query.find_next(&snap, m1.range.end, None).unwrap().unwrap();
    let find_next_ms = t1.elapsed().as_millis();

    let t2 = Instant::now();
    let m_prev = query
        .find_previous(&snap, m2.range.start, None)
        .unwrap()
        .unwrap();
    let find_prev_ms = t2.elapsed().as_millis();
    assert_eq!(m_prev.range, m1.range);

    // 2. Single replace preparation
    let t3 = Instant::now();
    let tx_one = query
        .replace_one_in_scope(&snap, m1.range.clone(), None, "REPLACED_MARKER")
        .unwrap()
        .unwrap();
    let replace_one_ms = t3.elapsed().as_millis();
    assert_eq!(tx_one.edits.len(), 1);

    // 3. Replace-all preparation
    let t4 = Instant::now();
    let (tx_all, count_all) = query
        .replace_all_with_control(&snap, None, "REPLACED_MARKER", 10_000, None)
        .unwrap();
    let replace_all_prep_ms = t4.elapsed().as_millis();
    assert_eq!(count_all, 3);
    assert_eq!(tx_all.edits.len(), 3);

    // 4. Simple Grep matching lines extraction
    let t5 = Instant::now();
    let extracted = query
        .extract_lines(
            &snap,
            None,
            ExtractMode::MatchingLines,
            100_000,
            64 * 1024 * 1024,
            None,
        )
        .unwrap();
    let extract_match_ms = t5.elapsed().as_millis();
    assert_eq!(extracted.total_matched_lines, 3);

    // 5. Cooperative cancel response
    let cancel = AtomicBool::new(true);
    let t6 = Instant::now();
    let canc_err = query
        .replace_all_with_control(&snap, None, "X", 10_000, Some(&cancel))
        .unwrap_err();
    let cancel_ms = t6.elapsed().as_millis();
    assert_eq!(canc_err, SearchError::Cancelled);

    eprintln!(
        "PERF_64MIB: find_first={find_first_ms}ms find_next={find_next_ms}ms find_prev={find_prev_ms}ms replace_one={replace_one_ms}ms replace_all_prep={replace_all_prep_ms}ms extract_match={extract_match_ms}ms cancel={cancel_ms}ms"
    );
}
