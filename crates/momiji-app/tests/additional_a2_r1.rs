// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-2-R1 dedicated reproduction, regression, resource-control,
//! and concurrency test suite covering B-A2-01, B-A2-02, B-A2-03, and B-A2-04.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    DiffSession, DiffSessionError, DiffSideSource, MAX_ACTIVE_WORKERS, MAX_DISPLAYED_RESULTS,
    MAX_PENDING_DIFF_JOBS, MAX_RETIRED_WORKERS, MAX_UNCOLLECTED_RESULTS,
};
use momiji_app::{App, CommandArgs, CommandId, Mode, OpenDocument};
use momiji_core::diff::{
    DiffBudget, DiffCompleteness, DiffContext, DiffLimitReason, DiffOptions, DiffSessionId,
    DiffSideIdentity, DiffTargetId, MergeDirection, MergeError, MergeRequest, MergeSelection,
    build_merge_transaction, checked_budget_add, checked_slice_bytes, compute_diff,
    compute_diff_with_hasher, compute_snapshot_diff, materialize_snapshot_checked,
};
use momiji_core::{BytePos, Document, Edit, Transaction};
use momiji_storage::{Encoding, encode};

fn make_repeated_lines(target_bytes: usize, prefix: &str) -> String {
    let mut s = String::with_capacity(target_bytes + 64);
    let mut i = 0usize;
    while s.len() < target_bytes {
        s.push_str(prefix);
        s.push_str(&format!("_{i:06}\n"));
        i += 1;
    }
    s
}

// ---------------------------------------------------------------------------
// B-A2-01: Zero synchronous full-text copy on caller thread
// ---------------------------------------------------------------------------

#[test]
fn b_a2_01_schedule_compare_o1_accept_latency_1m_10m_64m_and_snapshot_cap() {
    let sizes = [
        ("1MiB", 1024 * 1024usize),
        ("10MiB", 10 * 1024 * 1024usize),
        ("64MiB", 64 * 1024 * 1024usize),
    ];

    for (label, size) in sizes {
        let mut app = App::new();
        let left_text = make_repeated_lines(size, "L_payload_data_line");
        let right_text = make_repeated_lines(size, "R_payload_data_line");
        let l_doc = app.create_document(&left_text).unwrap();
        let r_doc = app.create_document(&right_text).unwrap();
        let l_view = app.add_view(l_doc, Mode::Text).unwrap();
        let r_view = app.add_view(r_doc, Mode::Text).unwrap();

        let mut session = DiffSession::new(
            DiffSideSource::AppView {
                view: l_view,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: r_view,
                read_only: false,
            },
            DiffOptions::default(),
        );

        // Measure schedule_compare() acceptance latency (must be O(1), no full-text copy).
        let t0 = Instant::now();
        let gen1 = session.schedule_compare(&app).unwrap();
        let accept_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(gen1, 1);
        eprintln!("[A2-R1-B01] {label} x 2 schedule_compare accept={accept_ms:.3}ms");
        // Even in debug mode, O(1) Snapshot + thread spawn must stay well under 100 ms.
        assert!(
            accept_ms < 100.0,
            "{label} schedule_compare took {accept_ms:.2}ms (looks like synchronous full copy)"
        );

        let stop_dur = session.cancel_and_wait_worker();
        eprintln!(
            "[A2-R1-B01] {label} x 2 cancel_and_wait_worker={:.3}ms",
            stop_dur.as_secs_f64() * 1000.0
        );
        session.close();
    }
}

#[test]
fn b_a2_01_readonly_text_shared_arc_zero_copy() {
    let shared: Arc<str> = Arc::from("alpha\nbeta\ngamma\n");
    let expected_ptr = shared.as_ptr();
    let src =
        DiffSideSource::read_only_text(Arc::clone(&shared), Some(Encoding::Utf8), false, None);
    assert_eq!(src.shared_text_ptr(), Some(expected_ptr));

    let cloned = src.clone();
    assert_eq!(
        cloned.shared_text_ptr(),
        Some(expected_ptr),
        "cloning ReadOnlyText must share Arc<str> without copying full text"
    );
    assert_eq!(Arc::strong_count(&shared), 3);
}

#[test]
fn b_a2_01_snapshot_materialization_cancel_and_stale_revision_rejection() {
    // 1. Pre-cancelled Snapshot materialization stops immediately before allocating/copying.
    let big = make_repeated_lines(2 * 1024 * 1024, "chunk_line");
    let doc = Document::new(&big);
    let snap = doc.snapshot();
    let cancel = AtomicBool::new(true);
    let res = materialize_snapshot_checked(&snap, DiffBudget::default(), Some(&cancel));
    assert_eq!(res, Err(DiffCompleteness::Cancelled));

    // 2. Small memory budget rejects Snapshot materialization before full allocation.
    let res_mem = materialize_snapshot_checked(
        &snap,
        DiffBudget {
            max_memory_bytes: 1024,
            ..DiffBudget::default()
        },
        None,
    );
    assert_eq!(
        res_mem,
        Err(DiffCompleteness::BudgetExceeded(
            DiffLimitReason::MemoryBudgetExceeded
        ))
    );

    // 3. After editing document, old revision result is never accepted; rapid edits keep
    //    held snapshot pairs strictly bounded.
    let mut app = App::new();
    let d1 = app.create_document("a\nb\nc\n").unwrap();
    let d2 = app.create_document("a\nX\nc\n").unwrap();
    let v1 = app.add_view(d1, Mode::Text).unwrap();
    let v2 = app.add_view(d2, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: v1,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: v2,
            read_only: false,
        },
        DiffOptions::default(),
    );

    let old_diff = session.run_compare_sync(&app).unwrap().clone();
    let snap_before = app.snapshot(v1).unwrap();
    app.apply_checked_transaction(
        v1,
        snap_before.revision(),
        Transaction {
            edits: vec![Edit {
                range: BytePos(0)..BytePos(0),
                replacement: "edited\n".into(),
            }],
            selections: None,
        },
    )
    .unwrap();

    // Injecting old revision result must be rejected.
    assert!(!session.try_accept_result(&app, old_diff).unwrap());

    // Rapid consecutive edits + schedule_compare must keep held job pairs bounded.
    for i in 0..12 {
        let s = app.snapshot(v1).unwrap();
        app.apply_checked_transaction(
            v1,
            s.revision(),
            Transaction {
                edits: vec![Edit {
                    range: BytePos(0)..BytePos(0),
                    replacement: format!("e{i}\n"),
                }],
                selections: None,
            },
        )
        .unwrap();
        session.schedule_compare(&app).unwrap();
        let counts = session.resource_counts();
        assert!(counts.active_workers <= MAX_ACTIVE_WORKERS);
        assert_eq!(counts.retired_workers, MAX_RETIRED_WORKERS);
        assert!(counts.pending_jobs <= MAX_PENDING_DIFF_JOBS);
        assert!(
            counts.total_held_job_pairs
                <= MAX_ACTIVE_WORKERS + MAX_RETIRED_WORKERS + MAX_PENDING_DIFF_JOBS
        );
    }
    let expected_gen = session.compare_generation();
    let latest = session
        .wait_for_latest(&app, Duration::from_secs(5))
        .unwrap()
        .expect("latest result");
    assert!(latest.meta.completeness.is_complete());
    assert_eq!(latest.meta.compare_generation, expected_gen);
    session.close();
}

// ---------------------------------------------------------------------------
// B-A2-02: Pre-allocation memory budget, overflow boundaries & phase cancellation
// ---------------------------------------------------------------------------

#[test]
fn b_a2_02_pre_allocation_budget_rejection_and_overflow_boundaries() {
    // Overflow boundary checks (checked arithmetic).
    assert_eq!(checked_budget_add(usize::MAX, 1, usize::MAX), None);
    assert_eq!(checked_budget_add(usize::MAX - 10, 11, usize::MAX), None);
    assert_eq!(checked_budget_add(100, 50, 150), Some(150));
    assert_eq!(checked_budget_add(100, 51, 150), None);
    assert_eq!(checked_slice_bytes(usize::MAX, 2, usize::MAX), None);
    assert_eq!(checked_slice_bytes(1024, 24, 1000), None);
    assert_eq!(checked_slice_bytes(10, 24, 1000), Some(240));

    // Tiny budget rejects BEFORE allocating line slices / interner / rows.
    let left = "a\nb\nc\nd\ne\n";
    let right = "a\nX\nc\nY\ne\n";
    let res = compute_diff(
        left,
        right,
        DiffOptions::default(),
        DiffBudget {
            max_memory_bytes: 32,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert_eq!(
        res.meta.completeness,
        DiffCompleteness::BudgetExceeded(DiffLimitReason::MemoryBudgetExceeded)
    );
    assert!(!res.meta.completeness.is_complete());
    assert!(!res.meta.completeness.is_merge_safe());

    // Budget-exceeded result must be rejected by build_merge_transaction.
    let l_doc = Document::new(left);
    let r_doc = Document::new(right);
    let l_snap = l_doc.snapshot();
    let r_snap = r_doc.snapshot();
    let left_id = DiffSideIdentity {
        target_id: DiffTargetId::Document(l_snap.revision().document_id()),
        revision: Some(l_snap.revision()),
        read_only: false,
    };
    let right_id = DiffSideIdentity {
        target_id: DiffTargetId::Document(r_snap.revision().document_id()),
        revision: Some(r_snap.revision()),
        read_only: false,
    };
    let budgeted_res = compute_snapshot_diff(
        &l_snap,
        &r_snap,
        DiffOptions::default(),
        DiffBudget {
            max_memory_bytes: 32,
            ..DiffBudget::default()
        },
        None,
        DiffContext {
            session_id: Some(DiffSessionId(10)),
            compare_generation: 1,
            left: Some(left_id),
            right: Some(right_id),
            exact_bytes_equal: None,
        },
    );
    let err = build_merge_transaction(
        &budgeted_res,
        &MergeRequest {
            session_id: Some(DiffSessionId(10)),
            expected_generation: 1,
            expected_options: DiffOptions::default(),
            current_left: left_id,
            current_right: right_id,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &r_snap,
        },
    )
    .unwrap_err();
    assert!(matches!(err, MergeError::ResultNotMergeable(_)));
}

#[test]
fn b_a2_02_pathological_inputs_huge_single_line_combining_and_expansion() {
    // 1. Many short lines with tight result memory budget -> BudgetExceeded (never panic).
    let short_l = "a\n".repeat(40_000);
    let short_r = "b\n".repeat(40_000);
    let res_short = compute_diff(
        &short_l,
        &short_r,
        DiffOptions::default(),
        DiffBudget {
            max_memory_bytes: 2 * 1024 * 1024,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert!(!res_short.meta.completeness.is_complete());

    // 2. Massive additions (result generation loop budget check).
    let empty = "";
    let many_adds = (0..20_000)
        .map(|i| format!("add_{i}\n"))
        .collect::<String>();
    let res_adds = compute_diff(
        empty,
        &many_adds,
        DiffOptions::default(),
        DiffBudget {
            max_memory_bytes: 1024 * 1024,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert_eq!(
        res_adds.meta.completeness,
        DiffCompleteness::BudgetExceeded(DiffLimitReason::MemoryBudgetExceeded)
    );

    // 3. Giant combining-mark grapheme cluster (1 base + 100,000 combining marks = 1 grapheme, 200KB).
    //    Bounded grapheme collector must skip intraline cleanly without OOM or hang.
    let mut giant_cluster_l = String::from("a");
    for _ in 0..100_000 {
        giant_cluster_l.push('\u{0301}');
    }
    giant_cluster_l.push('\n');
    let giant_cluster_r = format!("b{giant_cluster_l}");
    let res_cluster = compute_diff(
        &giant_cluster_l,
        &giant_cluster_r,
        DiffOptions::default(),
        DiffBudget {
            max_graphemes_per_line: 128,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert!(res_cluster.meta.completeness.is_complete());
    assert_eq!(res_cluster.hunks.len(), 1);
    assert!(res_cluster.hunks[0].intraline_truncated);

    // 4. Normalization that expands string length (e.g., Turkish İ -> i + U+0307 under ignore_case).
    let expanding_l = format!("{}\n", "İ".repeat(20_000));
    let expanding_r = format!("{}\n", "i\u{0307}".repeat(20_000));
    let res_expand = compute_diff(
        &expanding_l,
        &expanding_r,
        DiffOptions {
            ignore_case: true,
            ..DiffOptions::default()
        },
        DiffBudget {
            max_memory_bytes: 32 * 1024,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert_eq!(
        res_expand.meta.completeness,
        DiffCompleteness::BudgetExceeded(DiffLimitReason::MemoryBudgetExceeded)
    );

    // 5. High-repetition + zero-common-line + hash-collision stress with bounded budget.
    let rep_l = "dup\n".repeat(1_000);
    let rep_r = "other\n".repeat(1_000);
    let res_rep = compute_diff_with_hasher(
        &rep_l,
        &rep_r,
        DiffOptions::default(),
        DiffBudget {
            max_edit_distance: 16,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
        |_| 7u64,
    );
    assert_eq!(
        res_rep.meta.completeness,
        DiffCompleteness::PartialLimitReached(DiffLimitReason::EditDistanceExceeded)
    );
}

#[test]
fn b_a2_02_64mib_single_line_cancellation_stops_promptly() {
    // 64 MiB single line without any newline characters: byte-interval cancel check MUST stop it.
    let huge_line_l = "x".repeat(64 * 1024 * 1024);
    let huge_line_r = "y".repeat(64 * 1024 * 1024);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_w = Arc::clone(&cancel);

    let handle = std::thread::spawn(move || {
        compute_diff(
            &huge_line_l,
            &huge_line_r,
            DiffOptions::default(),
            DiffBudget::default(),
            Some(&cancel_w),
            DiffContext::default(),
        )
    });

    std::thread::sleep(Duration::from_millis(5));
    let t0 = Instant::now();
    cancel.store(true, Ordering::Relaxed);
    let res = handle.join().expect("worker join");
    let stop_ms = t0.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "[A2-R1-B02] 64MiB single-line cancel: stop={stop_ms:.2}ms completeness={:?}",
        res.meta.completeness
    );
    assert_eq!(res.meta.completeness, DiffCompleteness::Cancelled);
    assert!(
        stop_ms <= 200.0,
        "64 MiB single-line cancel stop {stop_ms:.2}ms exceeded 200ms"
    );
}

#[test]
fn b_a2_02_cancellation_across_normalization_and_result_generation() {
    // Cancel during normalization (ignore_case + ignore_whitespace_change on huge line).
    let norm_l = format!("{}\n", "Ab  Cd  ".repeat(500_000));
    let norm_r = format!("{}\n", "ab cd ".repeat(500_000));
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_w = Arc::clone(&cancel);

    let handle = std::thread::spawn(move || {
        compute_diff(
            &norm_l,
            &norm_r,
            DiffOptions {
                ignore_case: true,
                ignore_whitespace_change: true,
                ..DiffOptions::default()
            },
            DiffBudget::default(),
            Some(&cancel_w),
            DiffContext::default(),
        )
    });
    std::thread::sleep(Duration::from_millis(5));
    cancel.store(true, Ordering::Relaxed);
    let res = handle.join().unwrap();
    assert_eq!(res.meta.completeness, DiffCompleteness::Cancelled);

    // Cancel during massive addition result-row generation.
    let adds_r = (0..120_000)
        .map(|i| format!("added_row_{i:06}\n"))
        .collect::<String>();
    let cancel2 = Arc::new(AtomicBool::new(false));
    let cancel2_w = Arc::clone(&cancel2);
    let handle2 = std::thread::spawn(move || {
        compute_diff(
            "",
            &adds_r,
            DiffOptions::default(),
            DiffBudget {
                cancel_check_interval: 64,
                ..DiffBudget::default()
            },
            Some(&cancel2_w),
            DiffContext::default(),
        )
    });
    std::thread::sleep(Duration::from_millis(5));
    cancel2.store(true, Ordering::Relaxed);
    let res2 = handle2.join().unwrap();
    assert_eq!(res2.meta.completeness, DiffCompleteness::Cancelled);
}

// ---------------------------------------------------------------------------
// B-A2-03: Merge preserving ignored blank lines & EOF multi-byte UTF-8 boundary
// ---------------------------------------------------------------------------

fn run_merge_and_check_undo_redo(
    left_initial: &str,
    right_initial: &str,
    opts: DiffOptions,
    direction: MergeDirection,
    selection: MergeSelection,
    expected_after: &str,
) {
    let mut app = App::new();
    let l_doc = app.create_document(left_initial).unwrap();
    let r_doc = app.create_document(right_initial).unwrap();
    let l_view = app.add_view(l_doc, Mode::Text).unwrap();
    let r_view = app.add_view(r_doc, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: l_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: r_view,
            read_only: false,
        },
        opts,
    );
    session.run_compare_sync(&app).unwrap();
    session
        .apply_merge_to_app(&mut app, direction, selection)
        .unwrap();

    let (target_view, target_initial) = match direction {
        MergeDirection::LeftToRight => (r_view, right_initial),
        MergeDirection::RightToLeft => (l_view, left_initial),
    };

    let after = app.snapshot(target_view).unwrap();
    assert_eq!(
        after.text(BytePos(0)..BytePos(after.byte_len())).unwrap(),
        expected_after,
        "merge output mismatch"
    );

    // Single Undo must restore original target completely.
    app.dispatch(target_view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    let undone = app.snapshot(target_view).unwrap();
    assert_eq!(
        undone.text(BytePos(0)..BytePos(undone.byte_len())).unwrap(),
        target_initial,
        "single Undo must restore exact original"
    );

    // Single Redo must restore merged target completely.
    app.dispatch(target_view, CommandId::Redo, CommandArgs::None)
        .unwrap();
    let redone = app.snapshot(target_view).unwrap();
    assert_eq!(
        redone.text(BytePos(0)..BytePos(redone.byte_len())).unwrap(),
        expected_after,
        "single Redo must restore exact merged state"
    );
}

#[test]
fn b_a2_03_ignore_blank_lines_preserves_target_blank_line_on_merge() {
    let opts = DiffOptions {
        ignore_blank_lines: true,
        ..DiffOptions::default()
    };
    // Exact audit reproduction case:
    run_merge_and_check_undo_redo(
        "new_A\nnew_B\n",
        "old_A\n\nold_B\n",
        opts,
        MergeDirection::LeftToRight,
        MergeSelection::AllHunks,
        "new_A\n\nnew_B\n",
    );
}

#[test]
fn b_a2_03_blank_line_matrix_both_directions_and_whitespace_only_lines() {
    let opts = DiffOptions {
        ignore_blank_lines: true,
        ..DiffOptions::default()
    };

    // 1. Source only has blank lines -> source blank lines are NOT imported into target.
    run_merge_and_check_undo_redo(
        "new_A\n\n\nnew_B\n",
        "old_A\nold_B\n",
        opts,
        MergeDirection::LeftToRight,
        MergeSelection::AllHunks,
        "new_A\nnew_B\n",
    );

    // 2. Target has leading, consecutive, whitespace-only, and trailing blank lines.
    run_merge_and_check_undo_redo(
        "new_A\nnew_B\n",
        "\nold_A\n   \t\n\nold_B\n\n",
        opts,
        MergeDirection::LeftToRight,
        MergeSelection::AllHunks,
        "\nnew_A\n   \t\n\nnew_B\n\n",
    );

    // 3. Different blank line counts on left and right, merged RightToLeft.
    run_merge_and_check_undo_redo(
        "old_A\n\nold_B\n",
        "new_A\n\n\nnew_B\n",
        opts,
        MergeDirection::RightToLeft,
        MergeSelection::AllHunks,
        "new_A\n\nnew_B\n",
    );

    // 4. Target has MORE non-blank lines than source with blank lines between them ->
    //    extra target non-blank line removed, intervening blank lines preserved.
    run_merge_and_check_undo_redo(
        "only_A\n",
        "old_A\n\nold_B\n\nold_C\n",
        opts,
        MergeDirection::LeftToRight,
        MergeSelection::AllHunks,
        "only_A\n\n\n",
    );

    // 5. Source has MORE non-blank lines than target with blank line in target ->
    //    target blank line preserved, extra source line appended cleanly.
    run_merge_and_check_undo_redo(
        "new_A\nnew_B\nnew_C\n",
        "old_A\n\nold_B\n",
        opts,
        MergeDirection::LeftToRight,
        MergeSelection::AllHunks,
        "new_A\n\nnew_B\nnew_C\n",
    );

    // 6. Multi-hunk selective merge preserving blank lines in target.
    run_merge_and_check_undo_redo(
        "L0\nL1\nSAME\nL2\nL3\n",
        "R0\n\nR1\nSAME\nR2\n\nR3\n",
        opts,
        MergeDirection::LeftToRight,
        MergeSelection::SingleHunk(1),
        "R0\n\nR1\nSAME\nL2\n\nL3\n",
    );
}

#[test]
fn b_a2_03_blank_lines_with_other_options_and_mixed_eols() {
    let opts = DiffOptions {
        ignore_blank_lines: true,
        ignore_case: true,
        ignore_line_endings: true,
        ..DiffOptions::default()
    };
    // Mixed CRLF / LF / CR with ignored case-only line 0 and real diff on lines 1 & 3.
    run_merge_and_check_undo_redo(
        "Header\nNEW_1\nNEW_2",
        "header\r\nOLD_1\r\n\r\nOLD_2\r",
        opts,
        MergeDirection::LeftToRight,
        MergeSelection::AllHunks,
        "header\r\nNEW_1\n\r\nNEW_2",
    );
}

#[test]
fn b_a2_03_eof_insert_after_japanese_and_emoji_without_trailing_newline() {
    let opts = DiffOptions {
        ignore_line_endings: true,
        ..DiffOptions::default()
    };
    run_merge_and_check_undo_redo(
        "こんにちは🍁\n追加行\n",
        "こんにちは🍁",
        opts,
        MergeDirection::LeftToRight,
        MergeSelection::AllHunks,
        "こんにちは🍁\n追加行\n",
    );
    // Also test with ignore_blank_lines enabled on Japanese/emoji EOF without trailing newline.
    run_merge_and_check_undo_redo(
        "日本語\n\n新しい行\n",
        "日本語",
        DiffOptions {
            ignore_blank_lines: true,
            ignore_line_endings: true,
            ..DiffOptions::default()
        },
        MergeDirection::LeftToRight,
        MergeSelection::AllHunks,
        "日本語\n新しい行\n",
    );
}

#[test]
fn b_a2_03_unrepresentable_merge_with_blank_lines_leaves_target_untouched() {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let tmp_dir = base.join(format!("momiji-a2r1-sjis-{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sjis_path = tmp_dir.join("target_blank_sjis.txt");
    let orig = "古い行1\n\n古い行2\n";
    std::fs::write(
        &sjis_path,
        encode(orig, Encoding::ShiftJis, false, None).unwrap(),
    )
    .unwrap();

    let mut app = App::new();
    let opened = OpenDocument::load(&sjis_path, Some(Encoding::ShiftJis)).unwrap();
    let r_doc = app.attach_opened(opened).unwrap();
    let r_view = app.add_view(r_doc, Mode::Text).unwrap();
    let l_doc = app.create_document("新しい行1\n新しい行2🍁\n").unwrap();
    let l_view = app.add_view(l_doc, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: l_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: r_view,
            read_only: false,
        },
        DiffOptions {
            ignore_blank_lines: true,
            ..DiffOptions::default()
        },
    );
    session.run_compare_sync(&app).unwrap();
    let err = session
        .apply_merge_to_app(
            &mut app,
            MergeDirection::LeftToRight,
            MergeSelection::AllHunks,
        )
        .unwrap_err();
    assert!(matches!(err, DiffSessionError::UnrepresentableInTarget(_)));

    let snap = app.snapshot(r_view).unwrap();
    assert_eq!(
        snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap(),
        orig
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

// ---------------------------------------------------------------------------
// B-A2-04: Bounded async result slot, pending-job override & teardown safety
// ---------------------------------------------------------------------------

#[test]
fn b_a2_04_unpolled_flood_and_options_swap_cancel_recompute_bounds() {
    let mut app = App::new();
    let d1 = app.create_document("alpha\nbeta\ngamma\n").unwrap();
    let d2 = app.create_document("alpha\nBETA\ngamma\n").unwrap();
    let v1 = app.add_view(d1, Mode::Text).unwrap();
    let v2 = app.add_view(d2, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: v1,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: v2,
            read_only: false,
        },
        DiffOptions::default(),
    );

    // Issue 40 compare requests WITHOUT polling (simulating stalled GUI polling).
    for i in 0..40 {
        if i % 5 == 0 {
            session.set_options(DiffOptions {
                ignore_case: (i / 5) % 2 == 1,
                ..DiffOptions::default()
            });
        }
        if i % 7 == 0 {
            session.swap_sides();
        }
        session.schedule_compare(&app).unwrap();
        let counts = session.resource_counts();
        assert!(counts.active_workers <= MAX_ACTIVE_WORKERS);
        assert_eq!(counts.retired_workers, MAX_RETIRED_WORKERS);
        assert!(counts.pending_jobs <= MAX_PENDING_DIFF_JOBS);
        assert!(counts.uncollected_results <= MAX_UNCOLLECTED_RESULTS);
        assert!(counts.displayed_results <= MAX_DISPLAYED_RESULTS);
    }

    // Cancel immediately and schedule a fresh final compare; only the latest generation is accepted.
    session.cancel_current();
    let final_gen = session.schedule_compare(&app).unwrap();
    let latest = session
        .wait_for_latest(&app, Duration::from_secs(5))
        .unwrap()
        .expect("latest result");
    assert_eq!(latest.meta.compare_generation, final_gen);
    assert!(latest.meta.completeness.is_complete());

    // Close at capacity and verify real worker stop.
    session.close();
    assert!(session.is_closed());
    let final_counts = session.resource_counts();
    assert_eq!(final_counts.active_workers, 0);
    assert_eq!(final_counts.retired_workers, 0);
    assert_eq!(final_counts.pending_jobs, 0);
    assert_eq!(final_counts.uncollected_results, 0);
    assert_eq!(final_counts.displayed_results, 0);
}

#[test]
fn b_a2_04_drop_at_capacity_and_nonblocking_close_never_deadlock() {
    let mut app = App::new();
    let l_text = make_repeated_lines(2 * 1024 * 1024, "drop_L");
    let r_text = make_repeated_lines(2 * 1024 * 1024, "drop_R");
    let d1 = app.create_document(&l_text).unwrap();
    let d2 = app.create_document(&r_text).unwrap();
    let v1 = app.add_view(d1, Mode::Text).unwrap();
    let v2 = app.add_view(d2, Mode::Text).unwrap();

    // 1. Drop while active + retired + pending are saturated.
    {
        let mut session = DiffSession::new(
            DiffSideSource::AppView {
                view: v1,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v2,
                read_only: false,
            },
            DiffOptions::default(),
        );
        for _ in 0..6 {
            session.schedule_compare(&app).unwrap();
        }
        let t0 = Instant::now();
        drop(session);
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "Drop must be non-blocking and never deadlock"
        );
    }

    // 2. Non-blocking close returns promptly, followed by close() joining workers cleanly.
    let mut session2 = DiffSession::new(
        DiffSideSource::AppView {
            view: v1,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: v2,
            read_only: false,
        },
        DiffOptions::default(),
    );
    session2.schedule_compare(&app).unwrap();
    let t_nb = Instant::now();
    session2.close_nonblocking();
    assert!(t_nb.elapsed() < Duration::from_millis(200));
    assert!(session2.is_closed());
    session2.close();
    assert_eq!(session2.resource_counts().active_workers, 0);
    assert_eq!(session2.resource_counts().retired_workers, 0);
}
