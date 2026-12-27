// SPDX-License-Identifier: Apache-2.0
//! Additional Phase A-4-R2 Deterministic Tests for B-A4-R1-01:
//! - Single-snapshot fingerprint match (`LoadedFile::open_limited_matching_fingerprint`)
//! - Bounded conflict discard-and-reload via `ComparisonLoadManager`
//!   (WorkerPool cap 2, queue cap 8, outstanding cap 12, 64 MiB shared budget)
//! - Deterministic Barrier-synchronized post-approval external modifications
//!   (same-size edit, deletion/recreation, symlink/hardlink, invalid encoding,
//!   file growth/oversize, budget exceeded, queue full, cancellation, 0-byte release).

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    ComparisonLoadManager, ComparisonLoadMode, DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
    DEFAULT_MAX_COMPARE_LOAD_BYTES, LoadScheduleError, LoadTerminalOutcome, LoadedComparisonTarget,
    WorkerKind, WorkerPool,
};
use momiji_storage::{Encoding, FileFingerprint, LoadedFile, encode};

fn ext_tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("momiji-a4-r2-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create isolated external temp dir");
    #[cfg(unix)]
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 700");
    dir
}

fn wait_for_load(
    mgr: &mut ComparisonLoadManager,
    req_id: u64,
    timeout: Duration,
) -> LoadTerminalOutcome {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for item in mgr.poll_completed() {
            if item.request_id == req_id {
                return item.outcome;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for load request {req_id}");
}

#[cfg(unix)]
#[test]
fn b_a4_r1_01_single_snapshot_reload_barrier_race_and_resource_bounds() {
    let dir = ext_tmp_dir("reload_bounds");
    let target = dir.join("doc_sjis.txt");
    let sjis_v1 = encode(
        "承認済み行1\r\n承認済み行2\r\n",
        Encoding::ShiftJis,
        false,
        None,
    )
    .unwrap();
    fs::write(&target, &sjis_v1).unwrap();
    let approved_fp = FileFingerprint::capture(&target, u64::MAX).unwrap();

    // 1. Approved normal reload via ComparisonLoadManager succeeds & matches exact approved snapshot.
    let pool = WorkerPool::new(2);
    let mut mgr = ComparisonLoadManager::new_with_limits(
        Arc::clone(&pool),
        DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
        8,
        12,
    );
    let req_ok = mgr
        .schedule_load(
            target.clone(),
            None,
            ComparisonLoadMode::ConflictDiscardReload {
                approved_fingerprint: Box::new(approved_fp.clone()),
                fallback_encoding: Some(Encoding::ShiftJis),
            },
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap();
    match wait_for_load(&mut mgr, req_ok, Duration::from_secs(5)) {
        LoadTerminalOutcome::Completed(leased) => {
            assert!(leased.lease.bytes() > 0);
            match leased.target {
                LoadedComparisonTarget::Document(ref doc) => {
                    assert!(doc.matches_approved_fingerprint(&approved_fp));
                    assert_eq!(doc.text(), "承認済み行1\r\n承認済み行2\r\n");
                }
                _ => panic!("expected Document"),
            }
            drop(leased);
        }
        other => panic!(
            "expected Completed, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
    assert_eq!(mgr.outstanding_count(), 0);
    assert_eq!(mgr.load_budget_usage().0, 0);

    // 2. Deterministic Barrier test: hold both WorkerPool permits so the scheduled ConflictDiscardReload
    //    waits in the queue, mutate the file (SAME SIZE!) after approval but BEFORE the worker reads,
    //    then release permits -> worker MUST fail closed and release all reservations!
    let enter_b = Arc::new(Barrier::new(3));
    let release_b = Arc::new(Barrier::new(3));
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let p = Arc::clone(&pool);
        let eb = Arc::clone(&enter_b);
        let rb = Arc::clone(&release_b);
        blockers.push(std::thread::spawn(move || {
            let _permit = p.try_acquire_typed(WorkerKind::Compare).unwrap();
            eb.wait();
            rb.wait();
        }));
    }
    enter_b.wait();

    let req_race = mgr
        .schedule_load(
            target.clone(),
            None,
            ComparisonLoadMode::ConflictDiscardReload {
                approved_fingerprint: Box::new(approved_fp.clone()),
                fallback_encoding: Some(Encoding::ShiftJis),
            },
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap();
    assert_eq!(mgr.pending_count(), 1);

    // Mutate file with EXACT SAME BYTE LENGTH while reload is queued!
    let sjis_same_size = encode(
        "改ざん済行1\r\n改ざん済行2\r\n",
        Encoding::ShiftJis,
        false,
        None,
    )
    .unwrap();
    assert_eq!(sjis_same_size.len(), sjis_v1.len());
    fs::write(&target, &sjis_same_size).unwrap();

    // Release permits so reload executes against the modified file.
    release_b.wait();
    for h in blockers {
        h.join().unwrap();
    }
    match wait_for_load(&mut mgr, req_race, Duration::from_secs(5)) {
        LoadTerminalOutcome::Failed(_) => {}
        other => panic!(
            "same-size post-approval edit MUST fail closed, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
    assert_eq!(mgr.outstanding_count(), 0);
    assert_eq!(mgr.load_budget_usage().0, 0);

    // 3. Symlink substitution, hardlink, deletion/recreation, invalid bytes, oversize -> ALL fail closed!
    let decoy = dir.join("decoy.txt");
    fs::write(&decoy, &sjis_v1).unwrap();
    fs::remove_file(&target).unwrap();
    std::os::unix::fs::symlink(&decoy, &target).unwrap();
    assert!(
        LoadedFile::open_limited_matching_fingerprint(
            &target,
            Some(Encoding::ShiftJis),
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            &approved_fp
        )
        .is_err()
    );
    fs::remove_file(&target).unwrap();
    // Hardlink (nlink == 2) -> fail closed!
    fs::hard_link(&decoy, &target).unwrap();
    let hl_fp = FileFingerprint::capture(&target, u64::MAX).unwrap();
    assert_eq!(hl_fp.nlink, 2);
    assert!(
        LoadedFile::open_limited_matching_fingerprint(
            &target,
            Some(Encoding::ShiftJis),
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            &hl_fp
        )
        .is_err()
    );
    fs::remove_file(&target).unwrap();

    // Invalid encoding bytes -> fail closed!
    let bad_bytes = vec![0xFFu8, 0xFE, 0x80, 0x81, 0x00];
    fs::write(&target, &bad_bytes).unwrap();
    let bad_fp = FileFingerprint::capture(&target, u64::MAX).unwrap();
    assert!(
        LoadedFile::open_limited_matching_fingerprint(
            &target,
            Some(Encoding::ShiftJis),
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            &bad_fp
        )
        .is_err()
    );

    // Oversize beyond max_bytes -> fail closed!
    fs::write(&target, vec![b'A'; 4096]).unwrap();
    let big_fp = FileFingerprint::capture(&target, u64::MAX).unwrap();
    assert!(
        LoadedFile::open_limited_matching_fingerprint(&target, Some(Encoding::Utf8), 1024, &big_fp)
            .is_err()
    );

    // 4. Tight memory budget (512 B) -> MemoryBudgetExceeded & 0 residual bytes!
    let mut tight_mgr = ComparisonLoadManager::new_with_limits(Arc::clone(&pool), 512, 8, 12);
    let tight_req = tight_mgr.schedule_load(
        target.clone(),
        None,
        ComparisonLoadMode::ConflictDiscardReload {
            approved_fingerprint: Box::new(big_fp.clone()),
            fallback_encoding: Some(Encoding::Utf8),
        },
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
    );
    match tight_req {
        Err(LoadScheduleError::MemoryBudgetExceeded) => {}
        Ok(id) => {
            let out = wait_for_load(&mut tight_mgr, id, Duration::from_secs(5));
            assert!(matches!(out, LoadTerminalOutcome::Failed(_)));
        }
        Err(other) => panic!("unexpected tight error: {other:?}"),
    }
    assert_eq!(tight_mgr.outstanding_count(), 0);
    assert_eq!(tight_mgr.load_budget_usage().0, 0);

    // 5. Queue/outstanding cap (12) + Cancel -> QueueFull rejected & all reservations freed!
    let eb2 = Arc::new(Barrier::new(3));
    let rb2 = Arc::new(Barrier::new(3));
    let mut blockers2 = Vec::new();
    for _ in 0..2 {
        let p = Arc::clone(&pool);
        let eb = Arc::clone(&eb2);
        let rb = Arc::clone(&rb2);
        blockers2.push(std::thread::spawn(move || {
            let _permit = p.try_acquire_typed(WorkerKind::Compare).unwrap();
            eb.wait();
            rb.wait();
        }));
    }
    eb2.wait();
    for _ in 0..12 {
        let id = mgr
            .schedule_load(
                target.clone(),
                None,
                ComparisonLoadMode::ConflictDiscardReload {
                    approved_fingerprint: Box::new(big_fp.clone()),
                    fallback_encoding: Some(Encoding::Utf8),
                },
                DEFAULT_MAX_COMPARE_LOAD_BYTES,
            )
            .unwrap();
        mgr.cancel_request(id);
    }
    assert_eq!(
        mgr.schedule_load(
            target.clone(),
            None,
            ComparisonLoadMode::ConflictDiscardReload {
                approved_fingerprint: Box::new(big_fp),
                fallback_encoding: Some(Encoding::Utf8),
            },
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        ),
        Err(LoadScheduleError::QueueFull)
    );
    let drained = mgr.poll_completed();
    assert_eq!(drained.len(), 12);
    assert_eq!(mgr.outstanding_count(), 0);
    assert_eq!(mgr.load_budget_usage().0, 0);
    rb2.wait();
    for h in blockers2 {
        h.join().unwrap();
    }

    let _ = fs::remove_dir_all(&dir);
}
