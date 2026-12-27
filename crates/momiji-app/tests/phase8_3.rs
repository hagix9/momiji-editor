// SPDX-License-Identifier: Apache-2.0

//! Phase 8-3 deterministic failure and state-management tests covering all 24 cases
//! of the Phase 8-3 specification (without touching any real NAS or OS mount table).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use momiji_app::mount_runtime::{
    MOUNT_MAX_ACTIVE_TASKS, MOUNT_MAX_MANAGEMENT_BYTES, MOUNT_MAX_QUEUED_TASKS, MOUNT_TASK_TIMEOUT,
    MountApplyOutcome, MountDocStatus, MountProbeResult, MountRuntime, MountSubmitOutcome,
};
use momiji_storage::folder_compare::{
    CopyDirection, CopyFailureReason, FolderCompareConfig, build_copy_plan, compare_folders,
};
use momiji_storage::mount::{
    MountChangeReason, MountIdentity, MountKind, MountProbe, NetworkProtocol,
    is_network_uncertainty_error, sanitize_mount_source, verify_mount_unchanged_with,
};
use momiji_storage::outline_meta::{OutlineSidecarLoadResult, load_outline_sidecar};
use momiji_storage::{Conflict, FileError, LoadedFile, SaveError, read_safe_relative_asset};

struct SwitchableProbe {
    state: RwLock<Result<MountIdentity, io::ErrorKind>>,
}

impl SwitchableProbe {
    fn ok(identity: MountIdentity) -> Self {
        Self {
            state: RwLock::new(Ok(identity)),
        }
    }

    fn set(&self, next: Result<MountIdentity, io::ErrorKind>) {
        *self.state.write().unwrap() = next;
    }
}

impl MountProbe for SwitchableProbe {
    fn probe_path(&self, _path: &Path) -> io::Result<MountIdentity> {
        match &*self.state.read().unwrap() {
            Ok(id) => Ok(id.clone()),
            Err(kind) => Err(io::Error::new(*kind, "injected mount probe failure")),
        }
    }
}

fn smb_mount(point: &Path, source: &str, fsid: [i32; 2]) -> MountIdentity {
    MountIdentity::new(
        MountKind::Network(NetworkProtocol::Smb),
        "smbfs",
        point.to_path_buf(),
        source,
        fsid,
        0,
    )
}

fn local_mount(point: &Path) -> MountIdentity {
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
    let dir = base.join(format!("momiji-p8-3-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Cases 1, 2, 5, 6, 7 (Phase 8-6-NAS-FREEZE revision):
/// a document identified on a network mount opens (in memory) but is never
/// saved, re-verified or re-interpreted (refused before any I/O, file
/// unchanged); unknown type is never Local; mount disappearance and share
/// replacement are still detected. The former cases 8 and 9 (saving again
/// after a reconnect) exercised the removed network save path.
#[test]
fn p8_3_mount_identification_save_disappear_replace_reconnect_and_external_change() {
    let dir = temp_dir("save-lifecycle");
    let file_path = dir.join("doc.txt");
    std::fs::write(&file_path, b"hello nas\n").unwrap();

    // Case 1: network identification (credentials stripped); saving refused.
    let smb_a = smb_mount(&dir, "smb://user:secret@nas-a.local/share", [42, 7]);
    assert_eq!(smb_a.mount_source, "smb://nas-a.local/share");
    assert_eq!(sanitize_mount_source("smb://user:pw@nas/s"), "smb://nas/s");
    let probe = SwitchableProbe::ok(smb_a.clone());

    let mut loaded = LoadedFile::open_with_mount_probe(&file_path, None, &probe).unwrap();
    assert_eq!(loaded.mount_identity(), &smb_a);
    let err = loaded
        .save_with_mount_probe(b"updated 1\n", &probe)
        .unwrap_err();
    assert!(
        matches!(err, SaveError::Conflict(Conflict::NetworkLocation)),
        "{err:?}"
    );
    assert_eq!(std::fs::read(&file_path).unwrap(), b"hello nas\n");
    assert!(matches!(
        loaded.verify_current_with_mount_probe(&probe),
        Err(FileError::Conflict(Conflict::NetworkLocation))
    ));
    assert!(matches!(
        loaded.reinterpret_encoding(None, &probe),
        Err(FileError::Conflict(Conflict::NetworkLocation))
    ));

    // Case 2: Unknown filesystem type is never silently classified as Local.
    let unknown_probe = SwitchableProbe::ok(MountIdentity::unknown());
    let unknown_loaded =
        LoadedFile::open_with_mount_probe(&file_path, None, &unknown_probe).unwrap();
    assert!(unknown_loaded.mount_identity().is_unknown());
    assert!(!unknown_loaded.mount_identity().is_local());

    // Case 5 & 6: Mount disappears leaving a residual local directory: still
    // refused, nothing written.
    probe.set(Ok(local_mount(&dir)));
    let err = loaded
        .save_with_mount_probe(b"must-not-write-to-local\n", &probe)
        .unwrap_err();
    assert!(matches!(
        err,
        SaveError::Conflict(Conflict::NetworkLocation)
    ));
    assert_eq!(std::fs::read(&file_path).unwrap(), b"hello nas\n");
    assert_eq!(
        verify_mount_unchanged_with(&probe, &smb_a, &dir),
        Err(MountChangeReason::MountDisappeared)
    );

    // Case 7: Different share mounted at the same path: detected.
    let smb_b = smb_mount(&dir, "smb://nas-b.local/other-share", [42, 8]);
    probe.set(Ok(smb_b));
    assert_eq!(
        verify_mount_unchanged_with(&probe, &smb_a, &dir),
        Err(MountChangeReason::ShareReplaced)
    );
    assert_eq!(std::fs::read(&file_path).unwrap(), b"hello nas\n");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Cases 3, 4, 12, 13, 14, 15, 20, 21, 22:
/// Pre-open disconnect, mid-edit disconnect, pre-write failure, network uncertainty classification,
/// local editing during NAS outage, unavailable session restore, unavailable sidecar & MD image.
#[test]
fn p8_3_disconnect_uncertainty_local_isolation_and_sidecar_image_resilience() {
    let dir = temp_dir("resilience");

    // Case 3: Pre-open disconnect (missing path).
    let missing = dir.join("disconnected.txt");
    let missing_probe = SwitchableProbe {
        state: RwLock::new(Err(io::ErrorKind::NotConnected)),
    };
    assert!(matches!(
        LoadedFile::open_with_mount_probe(&missing, None, &missing_probe),
        Err(FileError::Conflict(Conflict::MissingTarget))
    ));

    // Case 4 & 12: Mid-edit disconnect -> save fails before write, original untouched.
    let nas_file = dir.join("nas.txt");
    std::fs::write(&nas_file, b"original\n").unwrap();
    let smb_a = smb_mount(&dir, "smb://nas.local/docs", [9, 1]);
    let probe = SwitchableProbe::ok(smb_a);
    let mut nas_loaded = LoadedFile::open_with_mount_probe(&nas_file, None, &probe).unwrap();
    probe.set(Err(io::ErrorKind::TimedOut));
    // Phase 8-6-NAS-FREEZE: a network document is refused before the probe.
    assert!(matches!(
        nas_loaded.save_with_mount_probe(b"edited\n", &probe),
        Err(SaveError::Conflict(Conflict::NetworkLocation))
    ));
    assert_eq!(std::fs::read(&nas_file).unwrap(), b"original\n");

    // Case 14: Network disconnect errors during replace are classified as uncertainty errors.
    for kind in [
        io::ErrorKind::TimedOut,
        io::ErrorKind::Interrupted,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::NotConnected,
        io::ErrorKind::BrokenPipe,
    ] {
        assert!(is_network_uncertainty_error(&io::Error::new(kind, "net")));
    }

    // Case 15: SaveUncertain state preserves notice and status.
    let mut rt = MountRuntime::new();
    let now = Instant::now();
    rt.mark_save_uncertain(&nas_file, now);
    assert_eq!(
        rt.status_for(&nas_file),
        Some(&MountDocStatus::SaveUncertain)
    );
    assert!(
        rt.status_for(&nas_file)
            .unwrap()
            .label(true)
            .unwrap()
            .contains("保存結果を確認できません")
    );
    assert!(
        rt.status_for(&nas_file)
            .unwrap()
            .label(false)
            .unwrap()
            .contains("Save outcome uncertain")
    );

    // Case 20: Local file editing/saving continues unaffected while NAS is unavailable.
    let local_file = dir.join("local.txt");
    std::fs::write(&local_file, b"local-1\n").unwrap();
    let mut local_loaded = LoadedFile::open(&local_file, None).unwrap();
    assert!(local_loaded.mount_identity().is_local());
    local_loaded.save(b"local-2\n").unwrap();
    assert_eq!(std::fs::read(&local_file).unwrap(), b"local-2\n");

    // Case 21: Unavailable NAS path during session restore does NOT create a new file.
    let ghost = dir.join("never-create-on-restore.txt");
    assert!(LoadedFile::open(&ghost, None).is_err());
    assert!(!ghost.exists());

    // Case 22: Unavailable sidecar & Markdown relative image fail safely without blocking.
    let sc = load_outline_sidecar(&dir.join("missing-doc.md"));
    assert!(!matches!(sc, OutlineSidecarLoadResult::Loaded(_)));
    let img_err = read_safe_relative_asset(&dir, "missing-image.png", 1024 * 1024);
    assert!(img_err.is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

/// Cases 10, 11, 16, 17, 18, 19, 24:
/// Long stall timeout, deduplication, delayed completion discard, stale generation & superseded
/// discard, reservation held until actual completion + drop + release_finished, concurrency
/// caps (active 2 / queued 4 / 7th rejected), and final request charge == 0 B.
#[test]
fn p8_3_mount_runtime_bounds_timeouts_superseded_and_zero_final_charge() {
    let mut rt = MountRuntime::new();
    let t0 = Instant::now();
    let initial = rt.resource_snapshot();
    assert_eq!(initial.request_charge_bytes, 0);
    assert_eq!(initial.reserved_bytes, initial.base_bytes);

    let p = |i: usize| PathBuf::from(format!("/mnt/nas/file-{i}.txt"));

    // Fill active (2) + queued (4) = 6 requests; 7th MUST be rejected.
    let mut started_ids = Vec::new();
    for i in 0..MOUNT_MAX_ACTIVE_TASKS {
        match rt.submit_probe(p(i), None, false, t0) {
            MountSubmitOutcome::Started(task) => started_ids.push(task.request_id),
            other => panic!("expected Started for slot {i}, got {other:?}"),
        }
    }
    // Duplicate submission of already-active path is deduplicated (prevents unbounded retries).
    assert_eq!(
        rt.submit_probe(p(0), None, false, t0),
        MountSubmitOutcome::Deduplicated
    );

    for i in MOUNT_MAX_ACTIVE_TASKS..(MOUNT_MAX_ACTIVE_TASKS + MOUNT_MAX_QUEUED_TASKS) {
        assert!(matches!(
            rt.submit_probe(p(i), None, false, t0),
            MountSubmitOutcome::Queued { .. }
        ));
    }
    // 7th distinct request rejected at bound.
    assert_eq!(
        rt.submit_probe(p(99), None, false, t0),
        MountSubmitOutcome::RejectedLimit
    );

    let mid = rt.resource_snapshot();
    assert_eq!(mid.active, MOUNT_MAX_ACTIVE_TASKS);
    assert_eq!(mid.queued, MOUNT_MAX_QUEUED_TASKS);
    assert!(mid.request_charge_bytes > 0);
    assert!(mid.reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES);

    // Case 10 & 11 & 18: Logical timeout marks TimedOut, drops queued, keeps active + reservation.
    let t_expired = t0 + MOUNT_TASK_TIMEOUT + Duration::from_millis(1);
    assert!(rt.expire_overdue_at(t_expired));
    assert_eq!(rt.take_timeout_events(), 6);
    assert_eq!(rt.status_for(&p(0)), Some(&MountDocStatus::TimedOut));
    let after_to = rt.resource_snapshot();
    assert_eq!(after_to.active, MOUNT_MAX_ACTIVE_TASKS);
    assert_eq!(after_to.queued, 0);
    assert!(after_to.request_charge_bytes > 0);

    // Case 16: Delayed completion after timeout is discarded (Superseded) and does NOT overwrite TimedOut.
    for req_id in started_ids {
        let res = MountProbeResult {
            path: p(0),
            outcome: Ok(smb_mount(Path::new("/mnt/nas"), "smb://nas/share", [1, 2])),
        };
        let finish = rt.finish_at(req_id, &res, t_expired).unwrap();
        assert_eq!(finish.apply_outcome, MountApplyOutcome::Superseded);
        assert!(finish.new_status.is_none());
        // Reservation is STILL held in `finishing` until caller drops `res` and calls `release_finished`.
        assert!(rt.resource_snapshot().finishing > 0);
        drop(res);
        assert!(rt.release_finished(req_id));
        // Double release is safe no-op.
        assert!(!rt.release_finished(req_id));
    }
    assert_eq!(rt.status_for(&p(0)), Some(&MountDocStatus::TimedOut));

    // Case 17: Generation invalidation discards stale completion without overwriting status.
    let t2 = t_expired + Duration::from_secs(1);
    let task_stale = match rt.submit_probe(p(10), None, true, t2) {
        MountSubmitOutcome::Started(t) => t,
        other => panic!("expected Started, got {other:?}"),
    };
    rt.invalidate_all();
    // Invalidated active request expiring must NOT increment timeout_events.
    let _ = rt.expire_overdue_at(t2 + MOUNT_TASK_TIMEOUT + Duration::from_secs(1));
    assert_eq!(rt.take_timeout_events(), 0);
    let stale_res = MountProbeResult {
        path: p(10),
        outcome: Ok(local_mount(Path::new("/"))),
    };
    let stale_finish = rt.finish_at(task_stale.request_id, &stale_res, t2).unwrap();
    assert_eq!(
        stale_finish.apply_outcome,
        MountApplyOutcome::StaleGeneration
    );
    drop(stale_res);
    assert!(rt.release_finished(task_stale.request_id));

    // Case 24: Final request charge MUST be 0 B (`reserved_bytes == base_bytes`).
    let final_snap = rt.resource_snapshot();
    assert_eq!(final_snap.active, 0);
    assert_eq!(final_snap.queued, 0);
    assert_eq!(final_snap.finishing, 0);
    assert_eq!(final_snap.request_charge_bytes, 0);
    assert_eq!(final_snap.reserved_bytes, final_snap.base_bytes);
}

/// Case 23: Folder compare explicit copy refuses destination mount disappearance / share replacement.
#[test]
fn p8_3_folder_compare_copy_rejects_destination_mount_change() {
    let dir = temp_dir("folder-copy");
    let left = dir.join("left");
    let right = dir.join("right");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::create_dir_all(&right).unwrap();
    std::fs::write(left.join("a.txt"), b"left-data\n").unwrap();

    let cancel = AtomicBool::new(false);
    let config = FolderCompareConfig::default();
    let result = compare_folders(&left, &right, &config, &cancel, |_| {}).unwrap();
    let plan = build_copy_plan(
        1,
        1,
        &result,
        CopyDirection::LeftToRight,
        &["a.txt".to_owned()],
        64,
        &cancel,
    )
    .unwrap();

    let expected_nas = smb_mount(&right, "smb://nas.local/target", [77, 1]);
    let probe = SwitchableProbe::ok(expected_nas.clone());
    assert!(plan.verify_dest_mount_with(&expected_nas, &probe).is_ok());

    // Mount disappears -> residual local dir -> MUST fail closed with RootChanged.
    probe.set(Ok(local_mount(&right)));
    assert_eq!(
        plan.verify_dest_mount_with(&expected_nas, &probe),
        Err(CopyFailureReason::RootChanged)
    );

    // Different share mounted -> MUST fail closed with RootChanged.
    probe.set(Ok(smb_mount(&right, "smb://nas-other/target", [77, 2])));
    assert_eq!(
        plan.verify_dest_mount_with(&expected_nas, &probe),
        Err(CopyFailureReason::RootChanged)
    );

    drop(plan);
    drop(result);
    let _ = std::fs::remove_dir_all(&dir);
}
