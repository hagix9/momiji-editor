// SPDX-License-Identifier: Apache-2.0

//! Phase 8-3-R1 comprehensive remediation tests for all 7 independent audit findings:
//! B-P8-3-01, B-P8-3-02, B-P8-3-03, B-P8-3-04, B-P8-3-05, B-P8-3-06, and B-P8-3-07.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use momiji_app::mount_runtime::{
    MOUNT_MAX_FINISHING_TASKS, MOUNT_MAX_MANAGEMENT_BYTES, MOUNT_MAX_QUEUED_TASKS,
    MOUNT_MAX_TRACKED_DOCS, MOUNT_TASK_TIMEOUT, MountApplyOutcome, MountDocStatus,
    MountProbeResult, MountRuntime, MountSubmitOutcome,
};
use momiji_storage::folder_compare::{
    CopyDirection, CopyExecutionContext, CopyFailureReason, CopyFaultInjector, CopyItemOutcome,
    FolderCompareConfig, UnlimitedFolderBudget, build_copy_plan_with_budget,
    compare_folders_with_budget_and_mount_probe, execute_copy_plan_with_budget_and_mount_probe,
};
use momiji_storage::mount::{
    MAX_MOUNT_POINT_BYTES, MountChangeReason, MountIdentity, MountKind, MountProbe,
    NetworkProtocol, sanitize_mount_source, verify_mount_unchanged_with,
};
use momiji_storage::{
    Conflict, LoadedFile, RecoveryStore, SaveError, save_as_new_with_encoding_and_mount_probe,
    save_as_new_with_expected_mount_and_probe,
};

struct RoutingProbe {
    rules: RwLock<Vec<(PathBuf, Result<MountIdentity, io::ErrorKind>)>>,
}

impl RoutingProbe {
    fn new(rules: Vec<(PathBuf, Result<MountIdentity, io::ErrorKind>)>) -> Self {
        Self {
            rules: RwLock::new(rules),
        }
    }

    fn set(&self, prefix: &Path, result: Result<MountIdentity, io::ErrorKind>) {
        let mut guard = self.rules.write().unwrap();
        if let Some(entry) = guard.iter_mut().find(|(p, _)| p == prefix) {
            entry.1 = result;
        } else {
            guard.push((prefix.to_path_buf(), result));
        }
    }
}

impl MountProbe for RoutingProbe {
    fn probe_path(&self, path: &Path) -> io::Result<MountIdentity> {
        let guard = self.rules.read().unwrap();
        for (prefix, res) in guard.iter() {
            if path.starts_with(prefix) {
                return match res {
                    Ok(id) => Ok(id.clone()),
                    Err(kind) => Err(io::Error::new(*kind, "injected probe error")),
                };
            }
        }
        momiji_storage::probe_mount(path)
    }
}

fn smb(point: &Path, source: &str, fsid: [i32; 2]) -> MountIdentity {
    MountIdentity::new(
        MountKind::Network(NetworkProtocol::Smb),
        "smbfs",
        point.to_path_buf(),
        source,
        fsid,
        0,
    )
}

fn local(point: &Path) -> MountIdentity {
    MountIdentity::new(
        MountKind::Local,
        "apfs",
        point.to_path_buf(),
        "/dev/disk3s1",
        [1, 1],
        0x1000,
    )
}

fn temp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = base.join(format!(
        "momiji-p8-3r1-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// B-P8-3-01: Unknown MUST NEVER compare as Unchanged or permit normal save / copy.
#[test]
fn r1_b01_unknown_always_fails_closed_for_save_and_copy() {
    let dir = temp_dir("b01");
    let doc = dir.join("doc.txt");
    std::fs::write(&doc, b"original-b01\n").unwrap();

    let unknown = MountIdentity::unknown();
    let loc = local(&dir);
    let net = smb(&dir, "//nas.example/share", [11, 1]);

    // Exhaustive matrix for Unknown.
    assert_eq!(
        unknown.compare_with(&unknown),
        MountChangeReason::UnknownUnverified
    );
    assert_eq!(
        unknown.compare_with(&loc),
        MountChangeReason::UnknownUnverified
    );
    assert_eq!(
        unknown.compare_with(&net),
        MountChangeReason::UnknownUnverified
    );
    assert_eq!(
        loc.compare_with(&unknown),
        MountChangeReason::UnknownUnverified
    );
    assert_eq!(
        net.compare_with(&unknown),
        MountChangeReason::UnknownUnverified
    );

    // OS API error -> Unavailable.
    let err_probe = RoutingProbe::new(vec![(dir.clone(), Err(io::ErrorKind::PermissionDenied))]);
    assert_eq!(
        verify_mount_unchanged_with(&err_probe, &net, &dir),
        Err(MountChangeReason::Unavailable)
    );

    // Normal save refused when baseline & current are both Unknown (disk unchanged).
    let unk_probe = RoutingProbe::new(vec![(dir.clone(), Ok(MountIdentity::unknown()))]);
    let mut loaded_unk = LoadedFile::open_with_mount_probe(&doc, None, &unk_probe).unwrap();
    assert!(loaded_unk.mount_identity().is_unknown());
    assert!(matches!(
        loaded_unk.save_with_mount_probe(b"must-not-write\n", &unk_probe),
        Err(SaveError::Conflict(Conflict::MountChanged))
    ));
    assert_eq!(std::fs::read(&doc).unwrap(), b"original-b01\n");

    // Verified local document still saves normally.
    let mut loaded_local = LoadedFile::open(&doc, None).unwrap();
    assert!(loaded_local.mount_identity().is_local());
    loaded_local.save(b"verified-local-save\n").unwrap();
    assert_eq!(std::fs::read(&doc).unwrap(), b"verified-local-save\n");

    let _ = std::fs::remove_dir_all(&dir);
}

/// B-P8-3-02: Real folder compare -> build_copy_plan -> execute_copy_plan mount integration.
#[test]
fn r1_b02_real_folder_compare_copy_pipeline_mount_enforcement() {
    let dir = temp_dir("b02");
    let left = dir.join("left");
    let right = dir.join("right");
    let rec_dir = dir.join("recovery");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::create_dir_all(&right).unwrap();
    let rec = RecoveryStore::open(&rec_dir).unwrap();

    std::fs::write(left.join("f1.txt"), b"file-one\n").unwrap();
    std::fs::write(left.join("f2.txt"), b"file-two\n").unwrap();

    let left_m = local(&left);
    let right_smb_a = smb(&right, "//nas-a.example/dest", [50, 1]);
    let right_smb_b = smb(&right, "//nas-b.example/other", [50, 2]);
    let right_local_residual = local(&right);
    let probe = Arc::new(RoutingProbe::new(vec![
        (left.clone(), Ok(left_m.clone())),
        (right.clone(), Ok(right_smb_a.clone())),
    ]));
    let cancel = AtomicBool::new(false);
    let cfg = FolderCompareConfig::default();
    let budget = UnlimitedFolderBudget;

    // 1. Compare + plan + execute succeeds when mounts remain unchanged.
    let cmp = compare_folders_with_budget_and_mount_probe(
        &left,
        &right,
        &cfg,
        &budget,
        probe.as_ref(),
        &cancel,
        |_| {},
    )
    .unwrap();
    let mut plan = build_copy_plan_with_budget(
        1,
        1,
        &cmp,
        CopyDirection::LeftToRight,
        &["f1.txt".to_owned()],
        64,
        &budget,
        &cancel,
    )
    .unwrap();
    plan.overwrite_approved = true;
    let ctx = CopyExecutionContext {
        current_session_id: 1,
        current_compare_generation: 1,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };
    let rep = execute_copy_plan_with_budget_and_mount_probe(
        &mut plan,
        ctx,
        &rec,
        &(),
        &(),
        &budget,
        probe.as_ref(),
        &cancel,
    )
    .unwrap();
    assert_eq!(rep.succeeded_count, 1);
    assert_eq!(std::fs::read(right.join("f1.txt")).unwrap(), b"file-one\n");

    // 2. Plan built -> user approves -> mount disappears to residual local dir -> MUST refuse
    //    and MUST NOT create `f2.txt` in the residual local directory.
    let mut plan2 = build_copy_plan_with_budget(
        1,
        1,
        &cmp,
        CopyDirection::LeftToRight,
        &["f2.txt".to_owned()],
        64,
        &budget,
        &cancel,
    )
    .unwrap();
    plan2.overwrite_approved = true;
    probe.set(&right, Ok(right_local_residual.clone()));
    let rep2 = execute_copy_plan_with_budget_and_mount_probe(
        &mut plan2,
        ctx,
        &rec,
        &(),
        &(),
        &budget,
        probe.as_ref(),
        &cancel,
    )
    .unwrap();
    assert_eq!(rep2.succeeded_count, 0);
    assert_eq!(rep2.failed_pre_commit_count, 1);
    assert!(matches!(
        rep2.items[0].outcome,
        CopyItemOutcome::FailedPreCommit(CopyFailureReason::RootChanged)
    ));
    assert!(!right.join("f2.txt").exists());

    // 3. Approved -> destination replaced with different share -> MUST refuse.
    probe.set(&right, Ok(right_smb_b));
    let rep3 = execute_copy_plan_with_budget_and_mount_probe(
        &mut plan2,
        ctx,
        &rec,
        &(),
        &(),
        &budget,
        probe.as_ref(),
        &cancel,
    )
    .unwrap();
    assert_eq!(rep3.failed_pre_commit_count, 1);
    assert!(!right.join("f2.txt").exists());

    // 4. Destination Unknown -> MUST refuse.
    probe.set(&right, Ok(MountIdentity::unknown()));
    let rep4 = execute_copy_plan_with_budget_and_mount_probe(
        &mut plan2,
        ctx,
        &rec,
        &(),
        &(),
        &budget,
        probe.as_ref(),
        &cancel,
    )
    .unwrap();
    assert_eq!(rep4.failed_pre_commit_count, 1);
    assert!(!right.join("f2.txt").exists());

    // 5. Source mount replaced -> MUST refuse.
    probe.set(&right, Ok(right_smb_a.clone()));
    probe.set(&left, Ok(smb(&left, "//nas-src-replaced/x", [51, 9])));
    let rep5 = execute_copy_plan_with_budget_and_mount_probe(
        &mut plan2,
        ctx,
        &rec,
        &(),
        &(),
        &budget,
        probe.as_ref(),
        &cancel,
    )
    .unwrap();
    assert_eq!(rep5.failed_pre_commit_count, 1);
    assert!(!right.join("f2.txt").exists());

    // 6. Mid-batch mount disappearance during multi-file copy:
    //    `m1.txt` succeeds, then before `m2.txt` mount disappears -> `m1.txt` stays Succeeded
    //    (no blind rollback), `m2.txt` fails with RootChanged and is NOT created.
    probe.set(&left, Ok(left_m));
    probe.set(&right, Ok(right_smb_a));
    std::fs::write(left.join("m1.txt"), b"multi-1\n").unwrap();
    std::fs::write(left.join("m2.txt"), b"multi-2\n").unwrap();
    let cmp_multi = compare_folders_with_budget_and_mount_probe(
        &left,
        &right,
        &cfg,
        &budget,
        probe.as_ref(),
        &cancel,
        |_| {},
    )
    .unwrap();
    let mut plan_multi = build_copy_plan_with_budget(
        1,
        2,
        &cmp_multi,
        CopyDirection::LeftToRight,
        &["m1.txt".to_owned(), "m2.txt".to_owned()],
        64,
        &budget,
        &cancel,
    )
    .unwrap();
    plan_multi.overwrite_approved = true;

    struct DisappearOnSecond {
        count: AtomicUsize,
        probe: Arc<RoutingProbe>,
        right: PathBuf,
        residual: MountIdentity,
    }
    impl CopyFaultInjector for DisappearOnSecond {
        fn before_item(&self, _relative_path: &str) {
            if self.count.fetch_add(1, Ordering::SeqCst) == 1 {
                self.probe.set(&self.right, Ok(self.residual.clone()));
            }
        }
    }
    let fault = DisappearOnSecond {
        count: AtomicUsize::new(0),
        probe: Arc::clone(&probe),
        right: right.clone(),
        residual: right_local_residual,
    };
    let ctx_multi = CopyExecutionContext {
        current_session_id: 1,
        current_compare_generation: 2,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };
    let rep_multi = execute_copy_plan_with_budget_and_mount_probe(
        &mut plan_multi,
        ctx_multi,
        &rec,
        &(),
        &fault,
        &budget,
        probe.as_ref(),
        &cancel,
    )
    .unwrap();
    assert_eq!(rep_multi.succeeded_count, 1);
    assert_eq!(rep_multi.failed_pre_commit_count, 1);
    assert_eq!(std::fs::read(right.join("m1.txt")).unwrap(), b"multi-1\n");
    assert!(!right.join("m2.txt").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

/// B-P8-3-03: Deadline completion before timer, dedup after timeout, rejected force_recheck
/// preserving existing valid request, and latest-state protection across all update paths.
#[test]
fn r1_b03_deadline_completion_ordering_dedup_and_latest_state_protection() {
    let mut rt = MountRuntime::new();
    let t0 = Instant::now();
    let p_a = PathBuf::from("/mnt/nas/a.txt");
    let p_b = PathBuf::from("/mnt/nas/b.txt");
    let net_a = smb(Path::new("/mnt/nas"), "//nas/share", [1, 2]);

    // 1. Completion BEFORE deadline succeeds; completion AT exact deadline (without timer firing)
    //    is treated as TimedOut and does NOT restore NetworkAvailable.
    let task_before = match rt.submit_probe(p_a.clone(), None, false, t0) {
        MountSubmitOutcome::Started(t) => t,
        other => panic!("expected Started, got {other:?}"),
    };
    let res_ok = MountProbeResult {
        path: p_a.clone(),
        outcome: Ok(net_a.clone()),
    };
    let fin_before = rt
        .finish_at(
            task_before.request_id,
            &res_ok,
            t0 + MOUNT_TASK_TIMEOUT - Duration::from_millis(1),
        )
        .unwrap();
    assert_eq!(fin_before.apply_outcome, MountApplyOutcome::Applied);
    assert!(rt.release_finished(task_before.request_id));

    let task_at_deadline = match rt.submit_probe(p_a.clone(), None, true, t0) {
        MountSubmitOutcome::Started(t) => t,
        other => panic!("expected Started, got {other:?}"),
    };
    let fin_at = rt
        .finish_at(
            task_at_deadline.request_id,
            &res_ok,
            t0 + MOUNT_TASK_TIMEOUT,
        )
        .unwrap();
    assert_eq!(fin_at.apply_outcome, MountApplyOutcome::TimedOut);
    assert_eq!(rt.status_for(&p_a), Some(&MountDocStatus::TimedOut));
    assert_eq!(rt.take_timeout_events(), 1);
    assert!(rt.release_finished(task_at_deadline.request_id));

    // 2. Normal re-submission of a logically timed-out STILL-ACTIVE worker MUST be deduplicated.
    let t1 = t0 + Duration::from_secs(10);
    let task_stalled = match rt.submit_probe(p_b.clone(), None, false, t1) {
        MountSubmitOutcome::Started(t) => t,
        other => panic!("expected Started, got {other:?}"),
    };
    assert!(rt.expire_overdue_at(t1 + MOUNT_TASK_TIMEOUT + Duration::from_millis(1)));
    assert_eq!(rt.take_timeout_events(), 1);
    assert_eq!(
        rt.submit_probe(
            p_b.clone(),
            None,
            false,
            t1 + MOUNT_TASK_TIMEOUT + Duration::from_secs(1)
        ),
        MountSubmitOutcome::Deduplicated
    );

    // 3. Rejected `force_recheck` (when active+queue full) MUST NOT supersede existing valid request.
    let task_valid = match rt.submit_probe(p_a.clone(), None, true, t1) {
        MountSubmitOutcome::Started(t) => t,
        other => panic!("expected Started, got {other:?}"),
    };
    for i in 0..MOUNT_MAX_QUEUED_TASKS {
        assert!(matches!(
            rt.submit_probe(
                PathBuf::from(format!("/mnt/nas/q-{i}.txt")),
                None,
                false,
                t1
            ),
            MountSubmitOutcome::Queued { .. }
        ));
    }
    // Queue is now full -> force_recheck for `p_a` is rejected, so `task_valid` MUST remain valid!
    assert_eq!(
        rt.submit_probe(p_a.clone(), None, true, t1),
        MountSubmitOutcome::RejectedLimit
    );
    let fin_valid = rt
        .finish_at(
            task_valid.request_id,
            &res_ok,
            t1 + Duration::from_millis(10),
        )
        .unwrap();
    assert_eq!(fin_valid.apply_outcome, MountApplyOutcome::Applied);
    let promoted = fin_valid
        .next_task
        .expect("q-0 should be promoted to active");
    assert!(rt.release_finished(task_valid.request_id));

    // Clean up remaining active/queued (including promoted active task).
    rt.invalidate_all();
    let fin_stalled = rt
        .finish_at(
            task_stalled.request_id,
            &res_ok,
            t1 + Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(
        fin_stalled.apply_outcome,
        MountApplyOutcome::StaleGeneration
    );
    assert!(rt.release_finished(task_stalled.request_id));
    let fin_promoted = rt
        .finish_at(promoted.request_id, &res_ok, t1 + Duration::from_secs(10))
        .unwrap();
    assert_eq!(
        fin_promoted.apply_outcome,
        MountApplyOutcome::StaleGeneration
    );
    assert!(rt.release_finished(promoted.request_id));

    // 4. Direct updates (`record_observed`, `mark_unavailable`, `mark_save_uncertain`, `remove_doc`)
    //    MUST supersede in-flight probes so late arrivals never overwrite newer state.
    let t2 = t1 + Duration::from_secs(20);
    for mode in 0..4 {
        let p = PathBuf::from(format!("/mnt/nas/direct-{mode}.txt"));
        let task = match rt.submit_probe(p.clone(), None, false, t2) {
            MountSubmitOutcome::Started(t) => t,
            other => panic!("expected Started, got {other:?}"),
        };
        match mode {
            0 => assert!(rt.record_observed(&p, local(Path::new("/")), t2)),
            1 => assert!(rt.mark_unavailable(&p, t2)),
            2 => assert!(rt.mark_save_uncertain(&p, t2)),
            _ => rt.remove_doc(&p),
        }
        let late = MountProbeResult {
            path: p.clone(),
            outcome: Ok(net_a.clone()),
        };
        let fin = rt
            .finish_at(task.request_id, &late, t2 + Duration::from_millis(5))
            .unwrap();
        assert_eq!(fin.apply_outcome, MountApplyOutcome::Superseded);
        assert!(rt.release_finished(task.request_id));
        if mode == 3 {
            assert!(rt.status_for(&p).is_none());
        }
    }

    let snap = rt.resource_snapshot();
    assert_eq!(snap.request_charge_bytes, 0);
    assert_eq!(snap.reserved_bytes, snap.base_bytes);
}

/// B-P8-3-04: Finishing cap prevents reservation loss, tracked docs 64 cap, huge-capacity input
/// rejected before allocation, and final request charge == 0 B.
#[test]
fn r1_b04_budget_accounting_fixed_capacity_and_reservation_lifetimes() {
    let mut rt = MountRuntime::new();
    let t0 = Instant::now();

    // 1. Huge pre-allocated PathBuf capacity (> 4 MiB) MUST be rejected before acceptance.
    let mut huge_str = String::with_capacity(MOUNT_MAX_MANAGEMENT_BYTES + 4096);
    huge_str.push_str("/mnt/nas/small.txt");
    let huge_path = PathBuf::from(huge_str);
    assert_eq!(
        rt.submit_probe(huge_path, None, false, t0),
        MountSubmitOutcome::RejectedLimit
    );

    // 2. Path exceeding MAX_MOUNT_POINT_BYTES is rejected.
    let too_long = PathBuf::from(format!("/{}", "a".repeat(MAX_MOUNT_POINT_BYTES + 1)));
    assert_eq!(
        rt.submit_probe(too_long, None, false, t0),
        MountSubmitOutcome::RejectedPathTooLong
    );

    // 3. Finishing cap (8): fill finishing to 8 without calling release_finished ->
    //    no new active task may start (so finishing can NEVER overflow & drop a reservation).
    let mut held_finishing = Vec::new();
    for i in 0..MOUNT_MAX_FINISHING_TASKS {
        let p = PathBuf::from(format!("/mnt/nas/fin-{i}.txt"));
        let task = match rt.submit_probe(p.clone(), None, false, t0) {
            MountSubmitOutcome::Started(t) => t,
            other => panic!("expected Started for finishing slot {i}, got {other:?}"),
        };
        let res = MountProbeResult {
            path: p,
            outcome: Ok(local(Path::new("/"))),
        };
        let _ = rt
            .finish_at(task.request_id, &res, t0 + Duration::from_millis(1))
            .unwrap();
        held_finishing.push(task.request_id);
    }
    assert_eq!(rt.resource_snapshot().finishing, MOUNT_MAX_FINISHING_TASKS);
    // While finishing is full (8), a new submission can only queue (never start active).
    assert!(matches!(
        rt.submit_probe(
            PathBuf::from("/mnt/nas/blocked-by-finishing.txt"),
            None,
            false,
            t0
        ),
        MountSubmitOutcome::Queued { .. }
    ));
    assert_eq!(rt.resource_snapshot().active, 0);

    // Release all finishing entries -> clean up queued via invalidate_all -> charge returns to 0 B.
    for id in held_finishing {
        assert!(rt.release_finished(id));
        assert!(!rt.release_finished(id)); // Double release is safe no-op.
    }
    rt.invalidate_all();

    // 4. Tracked docs cap (64) strictly enforced with eviction; total reserved <= 4 MiB.
    for i in 0..(MOUNT_MAX_TRACKED_DOCS + 16) {
        let p = PathBuf::from(format!("/mnt/nas/doc-{i:03}.txt"));
        assert!(rt.record_observed(
            &p,
            smb(Path::new("/mnt/nas"), "//nas/share", [1, 1]),
            t0 + Duration::from_millis(i as u64)
        ));
        let snap = rt.resource_snapshot();
        assert!(snap.tracked_docs <= MOUNT_MAX_TRACKED_DOCS);
        assert!(snap.reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES);
    }

    let final_snap = rt.resource_snapshot();
    assert_eq!(final_snap.active, 0);
    assert_eq!(final_snap.queued, 0);
    assert_eq!(final_snap.finishing, 0);
    assert_eq!(final_snap.request_charge_bytes, 0);
    assert_eq!(final_snap.reserved_bytes, final_snap.base_bytes);
}

/// B-P8-3-05: Save As verifies destination mount BEFORE writing and creates zero residual files
/// when refused (disappeared, replaced, or Unknown).
#[test]
fn r1_b05_save_as_prewrite_mount_verification_and_no_residual_files() {
    let dir = temp_dir("b05");
    let nas_dir = dir.join("nas");
    let local_dir = dir.join("local");
    std::fs::create_dir_all(&nas_dir).unwrap();
    std::fs::create_dir_all(&local_dir).unwrap();

    let nas_m = smb(&nas_dir, "//nas.example/work", [90, 1]);
    let probe = RoutingProbe::new(vec![(nas_dir.clone(), Ok(nas_m.clone()))]);

    // 1. Normal local Save As succeeds.
    let local_out = local_dir.join("ok-local.txt");
    let saved_local =
        save_as_new_with_encoding_and_mount_probe(&local_out, b"local-body\n", None, &probe)
            .unwrap();
    assert!(saved_local.mount_identity().is_local());
    assert_eq!(std::fs::read(&local_out).unwrap(), b"local-body\n");

    // 2. Phase 8-6-NAS-FREEZE: a Save As to a (simulated) NAS destination is
    //    refused before any I/O and creates nothing.
    let nas_out = nas_dir.join("ok-nas.txt");
    assert!(matches!(
        save_as_new_with_expected_mount_and_probe(
            &nas_out,
            b"nas-body\n",
            None,
            Some(&nas_m),
            &probe,
        ),
        Err(SaveError::Conflict(Conflict::NetworkLocation))
    ));
    assert!(!nas_out.exists());
    assert_eq!(std::fs::read_dir(&nas_dir).unwrap().count(), 0);
    // Without an expected identity the destination probe classifies it as
    // network: also refused, nothing created.
    assert!(matches!(
        save_as_new_with_encoding_and_mount_probe(&nas_out, b"nas-body\n", None, &probe),
        Err(SaveError::Conflict(Conflict::NetworkLocation))
    ));
    assert_eq!(std::fs::read_dir(&nas_dir).unwrap().count(), 0);

    // 3. Refused cases MUST create zero files (no target, no temp files) in `empty_target_dir`.
    let empty_dir = dir.join("must-stay-empty");
    std::fs::create_dir_all(&empty_dir).unwrap();
    let expected = smb(&empty_dir, "//nas-a.example/s", [91, 1]);

    // 3a. Disappeared (residual local dir).
    probe.set(&empty_dir, Ok(local(&empty_dir)));
    assert!(matches!(
        save_as_new_with_expected_mount_and_probe(
            empty_dir.join("disappeared.txt"),
            b"no",
            None,
            Some(&expected),
            &probe,
        ),
        Err(SaveError::Conflict(Conflict::NetworkLocation))
    ));
    assert_eq!(std::fs::read_dir(&empty_dir).unwrap().count(), 0);

    // 3b. Replaced with different share.
    probe.set(
        &empty_dir,
        Ok(smb(&empty_dir, "//nas-b.example/other", [91, 2])),
    );
    assert!(matches!(
        save_as_new_with_expected_mount_and_probe(
            empty_dir.join("replaced.txt"),
            b"no",
            None,
            Some(&expected),
            &probe,
        ),
        Err(SaveError::Conflict(Conflict::NetworkLocation))
    ));
    assert_eq!(std::fs::read_dir(&empty_dir).unwrap().count(), 0);

    // 3c. Unknown destination mount (even without expected_mount).
    probe.set(&empty_dir, Ok(MountIdentity::unknown()));
    assert!(matches!(
        save_as_new_with_encoding_and_mount_probe(
            empty_dir.join("unknown.txt"),
            b"no",
            None,
            &probe,
        ),
        Err(SaveError::Conflict(Conflict::MountChanged))
    ));
    assert_eq!(std::fs::read_dir(&empty_dir).unwrap().count(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

/// B-P8-3-06: Comprehensive synthetic credential stripping verification.
#[test]
fn r1_b06_mount_source_credential_stripping_all_forms() {
    let cases = [
        (
            "smb://user1:SYNTH_PASS_A@nas.example/share?tok=SYNTH_TOK#SYNTH_FRAG",
            "smb://nas.example/share",
        ),
        (
            "//user2:SYNTH_PASS_B@nas.example/share",
            "//nas.example/share",
        ),
        ("//user3@nas.example/share", "//nas.example/share"),
        (
            "\\\\user4:SYNTH_PASS_C@nas.example\\share",
            "\\\\nas.example\\share",
        ),
        (
            "user5:SYNTH_PASS_D@nfs.example:/export/docs",
            "nfs.example:/export/docs",
        ),
    ];
    for (raw, expected) in cases {
        let cleaned = sanitize_mount_source(raw);
        assert_eq!(cleaned, expected);
        assert!(!cleaned.contains("SYNTH_PASS"));
        assert!(!cleaned.contains("SYNTH_TOK"));
        assert!(!cleaned.contains("SYNTH_FRAG"));
        assert!(!cleaned.contains("user"));
    }
    // Distinct shares remain distinct.
    assert_ne!(
        sanitize_mount_source("//u:p@nas-a.example/s1"),
        sanitize_mount_source("//u:p@nas-a.example/s2")
    );
}
