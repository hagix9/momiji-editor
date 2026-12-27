// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-3-R1 integration tests:
//! - B-A3-02: Merge-prepare & load workers governed by shared `WorkerPool`, real concurrency cap,
//!   cancellation, rapid open/close, panic permit release, and zero leaked `MemoryLease`s
//! - B-A3-04: Bounded safe asynchronous loading for saved-on-disk & comparison files across
//!   UTF-8 / Shift_JIS / CP932 / UTF-16LE / UTF-16BE, invalid bytes, binary, missing, permission,
//!   symlink, size/budget limits, mid-load cancel, and recovery

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    ComparisonLoadError, ComparisonLoadManager, ComparisonLoadMode, DEFAULT_MAX_COMPARE_LOAD_BYTES,
    DEFAULT_SESSION_MEMORY_BUDGET_BYTES, DecodeCompareError, DiffSession, DiffSideSource,
    LoadTerminalOutcome, LoadedComparisonTarget, WorkerKind, WorkerPool,
    load_comparison_source_checked,
};
use momiji_app::{App, Mode, ViewId};
use momiji_core::diff::{DiffOptions, MergeDirection, MergeSelection};
use momiji_storage::{Encoding, encode};

fn ext_tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("momiji_a3r1_{tag}_{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn setup_docs(left: &str, right: &str) -> (App, ViewId, ViewId) {
    let mut app = App::new();
    let d1 = app.create_document(left).unwrap();
    let d2 = app.create_document(right).unwrap();
    let v1 = app.add_view(d1, Mode::Text).unwrap();
    let v2 = app.add_view(d2, Mode::Text).unwrap();
    (app, v1, v2)
}

#[test]
fn b_a3_02_worker_pool_unifies_compare_merge_and_load_with_barrier_and_rapid_churn() {
    let pool = WorkerPool::new(2);
    let left_big = "alpha_日本語_line\n".repeat(1500);
    let right_big = "beta_日本語_line\n".repeat(1500);
    let (mut app, v1, v2) = setup_docs(&left_big, &right_big);

    // 1. Hold 1 permit deterministically with a Barrier; remaining capacity is 1.
    let b_enter = Arc::new(Barrier::new(2));
    let b_release = Arc::new(Barrier::new(2));
    let p_hold = pool
        .try_acquire_typed(WorkerKind::Compare)
        .expect("permit 1");
    let be_w = Arc::clone(&b_enter);
    let br_w = Arc::clone(&b_release);
    let holder = std::thread::spawn(move || {
        let _p = p_hold;
        be_w.wait();
        br_w.wait();
    });
    b_enter.wait();
    assert_eq!(pool.worker_counts().compare_in_use, 1);
    assert_eq!(pool.worker_counts().total_in_use, 1);

    // 2. Prepare 3 sessions & schedule merge prepares concurrently under pool cap 2 (only 1 slot free!).
    let mut s1 = DiffSession::new_with_worker_pool(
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
    let mut s2 = DiffSession::new_with_worker_pool(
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
    s1.run_compare_sync(&app).unwrap();
    s2.run_compare_sync(&app).unwrap();

    // Schedule rapid back-to-back merge prepares on s1 & s2 while pool only has 1 free slot.
    for _ in 0..4 {
        let _ =
            s1.schedule_merge_prepare(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks);
        let _ =
            s2.schedule_merge_prepare(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks);
        assert!(
            pool.peak_in_use() <= 2,
            "total workers across compare+merge+load must NEVER exceed pool cap 2"
        );
    }

    // Cancel s2's merge prepare and verify fast real worker stop.
    let cancel_t0 = Instant::now();
    let stop_dur = s2.cancel_merge_and_wait_worker();
    assert!(cancel_t0.elapsed() < Duration::from_secs(2));
    assert!(stop_dur < Duration::from_secs(2));

    // Release the held compare permit -> s1's merge prepare completes and applies cleanly.
    b_release.wait();
    holder.join().unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut s1_applied = false;
    while Instant::now() < deadline {
        let _ = s1.poll_results(&app);
        if let Some(res) = s1.poll_prepared_merge(&mut app) {
            res.expect("s1 merge must succeed");
            s1_applied = true;
            break;
        }
        std::thread::yield_now();
    }
    assert!(s1_applied, "s1 merge prepare must not stall permanently");
    assert!(pool.peak_in_use() <= 2);

    // 3. Rapid session create -> schedule_merge_prepare -> close_nonblocking churn.
    for _ in 0..8 {
        let mut sc = DiffSession::new_with_worker_pool(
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
        let _ = sc.schedule_compare(&app);
        sc.close_nonblocking();
        assert!(pool.peak_in_use() <= 2);
    }

    s1.close();
    s2.close();
    assert_eq!(s1.memory_usage().reserved_bytes, 0);
    assert_eq!(s2.memory_usage().reserved_bytes, 0);

    // Wait briefly for any detached stopping workers from churn loop to exit and release permits.
    let wait_end = Instant::now() + Duration::from_secs(5);
    while pool.in_use() > 0 && Instant::now() < wait_end {
        std::thread::yield_now();
    }
    let counts = pool.worker_counts();
    assert_eq!(
        counts.total_in_use, 0,
        "all permits must return to 0 at idle"
    );
    assert_eq!(counts.compare_in_use, 0);
    assert_eq!(counts.merge_in_use, 0);
    assert_eq!(counts.load_in_use, 0);
    assert!(counts.peak_total_in_use <= 2);
}

#[cfg(unix)]
#[test]
fn b_a3_04_bounded_safe_async_loading_encodings_errors_limits_symlink_and_cancel() {
    let dir = ext_tmp_dir("loader");
    let pool = WorkerPool::new(2);

    // 1. UTF-8, Shift_JIS, CP932, UTF-16LE, UTF-16BE valid files load cleanly.
    let sample_ja = "紅葉エディタ比較テスト\n2行目データ\n";
    let utf8_path = dir.join("utf8.txt");
    fs::write(&utf8_path, sample_ja.as_bytes()).unwrap();
    let sjis_path = dir.join("sjis.txt");
    fs::write(
        &sjis_path,
        encode(sample_ja, Encoding::ShiftJis, false, None).unwrap(),
    )
    .unwrap();
    let cp932_path = dir.join("cp932.txt");
    fs::write(
        &cp932_path,
        encode(sample_ja, Encoding::Cp932, false, None).unwrap(),
    )
    .unwrap();
    let utf16le_path = dir.join("utf16le.txt");
    fs::write(
        &utf16le_path,
        encode(sample_ja, Encoding::Utf16Le, true, None).unwrap(),
    )
    .unwrap();
    let utf16be_path = dir.join("utf16be.txt");
    fs::write(
        &utf16be_path,
        encode(sample_ja, Encoding::Utf16Be, true, None).unwrap(),
    )
    .unwrap();

    for (p, enc) in [
        (&utf8_path, Some(Encoding::Utf8)),
        (&sjis_path, Some(Encoding::ShiftJis)),
        (&cp932_path, Some(Encoding::Cp932)),
        (&utf16le_path, Some(Encoding::Utf16Le)),
        (&utf16be_path, Some(Encoding::Utf16Be)),
    ] {
        let loaded = load_comparison_source_checked(
            p,
            enc,
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            DEFAULT_SESSION_MEMORY_BUDGET_BYTES,
            None,
        )
        .expect("valid encoding must load");
        match loaded {
            LoadedComparisonTarget::ReadOnlyDecoded(d) => {
                assert_eq!(d.text, sample_ja);
                assert_eq!(Some(d.encoding), enc);
            }
            _ => panic!("expected ReadOnlyDecoded"),
        }
    }

    // 2. Invalid UTF-8 bytes -> fail-closed (no silent U+FFFD or UTF-8 fallback).
    let invalid_path = dir.join("invalid.bin");
    fs::write(&invalid_path, [0xFF, 0xFE, 0x00, 0xD8, 0x00]).unwrap();
    let err = load_comparison_source_checked(
        &invalid_path,
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        DEFAULT_SESSION_MEMORY_BUDGET_BYTES,
        None,
    )
    .err()
    .expect("invalid bytes must fail closed");
    assert!(matches!(
        err,
        ComparisonLoadError::Decode(DecodeCompareError::InvalidByteSequence { .. })
            | ComparisonLoadError::Decode(DecodeCompareError::BinaryInput)
    ));

    // 3. Missing file -> File error (never treated as empty document).
    let missing_path = dir.join("does_not_exist.txt");
    let err = load_comparison_source_checked(
        &missing_path,
        None,
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        DEFAULT_SESSION_MEMORY_BUDGET_BYTES,
        None,
    )
    .err()
    .expect("missing file must fail");
    assert!(matches!(err, ComparisonLoadError::File(_)));

    // 4. Permission denied (0o000) -> File error.
    let no_perm_path = dir.join("noperm.txt");
    fs::write(&no_perm_path, b"secret").unwrap();
    fs::set_permissions(&no_perm_path, fs::Permissions::from_mode(0o000)).unwrap();
    let perm_res = load_comparison_source_checked(
        &no_perm_path,
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        DEFAULT_SESSION_MEMORY_BUDGET_BYTES,
        None,
    );
    fs::set_permissions(&no_perm_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(perm_res.is_err(), "unreadable file must fail closed");

    // 5. Symlink rejected by existing safe-read policy.
    let sym_path = dir.join("link.txt");
    let _ = fs::remove_file(&sym_path);
    std::os::unix::fs::symlink(&utf8_path, &sym_path).unwrap();
    let sym_err = load_comparison_source_checked(
        &sym_path,
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        DEFAULT_SESSION_MEMORY_BUDGET_BYTES,
        None,
    )
    .err()
    .expect("symlink must be rejected");
    assert!(matches!(sym_err, ComparisonLoadError::File(_)));

    // 6. Size limit exceeded AND tight memory budget exceeded -> fail-closed, then recovery!
    let big_path = dir.join("over_limit.txt");
    fs::write(&big_path, "A".repeat(4096)).unwrap();
    let too_large = load_comparison_source_checked(
        &big_path,
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        1024,
        DEFAULT_SESSION_MEMORY_BUDGET_BYTES,
        None,
    )
    .err()
    .expect("exceeding max_bytes must fail closed");
    assert!(matches!(too_large, ComparisonLoadError::File(_)));

    let budget_err = load_comparison_source_checked(
        &big_path,
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        1024,
        None,
    )
    .err()
    .expect("exceeding memory budget must fail closed");
    assert!(matches!(
        budget_err,
        ComparisonLoadError::MemoryBudgetExceeded
    ));

    // Normal recovery immediately after failure.
    assert!(
        load_comparison_source_checked(
            &utf8_path,
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            DEFAULT_SESSION_MEMORY_BUDGET_BYTES,
            None,
        )
        .is_ok()
    );

    // 7. Async ComparisonLoadManager under WorkerPool cap 2 + cancel + multi-load + idle return.
    let mut loader = ComparisonLoadManager::new(Arc::clone(&pool));
    let r1 = loader
        .schedule_load(
            utf8_path.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .expect("r1 must be accepted");
    let r2 = loader
        .schedule_load(
            sjis_path.clone(),
            Some(Encoding::ShiftJis),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .expect("r2 must be accepted");
    let r3 = loader
        .schedule_load(
            cp932_path.clone(),
            Some(Encoding::Cp932),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .expect("r3 must be accepted");
    // Cancel r2 immediately.
    let cancel_dur = loader.cancel_and_wait_request(r2);
    assert!(cancel_dur < Duration::from_secs(2));
    assert!(pool.peak_in_use() <= 2);

    let mut got_r1 = false;
    let mut got_r2_cancelled = false;
    let mut got_r3 = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && (!got_r1 || !got_r2_cancelled || !got_r3) {
        for item in loader.poll_completed() {
            if item.request_id == r2 {
                assert!(
                    matches!(item.outcome, LoadTerminalOutcome::Cancelled),
                    "cancelled request must deliver Cancelled terminal outcome, never Completed"
                );
                got_r2_cancelled = true;
            }
            if item.request_id == r1 {
                assert!(matches!(item.outcome, LoadTerminalOutcome::Completed(_)));
                got_r1 = true;
            }
            if item.request_id == r3 {
                assert!(matches!(item.outcome, LoadTerminalOutcome::Completed(_)));
                got_r3 = true;
            }
        }
        std::thread::yield_now();
    }
    assert!(got_r1 && got_r2_cancelled && got_r3);
    assert_eq!(loader.load_budget_usage().0, 0);
    loader.close_nonblocking();
    let wait_end = Instant::now() + Duration::from_secs(5);
    while pool.in_use() > 0 && Instant::now() < wait_end {
        std::thread::yield_now();
    }
    assert_eq!(pool.in_use(), 0);
    let _ = fs::remove_dir_all(&dir);
}
