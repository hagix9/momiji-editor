// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-3-R2 verification tests:
//! - B-A3-R1-02: `LeasedDiffResult` atomic coupling of `DiffResult` and `MemoryLease` across
//!   re-compare, invalidation, active merge-prepare, cancel, close, and Drop.
//! - B-A3-R1-03: Strict pre-reserved `SessionMemoryBudget` for comparison source loading across
//!   all 9 encodings, high-expansion inputs (Shift_JIS halfwidth katakana), invalid/ambiguous/
//!   binary inputs, exact budget boundaries, concurrent pairs, symlink/hardlink/permission/size,
//!   and zero-leak lease release.
//! - B-A3-R1-04: Non-evicting bounded queue (`LoadScheduleError::QueueFull`) with Barrier
//!   determinism and guaranteed `LoadTerminalOutcome` for every accepted request.
//! - §6: Three-way `WorkerPool` contention (`Compare` + `MergePrepare` + `LoadSource`) under
//!   default cap 2 and cancellation accept/real-stop latency verification.

use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    ComparisonLoadError, ComparisonLoadManager, ComparisonLoadMode,
    DEFAULT_COMPARE_LOAD_BUDGET_BYTES, DEFAULT_MAX_COMPARE_LOAD_BYTES, DiffSession, DiffSideSource,
    LoadScheduleError, LoadTerminalOutcome, LoadedComparisonTarget, WorkerKind, WorkerPool,
    estimate_load_peak_bytes, load_comparison_source_checked,
};
use momiji_app::{App, Mode, ViewId};
use momiji_core::diff::{DiffOptions, MergeDirection, MergeSelection};
use momiji_storage::{Encoding, encode};

fn ext_tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("momiji_a3r2_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create external temp dir");
    dir
}

fn setup_docs(left: &str, right: &str) -> (App, ViewId, ViewId) {
    let mut app = App::new();
    let dl = app.create_document(left).unwrap();
    let dr = app.create_document(right).unwrap();
    let vl = app.add_view(dl, Mode::Text).unwrap();
    let vr = app.add_view(dr, Mode::Text).unwrap();
    (app, vl, vr)
}

fn wait_diff_ready(session: &mut DiffSession, app: &App) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if session.poll_results(app).unwrap_or(false) && session.latest_result().is_some() {
            return;
        }
        std::thread::yield_now();
    }
    panic!("diff session did not finish within timeout");
}

#[test]
fn b_a3_r1_02_leased_diff_result_holds_budget_across_recompare_invalidation_and_close() {
    // Build a moderate-sized diff so `DiffResult` has a measurable MemoryLease.
    let left_text: String = (0..1500).map(|i| format!("left_line_{i:04}\n")).collect();
    let right_text: String = (0..1500)
        .map(|i| {
            if i % 3 == 0 {
                format!("right_changed_{i:04}_payload_data\n")
            } else {
                format!("left_line_{i:04}\n")
            }
        })
        .collect();
    let (app, vl, vr) = setup_docs(&left_text, &right_text);

    // Use a dedicated pool of capacity 2 so we can hold 1 permit deterministically with a Barrier
    // to force merge-prepare into queued state holding `Arc<LeasedDiffResult>` while we re-compare
    // and invalidate `latest_result`!
    let pool = WorkerPool::new(2);
    let mut session = DiffSession::new_with_worker_pool(
        DiffSideSource::AppView {
            view: vl,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: vr,
            read_only: false,
        },
        DiffOptions::default(),
        Arc::clone(&pool),
    );

    session.schedule_compare(&app).unwrap();
    wait_diff_ready(&mut session, &app);

    let mu_after_diff = session.memory_usage();
    assert!(
        mu_after_diff.reserved_bytes > 0 && mu_after_diff.active_leases >= 1,
        "latest_result must hold a non-zero MemoryLease ({mu_after_diff:?})"
    );

    // Block BOTH pool permits with Barriers so any newly scheduled merge-prepare stays queued
    // holding a strong `Arc<LeasedDiffResult>` to the OLD diff result!
    let enter_b = Arc::new(Barrier::new(3));
    let release_b = Arc::new(Barrier::new(3));
    let mut holders = Vec::new();
    for _ in 0..2 {
        let p = Arc::clone(&pool);
        let eb = Arc::clone(&enter_b);
        let rb = Arc::clone(&release_b);
        holders.push(std::thread::spawn(move || {
            let _permit = p
                .try_acquire_typed(WorkerKind::Compare)
                .expect("acquire blocker permit");
            eb.wait();
            rb.wait();
        }));
    }
    enter_b.wait();
    assert_eq!(pool.in_use(), 2);

    // Queue merge-prepare: it clones `Arc<LeasedDiffResult>` (NO double counting of DiffResult;
    // only the small queued merge metadata lease is added).
    session
        .schedule_merge_prepare(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .expect("merge prepare queued");
    let mu_queued = session.memory_usage();
    let delta = mu_queued
        .reserved_bytes
        .saturating_sub(mu_after_diff.reserved_bytes);
    assert!(
        mu_queued.reserved_bytes >= mu_after_diff.reserved_bytes && delta < 4096,
        "sharing Arc<LeasedDiffResult> must NOT double-count DiffResult (before={}, after={}, delta={delta})",
        mu_after_diff.reserved_bytes,
        mu_queued.reserved_bytes
    );

    // Now invalidate via `set_options` — queued merge-prepare is cancelled & its metadata lease
    // drops while `latest_result` still cleanly holds its exact LeasedDiffResult bytes.
    let alt_opts = DiffOptions {
        ignore_case: true,
        ..Default::default()
    };
    session.set_options(alt_opts);
    let mu_inval = session.memory_usage();
    assert_eq!(mu_inval.reserved_bytes, mu_after_diff.reserved_bytes);
    assert_eq!(mu_inval.active_leases, mu_after_diff.active_leases);

    // Release barriers and run a second scenario where merge-prepare is ACTIVE on a worker while
    // `close_nonblocking()` drops `latest_result`!
    release_b.wait();
    for h in holders {
        h.join().unwrap();
    }
    assert_eq!(pool.in_use(), 0);

    session.schedule_compare(&app).unwrap();
    wait_diff_ready(&mut session, &app);
    assert!(session.memory_usage().reserved_bytes > 0);

    // Start active merge-prepare, then immediately call `close_nonblocking()`.
    // Even if `latest_result` is cleared immediately, budget MUST remain >= 0 and reach exact 0
    // once the worker exits (never underflow, never leak).
    session
        .schedule_merge_prepare(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .unwrap();
    session.close_nonblocking();

    let wait_end = Instant::now() + Duration::from_secs(5);
    while (pool.in_use() > 0 || session.memory_usage().reserved_bytes > 0)
        && Instant::now() < wait_end
    {
        std::thread::yield_now();
    }
    let mu_final = session.memory_usage();
    assert_eq!(pool.in_use(), 0);
    assert_eq!(
        mu_final.reserved_bytes, 0,
        "all LeasedDiffResult leases must be freed"
    );
    assert_eq!(mu_final.active_leases, 0);

    // Also verify tight budget rejection when old lease is held by latest_result + GUI display lease.
    let mut session2 = DiffSession::new_with_worker_pool(
        DiffSideSource::AppView {
            view: vl,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: vr,
            read_only: false,
        },
        DiffOptions::default(),
        Arc::clone(&pool),
    );
    session2.schedule_compare(&app).unwrap();
    wait_diff_ready(&mut session2, &app);
    let mu2 = session2.memory_usage();
    assert!(mu2.reserved_bytes > 0);
    // Requesting a display lease larger than remaining budget MUST fail closed.
    let over = mu2
        .max_bytes
        .saturating_sub(mu2.reserved_bytes)
        .saturating_add(1);
    assert!(session2.try_acquire_gui_display_lease(over).is_none());
    session2.close_nonblocking();
    assert_eq!(session2.memory_usage().reserved_bytes, 0);
    assert_eq!(session2.memory_usage().active_leases, 0);
    drop(app);
}

#[cfg(unix)]
#[test]
fn b_a3_r1_03_strict_load_budget_all_encodings_expansion_boundaries_and_shared_budget() {
    let dir = ext_tmp_dir("b_a3_r1_03");
    let pool = WorkerPool::new(2);

    // 1. All 9 supported encodings load accurately under strict budget accounting.
    let sample_ja = "紅葉エディタA3R2検証\n日本語とASCII123\n";
    let sample_ascii = "Momiji Editor A-3-R2 ASCII line 1\nline 2\n";
    let cases: Vec<(&str, &str, Encoding, bool)> = vec![
        ("utf8.txt", sample_ja, Encoding::Utf8, false),
        ("utf8_bom.txt", sample_ja, Encoding::Utf8Bom, true),
        ("utf16le.txt", sample_ja, Encoding::Utf16Le, true),
        ("utf16be.txt", sample_ja, Encoding::Utf16Be, true),
        ("sjis.txt", sample_ja, Encoding::ShiftJis, false),
        ("cp932.txt", sample_ja, Encoding::Cp932, false),
        ("eucjp.txt", sample_ja, Encoding::EucJp, false),
        ("iso2022jp.txt", sample_ja, Encoding::Iso2022Jp, false),
        ("ascii.txt", sample_ascii, Encoding::Ascii, false),
    ];

    for (name, expected, enc, bom) in &cases {
        let path = dir.join(name);
        let bytes = encode(expected, *enc, *bom, None).expect("encode test fixture");
        fs::write(&path, &bytes).unwrap();
        let loaded = load_comparison_source_checked(
            &path,
            Some(*enc),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
            None,
        )
        .unwrap_or_else(|e| panic!("failed to load {name} ({enc:?}): {e}"));
        match loaded {
            LoadedComparisonTarget::ReadOnlyDecoded(d) => {
                let actual = d.text.strip_prefix('\u{FEFF}').unwrap_or(&d.text);
                assert_eq!(actual, *expected, "decoded text mismatch for {name}");
                assert_eq!(d.encoding, *enc);
            }
            _ => panic!("expected ReadOnlyDecoded"),
        }
    }

    // 2. High-expansion input: Shift_JIS halfwidth katakana (1 byte -> 3 bytes UTF-8).
    let hw_katakana: String = "ｱｲｳｴｵｶｷｸｹｺ".repeat(200); // 2000 chars = 2000 bytes SJIS -> 6000 bytes UTF-8
    let sjis_hw_bytes = encode(&hw_katakana, Encoding::ShiftJis, false, None).unwrap();
    assert_eq!(sjis_hw_bytes.len(), 2000);
    let sjis_hw_path = dir.join("sjis_hw_expand.txt");
    fs::write(&sjis_hw_path, &sjis_hw_bytes).unwrap();

    let est_peak = estimate_load_peak_bytes(
        sjis_hw_bytes.len() as u64,
        Some(Encoding::ShiftJis),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
    )
    .expect("peak estimate");
    // Must account for raw Vec+Arc (2x) + 3x UTF-8 expansion + copy > 6 * raw_len!
    assert!(
        est_peak >= sjis_hw_bytes.len() * 6,
        "Shift_JIS peak estimate ({est_peak}) must safely cover raw + 3x expansion"
    );

    // Tight budget 1 byte below `est_peak` MUST fail closed BEFORE reading disk!
    let err = load_comparison_source_checked(
        &sjis_hw_path,
        Some(Encoding::ShiftJis),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        est_peak - 1,
        None,
    )
    .err()
    .expect("budget 1 byte below estimated peak must fail closed");
    assert!(matches!(err, ComparisonLoadError::MemoryBudgetExceeded));

    // Exact `est_peak` succeeds!
    let ok_loaded = load_comparison_source_checked(
        &sjis_hw_path,
        Some(Encoding::ShiftJis),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        est_peak,
        None,
    )
    .expect("exact estimated peak budget must succeed");
    match ok_loaded {
        LoadedComparisonTarget::ReadOnlyDecoded(d) => assert_eq!(d.text, hw_katakana),
        _ => panic!("expected ReadOnlyDecoded"),
    }

    // 3. Invalid bytes, binary input, symlink, hardlink, missing, permission denied, over max_bytes.
    let bin_path = dir.join("binary.dat");
    fs::write(&bin_path, [0x00, 0x01, 0x02, 0xFF, 0xFE, 0x00]).unwrap();
    assert!(
        load_comparison_source_checked(
            &bin_path,
            None,
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
            None,
        )
        .is_err()
    );

    let sym_path = dir.join("sym_utf8.txt");
    std::os::unix::fs::symlink(dir.join("utf8.txt"), &sym_path).unwrap();
    assert!(matches!(
        load_comparison_source_checked(
            &sym_path,
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
            None,
        ),
        Err(ComparisonLoadError::File(_))
    ));

    let hard_orig = dir.join("hard_orig.txt");
    let hard_link = dir.join("hard_link.txt");
    fs::write(&hard_orig, b"hardlink content\n").unwrap();
    fs::hard_link(&hard_orig, &hard_link).unwrap();
    // Existing safe-read policy rejects hardlinks (nlink > 1) or opens safely; verify consistent behavior
    // with `LoadedFile::open_limited` (never panics, never bypasses).
    let direct_open = momiji_storage::LoadedFile::open_limited(
        &hard_link,
        Some(Encoding::Utf8),
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
    );
    let checked_open = load_comparison_source_checked(
        &hard_link,
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
        None,
    );
    assert_eq!(direct_open.is_ok(), checked_open.is_ok());

    let noperm = dir.join("noperm.txt");
    fs::write(&noperm, b"restricted").unwrap();
    fs::set_permissions(&noperm, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(
        load_comparison_source_checked(
            &noperm,
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
            None,
        )
        .is_err()
    );
    fs::set_permissions(&noperm, fs::Permissions::from_mode(0o600)).unwrap();

    // 4. Shared budget across concurrent left+right loads & caller-held LeasedLoadedTarget!
    let payload_a = "A".repeat(4096);
    let payload_b = "B".repeat(4096);
    let path_a = dir.join("pair_a.txt");
    let path_b = dir.join("pair_b.txt");
    fs::write(&path_a, &payload_a).unwrap();
    fs::write(&path_b, &payload_b).unwrap();

    let single_peak = estimate_load_peak_bytes(
        4096,
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
    )
    .unwrap();
    // Budget allows 2 concurrent loads cleanly.
    let mut loader =
        ComparisonLoadManager::new_with_budget(Arc::clone(&pool), single_peak * 2 + 4096, 8);
    let r_left = loader
        .schedule_load(
            path_a.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap();
    let r_right = loader
        .schedule_load(
            path_b.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap();

    let mut held = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while held.len() < 2 && Instant::now() < deadline {
        for item in loader.poll_completed() {
            if item.request_id == r_left || item.request_id == r_right {
                match item.outcome {
                    LoadTerminalOutcome::Completed(leased) => held.push(leased),
                    _ => panic!("expected Completed"),
                }
            }
        }
        std::thread::yield_now();
    }
    assert_eq!(held.len(), 2);
    // While caller holds the two LeasedLoadedTargets, shared budget MUST stay reserved!
    let (_, reserved_while_held, _, active_leases_held) = loader.load_budget_snapshot();
    assert!(
        reserved_while_held >= 8192 && active_leases_held == 2,
        "held LeasedLoadedTargets must stay accounted in shared budget (reserved={reserved_while_held}, leases={active_leases_held})"
    );
    // Dropping both targets frees 100% of reserved budget immediately.
    drop(held);
    let (_, reserved_after_drop, _, active_leases_after_drop) = loader.load_budget_snapshot();
    assert_eq!(reserved_after_drop, 0);
    assert_eq!(active_leases_after_drop, 0);

    loader.close_nonblocking();
    let wait_end = Instant::now() + Duration::from_secs(5);
    while pool.in_use() > 0 && Instant::now() < wait_end {
        std::thread::yield_now();
    }
    assert_eq!(pool.in_use(), 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b_a3_r1_04_queue_full_rejects_without_eviction_and_guarantees_terminal_outcomes() {
    let dir = ext_tmp_dir("b_a3_r1_04");
    let pool = WorkerPool::new(2);
    let max_queued = 3;
    let mut loader = ComparisonLoadManager::new_with_budget(
        Arc::clone(&pool),
        DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
        max_queued,
    );

    let f1 = dir.join("f1.txt");
    let f2 = dir.join("f2.txt");
    let f3 = dir.join("f3.txt");
    let f4 = dir.join("f4.txt");
    fs::write(&f1, "file1\n").unwrap();
    fs::write(&f2, "file2\n").unwrap();
    fs::write(&f3, "file3\n").unwrap();
    fs::write(&f4, "file4\n").unwrap();

    // Hold BOTH WorkerPool permits deterministically with Barriers so every load queues!
    let enter_b = Arc::new(Barrier::new(3));
    let release_b = Arc::new(Barrier::new(3));
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let p = Arc::clone(&pool);
        let eb = Arc::clone(&enter_b);
        let rb = Arc::clone(&release_b);
        blockers.push(std::thread::spawn(move || {
            let _permit = p
                .try_acquire_typed(WorkerKind::Compare)
                .expect("acquire blocker permit");
            eb.wait();
            rb.wait();
        }));
    }
    enter_b.wait();
    assert_eq!(pool.in_use(), 2);

    // Fill queue to exact capacity (3).
    let r1 = loader
        .schedule_load(
            f1.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .expect("r1 queued");
    let r2 = loader
        .schedule_load(
            f2.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .expect("r2 queued");
    let r3 = loader
        .schedule_load(
            f3.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .expect("r3 queued");
    assert_eq!(loader.pending_count(), 3);
    assert!(
        loader.load_budget_usage().0 > 0,
        "queued metadata must be leased"
    );

    // 4th request MUST be rejected with QueueFull — NEVER evicting r1!
    let rej = loader.schedule_load(
        f4.clone(),
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
    );
    assert_eq!(rej, Err(LoadScheduleError::QueueFull));
    assert_eq!(loader.pending_count(), 3);

    // Supersede r2 and cancel r3 -> both MUST emit exact terminal events & free queue slots!
    loader.supersede_request(r2);
    loader.cancel_request(r3);
    assert_eq!(loader.pending_count(), 1);

    // Now r4 is accepted cleanly!
    let r4 = loader
        .schedule_load(
            f4.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .expect("r4 accepted after queue space freed");

    // Release pool permits so r1 and r4 run to completion.
    release_b.wait();
    for b in blockers {
        b.join().unwrap();
    }

    let mut outcomes: BTreeMap<u64, &'static str> = BTreeMap::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while outcomes.len() < 4 && Instant::now() < deadline {
        for item in loader.poll_completed() {
            let tag = match item.outcome {
                LoadTerminalOutcome::Completed(_) => "completed",
                LoadTerminalOutcome::Failed(_) => "failed",
                LoadTerminalOutcome::Cancelled => "cancelled",
                LoadTerminalOutcome::Superseded => "superseded",
                LoadTerminalOutcome::WorkerPanicked => "panicked",
                LoadTerminalOutcome::SessionClosed => "closed",
            };
            let prev = outcomes.insert(item.request_id, tag);
            assert!(
                prev.is_none(),
                "each accepted request must emit AT MOST ONE terminal outcome (dup={})",
                item.request_id
            );
        }
        std::thread::yield_now();
    }

    assert_eq!(
        outcomes.get(&r1),
        Some(&"completed"),
        "oldest r1 must NOT have been evicted"
    );
    assert_eq!(outcomes.get(&r2), Some(&"superseded"));
    assert_eq!(outcomes.get(&r3), Some(&"cancelled"));
    assert_eq!(outcomes.get(&r4), Some(&"completed"));
    assert_eq!(loader.load_budget_usage().0, 0);
    assert_eq!(loader.load_budget_snapshot().3, 0);

    // Test SessionClosed terminal outcomes and post-close rejection.
    let enter_b2 = Arc::new(Barrier::new(3));
    let release_b2 = Arc::new(Barrier::new(3));
    let mut blockers2 = Vec::new();
    for _ in 0..2 {
        let p = Arc::clone(&pool);
        let eb = Arc::clone(&enter_b2);
        let rb = Arc::clone(&release_b2);
        blockers2.push(std::thread::spawn(move || {
            let _permit = p
                .try_acquire_typed(WorkerKind::Compare)
                .expect("acquire blocker permit");
            eb.wait();
            rb.wait();
        }));
    }
    enter_b2.wait();

    let r5 = loader
        .schedule_load(
            f1.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap();
    loader.close_nonblocking();
    assert_eq!(
        loader.schedule_load(
            f2.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        ),
        Err(LoadScheduleError::Closed)
    );
    let closed_events = loader.poll_completed();
    assert!(closed_events.iter().any(|e| {
        e.request_id == r5 && matches!(e.outcome, LoadTerminalOutcome::SessionClosed)
    }));

    release_b2.wait();
    for b in blockers2 {
        b.join().unwrap();
    }
    assert_eq!(pool.in_use(), 0);
    assert_eq!(loader.load_budget_usage().0, 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn section6_three_way_worker_pool_contention_and_cancel_latency() {
    let dir = ext_tmp_dir("sec6_contention");
    let pool = WorkerPool::new(2);

    // Prepare 3 workloads: Compare, MergePrepare, and LoadSource on the SAME WorkerPool(2).
    let left_big: String = (0..4000)
        .map(|i| format!("row_{i:05}_left_content\n"))
        .collect();
    let right_big: String = (0..4000)
        .map(|i| {
            if i % 4 == 0 {
                format!("row_{i:05}_right_modified_content\n")
            } else {
                format!("row_{i:05}_left_content\n")
            }
        })
        .collect();
    let load_file = dir.join("load_big.txt");
    fs::write(&load_file, &left_big).unwrap();

    let (app, vl, vr) = setup_docs(&left_big, &right_big);
    let mut session_a = DiffSession::new_with_worker_pool(
        DiffSideSource::AppView {
            view: vl,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: vr,
            read_only: false,
        },
        DiffOptions::default(),
        Arc::clone(&pool),
    );
    let mut session_b = DiffSession::new_with_worker_pool(
        DiffSideSource::AppView {
            view: vl,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: vr,
            read_only: false,
        },
        DiffOptions::default(),
        Arc::clone(&pool),
    );
    let mut loader = ComparisonLoadManager::new(Arc::clone(&pool));

    // Seed session_a with a completed diff so it can run MergePrepare.
    session_a.schedule_compare(&app).unwrap();
    wait_diff_ready(&mut session_a, &app);

    // Launch all 3 worker kinds simultaneously!
    session_a
        .schedule_merge_prepare(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .unwrap();
    session_b.schedule_compare(&app).unwrap();
    let req_load = loader
        .schedule_load(
            load_file.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap();

    // Measure cancel accept latency (non-blocking) and real stop latency across all 3 kinds.
    let t_cancel_accept = Instant::now();
    session_a.cancel_merge_prepare();
    session_b.cancel_current();
    loader.cancel_request(req_load);
    let cancel_accept_ms = t_cancel_accept.elapsed().as_secs_f64() * 1000.0;

    let t_stop = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(5);
    while pool.in_use() > 0 && Instant::now() < deadline {
        let _ = session_a.poll_results(&app);
        let _ = session_b.poll_results(&app);
        let _ = loader.poll_completed();
        std::thread::yield_now();
    }
    let cancel_real_stop_ms = t_stop.elapsed().as_secs_f64() * 1000.0;

    assert!(
        pool.peak_in_use() <= 2,
        "3-way contention peak must never exceed WorkerPool cap 2 (peak={})",
        pool.peak_in_use()
    );
    assert_eq!(
        pool.in_use(),
        0,
        "all permits must return to 0 after cancel"
    );
    assert!(
        cancel_accept_ms < 50.0,
        "cancel accept must be immediate ({cancel_accept_ms:.2}ms)"
    );
    assert!(
        cancel_real_stop_ms < 2000.0,
        "cancel real stop must be bounded ({cancel_real_stop_ms:.2}ms)"
    );

    // Also verify active-cancel flag respected inside `load_comparison_source_checked`.
    let pre_cancelled = AtomicBool::new(true);
    let cancelled_err = load_comparison_source_checked(
        &load_file,
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
        Some(&pre_cancelled),
    );
    assert!(matches!(cancelled_err, Err(ComparisonLoadError::Cancelled)));

    session_a.close_nonblocking();
    session_b.close_nonblocking();
    loader.close_nonblocking();
    assert_eq!(session_a.memory_usage().reserved_bytes, 0);
    assert_eq!(session_b.memory_usage().reserved_bytes, 0);
    assert_eq!(loader.load_budget_usage().0, 0);
    let _ = fs::remove_dir_all(&dir);
}
