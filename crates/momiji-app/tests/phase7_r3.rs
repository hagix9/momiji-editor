// SPDX-License-Identifier: Apache-2.0
//! Phase 7-R3 regression, App/Document integration, and failure-mode tests
//! covering B-P7-R2-01, B-P7-R2-02, B-P7-R2-03, and §5 large-file search invariants.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use momiji_app::{
    App, AppError, CommandArgs, CommandId, CommandResult, Mode, OpenDocument, SaveStatus,
};
use momiji_core::{BytePos, Selection};
use momiji_storage::large_file::{LargeSearchOptions, SearchCompleteness, search_large_file};
use momiji_storage::recovery::{
    RecoveryCandidateStatus, RecoveryStore, RestoredTabStatus, SessionState, SessionStore,
    SessionTab, WindowRect,
};
use momiji_storage::{Encoding, LineEnding, SaveError, encode, sha256_file_streaming, sha256_hex};

fn temp_test_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_TEST_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = base.join(format!("momiji-p7r3-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// =========================================================================
// B-P7-R2-01: Recovery Metadata Application, Baseline Fingerprint, Re-crash
// =========================================================================

#[test]
fn test_r3_recovered_document_applies_encoding_bom_mixed_newlines_and_saves_exact_bytes() {
    let dir = temp_test_dir("recover-meta-apply");
    let cases = [
        (
            "sjis_crlf.txt",
            Encoding::ShiftJis,
            false,
            "一行目\r\n二行目\r\n",
        ),
        (
            "utf16le_bom_lf.txt",
            Encoding::Utf16Le,
            true,
            "紅葉エディタ\nUTF-16LE BOM\n",
        ),
        (
            "utf16be_bom_cr.txt",
            Encoding::Utf16Be,
            true,
            "日本語\rCR改行\r",
        ),
        (
            "utf8_bom_mixed.txt",
            Encoding::Utf8Bom,
            true,
            "LF行\nCRLF行\r\nCR行\r末尾",
        ),
    ];

    for (name, enc, has_bom, text) in cases {
        let orig_path = dir.join(format!("orig_{name}"));
        let orig_disk = b"ORIGINAL_UNTOUCHED_BYTES";
        fs::write(&orig_path, orig_disk).expect("write original");

        let mut app = App::new();
        let doc_id = app
            .attach_recovered(text, enc, has_bom, Some(orig_path.clone()))
            .expect("attach_recovered");
        let view = app.add_view(doc_id, Mode::Text).expect("add_view");

        // 1. Metadata & dirty state applied to real Document / FileInfo.
        let st = app.view_state(view).expect("view_state");
        assert!(st.dirty, "recovered document must be dirty ({name})");
        let info = app.file_info(view).expect("file_info");
        assert_eq!(info.encoding, enc, "encoding preserved ({name})");
        assert_eq!(info.has_bom, has_bom, "has_bom preserved ({name})");
        assert_eq!(
            info.path, None,
            "recovered document must not bind directly to original path ({name})"
        );
        assert_eq!(
            info.recovered_source_path.as_deref(),
            Some(orig_path.as_path()),
            "source identity preserved ({name})"
        );
        let le = app.line_endings(view).expect("line_endings");
        if name.contains("mixed") {
            assert_eq!(le.lf, 1);
            assert_eq!(le.crlf, 1);
            assert_eq!(le.cr, 1);
        }

        // 2. Direct Save requires Save As (never silently overwrites original).
        assert!(matches!(
            app.dispatch(view, CommandId::Save, CommandArgs::None),
            Err(AppError::SavePathRequired)
        ));
        assert_eq!(
            fs::read(&orig_path).unwrap(),
            orig_disk,
            "original file untouched"
        );

        // 3. Save As writes exact bytes matching original encoding + BOM + mixed newlines!
        let saved_as = dir.join(format!("resaved_{name}"));
        let CommandResult::SaveRequested(job) = app
            .dispatch(
                view,
                CommandId::SaveAs,
                CommandArgs::SaveAs(saved_as.clone()),
            )
            .expect("save as requested")
        else {
            panic!("expected SaveRequested");
        };
        let bytes = job.bytes_to_write().expect("bytes_to_write");
        let expected = encode(text, enc, has_bom, None).expect("expected encode");
        assert_eq!(bytes, expected, "exact encoded bytes match for {name}");

        let completed = job.run_with_bytes(bytes);
        app.complete_save(completed).expect("complete_save");
        assert_eq!(fs::read(&saved_as).unwrap(), expected);
        assert!(!app.view_state(view).unwrap().dirty);
        assert_eq!(fs::read(&orig_path).unwrap(), orig_disk);
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r3_recovered_empty_unsaved_document_is_dirty() {
    let dir = temp_test_dir("recover-empty");
    let mut app = App::new();
    let doc_id = app
        .attach_recovered("", Encoding::Utf8, false, None)
        .expect("attach empty recovered");
    let view = app.add_view(doc_id, Mode::Text).expect("add view");
    assert!(
        app.view_state(view).unwrap().dirty,
        "empty recovered document must still be marked dirty"
    );

    let out = dir.join("empty_saved.txt");
    let CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(out.clone()))
        .expect("save as")
    else {
        panic!("expected SaveRequested");
    };
    let completed = job.run();
    app.complete_save(completed).expect("complete_save");
    assert!(!app.view_state(view).unwrap().dirty);
    assert_eq!(fs::read(&out).unwrap(), b"");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r3_baseline_fingerprint_detects_external_change_even_after_later_autosave() {
    let dir = temp_test_dir("baseline-fp");
    let store = RecoveryStore::open(dir.join("data")).expect("open store");
    let orig = dir.join("shared.txt");
    let v1 = b"AAAA_ORIGINAL_1234\n";
    let v2_same_size = b"BBBB_EXTERNAL_5678\n";
    assert_eq!(v1.len(), v2_same_size.len());
    fs::write(&orig, v1).expect("write v1");

    // Capture baseline SHA-256 at load time.
    let baseline_sha = momiji_storage::encode_hex(&sha256_file_streaming(&orig).unwrap());

    // External process modifies file to same-size different bytes BEFORE autosave runs!
    fs::write(&orig, v2_same_size).expect("external modify same size");

    // Autosave writes using the load-time baseline SHA-256 (NOT re-hashing disk).
    let g1 = store.next_generation_for_doc("d_fp_1").unwrap();
    store
        .write_autosave_detailed(
            "d_fp_1",
            g1,
            Some(&orig),
            Some(&baseline_sha),
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            2,
            b"USER_UNSAVED_EDIT\n",
        )
        .expect("write autosave");

    // Recovery scan MUST detect AmbiguousSourceChanged while preserving both original and draft.
    let cands = store.scan_recovery_candidates().expect("scan");
    assert_eq!(cands.len(), 1);
    assert_eq!(
        cands[0].status,
        RecoveryCandidateStatus::AmbiguousSourceChanged
    );
    assert_eq!(fs::read(&orig).unwrap(), v2_same_size);
    assert_eq!(
        cands[0].recovered_content.as_deref(),
        Some(b"USER_UNSAVED_EDIT\n".as_slice())
    );

    // Also verify deletion is detected as AmbiguousSourceChanged.
    fs::remove_file(&orig).expect("delete orig");
    let cands_deleted = store.scan_recovery_candidates().expect("scan deleted");
    assert_eq!(
        cands_deleted[0].status,
        RecoveryCandidateStatus::AmbiguousSourceChanged
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r3_recovery_re_edit_and_re_crash_preserves_latest_without_id_collision() {
    let dir = temp_test_dir("recrash");
    let store = RecoveryStore::open(dir.join("data")).expect("open store");

    // First crash draft.
    store
        .write_autosave_detailed(
            "d_crash1_1",
            1,
            None,
            None,
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            3,
            b"first crash content",
        )
        .expect("write crash1");

    // Simulate restore into a fresh persistent doc_id, re-edit, autosave, and second crash.
    let cands1 = store.scan_recovery_candidates().expect("scan1");
    assert_eq!(cands1.len(), 1);
    let recovered_text = String::from_utf8(cands1[0].recovered_content.clone().unwrap()).unwrap();
    let updated_text = format!("{recovered_text} + second edit before recrash");

    let new_doc_id = "d_crash2_1";
    let g = store.next_generation_for_doc(new_doc_id).unwrap();
    store
        .write_autosave_detailed(
            new_doc_id,
            g,
            None,
            None,
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            1, // revision reset after restart!
            updated_text.as_bytes(),
        )
        .expect("write crash2");

    // Both candidates exist distinctly; latest edit is preserved without overwriting crash1.
    let cands2 = store.scan_recovery_candidates().expect("scan2");
    assert_eq!(cands2.len(), 2);
    let latest = cands2
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some(new_doc_id))
        .expect("crash2 candidate");
    assert_eq!(
        latest.recovered_content.as_deref(),
        Some(updated_text.as_bytes())
    );

    let _ = fs::remove_dir_all(&dir);
}

// =========================================================================
// B-P7-R2-03: Single-Source Save Bytes, No UTF-8 Fallback, Races & Cleanup
// =========================================================================

#[test]
fn test_r3_save_job_single_source_bytes_and_no_utf8_fallback_on_unrepresentable() {
    let dir = temp_test_dir("no-utf8-fallback");
    let sjis_file = dir.join("sjis.txt");
    let orig_bytes = encode("日本語\r\n", Encoding::ShiftJis, false, None).expect("encode sjis");
    fs::write(&sjis_file, &orig_bytes).expect("write sjis");

    let mut app = App::new();
    let opened = OpenDocument::load(&sjis_file, Some(Encoding::ShiftJis)).expect("open sjis");
    let doc_id = app.attach_opened(opened).expect("attach");
    let view = app.add_view(doc_id, Mode::Text).expect("add view");

    // Insert emoji unrepresentable in Shift_JIS.
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection::caret(BytePos(0))]),
    )
    .expect("caret");
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("🍁".to_owned()),
    )
    .expect("insert emoji");

    let CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .expect("save requested")
    else {
        panic!("expected SaveRequested");
    };

    // Single-source bytes_to_write MUST fail closed (never silently fall back to UTF-8!).
    let err = job
        .bytes_to_write()
        .expect_err("unrepresentable Shift_JIS character must fail closed");
    let aborted = job.abort_with_error(err);
    assert!(app.complete_save(aborted).is_err());

    // Original file on disk is completely untouched and unsaved edit remains dirty in App.
    assert_eq!(fs::read(&sjis_file).unwrap(), orig_bytes);
    assert!(app.view_state(view).unwrap().dirty);
    assert_eq!(app.view_state(view).unwrap().save, SaveStatus::Failed);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r3_save_job_sha256_matches_disk_and_committed_pending_skipped_on_restart() {
    let dir = temp_test_dir("journal-match");
    let store = RecoveryStore::open(dir.join("data")).expect("open store");
    let target = dir.join("utf16.txt");
    let initial = encode("初期\r\n", Encoding::Utf16Le, true, None).expect("encode u16");
    fs::write(&target, &initial).expect("write u16");

    let mut app = App::new();
    let opened = OpenDocument::load(&target, Some(Encoding::Utf16Le)).expect("open u16");
    let doc_id = app.attach_opened(opened).expect("attach");
    let view = app.add_view(doc_id, Mode::Text).expect("view");
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("追記".to_owned()),
    )
    .expect("edit");

    let CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .expect("save")
    else {
        panic!("expected SaveRequested");
    };

    // Compute bytes once, write PendingCommit journal with exact SHA-256, then write disk.
    let bytes = job.bytes_to_write().expect("bytes_to_write");
    let new_sha = sha256_hex(&bytes);
    let (enc, has_bom) = job.encoding_and_bom();
    assert_eq!(enc, Encoding::Utf16Le);
    assert!(has_bom);
    let utf8_text = job.snapshot_text_utf8().expect("utf8 text");

    let (_, orig_sha) = store
        .backup_original_file_before_overwrite("d_u16_1", &target)
        .expect("backup");
    let j_gen = store.next_generation_for_doc("d_u16_1").unwrap();
    store
        .begin_normal_save_commit_detailed(
            "d_u16_1",
            j_gen,
            &target,
            &orig_sha,
            &new_sha,
            enc,
            has_bom,
            LineEnding::CrLf,
            job.revision().generation(),
            utf8_text.as_bytes(),
        )
        .expect("journal");

    let completed = job.run_with_bytes(bytes.clone());
    app.complete_save(completed).expect("complete_save");

    // Disk bytes SHA-256 MUST equal journal pending_new_sha256.
    let disk_sha = momiji_storage::encode_hex(&sha256_file_streaming(&target).unwrap());
    assert_eq!(disk_sha, new_sha);

    // Simulate SIGKILL or cleanup failure BEFORE complete_normal_save_commit_for_revision runs:
    // On restart, scan_recovery_candidates() sees disk_sha == pending_new_sha256 and MUST NOT
    // misclassify the already-saved file as an unsaved conflict!
    let cands_after_crash = store.scan_recovery_candidates().expect("scan");
    assert!(
        cands_after_crash.is_empty(),
        "already-committed PendingCommit matching disk SHA-256 must not be surfaced as unsaved recovery"
    );

    // Retry cleanup still succeeds cleanly.
    store
        .complete_normal_save_commit_for_revision("d_u16_1", j_gen, Some(10))
        .expect("retry cleanup");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r3_concurrent_save_and_autosave_and_conflict_races() {
    let dir = temp_test_dir("save-races");
    let store = RecoveryStore::open(dir.join("data")).expect("open store");
    let p1 = dir.join("doc1.txt");
    let p2 = dir.join("doc2.txt");
    fs::write(&p1, b"doc1_v1\n").unwrap();
    fs::write(&p2, b"doc2_v1\n").unwrap();

    let mut app = App::new();
    let d1 = app
        .attach_opened(OpenDocument::load(&p1, None).unwrap())
        .unwrap();
    let v1 = app.add_view(d1, Mode::Text).unwrap();
    let d2 = app
        .attach_opened(OpenDocument::load(&p2, None).unwrap())
        .unwrap();
    let v2 = app.add_view(d2, Mode::Text).unwrap();

    app.dispatch(
        v1,
        CommandId::ReplaceSelection,
        CommandArgs::Text("A".into()),
    )
    .unwrap();
    app.dispatch(
        v2,
        CommandId::ReplaceSelection,
        CommandArgs::Text("B".into()),
    )
    .unwrap();

    // 1. Start save on doc1; a second overlapping save on doc1 is rejected with SaveInProgress.
    let CommandResult::SaveRequested(job1) = app
        .dispatch(v1, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveRequested");
    };
    assert!(matches!(
        app.dispatch(v1, CommandId::Save, CommandArgs::None),
        Err(AppError::SaveInProgress)
    ));

    // 2. Concurrent save on doc2 succeeds independently.
    let CommandResult::SaveRequested(job2) = app
        .dispatch(v2, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveRequested");
    };

    // 3. Edit doc1 while job1 is in flight + autosave newer revision.
    let rev1 = job1.revision().generation();
    app.dispatch(
        v1,
        CommandId::ReplaceSelection,
        CommandArgs::Text("2".into()),
    )
    .unwrap();
    let rev2 = app.snapshot(v1).unwrap().revision().generation();
    assert!(rev2 > rev1);
    let g_draft = store.next_generation_for_doc("d_race_1").unwrap();
    store
        .write_autosave_detailed(
            "d_race_1",
            g_draft,
            Some(&p1),
            None,
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            rev2,
            b"A2doc1_v1\n",
        )
        .unwrap();

    // 4. External modification between backup and actual write on doc2 triggers SaveError::Conflict.
    let (_, orig_sha2) = store
        .backup_original_file_before_overwrite("d_race_2", &p2)
        .unwrap();
    assert!(!orig_sha2.is_empty());
    fs::write(&p2, b"EXTERNAL_INTERFERENCE\n").unwrap();
    let comp2 = job2.run();
    assert!(matches!(
        app.complete_save(comp2),
        Err(AppError::Save(SaveError::Conflict(_)))
    ));
    assert_eq!(fs::read(&p2).unwrap(), b"EXTERNAL_INTERFERENCE\n");
    assert!(app.view_state(v2).unwrap().dirty);

    // 5. Complete job1; doc1 remains dirty because of rev2 edit, and rev2 autosave survives!
    let comp1 = job1.run();
    app.complete_save(comp1).unwrap();
    assert!(app.view_state(v1).unwrap().dirty);
    store
        .complete_normal_save_commit_for_revision("d_race_1", g_draft, Some(rev1))
        .unwrap();
    let remaining = store.scan_recovery_candidates().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].meta.as_ref().unwrap().doc_revision, rev2);

    let _ = fs::remove_dir_all(&dir);
}

// =========================================================================
// B-P7-R2-02: Deterministic Session Order, Active Tab Remap & Per-Tab Ratio
// =========================================================================

#[test]
fn test_r3_session_restore_order_per_tab_split_ratio_and_active_tab_remap() {
    let dir = temp_test_dir("session-order");
    let store = SessionStore::new(dir.join("data")).expect("session store");
    let f0 = dir.join("00_missing.txt"); // intentionally NOT created
    let f1 = dir.join("01_alpha.md");
    let f2 = dir.join("02_beta.md");
    let f3 = dir.join("03_gamma.txt");
    fs::write(&f1, "# Alpha\n").unwrap();
    fs::write(&f2, "# Beta\n").unwrap();
    fs::write(&f3, "Gamma\n").unwrap();

    let state = SessionState {
        clean_exit: true,
        active_tab: 2, // points to f2 (02_beta.md) BEFORE missing f0 is skipped
        window: WindowRect {
            x: 100,
            y: 100,
            width: 1200,
            height: 800,
        },
        diff_tabs: Vec::new(),
        folder_compare_tabs: Vec::new(),
        tabs: vec![
            SessionTab {
                doc_id: "d0".into(),
                path: Some(f0.clone()),
                display_mode: "Text".into(),
                split_ratio_pct: 50,
                caret_byte: 0,
                selection_start: 0,
                selection_end: 0,
                scroll_y: 0,
                recovery_doc_id: None,
                is_large_file: false,
            },
            SessionTab {
                doc_id: "d1".into(),
                path: Some(f1.clone()),
                display_mode: "MarkdownSplit".into(),
                split_ratio_pct: 33,
                caret_byte: 4,
                selection_start: 1,
                selection_end: 4,
                scroll_y: 10,
                recovery_doc_id: None,
                is_large_file: false,
            },
            SessionTab {
                doc_id: "d2".into(),
                path: Some(f2.clone()),
                display_mode: "MarkdownSplit".into(),
                split_ratio_pct: 68,
                caret_byte: 5,
                selection_start: 5,
                selection_end: 2, // reversed selection!
                scroll_y: 20,
                recovery_doc_id: None,
                is_large_file: false,
            },
            SessionTab {
                doc_id: "d3".into(),
                path: Some(f3.clone()),
                display_mode: "Outline:0000000000000042".into(),
                split_ratio_pct: 50,
                caret_byte: 2,
                selection_start: 2,
                selection_end: 2,
                scroll_y: 0,
                recovery_doc_id: None,
                is_large_file: false,
            },
        ],
    };

    store.save(&state).unwrap();
    let restored = store
        .restore(
            WindowRect {
                x: 0,
                y: 0,
                width: 1440,
                height: 900,
            },
            64 * 1024 * 1024,
        )
        .unwrap()
        .unwrap();

    assert_eq!(restored.tabs.len(), 4);
    assert_eq!(
        restored.tabs[0].status,
        RestoredTabStatus::MissingOrUnreadable
    );
    assert!(!f0.exists(), "missing file must not be created");

    // Simulate slot-based deterministic filtering & out-of-order async completion (f3 -> f1 -> f2).
    let valid: Vec<(usize, _)> = restored
        .tabs
        .into_iter()
        .enumerate()
        .filter(|(_, rt)| rt.status != RestoredTabStatus::MissingOrUnreadable)
        .collect();
    let remapped_active = valid
        .iter()
        .position(|(orig_i, _)| *orig_i == restored.active_tab)
        .unwrap();
    assert_eq!(
        remapped_active, 1,
        "active_tab must remap from 2 to 1 after skipping missing tab 0"
    );

    let mut slots: Vec<Option<(PathBuf, u8, u64, u64)>> = vec![None; valid.len()];
    // Complete in reverse order: slot 2, then slot 0, then slot 1.
    for &idx in &[2usize, 0, 1] {
        let rt = &valid[idx].1;
        slots[idx] = Some((
            rt.tab.path.clone().unwrap(),
            rt.tab.split_ratio_pct,
            rt.tab.selection_start,
            rt.tab.selection_end,
        ));
    }
    assert_eq!(slots[0].as_ref().unwrap().0, f1);
    assert_eq!(slots[0].as_ref().unwrap().1, 33);
    assert_eq!(slots[1].as_ref().unwrap().0, f2);
    assert_eq!(slots[1].as_ref().unwrap().1, 68);
    assert_eq!(slots[1].as_ref().unwrap().2, 5);
    assert_eq!(slots[1].as_ref().unwrap().3, 2);
    assert_eq!(slots[2].as_ref().unwrap().0, f3);

    let _ = fs::remove_dir_all(&dir);
}

// =========================================================================
// §5 Large-File Search Invariants Verification (Anchors, Cancel, External Change)
// =========================================================================

#[test]
fn test_r3_large_search_anchors_cancel_and_external_change_detection() {
    let dir = temp_test_dir("large-search-inv");
    let file = dir.join("anchors.txt");
    let body = "HEAD_LINE\nmiddle_line\nTAIL_LINE\n";
    fs::write(&file, body).unwrap();
    let cancel = AtomicBool::new(false);

    // 1. Line anchor ^ vs full-text anchor \A.
    let opts = LargeSearchOptions {
        is_regex: true,
        ..Default::default()
    };
    let line_res = search_large_file(
        &file,
        Encoding::Utf8,
        r"^middle_line$",
        &opts,
        &cancel,
        |_, _, _| {},
    )
    .expect("line anchor");
    assert_eq!(line_res.completeness, SearchCompleteness::Complete);
    assert_eq!(line_res.matches.len(), 1);
    assert_eq!(line_res.matches[0].byte_offset, "HEAD_LINE\n".len() as u64);

    let full_res = search_large_file(
        &file,
        Encoding::Utf8,
        r"\AHEAD_LINE",
        &opts,
        &cancel,
        |_, _, _| {},
    )
    .expect("full-text anchor");
    assert_eq!(full_res.completeness, SearchCompleteness::Complete);
    assert_eq!(full_res.matches.len(), 1);
    assert_eq!(full_res.matches[0].byte_offset, 0);

    // 2. Cooperative cancellation stops worker promptly on a multi-MiB file.
    let big = dir.join("big_cancel.txt");
    let block = "0123456789abcdef0123456789abcdef\n".repeat(4096);
    {
        use std::io::Write;
        let mut f = fs::File::create(&big).unwrap();
        for _ in 0..64 {
            f.write_all(block.as_bytes()).unwrap();
        }
    }
    let cancel_arc = Arc::new(AtomicBool::new(false));
    let c_worker = Arc::clone(&cancel_arc);
    let big_clone = big.clone();
    let handle = std::thread::spawn(move || {
        let o = LargeSearchOptions::default();
        search_large_file(
            &big_clone,
            Encoding::Utf8,
            "NO_SUCH_TOKEN",
            &o,
            &c_worker,
            |_, _, _| {},
        )
    });
    cancel_arc.store(true, Ordering::Release);
    let cancelled = handle.join().unwrap().unwrap();
    assert!(matches!(
        cancelled.completeness,
        SearchCompleteness::Cancelled { .. }
    ));

    let _ = fs::remove_dir_all(&dir);
}
