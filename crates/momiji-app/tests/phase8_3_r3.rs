// SPDX-License-Identifier: Apache-2.0

//! Phase 8-3-R3 deterministic integration tests:
//! - B-P8-3-R2-01: Production `AppMountProbe` real macOS fd `fstatfs(2)` verification &
//!   `SaveAsWithMount` refusal when `expected_mount` mismatches the real open directory fd.
//! - B-P8-3-R2-02: `MountRuntime::known_network_mount_for_path` & 4 MiB coexistence boundaries.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use momiji_app::mount_runtime::{
    AppMountProbe, MOUNT_MAX_MANAGEMENT_BYTES, MountApplyOutcome, MountDocStatus, MountProbeResult,
    MountRuntime, MountSubmitOutcome,
};
use momiji_app::{App, AppError, CommandArgs, CommandId, CommandResult, Mode};
use momiji_storage::mount::{MountIdentity, MountKind, NetworkProtocol};
use momiji_storage::{Conflict, Encoding, MountProbe, SaveError};

fn make_temp_dir(prefix: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn smb_id(point: &Path, source: &str, fsid: [i32; 2]) -> MountIdentity {
    MountIdentity::new(
        MountKind::Network(NetworkProtocol::Smb),
        "smbfs",
        point.to_path_buf(),
        source,
        fsid,
        0,
    )
}

#[test]
fn r3_b01_app_mount_probe_must_be_os_probe_when_no_mock_installed() {
    assert!(
        AppMountProbe.is_os_probe(),
        "Production AppMountProbe MUST report is_os_probe() == true so Parent::verify_expected_mount compares against the real open directory fd fstatfs(2)"
    );
}

#[test]
fn r3_b01_real_app_mount_probe_refuses_mismatched_expected_mount_on_real_fd() {
    let dir = make_temp_dir("momiji-r3-realfd");
    let dest_refused = dir.join("must-not-be-created.txt");
    let dest_allowed = dir.join("allowed-local.txt");

    // 1. Direct storage API with real `AppMountProbe` (no mock) and mismatched SMB expected_mount
    //    against a real local directory fd -> MUST refuse with Conflict::MountChanged and create 0 files.
    // Phase 8-6-NAS-FREEZE: an SMB expected identity is now refused earlier
    // (Conflict::NetworkLocation, checked below); the real-fd comparison is
    // exercised with a mismatched LOCAL identity (wrong fsid).
    let fake_smb_expected = MountIdentity::new(
        MountKind::Local,
        "apfs",
        dir.clone(),
        "/dev/disk-not-this-one",
        [777, 888],
        0x1000,
    );
    let smb_expected = smb_id(&dir, "smb://nas.example/share", [777, 888]);
    assert!(matches!(
        momiji_storage::save_as_new_with_expected_mount_and_steps(
            &dest_refused,
            b"should never be written\n",
            Some(Encoding::Utf8),
            Some(&smb_expected),
            &AppMountProbe,
            &mut (),
        ),
        Err(SaveError::Conflict(Conflict::NetworkLocation))
    ));
    assert!(!dest_refused.exists());
    let mut steps = ();
    let err = match momiji_storage::save_as_new_with_expected_mount_and_steps(
        &dest_refused,
        b"should never be written\n",
        Some(Encoding::Utf8),
        Some(&fake_smb_expected),
        &AppMountProbe,
        &mut steps,
    ) {
        Ok(_) => panic!("real fd fstatfs(2) mismatch must fail closed"),
        Err(err) => err,
    };
    assert!(
        matches!(err, SaveError::Conflict(Conflict::MountChanged)),
        "expected Conflict::MountChanged, got {err:?}"
    );
    assert!(!dest_refused.exists());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    // 2. Full `App::dispatch(SaveAsWithMount)` -> `SaveJob::run_with_bytes` using real `AppMountProbe`
    //    with mismatched expected_mount -> MUST refuse with Conflict::MountChanged and create 0 files.
    let mut app = App::new();
    let doc = app.create_document("r3 real fd test\n").unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    let job = match app
        .dispatch(
            view,
            CommandId::SaveAs,
            CommandArgs::SaveAsWithMount(dest_refused.clone(), fake_smb_expected),
        )
        .unwrap()
    {
        CommandResult::SaveRequested(job) => job,
        _ => panic!("expected SaveRequested"),
    };
    let bytes = job.bytes_to_write().unwrap();
    let completed = job.run_with_bytes(bytes);
    let complete_err = app
        .complete_save(completed)
        .expect_err("SaveJob with mismatched expected_mount must fail closed on real fd");
    assert!(
        matches!(
            complete_err,
            AppError::Save(SaveError::Conflict(Conflict::MountChanged))
        ),
        "expected AppError::Save(Conflict::MountChanged), got {complete_err:?}"
    );
    assert!(!dest_refused.exists());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    // 3. Matching real OS mount identity from `AppMountProbe::probe_path` succeeds cleanly.
    let real_local_mount = AppMountProbe
        .probe_path(&dir)
        .expect("real OS probe on local fixture dir must succeed");
    assert!(real_local_mount.is_verified() && real_local_mount.is_local());
    let job_ok = match app
        .dispatch(
            view,
            CommandId::SaveAs,
            CommandArgs::SaveAsWithMount(dest_allowed.clone(), real_local_mount),
        )
        .unwrap()
    {
        CommandResult::SaveRequested(job) => job,
        _ => panic!("expected SaveRequested"),
    };
    let bytes_ok = job_ok.bytes_to_write().unwrap();
    let completed_ok = job_ok.run_with_bytes(bytes_ok);
    app.complete_save(completed_ok)
        .expect("matching real OS mount identity must succeed");
    assert!(dest_allowed.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r3_b01_known_network_mount_for_path_prefers_most_specific_mount_point() {
    let mut rt = MountRuntime::new();
    let now = Instant::now();
    let root_nas = PathBuf::from("/Volumes/NasRoot");
    let sub_nas = PathBuf::from("/Volumes/NasRoot/SubShare");
    let id_root = smb_id(&root_nas, "smb://nas.example/root", [10, 1]);
    let id_sub = smb_id(&sub_nas, "smb://nas.example/sub", [10, 2]);

    assert!(rt.record_observed(&root_nas.join("a.txt"), id_root, now));
    assert!(rt.record_observed(&sub_nas.join("b.txt"), id_sub.clone(), now));

    let matched = rt
        .known_network_mount_for_path(&sub_nas.join("nested/new.txt"))
        .expect("must match most specific known network mount");
    assert_eq!(matched.mount_point, sub_nas);
    assert_eq!(matched.fsid, [10, 2]);
    assert!(
        rt.known_network_mount_for_path(Path::new("/var/local/file.txt"))
            .is_none()
    );
}

#[test]
fn r3_b02_active_reservation_and_direct_update_coexistence_stays_within_4mib() {
    let mut rt = MountRuntime::new();
    let now = Instant::now();
    let p_active = PathBuf::from("/Volumes/Nas/active-doc.txt");
    let id_active = smb_id(
        Path::new("/Volumes/Nas"),
        "smb://nas.example/share",
        [21, 1],
    );

    let task = match rt.submit_probe(p_active.clone(), Some(id_active.clone()), false, now) {
        MountSubmitOutcome::Started(t) => t,
        other => panic!("expected Started, got {other:?}"),
    };
    let snap_mid = rt.resource_snapshot();
    assert!(snap_mid.reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES);
    assert!(snap_mid.request_charge_bytes > 0);

    // Direct update while active task is running must keep total <= 4 MiB and supersede old task.
    assert!(rt.mark_unavailable(&p_active, now + Duration::from_millis(50)));
    assert!(matches!(
        rt.status_for(&p_active),
        Some(MountDocStatus::Unavailable { .. })
    ));

    let res = MountProbeResult {
        path: p_active.clone(),
        outcome: Ok(id_active),
    };
    let fin = rt
        .finish_at(task.request_id, &res, now + Duration::from_millis(100))
        .expect("finish_at");
    assert_eq!(fin.apply_outcome, MountApplyOutcome::Superseded);
    assert!(rt.release_finished(task.request_id));

    let snap_end = rt.resource_snapshot();
    assert_eq!(snap_end.request_charge_bytes, 0);
    assert_eq!(snap_end.reserved_bytes, snap_end.base_bytes);
    assert!(snap_end.peak_reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES);
}
