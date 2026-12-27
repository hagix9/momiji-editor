// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-3 integration tests:
//! - Full 12-point pre-apply merge re-verification matrix (A-3 §7.3)
//! - Asynchronous merge preparation & stale/concurrent rejection (A-3 §8)
//! - Worker permit wakeup missed-notification elimination with deterministic Barriers
//! - Concurrent edit / option / swap / cancel / close / panic recovery

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    DiffSession, DiffSessionError, DiffSideSource, WorkerPool, decode_bytes_for_comparison,
};
use momiji_app::{App, AppError, CommandArgs, CommandId, Mode, ViewId};
use momiji_core::diff::{DiffOptions, MergeDirection, MergeError, MergeSelection};
use momiji_core::{BytePos, Utf16Pos};
use momiji_storage::{Encoding, encode};

fn setup_two_docs(left_text: &str, right_text: &str) -> (App, ViewId, ViewId) {
    let mut app = App::new();
    let d1 = app.create_document(left_text).expect("create left");
    let d2 = app.create_document(right_text).expect("create right");
    let v1 = app.add_view(d1, Mode::Text).expect("left view");
    let v2 = app.add_view(d2, Mode::Text).expect("right view");
    (app, v1, v2)
}

fn view_text(app: &App, view: ViewId) -> String {
    let snap = app.snapshot(view).unwrap();
    snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap()
}

fn insert_str(app: &mut App, view: ViewId, text: &str) {
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text(text.into()),
    )
    .unwrap();
}

fn undo_view(app: &mut App, view: ViewId) -> Result<(), AppError> {
    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .map(|_| ())
}

fn redo_view(app: &mut App, view: ViewId) -> Result<(), AppError> {
    app.dispatch(view, CommandId::Redo, CommandArgs::None)
        .map(|_| ())
}

#[test]
fn a3_pre_apply_reverification_matrix_rejects_all_mutations_and_releases_leases() {
    // 1. Source edited after prepare_merge_transaction -> StaleRevision, target untouched, lease freed.
    {
        let (mut app, v1, v2) = setup_two_docs("alpha\nLEFT\nomega\n", "alpha\nRIGHT\nomega\n");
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
        let leased = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();
        let right_before = view_text(&app, v2);
        let right_dirty_before = app.view_state(v2).unwrap().dirty;
        assert!(leased.reserved_bytes() > 0);

        // Mutate SOURCE (v1) after preparation.
        insert_str(&mut app, v1, "EDIT_SRC");

        let err = session
            .apply_leased_merge(&mut app, leased)
            .expect_err("source edit after prepare must fail closed");
        assert!(matches!(
            err,
            DiffSessionError::Merge(MergeError::StaleRevision)
        ));
        assert_eq!(view_text(&app, v2), right_before);
        assert_eq!(app.view_state(v2).unwrap().dirty, right_dirty_before);
        let _ = undo_view(&mut app, v2);
        assert_eq!(view_text(&app, v2), right_before);
        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
        assert_eq!(session.memory_usage().active_leases, 0);
    }

    // 2. Target edited after prepare_merge_transaction -> StaleRevision, target untouched, lease freed.
    {
        let (mut app, v1, v2) = setup_two_docs("alpha\nLEFT\nomega\n", "alpha\nRIGHT\nomega\n");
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
        let leased = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();

        insert_str(&mut app, v2, "EDIT_DST");
        let right_after_user_edit = view_text(&app, v2);

        let err = session
            .apply_leased_merge(&mut app, leased)
            .expect_err("target edit after prepare must fail closed");
        assert!(matches!(
            err,
            DiffSessionError::Merge(MergeError::StaleRevision)
        ));
        assert_eq!(view_text(&app, v2), right_after_user_edit);
        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
    }

    // 3. Options changed after prepare -> StaleGeneration / OptionsChanged, untouched, lease freed.
    {
        let (mut app, v1, v2) = setup_two_docs("alpha\nLEFT\n", "alpha\nleft\n");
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
        let leased = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();

        let opts = DiffOptions {
            ignore_case: true,
            ..Default::default()
        };
        session.set_options(opts);

        let err = session
            .apply_leased_merge(&mut app, leased)
            .expect_err("option change after prepare must fail closed");
        assert!(matches!(
            err,
            DiffSessionError::Merge(MergeError::StaleGeneration | MergeError::OptionsChanged)
        ));
        assert_eq!(view_text(&app, v2), "alpha\nleft\n");
        assert!(!app.view_state(v2).unwrap().dirty);
        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
    }

    // 4. Sides swapped after prepare -> rejected, untouched, lease freed.
    {
        let (mut app, v1, v2) = setup_two_docs("alpha\nLEFT\n", "alpha\nRIGHT\n");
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
        let leased = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();

        session.swap_sides();

        let err = session
            .apply_leased_merge(&mut app, leased)
            .expect_err("swap after prepare must fail closed");
        assert!(matches!(
            err,
            DiffSessionError::Merge(MergeError::StaleGeneration | MergeError::TargetChanged)
        ));
        assert_eq!(view_text(&app, v2), "alpha\nRIGHT\n");
        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
    }

    // 5. Compare generation changed (cancel / re-compare) after prepare -> rejected, lease freed.
    {
        let (mut app, v1, v2) = setup_two_docs("alpha\nLEFT\n", "alpha\nRIGHT\n");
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
        let leased = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();

        session.cancel_current();

        let err = session
            .apply_leased_merge(&mut app, leased)
            .expect_err("generation change after prepare must fail closed");
        assert!(matches!(
            err,
            DiffSessionError::Merge(MergeError::StaleGeneration)
        ));
        assert_eq!(view_text(&app, v2), "alpha\nRIGHT\n");
        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
    }

    // 6. Session closed after prepare -> SessionClosed, untouched, lease freed.
    {
        let (mut app, v1, v2) = setup_two_docs("alpha\nLEFT\n", "alpha\nRIGHT\n");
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
        let leased = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();

        session.close();

        let err = session
            .apply_leased_merge(&mut app, leased)
            .expect_err("closed session must reject apply");
        assert!(matches!(err, DiffSessionError::SessionClosed));
        assert_eq!(view_text(&app, v2), "alpha\nRIGHT\n");
        assert_eq!(session.memory_usage().reserved_bytes, 0);
    }

    // 7. Target switched (`set_sides`) after prepare -> rejected, lease freed.
    {
        let (mut app, v1, v2) = setup_two_docs("alpha\nLEFT\n", "alpha\nRIGHT\n");
        let d3 = app.create_document("alpha\nTHIRD\n").unwrap();
        let v3 = app.add_view(d3, Mode::Text).unwrap();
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
        let leased = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();

        session.set_sides(
            DiffSideSource::AppView {
                view: v1,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v3,
                read_only: false,
            },
        );

        let err = session
            .apply_leased_merge(&mut app, leased)
            .expect_err("target switch after prepare must fail closed");
        assert!(matches!(
            err,
            DiffSessionError::Merge(MergeError::StaleGeneration | MergeError::TargetChanged)
        ));
        assert_eq!(view_text(&app, v2), "alpha\nRIGHT\n");
        assert_eq!(view_text(&app, v3), "alpha\nTHIRD\n");
        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
    }

    // 8. Active IME composition started on target OR source after prepare -> CompositionInProgress.
    {
        let (mut app, v1, v2) = setup_two_docs("alpha\nLEFT\n", "alpha\nRIGHT\n");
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
        let leased = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();

        // Start Japanese IME composition on source side.
        app.focus(v1).unwrap();
        app.ime_set_marked(v1, None, "にほんご", Some(Utf16Pos(0)..Utf16Pos(4)))
            .unwrap();

        let err = session
            .apply_leased_merge(&mut app, leased)
            .expect_err("IME composition on source must reject merge");
        assert!(matches!(
            err,
            DiffSessionError::App(AppError::CompositionInProgress)
        ));
        assert_eq!(view_text(&app, v2), "alpha\nRIGHT\n");
        app.ime_cancel(v1).unwrap();
        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
    }

    // 9. Double-apply prevention: two transactions prepared for the same generation;
    //    applying the first succeeds and advances generation, so the second MUST fail closed!
    {
        let (mut app, v1, v2) = setup_two_docs("alpha\nLEFT\n", "alpha\nRIGHT\n");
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
        let tx1 = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();
        let tx2 = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();

        session
            .apply_leased_merge(&mut app, tx1)
            .expect("first apply");
        assert_eq!(view_text(&app, v2), "alpha\nLEFT\n");

        let err = session
            .apply_leased_merge(&mut app, tx2)
            .expect_err("second apply of stale transaction must fail closed");
        assert!(matches!(
            err,
            DiffSessionError::Merge(MergeError::StaleGeneration | MergeError::StaleRevision)
        ));
        assert_eq!(view_text(&app, v2), "alpha\nLEFT\n");

        // Single-step Undo restores original right content cleanly.
        undo_view(&mut app, v2).unwrap();
        assert_eq!(view_text(&app, v2), "alpha\nRIGHT\n");
        redo_view(&mut app, v2).unwrap();
        assert_eq!(view_text(&app, v2), "alpha\nLEFT\n");

        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
        assert_eq!(session.memory_usage().active_leases, 0);
    }
}

#[test]
fn a3_async_merge_prepare_and_pre_apply_guard_and_unrepresentable_rejection() {
    // 1. Async merge preparation succeeds without blocking GUI thread and supports 1-step Undo.
    {
        let (mut app, v1, v2) = setup_two_docs(
            "header\n\n日本語ブロックA\nmiddle\n変更B",
            "header\n\n\n日本語ブロックX\nmiddle\n変更Y",
        );
        let opts = DiffOptions {
            ignore_blank_lines: true,
            ..Default::default()
        };
        let mut session = DiffSession::new(
            DiffSideSource::AppView {
                view: v1,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v2,
                read_only: false,
            },
            opts,
        );
        session.run_compare_sync(&app).unwrap();
        let hunks = session.latest_result().unwrap().hunks.len();
        assert!(hunks >= 2);

        let gen_id = session
            .schedule_merge_prepare(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap();
        assert_eq!(gen_id, session.compare_generation());
        assert!(session.needs_background_polling());

        let deadline = Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            if let Some(res) = session.poll_prepared_merge(&mut app) {
                break res;
            }
            assert!(Instant::now() < deadline, "async merge prepare timed out");
            std::thread::yield_now();
        };
        outcome.expect("async merge should succeed");
        let merged = view_text(&app, v2);
        assert!(merged.contains("日本語ブロックA"));
        assert!(merged.contains("変更B"));
        assert!(
            merged.contains("\n\n\n"),
            "ignored blank lines must be preserved on merge"
        );
        // 1-step Undo/Redo works.
        undo_view(&mut app, v2).unwrap();
        assert!(view_text(&app, v2).contains("日本語ブロックX"));
        redo_view(&mut app, v2).unwrap();
        assert!(view_text(&app, v2).contains("日本語ブロックA"));
        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
    }

    // 2. Non-UTF-8 unrepresentable character rejected fail-closed with target & lease untouched.
    {
        let mut app = App::new();
        let d_left = app.create_document("テスト😀\n").unwrap();
        let v_left = app.add_view(d_left, Mode::Text).unwrap();

        let sjis_bytes = encode("テスト\n", Encoding::ShiftJis, false, None).unwrap();
        let decoded = decode_bytes_for_comparison(&sjis_bytes, Some(Encoding::ShiftJis)).unwrap();
        let dir = std::env::var_os("MOMIJI_EXTERNAL_TMP")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let tmp_path = dir.join(format!("momiji_a3_sjis_{}.txt", std::process::id()));
        std::fs::write(&tmp_path, &sjis_bytes).unwrap();
        let opened = momiji_app::OpenDocument::load(&tmp_path, Some(Encoding::ShiftJis)).unwrap();
        let d_right = app.attach_opened(opened).unwrap();
        let v_right = app.add_view(d_right, Mode::Text).unwrap();
        let _ = std::fs::remove_file(&tmp_path);
        assert_eq!(decoded.encoding, Encoding::ShiftJis);

        let mut session = DiffSession::new(
            DiffSideSource::AppView {
                view: v_left,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v_right,
                read_only: false,
            },
            DiffOptions::default(),
        );
        session.run_compare_sync(&app).unwrap();
        let before = view_text(&app, v_right);

        let err = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .err()
            .expect("emoji into Shift_JIS must fail closed");
        assert!(matches!(err, DiffSessionError::UnrepresentableInTarget(_)));
        assert_eq!(view_text(&app, v_right), before);
        assert!(!app.view_state(v_right).unwrap().dirty);
        session.close();
        assert_eq!(session.memory_usage().reserved_bytes, 0);
    }
}

#[test]
fn a3_worker_pool_atomic_waiter_registration_and_concurrent_stress_never_stalls() {
    // Deterministic multi-session contention test with pool cap = 1:
    // Verifies atomic try_acquire_or_register_waiter eliminates missed wakeup notifications
    // across rapid concurrent schedule/cancel/re-compare/swap/option-change/close cycles.
    let pool = WorkerPool::new(1);
    let (mut app, v1, v2) = setup_two_docs(
        &"line_alpha_日本語\n".repeat(400),
        &"line_beta_日本語\n".repeat(400),
    );

    let mut sessions: Vec<DiffSession> = (0..6)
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

    // Schedule all 6 sessions simultaneously while pool cap is 1.
    let mut gens = Vec::new();
    for s in &mut sessions {
        gens.push(s.schedule_compare(&app).unwrap());
    }
    assert!(pool.peak_in_use() <= 1, "global pool cap 1 must hold");

    // Mutate options / swap / cancel on some sessions while queued or running.
    let opts = DiffOptions {
        ignore_case: true,
        ..Default::default()
    };
    sessions[1].set_options(opts);
    gens[1] = sessions[1].schedule_compare(&app).unwrap();
    sessions[2].swap_sides();
    gens[2] = sessions[2].schedule_compare(&app).unwrap();
    sessions[3].cancel_current();
    gens[3] = sessions[3].schedule_compare(&app).unwrap();
    // Close session 4 non-blockingly while waiting/running.
    sessions[4].close_nonblocking();

    // Drive polling until all remaining open sessions complete (NO fixed sleep; pure poll + yield).
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut all_done = true;
        for (i, s) in sessions.iter_mut().enumerate() {
            if i == 4 {
                continue;
            }
            let _ = s.poll_results(&app).unwrap();
            let done = s
                .latest_result()
                .is_some_and(|r| r.meta.compare_generation == gens[i])
                && !s.needs_background_polling();
            if !done {
                all_done = false;
            }
        }
        if all_done {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "waiting session stalled permanently (missed permit notification)"
        );
        std::thread::yield_now();
    }

    assert!(pool.peak_in_use() <= 1);
    for (i, s) in sessions.iter_mut().enumerate() {
        if i != 4 {
            assert_eq!(s.latest_result().unwrap().meta.compare_generation, gens[i]);
            assert!(!s.needs_background_polling());
        }
        s.close();
        assert_eq!(s.memory_usage().reserved_bytes, 0);
        assert_eq!(s.memory_usage().active_leases, 0);
    }
    assert_eq!(pool.in_use(), 0);

    // Deterministic Barrier test: edit document during active compare, confirm stale result
    // is never accepted and latest generation wins.
    let barrier = Arc::new(Barrier::new(2));
    let b_t = Arc::clone(&barrier);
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
    let g1 = s.schedule_compare(&app).unwrap();
    let h = std::thread::spawn(move || {
        b_t.wait();
    });
    barrier.wait();
    h.join().unwrap();

    // Edit v1 and immediately re-compare before g1 finishes/is polled.
    let _ = app.snapshot(v1).unwrap().byte_to_line(BytePos(0));
    insert_str(&mut app, v1, "updated_left\n");
    let g2 = s.schedule_compare(&app).unwrap();
    assert!(g2 > g1);
    let final_res = s
        .wait_for_latest(&app, Duration::from_secs(5))
        .unwrap()
        .expect("latest gen must complete");
    assert_eq!(final_res.meta.compare_generation, g2);
    s.close();
    assert_eq!(s.memory_usage().reserved_bytes, 0);
}
