// SPDX-License-Identifier: Apache-2.0
//! Phase 7-R2 regression, failure-mode, and oracle tests covering B-P7-R1-01..04.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use momiji_app::grep::{GrepControl, GrepRequest, run_grep};
use momiji_core::Document;
use momiji_core::search::{SearchOptions, SearchQuery};
use momiji_storage::large_file::{LargeSearchOptions, SearchCompleteness, search_large_file};
use momiji_storage::recovery::{
    RecoveryStore, RestoredTabStatus, SessionState, SessionStore, SessionTab, WindowRect,
};
use momiji_storage::{Encoding, LineEnding, encode, sha256_hex};

fn temp_test_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_TEST_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = base.join(format!("momiji-p7r2-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// =========================================================================
// B-P7-R1-01: Autosave, Pre-Overwrite Backup, Revision-Gated Commit, Lock
// =========================================================================

#[test]
fn test_r2_backup_saves_pre_overwrite_original_bytes() {
    let dir = temp_test_dir("backup-orig");
    let store = RecoveryStore::open(dir.join("data")).expect("open store");
    let orig_path = dir.join("important.txt");
    let original_bytes = b"ORIGINAL_ON_DISK_V1\r\nLINE2\r\n";
    let edited_bytes = b"EDITED_IN_MEMORY_V2\r\nLINE2_MODIFIED\r\n";
    fs::write(&orig_path, original_bytes).expect("write original");

    let (backup_path, orig_sha) = store
        .backup_original_file_before_overwrite("d_important_1", &orig_path)
        .expect("backup succeeds");

    let backed_up = fs::read(&backup_path).expect("read backup");
    assert_eq!(
        backed_up, original_bytes,
        "backup must match pre-overwrite disk bytes"
    );
    assert_eq!(orig_sha, sha256_hex(original_bytes));
    assert_ne!(
        backed_up, edited_bytes,
        "backup must NOT contain unsaved edit buffer"
    );

    // Simulate normal overwrite after backup.
    fs::write(&orig_path, edited_bytes).expect("overwrite original");
    assert_eq!(fs::read(&backup_path).unwrap(), original_bytes);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r2_revision_gated_commit_preserves_newer_autosave() {
    let dir = temp_test_dir("rev-gated");
    let store = RecoveryStore::open(dir.join("data")).expect("open store");
    let target = dir.join("doc.txt");
    fs::write(&target, b"base").expect("write target");
    let orig_sha = sha256_hex(b"base");

    let doc_id = "d_test_rev_1";
    // Draft at revision 1 (about to be saved).
    let gen1 = store.next_generation_for_doc(doc_id).expect("gen1");
    assert_eq!(gen1, 1);
    store
        .write_autosave_detailed(
            doc_id,
            gen1,
            Some(&target),
            Some(&orig_sha),
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            1,
            b"rev1 content",
        )
        .expect("write rev1 draft");

    let commit_gen = store.next_generation_for_doc(doc_id).expect("commit_gen");
    let encoded_rev1 =
        encode("rev1 content", Encoding::Utf8, false, Some(LineEnding::Lf)).expect("encode rev1");
    let new_sha = sha256_hex(&encoded_rev1);
    let _commit = store
        .begin_normal_save_commit_detailed(
            doc_id,
            commit_gen,
            &target,
            &orig_sha,
            &new_sha,
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            1,
            b"rev1 content",
        )
        .expect("begin commit");

    // User edits again while async save is in flight -> revision 2 draft is written!
    let gen_rev2 = store.next_generation_for_doc(doc_id).expect("gen_rev2");
    assert!(gen_rev2 > commit_gen);
    store
        .write_autosave_detailed(
            doc_id,
            gen_rev2,
            Some(&target),
            Some(&orig_sha),
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            2,
            b"rev2 newer edit during save",
        )
        .expect("write rev2 draft");

    // Async save for revision 1 completes (even if committed_gen were high, revision gate protects rev2).
    store
        .complete_normal_save_commit_for_revision(doc_id, gen_rev2, Some(1))
        .expect("complete commit rev1");

    // Revision 2 draft MUST still survive as a recovery candidate!
    let candidates = store.scan_recovery_candidates().expect("scan candidates");
    assert_eq!(candidates.len(), 1);
    let meta = candidates[0].meta.as_ref().expect("meta present");
    assert_eq!(meta.doc_id, doc_id);
    assert_eq!(meta.doc_revision, 2);
    assert_eq!(meta.generation, gen_rev2);
    assert_eq!(
        candidates[0].recovered_content.as_deref(),
        Some(b"rev2 newer edit during save".as_slice())
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r2_generation_monotonic_across_restart() {
    let dir = temp_test_dir("gen-mono");
    let data_dir = dir.join("data");
    let doc_id = "d_persistent_42";

    {
        let store1 = RecoveryStore::open(&data_dir).expect("open store1");
        let g1 = store1.next_generation_for_doc(doc_id).expect("g1");
        assert_eq!(g1, 1);
        store1
            .write_autosave_detailed(
                doc_id,
                g1,
                None,
                None,
                Encoding::Utf8,
                false,
                LineEnding::Lf,
                1,
                b"v1",
            )
            .expect("write g1");
        let g2 = store1.next_generation_for_doc(doc_id).expect("g2");
        assert_eq!(g2, 2);
        store1
            .write_autosave_detailed(
                doc_id,
                g2,
                None,
                None,
                Encoding::Utf8,
                false,
                LineEnding::Lf,
                2,
                b"v2",
            )
            .expect("write g2");
    }

    // Reopen store (simulates process restart).
    let store2 = RecoveryStore::open(&data_dir).expect("open store2");
    let g3 = store2.next_generation_for_doc(doc_id).expect("g3");
    assert_eq!(
        g3, 3,
        "generation must advance past existing on-disk generations after restart"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r2_encoding_bom_newline_and_non_lossy_recovery() {
    let dir = temp_test_dir("enc-bom");
    let store = RecoveryStore::open(dir.join("data")).expect("open store");

    // 1. Valid UTF-8 text with BOM + CRLF metadata preserved.
    let body = "日本語テスト\r\n二行目\r\n";
    store
        .write_autosave_detailed(
            "d_enc_1",
            1,
            None,
            None,
            Encoding::ShiftJis,
            true,
            LineEnding::CrLf,
            5,
            body.as_bytes(),
        )
        .expect("write autosave");

    let cands = store.scan_recovery_candidates().expect("scan");
    let c = cands
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("d_enc_1"))
        .expect("candidate");
    let meta = c.meta.as_ref().expect("meta");
    assert_eq!(meta.encoding, Encoding::ShiftJis);
    assert!(meta.has_bom);
    assert_eq!(meta.line_ending, LineEnding::CrLf);
    assert_eq!(meta.doc_revision, 5);
    let raw = c.recovered_content.clone().expect("recovered bytes");
    assert_eq!(String::from_utf8(raw).expect("valid utf8"), body);

    // 2. Invalid UTF-8 bytes must NOT be silently replaced with U+FFFD.
    let bad_utf8 = vec![0xFF, 0xFE, 0x80, 0x81];
    store
        .write_autosave_detailed(
            "d_bad_utf8",
            1,
            None,
            None,
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            1,
            &bad_utf8,
        )
        .expect("write raw bytes");
    let cands2 = store.scan_recovery_candidates().expect("scan2");
    let bad = cands2
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("d_bad_utf8"))
        .expect("bad cand");
    let raw_bad = bad.recovered_content.clone().expect("raw bad bytes");
    assert!(
        String::from_utf8(raw_bad).is_err(),
        "invalid UTF-8 recovery payload must fail strict UTF-8 decode instead of lossy replacement"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r2_instance_lock_fail_closed_blocks_second_holder() {
    let dir = temp_test_dir("inst-lock");
    let store1 = RecoveryStore::open(dir.join("data")).expect("open1");
    let store2 = RecoveryStore::open(dir.join("data")).expect("open2");

    let lock1 = store1.acquire_instance_lock().expect("first lock succeeds");
    let second = store2.acquire_instance_lock();
    assert!(
        second.is_err(),
        "second concurrent instance lock must fail closed"
    );

    drop(lock1);
    let _lock3 = store2
        .acquire_instance_lock()
        .expect("lock succeeds after first holder exits");

    let _ = fs::remove_dir_all(&dir);
}

// =========================================================================
// B-P7-R1-02: Complete Session Restore & Corruption Resilience
// =========================================================================

#[test]
fn test_r2_session_roundtrip_all_fields_and_missing_file_safety() {
    let dir = temp_test_dir("session-rt");
    let store = SessionStore::new(dir.join("data")).expect("open session store");

    let first_md = dir.join("first.md");
    let outline_txt = dir.join("outline.txt");
    let missing_txt = dir.join("does_not_exist.txt");
    fs::write(&first_md, "# heading\nbody\n").expect("write first.md");
    fs::write(&outline_txt, ".section\ncontent\n").expect("write outline.txt");

    let session = SessionState {
        clean_exit: true,
        active_tab: 1,
        window: WindowRect {
            x: 120,
            y: 80,
            width: 1440,
            height: 900,
        },
        diff_tabs: Vec::new(),
        folder_compare_tabs: Vec::new(),
        tabs: vec![
            SessionTab {
                doc_id: "d_tab_1".to_string(),
                path: Some(first_md.clone()),
                display_mode: "MarkdownSplit".to_string(),
                split_ratio_pct: 45,
                caret_byte: 42,
                selection_start: 10,
                selection_end: 42,
                scroll_y: 128,
                recovery_doc_id: None,
                is_large_file: false,
            },
            SessionTab {
                doc_id: "d_tab_2".to_string(),
                path: Some(outline_txt.clone()),
                display_mode: "Outline:0123456789abcdef".to_string(),
                split_ratio_pct: 35,
                caret_byte: 100,
                selection_start: 100,
                selection_end: 100,
                scroll_y: 512,
                recovery_doc_id: None,
                is_large_file: false,
            },
            SessionTab {
                doc_id: "d_tab_3".to_string(),
                path: None,
                display_mode: "Text".to_string(),
                split_ratio_pct: 50,
                caret_byte: 7,
                selection_start: 2,
                selection_end: 7,
                scroll_y: 0,
                recovery_doc_id: Some("d_untitled_99".to_string()),
                is_large_file: false,
            },
            SessionTab {
                doc_id: "d_tab_missing".to_string(),
                path: Some(missing_txt.clone()),
                display_mode: "Text".to_string(),
                split_ratio_pct: 50,
                caret_byte: 0,
                selection_start: 0,
                selection_end: 0,
                scroll_y: 0,
                recovery_doc_id: None,
                is_large_file: false,
            },
        ],
    };

    store.save(&session).expect("save session");
    // Clamp into a smaller actual display (1280x800) to verify display clamping!
    let display = WindowRect {
        x: 0,
        y: 0,
        width: 1280,
        height: 800,
    };
    let restored = store
        .restore(display, 64 * 1024 * 1024)
        .expect("restore session")
        .expect("some session");

    assert!(!restored.was_crash_recovery);
    assert_eq!(restored.active_tab, 1);
    assert_eq!(restored.window.width, 1280);
    assert_eq!(restored.window.height, 800);
    assert_eq!(restored.tabs.len(), 4);
    assert_eq!(restored.tabs[0].status, RestoredTabStatus::Ready);
    assert_eq!(restored.tabs[0].tab.selection_start, 10);
    assert_eq!(restored.tabs[0].tab.selection_end, 42);
    assert_eq!(restored.tabs[0].tab.scroll_y, 128);
    assert_eq!(restored.tabs[0].tab.display_mode, "MarkdownSplit");
    assert_eq!(restored.tabs[0].tab.split_ratio_pct, 45);
    assert_eq!(
        restored.tabs[1].tab.display_mode,
        "Outline:0123456789abcdef"
    );
    assert_eq!(
        restored.tabs[2].status,
        RestoredTabStatus::UntitledWithRecovery
    );
    assert_eq!(
        restored.tabs[2].tab.recovery_doc_id.as_deref(),
        Some("d_untitled_99")
    );
    assert_eq!(
        restored.tabs[3].status,
        RestoredTabStatus::MissingOrUnreadable
    );
    assert!(
        !missing_txt.exists(),
        "missing session file must NEVER be auto-created"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r2_session_corrupt_file_handled_gracefully() {
    let dir = temp_test_dir("session-corrupt");
    let data_dir = dir.join("data");
    let store = SessionStore::new(&data_dir).expect("open session store");
    fs::write(data_dir.join("session.v1"), b"\x00\xFFnot valid session").expect("write corrupt");

    let display = WindowRect {
        x: 0,
        y: 0,
        width: 1440,
        height: 900,
    };
    let res = store.restore(display, 64 * 1024 * 1024);
    assert!(res.is_err() || matches!(res, Ok(None)));

    let _ = fs::remove_dir_all(&dir);
}

// =========================================================================
// B-P7-R1-03: HIR Multiline Regex Detection, Oracle Parity & Memory Caps
// =========================================================================

#[test]
fn test_r2_hir_newline_detection_and_oracle_parity() {
    let dir = temp_test_dir("hir-oracle");
    let file = dir.join("sample.txt");
    let content = "alpha\nbeta\ngamma\r\ndelta\nfoo\nbar\nbaz\n日本語\nテスト\n";
    fs::write(&file, content).expect("write sample");

    let patterns = [
        r"alpha\x0Abeta",
        r"beta\u{000A}gamma",
        r"gamma\u{000D}\u{000A}delta",
        r"foo[\t-\x0D]bar",
        r"foo[^z]bar",
        r"foo\p{Cc}bar",
        r"(?s:foo.bar)",
        r"\Aalpha",
        r"テスト\n\z",
    ];

    let cancel = AtomicBool::new(false);
    for pat in patterns {
        let opts = LargeSearchOptions {
            is_regex: true,
            case_insensitive: false,
            max_matches: 100,
            ..Default::default()
        };
        let res = search_large_file(&file, Encoding::Utf8, pat, &opts, &cancel, |_, _, _| {})
            .unwrap_or_else(|e| panic!("search failed for {pat}: {e}"));
        assert_eq!(
            res.completeness,
            SearchCompleteness::Complete,
            "pattern {pat} must complete"
        );

        let oracle_query = SearchQuery::compile(
            pat,
            SearchOptions {
                case_sensitive: true,
                regex: true,
                whole_word: false,
                in_selection: false,
                wrap_around: false,
            },
        )
        .expect("compile oracle query");
        let doc = Document::new(content);
        let snap = doc.snapshot();
        let oracle_matches = oracle_query
            .find_all(&snap, None, 100)
            .expect("oracle find_all");
        let expected: Vec<(u64, usize)> = oracle_matches
            .iter()
            .map(|m| (m.range.start.0 as u64, m.range.end.0 - m.range.start.0))
            .collect();
        let actual: Vec<(u64, usize)> = res
            .matches
            .iter()
            .map(|m| (m.byte_offset, m.byte_len))
            .collect();
        assert_eq!(
            actual, expected,
            "HIR large-file search must match full-file regex oracle for pattern: {pat}"
        );
        assert!(
            !actual.is_empty(),
            "test pattern {pat} should produce at least one match"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r2_multiline_literal_and_regex_respect_memory_cap() {
    let dir = temp_test_dir("mem-cap");
    let file = dir.join("big_multiline.txt");
    let mut data = String::new();
    for i in 0..4000 {
        data.push_str(&format!("line-{i:04}-payload-0123456789abcdef\n"));
    }
    data.push_str("NEEDLE_A\nNEEDLE_B\n");
    fs::write(&file, &data).expect("write big_multiline");
    assert!(data.len() > 128 * 1024);

    let cancel = AtomicBool::new(false);
    // Cap whole-text multiline search to 32 KiB (< file size).
    let capped_literal = LargeSearchOptions {
        is_regex: false,
        case_insensitive: false,
        max_matches: 100,
        multiline_exact_limit_bytes: 32 * 1024,
        max_memory_bytes: 32 * 1024,
        ..Default::default()
    };
    let lit_res = search_large_file(
        &file,
        Encoding::Utf8,
        "NEEDLE_A\nNEEDLE_B",
        &capped_literal,
        &cancel,
        |_, _, _| {},
    )
    .expect("capped multiline literal must not error/OOM");
    assert!(
        matches!(
            lit_res.completeness,
            SearchCompleteness::LimitReached { .. }
                | SearchCompleteness::UnsupportedUnboundedMultilineRegex { .. }
        ),
        "multiline literal over cap must fail-safe without OOM, got {:?}",
        lit_res.completeness
    );

    let capped_regex = LargeSearchOptions {
        is_regex: true,
        ..capped_literal
    };
    let re_res = search_large_file(
        &file,
        Encoding::Utf8,
        r"NEEDLE_A\x0ANEEDLE_B",
        &capped_regex,
        &cancel,
        |_, _, _| {},
    )
    .expect("capped multiline regex must not error/OOM");
    assert!(
        matches!(
            re_res.completeness,
            SearchCompleteness::UnsupportedUnboundedMultilineRegex { .. }
        ),
        "multiline regex over cap must fail-safe, got {:?}",
        re_res.completeness
    );

    // With sufficient cap, both find the exact match.
    let generous = LargeSearchOptions {
        is_regex: false,
        multiline_exact_limit_bytes: 2 * 1024 * 1024,
        max_memory_bytes: 2 * 1024 * 1024,
        ..Default::default()
    };
    let ok_res = search_large_file(
        &file,
        Encoding::Utf8,
        "NEEDLE_A\nNEEDLE_B",
        &generous,
        &cancel,
        |_, _, _| {},
    )
    .expect("generous multiline literal");
    assert_eq!(ok_res.completeness, SearchCompleteness::Complete);
    assert_eq!(ok_res.matches.len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r2_encodings_byte_offset_exactness() {
    let dir = temp_test_dir("enc-offsets");
    let text = "header line\n検索対象キーワード: 紅葉エディタ\ntail line\n";
    let encodings = [
        (Encoding::Utf8, false),
        (Encoding::Utf8, true),
        (Encoding::ShiftJis, false),
        (Encoding::EucJp, false),
        (Encoding::Iso2022Jp, false),
        (Encoding::Utf16Le, true),
        (Encoding::Utf16Be, true),
    ];
    let cancel = AtomicBool::new(false);
    let opts = LargeSearchOptions::default();

    for (idx, (enc, bom)) in encodings.iter().enumerate() {
        let encoded = encode(text, *enc, *bom, Some(LineEnding::Lf)).expect("encode");
        let path = dir.join(format!("enc_{idx}.txt"));
        fs::write(&path, &encoded).expect("write encoded");

        let res = search_large_file(&path, *enc, "紅葉", &opts, &cancel, |_, _, _| {})
            .expect("search encoded");
        assert_eq!(res.completeness, SearchCompleteness::Complete);
        assert_eq!(res.matches.len(), 1, "encoding {enc:?} must find 1 match");
        let m = &res.matches[0];
        assert!(
            (m.byte_offset as usize) + m.byte_len <= encoded.len(),
            "byte range must lie within encoded file for {enc:?}"
        );
        assert!(m.byte_len > 0, "byte_len must be positive for {enc:?}");
    }

    let _ = fs::remove_dir_all(&dir);
}

// =========================================================================
// B-P7-R1-04: Large-File Streaming Grep & Cooperative Cancellation
// =========================================================================

#[test]
fn test_r2_grep_streaming_large_file_finds_matches_and_respects_limits() {
    let dir = temp_test_dir("grep-stream");
    let large_path = dir.join("big.log");
    let mut content = String::new();
    content.push_str("START_HIT_TOKEN line 0\n");
    for i in 1..4000 {
        content.push_str(&format!(
            "normal log entry number {i:06} padding-0123456789\n"
        ));
    }
    content.push_str("MID_HIT_TOKEN middle\n");
    for i in 4001..8000 {
        content.push_str(&format!(
            "normal log entry number {i:06} padding-0123456789\n"
        ));
    }
    content.push_str("END_HIT_TOKEN tail\n");
    fs::write(&large_path, &content).expect("write big.log");
    assert!(content.len() > 256 * 1024);

    let search_opts = SearchOptions {
        case_sensitive: true,
        regex: false,
        whole_word: false,
        in_selection: false,
        wrap_around: false,
    };

    // 1. Default stream_large_files = false skips file above max_file_bytes (preserves Phase 4 contract).
    let mut req_skip = GrepRequest::new(dir.clone(), "HIT_TOKEN".to_string(), search_opts);
    req_skip.max_file_bytes = 8 * 1024;
    let ctrl_skip = GrepControl::new();
    let sum_skip = run_grep(&req_skip, &ctrl_skip).expect("grep skip");
    assert_eq!(sum_skip.files_skipped_large, 1);
    assert_eq!(sum_skip.matches.len(), 0);

    // 2. stream_large_files = true streams and finds all 3 hits with exact offsets.
    let mut req_stream = GrepRequest::new(dir.clone(), "HIT_TOKEN".to_string(), search_opts);
    req_stream.max_file_bytes = 8 * 1024;
    req_stream.stream_large_files = true;
    let ctrl_stream = GrepControl::new();
    let sum_stream = run_grep(&req_stream, &ctrl_stream).expect("grep stream");
    assert_eq!(sum_stream.files_skipped_large, 0);
    assert_eq!(sum_stream.files_partial_large, 0);
    assert_eq!(sum_stream.matches.len(), 3);
    assert_eq!(sum_stream.matches[0].line.0, 0);
    assert_eq!(sum_stream.matches[1].line.0, 4000);
    assert_eq!(sum_stream.matches[2].line.0, 8000);
    for m in &sum_stream.matches {
        assert_eq!(
            &content.as_bytes()[m.byte_offset..m.byte_offset + "HIT_TOKEN".len()],
            b"HIT_TOKEN"
        );
    }

    // 3. max_results limit triggers truncated + files_partial_large >= 1.
    let mut req_lim = GrepRequest::new(dir.clone(), "HIT_TOKEN".to_string(), search_opts);
    req_lim.max_file_bytes = 8 * 1024;
    req_lim.stream_large_files = true;
    req_lim.max_results = 1;
    let ctrl_lim = GrepControl::new();
    let sum_lim = run_grep(&req_lim, &ctrl_lim).expect("grep limit");
    assert!(sum_lim.truncated);
    assert_eq!(sum_lim.matches.len(), 1);
    assert!(sum_lim.files_partial_large >= 1);

    // 4. Pre-cancelled control stops immediately.
    let ctrl_cancel = GrepControl::new();
    ctrl_cancel.cancel();
    assert!(ctrl_cancel.cancel_flag().load(Ordering::Relaxed));
    let sum_cancel = run_grep(&req_stream, &ctrl_cancel).expect("grep cancel");
    assert!(sum_cancel.cancelled);
    assert_eq!(sum_cancel.matches.len(), 0);

    let _ = fs::remove_dir_all(&dir);
}
