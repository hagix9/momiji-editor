// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-2-R2 dedicated tests for B-A2-R1-01:
//! - Session-wide RAII memory budget across displayed result, uncollected result,
//!   pending job, active worker working memory, and merge temporary payload
//! - Strict single concurrent worker limit (`MAX_CONCURRENT_WORKERS = 1`)
//! - Pending overwrite, cancel, close, Drop, and rapid open/close worker cleanup
//! - Continuous recompare latency & coalescing while an active worker is running.

use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    DiffSession, DiffSessionError, DiffSideSource, MAX_CONCURRENT_WORKERS, MAX_PENDING_DIFF_JOBS,
    MAX_RETIRED_WORKERS, detached_stopping_workers,
};
use momiji_app::{App, Mode};
use momiji_core::diff::{
    DiffCompleteness, DiffLimitReason, DiffOptions, MergeDirection, MergeSelection,
};
use momiji_core::{BytePos, Edit, Transaction};

fn make_lines(count: usize, prefix: &str) -> String {
    let mut s = String::with_capacity(count * 24);
    for i in 0..count {
        s.push_str(&format!("{prefix}_{i:05}\n"));
    }
    s
}

#[test]
fn b_a2_r1_01_displayed_and_uncollected_result_budget_reclaim_and_recovery() {
    let mut app = App::new();
    let d1 = app.create_document(&make_lines(200, "L")).unwrap();
    let d2 = app.create_document(&make_lines(200, "R")).unwrap();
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

    // 1. Run with an artificially tiny session-wide budget -> explicit BudgetExceeded,
    //    NOT Complete, and merge is refused.
    session.set_session_memory_budget(256);
    session.schedule_compare(&app).unwrap();
    let exceeded = session
        .wait_for_latest(&app, Duration::from_secs(5))
        .unwrap()
        .expect("budget exceeded result");
    assert_eq!(
        exceeded.meta.completeness,
        DiffCompleteness::BudgetExceeded(DiffLimitReason::MemoryBudgetExceeded)
    );
    assert!(!exceeded.meta.completeness.is_complete());
    assert!(!exceeded.meta.completeness.is_merge_safe());
    assert!(
        session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .is_err(),
        "BudgetExceeded result must never be mergeable"
    );

    // 2. Restore a sufficient session budget -> subsequent compare succeeds cleanly.
    session.set_session_memory_budget(4 * 1024 * 1024);
    session.schedule_compare(&app).unwrap();
    let ok1 = session
        .wait_for_latest(&app, Duration::from_secs(5))
        .unwrap()
        .expect("recovered complete result");
    assert!(ok1.meta.completeness.is_complete());

    let mem_with_displayed = session.memory_usage();
    assert!(
        mem_with_displayed.displayed_result_bytes > 0,
        "displayed result must be accounted in session memory"
    );
    assert!(mem_with_displayed.reserved_bytes <= mem_with_displayed.max_bytes);

    // 3. Recompare while holding displayed result under a tight budget that requires
    //    reclaiming the old displayed result before starting the new comparison.
    let tight_budget = mem_with_displayed.displayed_result_bytes + 64 * 1024;
    session.set_session_memory_budget(tight_budget);
    session.schedule_compare(&app).unwrap();
    let ok2 = session
        .wait_for_latest(&app, Duration::from_secs(5))
        .unwrap()
        .expect("recompare with displayed result reclaimed");
    assert!(ok2.meta.completeness.is_complete());
    assert!(session.memory_usage().reserved_bytes <= tight_budget);

    // 4. Issue two compares without polling the first (uncollected result held in slot),
    //    verify old uncollected result lease is reclaimed and never accumulates.
    session.schedule_compare(&app).unwrap();
    session.schedule_compare(&app).unwrap();
    let ok3 = session
        .wait_for_latest(&app, Duration::from_secs(5))
        .unwrap()
        .expect("latest after uncollected overwrite");
    assert!(ok3.meta.completeness.is_complete());
    assert_eq!(session.memory_usage().uncollected_result_bytes, 0);

    // 5. Close releases all retained RAII leases back to 0.
    session.close();
    let after_close = session.memory_usage();
    assert_eq!(after_close.reserved_bytes, 0);
    assert_eq!(after_close.active_leases, 0);
    assert_eq!(after_close.displayed_result_bytes, 0);
    assert_eq!(after_close.uncollected_result_bytes, 0);
    assert_eq!(after_close.pending_job_bytes, 0);
}

#[test]
fn b_a2_r1_01_pending_cancel_close_and_snapshot_old_generation_cleanup() {
    let mut app = App::new();
    let d1 = app.create_document(&make_lines(8_000, "L_old")).unwrap();
    let d2 = app.create_document(&make_lines(8_000, "R_old")).unwrap();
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

    // Start worker, then edit document repeatedly so old Snapshot generations are created
    // while overwriting pending_job; verify strict worker cap & no lease leak.
    session.schedule_compare(&app).unwrap();
    for i in 0..8 {
        let snap = app.snapshot(v1).unwrap();
        app.apply_checked_transaction(
            v1,
            snap.revision(),
            Transaction {
                edits: vec![Edit {
                    range: BytePos(0)..BytePos(0),
                    replacement: format!("edit_{i}\n"),
                }],
                selections: None,
            },
        )
        .unwrap();
        session.schedule_compare(&app).unwrap();
        let c = session.resource_counts();
        assert!(c.active_workers <= MAX_CONCURRENT_WORKERS);
        assert_eq!(c.retired_workers, MAX_RETIRED_WORKERS);
        assert!(c.pending_jobs <= MAX_PENDING_DIFF_JOBS);
        let mem = session.memory_usage();
        assert!(mem.reserved_bytes <= mem.max_bytes);
    }

    // Cancel while pending exists -> pending is discarded immediately.
    session.cancel_current();
    assert_eq!(session.pending_queue_len(), 0);
    assert_eq!(session.memory_usage().pending_job_bytes, 0);

    // Schedule again and immediately close -> pending must NEVER launch after close.
    session.schedule_compare(&app).unwrap();
    session.close();
    assert!(session.is_closed());
    assert_eq!(session.resource_counts().active_workers, 0);
    assert_eq!(session.resource_counts().pending_jobs, 0);
    assert_eq!(session.memory_usage().reserved_bytes, 0);
    assert_eq!(session.memory_usage().active_leases, 0);
    assert!(matches!(
        session.poll_results(&app),
        Err(DiffSessionError::SessionClosed)
    ));
}

#[test]
fn b_a2_r1_01_rapid_session_open_close_recreate_stops_detached_workers() {
    let mut app = App::new();
    let d1 = app.create_document(&make_lines(10_000, "rapid_L")).unwrap();
    let d2 = app.create_document(&make_lines(10_000, "rapid_R")).unwrap();
    let v1 = app.add_view(d1, Mode::Text).unwrap();
    let v2 = app.add_view(d2, Mode::Text).unwrap();

    // Rapidly create, start compare, and drop/close_nonblocking 15 sessions in a row.
    for _ in 0..15 {
        let mut s = DiffSession::new(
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
        s.schedule_compare(&app).unwrap();
        let t0 = Instant::now();
        s.close_nonblocking();
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "close_nonblocking must never block caller"
        );
    }

    // Detached stopping workers must all actually exit promptly (no unbounded accumulation).
    let deadline = Instant::now() + Duration::from_secs(5);
    while detached_stopping_workers() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        detached_stopping_workers(),
        0,
        "all detached workers must stop cleanly"
    );
}

#[test]
fn b_a2_r1_01_continuous_recompare_while_worker_running_accept_and_handoff() {
    let mut app = App::new();
    let mut left_s = String::with_capacity(20_000 * 32);
    let mut right_s = String::with_capacity(20_000 * 32);
    for i in 0..20_000usize {
        let base = format!("fn item_{i:05}() -> usize {{ {i} }}\n");
        left_s.push_str(&base);
        if i.is_multiple_of(100) {
            right_s.push_str(&format!("fn item_{i:05}() -> usize {{ {} }}\n", i + 1));
        } else {
            right_s.push_str(&base);
        }
    }
    let d1 = app.create_document(&left_s).unwrap();
    let d2 = app.create_document(&right_s).unwrap();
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

    // Kick off first worker, then issue 10 consecutive compare requests while running.
    session.schedule_compare(&app).unwrap();
    let mut accept_times_ms = Vec::with_capacity(10);
    let mut final_gen = 0;
    for _ in 0..10 {
        let t0 = Instant::now();
        final_gen = session.schedule_compare(&app).unwrap();
        accept_times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        let c = session.resource_counts();
        assert!(c.active_workers <= MAX_CONCURRENT_WORKERS);
        assert!(c.pending_jobs <= MAX_PENDING_DIFF_JOBS);
    }
    let t_handoff = Instant::now();
    let latest = session
        .wait_for_latest(&app, Duration::from_secs(10))
        .unwrap()
        .expect("latest generation completes after old worker stops");
    let handoff_and_complete_ms = t_handoff.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(latest.meta.compare_generation, final_gen);
    assert!(latest.meta.completeness.is_complete());

    let max_accept = accept_times_ms.iter().copied().fold(0.0f64, f64::max);
    eprintln!(
        "[A2-R2-CONT] 10x continuous schedule while worker active: max_accept={max_accept:.3}ms coalesced={} handoff_and_complete={handoff_and_complete_ms:.2}ms",
        session.coalesced_jobs()
    );
    assert!(
        max_accept < 50.0,
        "continuous accept {max_accept:.2}ms too slow"
    );

    session.close();
    assert_eq!(session.memory_usage().reserved_bytes, 0);
}
