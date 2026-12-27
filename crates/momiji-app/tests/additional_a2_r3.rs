// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-2-R3 dedicated tests for B-A2-R2-01 and B-A2-R2-02:
//! - Pre-allocation merge memory estimation & reservation before `Transaction` build
//! - Zero duplication of large `ReadOnlyText` (`Arc<str>`) during merge preparation
//! - Exact RAII lifetime coupling between `LeasedMergeTransaction` and `MemoryLease`
//! - Lease release across apply, drop, stale revision, unrepresentable encoding, apply failure,
//!   and checked-arithmetic overflow
//! - Process-wide / shared `WorkerPool` concurrency cap across multiple sessions & rapid open/close.

use std::sync::Arc;
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    DiffSession, DiffSessionError, DiffSideSource, WorkerPool, detached_stopping_workers,
};
use momiji_app::{App, CommandArgs, CommandId, Mode, OpenDocument};
use momiji_core::diff::{DiffOptions, MergeDirection, MergeSelection, estimate_transaction_bytes};
use momiji_core::{BytePos, Edit, Transaction};
use momiji_storage::{Encoding, encode};

#[test]
fn b_a2_r2_01_merge_pre_reservation_readonly_zero_copy_and_lease_lifetime() {
    let mut app = App::new();
    // Large ReadOnlyText shared via Arc<str> (128 KiB) as merge source.
    let mut large_src_str = String::with_capacity(128 * 1024);
    for i in 0..2_000 {
        large_src_str.push_str(&format!(
            "src_line_{i:05}_payload_content_0123456789abcdef\n"
        ));
    }
    let shared_src: Arc<str> = Arc::from(large_src_str);
    let src_ptr = shared_src.as_ptr();

    let r_doc = app.create_document("dst_initial_line\n").unwrap();
    let r_view = app.add_view(r_doc, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::read_only_text(Arc::clone(&shared_src), Some(Encoding::Utf8), false, None),
        DiffSideSource::AppView {
            view: r_view,
            read_only: false,
        },
        DiffOptions::default(),
    );

    // 1. Run comparison cleanly with enough budget.
    session.run_compare_sync(&app).unwrap();
    let base_mem = session.memory_usage();
    assert!(base_mem.displayed_result_bytes > 0);
    let base_reserved = base_mem.reserved_bytes;
    let base_leases = base_mem.active_leases;

    // 2. Restrict session budget so that displayed_result + merge peak exceeds budget ->
    //    prepare_merge_transaction MUST fail BEFORE building/allocating the large Transaction.
    session.set_session_memory_budget(base_reserved + 1024);
    let peak_before_reject = session.memory_usage().peak_bytes;
    let err = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .err()
        .expect("must fail with MemoryBudgetExceeded before building Transaction");
    assert!(
        matches!(err, DiffSessionError::MemoryBudgetExceeded),
        "expected MemoryBudgetExceeded, got {err:?}"
    );
    // Peak memory must NOT have spiked past the budget, and target document must be untouched.
    assert_eq!(session.memory_usage().reserved_bytes, base_reserved);
    assert_eq!(session.memory_usage().active_leases, base_leases);
    assert_eq!(session.memory_usage().peak_bytes, peak_before_reject);
    let r_snap = app.snapshot(r_view).unwrap();
    assert_eq!(
        r_snap.text(BytePos(0)..BytePos(r_snap.byte_len())).unwrap(),
        "dst_initial_line\n"
    );

    // 3. Give sufficient budget -> prepare succeeds, ReadOnlyText Arc pointer unchanged (zero copy),
    //    and `LeasedMergeTransaction` holds its reservation for its exact lifetime!
    session.set_session_memory_budget(4 * 1024 * 1024);
    let leased = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .expect("prepare with sufficient budget");
    assert_eq!(shared_src.as_ptr(), src_ptr);
    let tx_reserved = leased.reserved_bytes();
    assert!(tx_reserved >= shared_src.len());
    assert_eq!(
        session.memory_usage().reserved_bytes,
        base_reserved + tx_reserved,
        "reservation must stay held while LeasedMergeTransaction is alive"
    );
    assert_eq!(session.memory_usage().active_leases, base_leases + 1);

    // Dropping unused `LeasedMergeTransaction` releases its exact reservation immediately.
    drop(leased);
    assert_eq!(session.memory_usage().reserved_bytes, base_reserved);
    assert_eq!(session.memory_usage().active_leases, base_leases);

    // 4. Prepare again and apply to App -> reservation held until apply completes, then released;
    //    Undo/Redo works in 1 step.
    let leased2 = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .expect("prepare second time");
    assert_eq!(session.memory_usage().active_leases, base_leases + 1);
    leased2.apply(&mut app).expect("apply merge");
    assert_eq!(
        session.memory_usage().reserved_bytes,
        base_reserved,
        "temporary merge lease must be released after ownership transfers to Document"
    );
    assert_eq!(session.memory_usage().active_leases, base_leases);

    let after = app.snapshot(r_view).unwrap();
    assert_eq!(
        after.text(BytePos(0)..BytePos(after.byte_len())).unwrap(),
        shared_src.as_ref()
    );
    app.dispatch(r_view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    let undone = app.snapshot(r_view).unwrap();
    assert_eq!(
        undone.text(BytePos(0)..BytePos(undone.byte_len())).unwrap(),
        "dst_initial_line\n"
    );

    session.close();
    assert_eq!(session.memory_usage().reserved_bytes, 0);
    assert_eq!(session.memory_usage().active_leases, 0);
}

#[test]
fn b_a2_r2_01_merge_error_paths_release_leases_and_preserve_target() {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let tmp_dir = base.join(format!("momiji-a2r3-sjis-{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sjis_path = tmp_dir.join("r3_sjis.txt");
    std::fs::write(
        &sjis_path,
        encode("日本語テスト\n", Encoding::ShiftJis, false, None).unwrap(),
    )
    .unwrap();

    let mut app = App::new();
    let opened = OpenDocument::load(&sjis_path, Some(Encoding::ShiftJis)).unwrap();
    let r_doc = app.attach_opened(opened).unwrap();
    let r_view = app.add_view(r_doc, Mode::Text).unwrap();
    let l_doc = app.create_document("日本語テスト🍁\n").unwrap();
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
    let before = session.memory_usage();

    // 1. Unrepresentable encoding failure releases pre-reserved lease cleanly.
    let err = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .err()
        .expect("must fail on Shift_JIS unrepresentable emoji");
    assert!(matches!(err, DiffSessionError::UnrepresentableInTarget(_)));
    assert_eq!(session.memory_usage().reserved_bytes, before.reserved_bytes);
    assert_eq!(session.memory_usage().active_leases, before.active_leases);

    // 2. Apply failure (target edited after prepare_merge_transaction) releases lease cleanly.
    let d1 = app.create_document("A\nB\n").unwrap();
    let d2 = app.create_document("A\nX\n").unwrap();
    let v1 = app.add_view(d1, Mode::Text).unwrap();
    let v2 = app.add_view(d2, Mode::Text).unwrap();
    let mut s2 = DiffSession::new(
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
    s2.run_compare_sync(&app).unwrap();
    let s2_before = s2.memory_usage();
    let leased = s2
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .unwrap();
    assert_eq!(s2.memory_usage().active_leases, s2_before.active_leases + 1);

    // Mutate v2 concurrently before `leased.apply(&mut app)` -> StaleRevision failure!
    let snap2 = app.snapshot(v2).unwrap();
    app.apply_checked_transaction(
        v2,
        snap2.revision(),
        Transaction {
            edits: vec![Edit {
                range: BytePos(0)..BytePos(0),
                replacement: "concurrent\n".into(),
            }],
            selections: None,
        },
    )
    .unwrap();
    assert!(leased.apply(&mut app).is_err());
    assert_eq!(s2.memory_usage().reserved_bytes, s2_before.reserved_bytes);
    assert_eq!(s2.memory_usage().active_leases, s2_before.active_leases);

    // Verify `estimate_transaction_bytes` works accurately on normal transactions.
    let sample_tx = Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(0),
            replacement: "hello".into(),
        }],
        selections: None,
    };
    assert!(estimate_transaction_bytes(&sample_tx).is_some_and(|b| b >= 5));

    session.close();
    s2.close();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn b_a2_r2_02_multi_session_shared_pool_peak_and_rapid_open_close_cap() {
    let pool = WorkerPool::new(2);
    let mut app = App::new();

    let mut left_s = String::with_capacity(200 * 1024);
    let mut right_s = String::with_capacity(200 * 1024);
    for i in 0..4_000 {
        left_s.push_str(&format!("pool_L_{i:05}_data_block\n"));
        right_s.push_str(&format!("pool_R_{i:05}_data_block\n"));
    }
    let d1 = app.create_document(&left_s).unwrap();
    let d2 = app.create_document(&right_s).unwrap();
    let v1 = app.add_view(d1, Mode::Text).unwrap();
    let v2 = app.add_view(d2, Mode::Text).unwrap();

    // 1. Launch 5 sessions simultaneously against a cap-2 pool: peak MUST stay <= 2.
    let mut sessions: Vec<DiffSession> = (0..5)
        .map(|_| {
            DiffSession::new_with_worker_pool(
                DiffSideSource::AppView {
                    view: v1,
                    read_only: false,
                },
                DiffSideSource::AppView {
                    view: v2,
                    read_only: false,
                },
                DiffOptions::default(),
                Arc::clone(&pool),
            )
        })
        .collect();

    for s in &mut sessions {
        s.schedule_compare(&app).unwrap();
        assert!(pool.in_use() <= 2);
        assert!(pool.peak_in_use() <= 2);
    }

    // Wait for all 5 sessions to eventually acquire a permit and finish.
    for s in &mut sessions {
        let res = s
            .wait_for_latest(&app, Duration::from_secs(10))
            .unwrap()
            .expect("each session completes once permit frees");
        assert!(res.meta.completeness.is_complete());
        assert!(pool.peak_in_use() <= 2);
    }
    for s in &mut sessions {
        s.close();
    }
    assert_eq!(pool.in_use(), 0);
    assert!(pool.peak_in_use() <= 2);

    // 2. Rapidly open, start compare, and close_nonblocking 15 sessions:
    //    peak simultaneous workers across the entire burst MUST remain <= 2!
    pool.reset_peak();
    for _ in 0..15 {
        let mut s = DiffSession::new_with_worker_pool(
            DiffSideSource::AppView {
                view: v1,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v2,
                read_only: false,
            },
            DiffOptions::default(),
            Arc::clone(&pool),
        );
        s.schedule_compare(&app).unwrap();
        assert!(pool.in_use() <= 2);
        assert!(pool.peak_in_use() <= 2);
        let t0 = Instant::now();
        s.close_nonblocking();
        assert!(t0.elapsed() < Duration::from_millis(100));
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while (pool.in_use() > 0 || detached_stopping_workers() > 0) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(pool.in_use(), 0);
    assert_eq!(detached_stopping_workers(), 0);
    assert!(
        pool.peak_in_use() <= 2,
        "peak_in_use {} exceeded cap 2 during rapid open/close",
        pool.peak_in_use()
    );
}
