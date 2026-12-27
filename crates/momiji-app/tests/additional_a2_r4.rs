// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-2-R4 dedicated tests for B-A2-R3-01:
//! - Exact pre-allocation memory estimation (`actual_retained <= estimated_retained`,
//!   zero `Vec<Edit>` growth, zero `String` reallocation / `format!` doubling)
//! - Tight budget boundary: `required - 1` rejects BEFORE allocation (no peak spike,
//!   Document & Undo untouched), while `required` succeeds cleanly
//! - Non-UTF-8 encoding scratch budget boundary
//! - Zero-allocation hunk selection edge cases (SingleHunk, MultipleHunks with duplicates,
//!   AllHunks, missing ID, empty selection, non-mergeable hunk)
//! - EOF CRLF padding, ignored blank lines, multi-line concatenation, and checked overflow.

use momiji_app::diff_session::{DiffSession, DiffSessionError, DiffSideSource};
use momiji_app::{App, CommandArgs, CommandId, Mode, OpenDocument};
use momiji_core::BytePos;
use momiji_core::diff::{
    DiffOptions, MergeDirection, MergeError, MergeSelection, MergeSource, MergeSourceRequest,
    checked_budget_add, checked_slice_bytes, estimate_merge_memory_bytes,
    estimate_transaction_bytes,
};
use momiji_storage::{Encoding, encode};

fn assert_exact_budget_boundary_case(
    left_text: &str,
    right_text: &str,
    opts: DiffOptions,
    selection: MergeSelection,
    expected_right_after: &str,
) {
    let mut app = App::new();
    let l_doc = app.create_document(left_text).unwrap();
    let r_doc = app.create_document(right_text).unwrap();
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
    let diff = session.latest_result().unwrap().clone();
    let l_snap = app.snapshot(l_view).unwrap();
    let r_snap = app.snapshot(r_view).unwrap();

    let est = estimate_merge_memory_bytes(
        &diff,
        &MergeSourceRequest {
            session_id: diff.meta.session_id,
            expected_generation: diff.meta.compare_generation,
            expected_options: opts,
            current_left: diff.meta.left.unwrap(),
            current_right: diff.meta.right.unwrap(),
            direction: MergeDirection::LeftToRight,
            selection: selection.clone(),
            source: MergeSource::Snapshot(&l_snap),
            target_snapshot: &r_snap,
        },
        true,
    )
    .expect("pre-build estimate");

    let base_mem = session.memory_usage();
    let base_reserved = base_mem.reserved_bytes;
    let base_leases = base_mem.active_leases;

    // 1. `required - 1` bytes MUST fail BEFORE allocating Transaction (no peak spike, no mutation).
    let under_budget = base_reserved + est.total_peak_bytes - 1;
    session.set_session_memory_budget(under_budget);
    let peak_before = session.memory_usage().peak_bytes;
    let err = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, selection.clone())
        .err()
        .expect("budget - 1 must fail closed");
    assert!(matches!(err, DiffSessionError::MemoryBudgetExceeded));
    assert_eq!(session.memory_usage().reserved_bytes, base_reserved);
    assert_eq!(session.memory_usage().active_leases, base_leases);
    assert_eq!(session.memory_usage().peak_bytes, peak_before);
    let r_unchanged = app.snapshot(r_view).unwrap();
    assert_eq!(
        r_unchanged
            .text(BytePos(0)..BytePos(r_unchanged.byte_len()))
            .unwrap(),
        right_text
    );

    // 2. Exact `required` bytes MUST succeed with ZERO Vec/String over-allocation!
    let exact_budget = base_reserved + est.total_peak_bytes;
    session.set_session_memory_budget(exact_budget);
    let leased = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, selection)
        .expect("exact required budget must succeed");

    // Verify exact capacity reservation (zero Vec growth, zero String doubling/format! slack).
    let tx = leased.transaction();
    assert_eq!(tx.edits.len(), est.edit_count);
    assert_eq!(
        tx.edits.capacity(),
        tx.edits.len(),
        "Vec<Edit> must be allocated with exact capacity (no growth)"
    );
    for edit in &tx.edits {
        assert_eq!(
            edit.replacement.capacity(),
            edit.replacement.len(),
            "replacement String must be allocated with exact capacity (no reallocation)"
        );
    }
    let actual_retained = estimate_transaction_bytes(tx).unwrap();
    assert_eq!(
        actual_retained, est.retained_transaction_bytes,
        "pre-build estimate must match actual retained Transaction bytes exactly"
    );
    assert_eq!(leased.reserved_bytes(), actual_retained);
    assert_eq!(
        session.memory_usage().reserved_bytes,
        base_reserved + actual_retained
    );

    // 3. Apply atomically, verify output + release of lease + single-step Undo/Redo.
    leased.apply(&mut app).expect("apply");
    assert_eq!(session.memory_usage().reserved_bytes, base_reserved);
    assert_eq!(session.memory_usage().active_leases, base_leases);

    let after = app.snapshot(r_view).unwrap();
    assert_eq!(
        after.text(BytePos(0)..BytePos(after.byte_len())).unwrap(),
        expected_right_after
    );
    app.dispatch(r_view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    let undone = app.snapshot(r_view).unwrap();
    assert_eq!(
        undone.text(BytePos(0)..BytePos(undone.byte_len())).unwrap(),
        right_text
    );

    session.close();
    assert_eq!(session.memory_usage().reserved_bytes, 0);
    assert_eq!(session.memory_usage().active_leases, 0);
}

#[test]
fn b_a2_r3_01_exact_capacity_and_budget_boundary_across_all_merge_shapes() {
    // 1. Multiple hunks with duplicate/unsorted IDs (zero-allocation selection dedup + sort).
    assert_exact_budget_boundary_case(
        "L0\nkeep1\nL2\nkeep2\nL4\nkeep3\nL6\n",
        "R0\nkeep1\nR2\nkeep2\nR4\nkeep3\nR6\n",
        DiffOptions::default(),
        MergeSelection::MultipleHunks(vec![3, 1, 3, 0, 1]),
        "L0\nkeep1\nL2\nkeep2\nR4\nkeep3\nL6\n",
    );

    // 2. Ignored blank lines + disjoint non-contiguous edits + multi-line concatenation.
    assert_exact_budget_boundary_case(
        "new_A\nnew_B\nnew_C\n",
        "old_A\n\nold_B\n",
        DiffOptions {
            ignore_blank_lines: true,
            ..DiffOptions::default()
        },
        MergeSelection::AllHunks,
        "new_A\n\nnew_B\nnew_C\n",
    );

    // 3. EOF CRLF padding on target lacking trailing newline (no `format!` doubling).
    assert_exact_budget_boundary_case(
        "first\r\nsecond\r\nadded_tail\r\n",
        "first\r\nsecond",
        DiffOptions {
            ignore_line_endings: true,
            ..DiffOptions::default()
        },
        MergeSelection::AllHunks,
        "first\r\nsecond\r\nadded_tail\r\n",
    );

    // 4. Large single replacement string (64 KiB) with exact capacity.
    let big_line = format!("{}\n", "Z".repeat(65_536));
    assert_exact_budget_boundary_case(
        &big_line,
        "small\n",
        DiffOptions::default(),
        MergeSelection::SingleHunk(0),
        &big_line,
    );
}

#[test]
fn b_a2_r3_01_non_utf8_encoding_scratch_budget_boundary_and_recovery() {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let tmp_dir = base.join(format!("momiji-a2r4-sjis-{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sjis_path = tmp_dir.join("r4_sjis.txt");
    let orig = "古い日本語\n";
    std::fs::write(
        &sjis_path,
        encode(orig, Encoding::ShiftJis, false, None).unwrap(),
    )
    .unwrap();

    let mut app = App::new();
    let opened = OpenDocument::load(&sjis_path, Some(Encoding::ShiftJis)).unwrap();
    let r_doc = app.attach_opened(opened).unwrap();
    let r_view = app.add_view(r_doc, Mode::Text).unwrap();
    let l_doc = app.create_document("新しい日本語テキストです\n").unwrap();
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
        DiffOptions::default(),
    );
    session.run_compare_sync(&app).unwrap();
    let diff = session.latest_result().unwrap().clone();
    let l_snap = app.snapshot(l_view).unwrap();
    let r_snap = app.snapshot(r_view).unwrap();

    let est = estimate_merge_memory_bytes(
        &diff,
        &MergeSourceRequest {
            session_id: diff.meta.session_id,
            expected_generation: diff.meta.compare_generation,
            expected_options: DiffOptions::default(),
            current_left: diff.meta.left.unwrap(),
            current_right: diff.meta.right.unwrap(),
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            source: MergeSource::Snapshot(&l_snap),
            target_snapshot: &r_snap,
        },
        false, // non-UTF-8 target
    )
    .unwrap();
    assert!(
        est.encoding_scratch_bytes > 0,
        "non-UTF-8 target must reserve encoding scratch bytes"
    );

    let base_reserved = session.memory_usage().reserved_bytes;

    // Enough for retained Transaction, but 1 byte short of peak (including encoding scratch) -> reject!
    session.set_session_memory_budget(base_reserved + est.total_peak_bytes - 1);
    let err = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .err()
        .expect("short of encoding scratch budget must fail");
    assert!(matches!(err, DiffSessionError::MemoryBudgetExceeded));
    assert_eq!(session.memory_usage().reserved_bytes, base_reserved);

    // Exact peak budget -> succeeds, then resizes lease down to `retained_transaction_bytes`!
    session.set_session_memory_budget(base_reserved + est.total_peak_bytes);
    let leased = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .expect("exact peak budget succeeds");
    assert_eq!(leased.reserved_bytes(), est.retained_transaction_bytes);
    leased.apply(&mut app).unwrap();
    assert_eq!(session.memory_usage().reserved_bytes, base_reserved);

    session.close();
    assert_eq!(session.memory_usage().reserved_bytes, 0);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn b_a2_r3_01_hunk_selection_validation_and_checked_overflow() {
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
    session.run_compare_sync(&app).unwrap();
    let base_mem = session.memory_usage();

    // Empty MultipleHunks -> EmptySelection, zero lease leaked.
    let err_empty = session
        .prepare_merge_transaction(
            &app,
            MergeDirection::LeftToRight,
            MergeSelection::MultipleHunks(vec![]),
        )
        .err()
        .unwrap();
    assert!(matches!(
        err_empty,
        DiffSessionError::Merge(MergeError::EmptySelection)
    ));

    // Non-existent hunk ID -> HunkNotFound, zero lease leaked.
    let err_missing = session
        .prepare_merge_transaction(
            &app,
            MergeDirection::LeftToRight,
            MergeSelection::MultipleHunks(vec![0, 99]),
        )
        .err()
        .unwrap();
    assert!(matches!(
        err_missing,
        DiffSessionError::Merge(MergeError::HunkNotFound(99))
    ));
    assert_eq!(
        session.memory_usage().reserved_bytes,
        base_mem.reserved_bytes
    );
    assert_eq!(session.memory_usage().active_leases, base_mem.active_leases);

    // Checked arithmetic overflow boundaries.
    assert_eq!(checked_budget_add(usize::MAX, 1, usize::MAX), None);
    assert_eq!(checked_slice_bytes(usize::MAX, 4, usize::MAX), None);

    session.close();
}
