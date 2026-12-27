// SPDX-License-Identifier: Apache-2.0

//! Phase 8-3-R2 deterministic boundary, storage-stage fault-injection, and production
//! Save As mount-propagation tests for B-P8-3-R1-01 through B-P8-3-R1-05.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use momiji_app::mount_runtime::{
    MOUNT_MAX_MANAGEMENT_BYTES, MOUNT_MAX_TRACKED_DOCS, MOUNT_TASK_TIMEOUT, MountApplyOutcome,
    MountDocStatus, MountProbeResult, MountRuntime, MountSubmitOutcome,
};
use momiji_app::{App, CommandArgs, CommandId, CommandResult, Mode};
use momiji_storage::mount::{
    MountIdentity, MountKind, MountProbe, NetworkProtocol, OsMountProbe, probe_mount,
};
use momiji_storage::{Conflict, LoadedFile, SaveError, SaveStage, SaveSteps};

struct SwitchProbe {
    state: RwLock<Result<MountIdentity, io::ErrorKind>>,
}

impl SwitchProbe {
    fn ok(id: MountIdentity) -> Self {
        Self {
            state: RwLock::new(Ok(id)),
        }
    }
}

impl MountProbe for SwitchProbe {
    fn probe_path(&self, _path: &Path) -> io::Result<MountIdentity> {
        match &*self.state.read().unwrap() {
            Ok(id) => Ok(id.clone()),
            Err(kind) => Err(io::Error::new(*kind, "injected mount failure")),
        }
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

fn temp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = base.join(format!(
        "momiji-p8-3r2-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// B-P8-3-R1-01: Production `App::dispatch(SaveAs, SaveAsWithMount)` propagates `Some(expected)`
/// all the way through `SaveJob` into macOS `Parent::open` / `fstatfs(fd)` verification.
#[test]
fn r2_b01_production_save_as_command_propagates_expected_mount_to_macos_fd() {
    let dir = temp_dir("b01-saveas");
    let real_local_mount = probe_mount(&dir).expect("probe real local mount");
    assert!(real_local_mount.is_local());

    // 1. Real macOS OS probe (`OsMountProbe`): matching expected mount succeeds via `SaveAsWithMount`.
    let mut app = App::new();
    let doc = app.create_document("hello save as\n").unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    let ok_dest = dir.join("ok-local.txt");
    let job = match app
        .dispatch(
            view,
            CommandId::SaveAs,
            CommandArgs::SaveAsWithMount(ok_dest.clone(), real_local_mount.clone()),
        )
        .unwrap()
    {
        CommandResult::SaveRequested(job) => job,
        _ => panic!("expected SaveRequested"),
    };
    let completed = job.run();
    app.complete_save(completed).unwrap();
    assert_eq!(std::fs::read(&ok_dest).unwrap(), b"hello save as\n");

    // 2. Real macOS `fstatfs(fd)` verification: passing a mismatched SMB expected mount against
    //    a real local directory (simulating NAS disappearance leaving residual local dir!) MUST
    //    be refused BEFORE writing and create ZERO files in `residual_dir`.
    let residual_dir = dir.join("residual-local");
    std::fs::create_dir_all(&residual_dir).unwrap();
    let stale_nas_mount = smb(&residual_dir, "//nas-gone.example/share", [99, 1]);
    let bad_dest = residual_dir.join("must-not-exist.txt");
    let mut app2 = App::new();
    let doc2 = app2.create_document("unsaved body\n").unwrap();
    let view2 = app2.add_view(doc2, Mode::Text).unwrap();
    let job2 = match app2
        .dispatch(
            view2,
            CommandId::SaveAs,
            CommandArgs::SaveAsWithMount(bad_dest.clone(), stale_nas_mount),
        )
        .unwrap()
    {
        CommandResult::SaveRequested(job) => job,
        _ => panic!("expected SaveRequested"),
    };
    let completed2 = job2.run();
    let err = app2.complete_save(completed2).unwrap_err();
    assert!(matches!(
        err,
        // Phase 8-6-NAS-FREEZE: a network (SMB) destination identity is
        // refused before the destination is probed.
        momiji_app::AppError::Save(SaveError::Conflict(Conflict::NetworkLocation))
    ));
    assert!(!bad_dest.exists());
    assert_eq!(std::fs::read_dir(&residual_dir).unwrap().count(), 0);

    // 3. Passing `MountIdentity::unknown()` via `SaveAsWithMount` MUST be refused.
    let job3 = match app2
        .dispatch(
            view2,
            CommandId::SaveAs,
            CommandArgs::SaveAsWithMount(bad_dest.clone(), MountIdentity::unknown()),
        )
        .unwrap()
    {
        CommandResult::SaveRequested(job) => job,
        _ => panic!("expected SaveRequested"),
    };
    let completed3 = job3.run();
    assert!(matches!(
        app2.complete_save(completed3),
        Err(momiji_app::AppError::Save(SaveError::Conflict(
            Conflict::MountChanged
        )))
    ));
    assert_eq!(std::fs::read_dir(&residual_dir).unwrap().count(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

/// B-P8-3-R1-02: Deterministic 4 MiB coexistence boundary during cache eviction
/// (old + new MUST fit simultaneously; never subtract evicted entry before it is dropped).
#[test]
fn r2_b02_eviction_coexistence_must_not_subtract_evicted_before_drop() {
    let mut rt = MountRuntime::new();
    let t0 = Instant::now();
    let long_dir = PathBuf::from(format!("/{}", "d".repeat(3900)));

    // Fill all 64 doc slots.
    for i in 0..MOUNT_MAX_TRACKED_DOCS {
        let p = PathBuf::from(format!("/{}/{i:03}.txt", "p".repeat(3900)));
        let id = smb(
            &long_dir,
            &format!("//nas-{i:03}.example/{}", "s".repeat(900)),
            [1, i as i32],
        );
        assert!(rt.record_observed(&p, id, t0 + Duration::from_millis(i as u64)));
    }
    assert_eq!(rt.resource_snapshot().tracked_docs, MOUNT_MAX_TRACKED_DOCS);

    // Construct a 65th entry whose size fits ONLY if the oldest entry (~14 KiB) were subtracted
    // beforehand, but EXCEEDS 4 MiB when coexisting with all 64 current entries!
    let cur_reserved = rt.resource_snapshot().reserved_bytes;
    let remaining = MOUNT_MAX_MANAGEMENT_BYTES.saturating_sub(cur_reserved);
    // Pick a new entry with raw capacity `remaining + 2048` (which is < remaining + oldest_bytes
    // of ~14 KiB, so subtracting oldest first would wrongly accept it!).
    let mut coexistence_overflow = smb(&long_dir, "//nas-65.example/share", [2, 65]);
    coexistence_overflow.mount_source = String::with_capacity(remaining + 2048);
    coexistence_overflow
        .mount_source
        .push_str("//nas-65.example/share");

    let p65 = PathBuf::from("/mnt/nas/doc-65.txt");
    let accepted = rt.record_observed(&p65, coexistence_overflow, t0 + Duration::from_secs(10));
    assert!(
        !accepted,
        "B-P8-3-R1-02: MUST reject when old + new coexist above 4 MiB even if post-eviction would fit"
    );
    assert!(rt.resource_snapshot().reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES);
    assert_eq!(rt.resource_snapshot().request_charge_bytes, 0);
}

/// B-P8-3-R1-03: Budget-rejected direct observation supersedes old active probe and downgrades
/// stale Available state; meanwhile rejected `force_recheck` preserves existing valid probe.
#[test]
fn r2_b03_direct_observation_budget_reject_and_force_recheck_distinction() {
    let mut rt = MountRuntime::new();
    let t0 = Instant::now();
    let target = PathBuf::from("/mnt/nas/critical.txt");
    let other = PathBuf::from("/mnt/nas/unrelated.txt");
    let net = smb(Path::new("/mnt/nas"), "//nas.example/share", [1, 1]);

    // Seed `target` as NetworkAvailable first, then start a recheck probe on `target` and `other`.
    assert!(rt.record_observed(&target, net.clone(), t0));
    assert!(matches!(
        rt.status_for(&target),
        Some(MountDocStatus::NetworkAvailable { .. })
    ));

    let active_target = match rt.submit_probe(target.clone(), Some(net.clone()), true, t0) {
        MountSubmitOutcome::Started(t) => t,
        other_out => panic!("expected Started, got {other_out:?}"),
    };
    let active_other = match rt.submit_probe(other.clone(), Some(net.clone()), false, t0) {
        MountSubmitOutcome::Started(t) => t,
        other_out => panic!("expected Started, got {other_out:?}"),
    };

    // 1. Direct observation on `target` hits 4 MiB budget -> returns `false`,
    //    MUST supersede `active_target`, MUST downgrade existing status to Unavailable,
    //    and MUST NOT affect `active_other`.
    let mut huge_net = net.clone();
    huge_net.mount_source = String::with_capacity(MOUNT_MAX_MANAGEMENT_BYTES + 8192);
    huge_net.mount_source.push_str("//nas.example/share");
    assert!(!rt.record_observed(&target, huge_net, t0 + Duration::from_millis(10)));
    assert!(matches!(
        rt.status_for(&target),
        Some(MountDocStatus::Unavailable { .. })
    ));

    // 2. If `active_target` times out after being superseded, timeout_events MUST stay 0.
    let _ = rt.expire_overdue_at(t0 + MOUNT_TASK_TIMEOUT + Duration::from_millis(1));
    // Only `active_other` was valid, so exactly 1 timeout event (NOT 2).
    assert_eq!(rt.take_timeout_events(), 1);

    // 3. Delayed completion of `active_target` MUST be Superseded (never revives Available).
    let res_target = MountProbeResult {
        path: target.clone(),
        outcome: Ok(net.clone()),
    };
    let fin_target = rt
        .finish_at(
            active_target.request_id,
            &res_target,
            t0 + MOUNT_TASK_TIMEOUT + Duration::from_millis(5),
        )
        .unwrap();
    assert_eq!(fin_target.apply_outcome, MountApplyOutcome::Superseded);
    assert!(matches!(
        rt.status_for(&target),
        Some(MountDocStatus::Unavailable { .. })
    ));
    assert!(rt.release_finished(active_target.request_id));

    let res_other = MountProbeResult {
        path: other.clone(),
        outcome: Ok(net),
    };
    let _ = rt
        .finish_at(
            active_other.request_id,
            &res_other,
            t0 + MOUNT_TASK_TIMEOUT + Duration::from_millis(5),
        )
        .unwrap();
    assert!(rt.release_finished(active_other.request_id));

    assert_eq!(rt.resource_snapshot().request_charge_bytes, 0);
}

/// B-P8-3-R1-04: Real storage save stage fault injection through `SaveSteps` inside
/// `platform::store_with_mount_and_steps` (partial write, before replace, replace boundary,
/// after atomic rename before verification, and post-replace mount disappearance).
#[test]
fn r2_b04_real_storage_stage_fault_injection_exact_verification() {
    let dir = temp_dir("b04-stages");
    let doc = dir.join("target.txt");
    let orig = b"ORIGINAL-CONTENT-LINE-1\nORIGINAL-CONTENT-LINE-2\n";
    let new_body = b"NEW-UPDATED-BODY-LINE-1\nNEW-UPDATED-BODY-LINE-2\n";
    std::fs::write(&doc, orig).unwrap();

    // 1. REAL partial write into temporary file -> SaveError::Failed { stage: Write },
    //    original disk bytes completely untouched, temporary file cleaned up.
    struct PartialWriteSteps {
        wrote_bytes: usize,
    }
    impl SaveSteps for PartialWriteSteps {
        fn write(&mut self, file: &mut std::fs::File, bytes: &[u8]) -> io::Result<()> {
            let half = bytes.len() / 2;
            file.write_all(&bytes[..half])?;
            file.flush()?;
            self.wrote_bytes = half;
            Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "real partial write disconnect",
            ))
        }
    }
    let mut loaded = LoadedFile::open(&doc, None).unwrap();
    let mut pw = PartialWriteSteps { wrote_bytes: 0 };
    let err = loaded
        .save_with_mount_probe_and_steps(new_body, &OsMountProbe, &mut pw)
        .unwrap_err();
    assert!(pw.wrote_bytes > 0);
    assert!(matches!(
        err,
        SaveError::Failed {
            stage: SaveStage::Write,
            ..
        }
    ));
    assert_eq!(std::fs::read(&doc).unwrap(), orig);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

    // 2. REAL stage fault after sync_all, before replace (`SaveStage::Recheck`) -> Failed,
    //    original disk untouched, temp cleaned up.
    struct RecheckFailSteps;
    impl SaveSteps for RecheckFailSteps {
        fn stage(&mut self, stage: SaveStage) -> io::Result<()> {
            if stage == SaveStage::Recheck {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "disconnect before replace",
                ));
            }
            Ok(())
        }
    }
    let err2 = loaded
        .save_with_mount_probe_and_steps(new_body, &OsMountProbe, &mut RecheckFailSteps)
        .unwrap_err();
    assert!(matches!(
        err2,
        SaveError::Failed {
            stage: SaveStage::Recheck,
            ..
        }
    ));
    assert_eq!(std::fs::read(&doc).unwrap(), orig);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

    // 3. REAL replace-boundary timeout (`before_replace`) -> SaveError::Uncertain { stage: Replace }.
    struct ReplaceTimeoutSteps;
    impl SaveSteps for ReplaceTimeoutSteps {
        fn before_replace(&mut self) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "replace boundary timeout",
            ))
        }
    }
    let err3 = loaded
        .save_with_mount_probe_and_steps(new_body, &OsMountProbe, &mut ReplaceTimeoutSteps)
        .unwrap_err();
    assert!(matches!(
        err3,
        SaveError::Uncertain {
            stage: SaveStage::Replace,
            recovery: Some(_),
            ..
        }
    ));
    assert_eq!(std::fs::read(&doc).unwrap(), orig);
    // Clean up retained temp file from replace-uncertain test before next subcase.
    if let SaveError::Uncertain {
        recovery: Some(rec_p),
        ..
    } = err3
    {
        let _ = std::fs::remove_file(rec_p);
    }

    // 4. Phase 8-6-NAS-FREEZE: a document identified on a network mount is
    //    never saved (refused before any I/O; the former post-replace
    //    network-disappearance case exercised the removed network save path).
    let nas_m = smb(&dir, "//nas.example/docs", [44, 1]);
    let probe = Arc::new(SwitchProbe::ok(nas_m));
    let mut nas_loaded = LoadedFile::open_with_mount_probe(&doc, None, probe.as_ref()).unwrap();
    let err4 = nas_loaded
        .save_with_mount_probe_and_steps(new_body, probe.as_ref(), &mut ())
        .unwrap_err();
    assert!(
        matches!(err4, SaveError::Conflict(Conflict::NetworkLocation)),
        "{err4:?}"
    );
    assert_eq!(std::fs::read(&doc).unwrap(), orig);

    let _ = std::fs::remove_dir_all(&dir);
}
