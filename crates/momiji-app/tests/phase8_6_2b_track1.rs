//! Phase 8-6-2B Track 1 deterministic safety, runtime budget, and GUI-async regression tests
//! covering B-01 (logical timeout & delayed-write exclusion), B-02 (cached identity vs BG disk
//! re-verification), B-03 (MountRuntime sidecar sub-budget & local-save isolation), A-01/A-02
//! (lexical zero-syscall arbitration), A-04 (non-blocking session restore), and Work C (quit).

use std::path::PathBuf;
use std::sync::Arc;

use momiji_app::folder_compare_session::{
    DocumentMutationKind, LiveDocumentRegistry, normalize_lexical_path,
};
use momiji_app::mount_runtime::{
    BoundedNetworkIoCoordinator, MOUNT_MAX_MANAGEMENT_BYTES, MOUNT_SIDECAR_MAX_ACTIVE,
    MOUNT_SIDECAR_MAX_FINISHING, MOUNT_SIDECAR_SINGLE_CAP_BYTES, MOUNT_SIDECAR_SUB_BUDGET_BYTES,
    MountRuntime, NETWORK_BODY_SAVE_MAX_ACTIVE, NETWORK_BODY_SAVE_MAX_FINISHING, NetworkSlotReject,
};
use momiji_app::{App, AppError, CommandArgs, CommandId, Mode, OpenDocument, SaveStatus};
use momiji_storage::{
    SessionState, SessionStore, SessionTab, WindowRect,
    outline_meta::{
        OutlineSidecarMeta, resolve_sidecar_handle_for_path, save_outline_sidecar_checked,
    },
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "momiji-p8-6-2b-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

/// B-01 (HIGH): Save A starts -> stalls -> logical timeout -> Save B to SAME destination
/// (including alternate lexical path spelling) is REFUSED -> Save As rescue to a separate local
/// path SUCCEEDS -> stalled Save A returns late -> rejected as `StaleSave` without overwriting
/// the newer document state, and reservation/budget are released only when Save A worker exits.
#[test]
fn p8_6_2b_b01_logical_timeout_blocks_same_destination_save_b_allows_local_rescue_and_rejects_late_completion()
 {
    let dir = unique_temp_dir("b01_body");
    let target = dir.join("doc_a.txt");
    let rescue = dir.join("doc_a_rescued_local.txt");
    std::fs::write(&target, "initial content\n").unwrap();

    let registry = LiveDocumentRegistry::new();
    let net_coord = BoundedNetworkIoCoordinator::new_network_body_save();

    let mut app = App::new();
    app.set_document_arbitrator(Arc::clone(&registry));

    let opened = OpenDocument::load(&target, None).expect("open doc_a");
    let doc_id = app.attach_opened(opened).expect("attach");
    let view = app.add_view(doc_id, Mode::Text).expect("add view");

    // Edit doc_a so it is dirty.
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("[EDIT_A] ".into()),
    )
    .expect("insert edit");
    assert!(app.view_state(view).unwrap().dirty);

    // 1. Start Save A: acquires SaveReservationGuard inside SaveJob + network slot lease.
    let momiji_app::CommandResult::SaveRequested(job_a) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .expect("prepare Save A")
    else {
        panic!("expected SaveJob");
    };
    let lease_a = net_coord
        .try_acquire(job_a.estimated_memory_bytes())
        .expect("acquire network lease A");
    let cancel_a = lease_a.cancel_flag();
    assert_eq!(app.view_state(view).unwrap().save, SaveStatus::InProgress);
    assert_eq!(net_coord.snapshot().active, 1);

    // 2. Simulate stall -> logical timeout (5s):
    //    - Network coordinator moves lease A from active -> finishing and sets cancel_flag = true.
    //    - GUI detaches pending ticket -> SaveStatus::Uncertain (enables <= 5s quit & rescue).
    //    - Save A worker STILL holds `job_a` (with `SaveReservationGuard`) and `lease_a`!
    assert!(net_coord.mark_logical_timeout(lease_a.id()));
    assert!(cancel_a.load(std::sync::atomic::Ordering::SeqCst));
    // Publication may have started (the timeout lost the boundary race).
    app.detach_pending_save_on_timeout(view, false)
        .expect("detach pending on timeout");
    assert_eq!(app.view_state(view).unwrap().save, SaveStatus::Uncertain);
    assert!(app.view_state(view).unwrap().dirty);
    assert_eq!(net_coord.snapshot().active, 0);
    assert_eq!(net_coord.snapshot().finishing, 1);
    assert!(net_coord.snapshot().reserved_bytes > 0);

    // 3. Attempt Save B to the SAME destination via both canonical and alternate lexical spelling:
    //    MUST be refused because Save A's `SaveReservationGuard` is still held!
    let err_same = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .err()
        .expect("Save B same path must fail");
    assert!(matches!(err_same, AppError::CopyCommitInProgress));

    let alt_spelling = dir.join(".").join("doc_a.txt");
    let err_alt = registry
        .try_begin_save_with_identities(None, None, &alt_spelling, None)
        .err()
        .expect("Save B via alternate lexical spelling must fail");
    assert!(err_alt.contains("already active"));

    // 4. Local Save As rescue to a DIFFERENT safe local destination MUST SUCCEED!
    let momiji_app::CommandResult::SaveRequested(rescue_job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(rescue.clone()))
        .expect("local Save As rescue must succeed while Save A is timed out")
    else {
        panic!("expected SaveJob");
    };
    let rescue_bytes = rescue_job.bytes_to_write().unwrap();
    let rescue_done = rescue_job.run_with_bytes(rescue_bytes);
    app.complete_save(rescue_done)
        .expect("complete local rescue");
    assert_eq!(app.document_path(view).unwrap(), Some(rescue.clone()));
    assert_eq!(app.view_state(view).unwrap().save, SaveStatus::Saved);
    assert!(!app.view_state(view).unwrap().dirty);
    assert!(
        std::fs::read_to_string(&rescue)
            .unwrap()
            .contains("[EDIT_A]")
    );

    // 5. Network recovers and stalled Save A finally finishes late:
    //    - Worker checks cancel_a -> aborts without writing, or even if completion returns,
    //      `app.complete_save` rejects it as `AppError::StaleSave` and does NOT overwrite state.
    assert!(lease_a.is_cancelled());
    let late_completion =
        job_a.abort_with_error(AppError::Save(momiji_storage::SaveError::Uncertain {
            stage: momiji_storage::SaveStage::OpenParent,
            recovery: None,
            error: std::io::Error::new(std::io::ErrorKind::TimedOut, "late cancel"),
        }));
    let stale_err = app
        .complete_save(late_completion)
        .expect_err("late Save A completion must be rejected as StaleSave");
    assert!(matches!(stale_err, AppError::StaleSave));
    // Rescued document state remains intact!
    assert_eq!(app.document_path(view).unwrap(), Some(rescue.clone()));
    assert_eq!(app.view_state(view).unwrap().save, SaveStatus::Saved);

    // 6. Drop lease_a (worker exits) -> budget & finishing slot released to 0, destination unlocked.
    drop(lease_a);
    assert_eq!(net_coord.snapshot().active, 0);
    assert_eq!(net_coord.snapshot().finishing, 0);
    assert_eq!(net_coord.snapshot().reserved_bytes, 0);
    // Original destination can now be reserved again.
    let guard_after = registry
        .try_begin_save_with_identities(None, None, &target, None)
        .expect("destination unlocked after worker exit");
    drop(guard_after);

    let _ = std::fs::remove_dir_all(&dir);
}

/// B-01 + B-03: Sidecar save sub-budget (2 MiB / active 1 / finishing 4 / single cap 1 MiB)
/// keeps destination lock and memory reservation across logical timeout until worker drop.
#[test]
fn p8_6_2b_b01_b03_sidecar_sub_budget_timeout_exclusion_and_bounds() {
    let dir = unique_temp_dir("b01_sidecar");
    let doc_path = dir.join("outline.txt");
    std::fs::write(&doc_path, "# H1\nbody\n").unwrap();
    let handle = resolve_sidecar_handle_for_path(None, &doc_path).unwrap();
    let sc_path = handle.path().to_path_buf();

    let registry = LiveDocumentRegistry::new();
    let mount_rt = MountRuntime::new();
    let sc_coord = BoundedNetworkIoCoordinator::new_sidecar_sub_budget_linked(
        mount_rt.sidecar_reserved_counter(),
    );

    // Single sidecar exceeding 1 MiB cap is rejected BEFORE allocation.
    assert_eq!(
        sc_coord
            .try_acquire(MOUNT_SIDECAR_SINGLE_CAP_BYTES + 1)
            .err(),
        Some(NetworkSlotReject::BudgetExceeded)
    );

    // Acquire active slot 1 (cap = 1) + destination guard.
    let lease1 = sc_coord.try_acquire(512 * 1024).expect("sidecar lease 1");
    let guard1 = registry
        .try_begin_save_with_identities(None, None, &sc_path, None)
        .expect("sidecar guard 1");
    assert_eq!(sc_coord.snapshot().active, MOUNT_SIDECAR_MAX_ACTIVE);

    // Second concurrent sidecar rejected by ActiveLimitReached.
    assert_eq!(
        sc_coord.try_acquire(4096).err(),
        Some(NetworkSlotReject::ActiveLimitReached)
    );

    // Logical timeout moves lease1 to finishing; destination STILL locked!
    assert!(sc_coord.mark_logical_timeout(lease1.id()));
    assert!(lease1.is_cancelled());
    assert!(
        registry
            .try_begin_save_with_identities(None, None, &sc_path, None)
            .is_err()
    );

    // Fill finishing up to MOUNT_SIDECAR_MAX_FINISHING (4) without exceeding 2 MiB budget.
    let mut extra_leases = Vec::new();
    for _ in 1..MOUNT_SIDECAR_MAX_FINISHING {
        let l = sc_coord
            .try_acquire(256 * 1024)
            .expect("extra sidecar lease");
        assert!(sc_coord.mark_logical_timeout(l.id()));
        extra_leases.push(l);
    }
    assert_eq!(sc_coord.snapshot().finishing, MOUNT_SIDECAR_MAX_FINISHING);
    assert!(sc_coord.snapshot().reserved_bytes <= MOUNT_SIDECAR_SUB_BUDGET_BYTES);
    assert_eq!(
        sc_coord.try_acquire(1024).err(),
        Some(NetworkSlotReject::FinishingLimitReached)
    );

    // Linked MountRuntime reflects sidecar reservations AND combined ceiling never exceeds 4 MiB.
    assert!(mount_rt.reserved_bytes() <= MOUNT_MAX_MANAGEMENT_BYTES);
    assert_eq!(
        mount_rt.reserved_bytes(),
        mount_rt.probe_and_doc_reserved_bytes() + sc_coord.snapshot().reserved_bytes
    );
    // Reject sidecar acquisition that would breach the combined 4 MiB MountRuntime ceiling
    // (free one finishing slot first so the combined ceiling check is the exact rejection reason).
    extra_leases.pop();
    let sibling_almost_full = MOUNT_MAX_MANAGEMENT_BYTES - sc_coord.snapshot().reserved_bytes - 512;
    assert_eq!(
        sc_coord
            .try_acquire_within_total(1024, sibling_almost_full, MOUNT_MAX_MANAGEMENT_BYTES)
            .err(),
        Some(NetworkSlotReject::BudgetExceeded)
    );

    // Worker exits -> Drop releases everything cleanly, sidecar save succeeds normally.
    drop(guard1);
    drop(lease1);
    drop(extra_leases);
    assert_eq!(sc_coord.snapshot().active, 0);
    assert_eq!(sc_coord.snapshot().finishing, 0);
    assert_eq!(sc_coord.snapshot().reserved_bytes, 0);

    let mut h2 = resolve_sidecar_handle_for_path(None, &doc_path).unwrap();
    let meta = OutlineSidecarMeta::default();
    save_outline_sidecar_checked(&mut h2, &meta).expect("sidecar save succeeds after release");

    let _ = std::fs::remove_dir_all(&dir);
}

/// B-02 (MEDIUM): Cached `(dev, ino)` is for GUI non-blocking arbitration ONLY; background
/// save MUST still re-verify live disk state and refuse external replacement, external rename,
/// and symlink swap without weakening any safety contract.
#[test]
fn p8_6_2b_b02_cached_identity_never_weakens_bg_disk_reverification() {
    let dir = unique_temp_dir("b02_cache");
    let target = dir.join("b02.txt");
    std::fs::write(&target, "original line\n").unwrap();

    let registry = LiveDocumentRegistry::new();
    let mut app = App::new();
    app.set_document_arbitrator(Arc::clone(&registry));

    let opened = OpenDocument::load(&target, None).unwrap();
    let doc_id = app.attach_opened(opened).unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();

    // Cached identity is available with zero syscalls.
    let (arb_path, cached_id) = app
        .document_arbitration_path_and_identity(view)
        .unwrap()
        .expect("path and cached identity");
    assert_eq!(arb_path, target.as_path());
    assert!(cached_id.is_some());

    // Edit triggers zero-syscall GUI arbitration and succeeds.
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("edit ".into()),
    )
    .unwrap();

    // Case 1: External file replacement (different inode, same path) -> BG save MUST refuse.
    let replacement = dir.join("b02_repl.txt");
    std::fs::write(&replacement, "external replacement\n").unwrap();
    std::fs::rename(&replacement, &target).unwrap();
    let momiji_app::CommandResult::SaveRequested(job1) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveJob");
    };
    let bytes1 = job1.bytes_to_write().unwrap();
    let done1 = job1.run_with_bytes(bytes1);
    let err1 = app
        .complete_save(done1)
        .expect_err("external replacement must conflict");
    assert!(matches!(
        err1,
        AppError::Save(momiji_storage::SaveError::Conflict(
            momiji_storage::Conflict::FileChanged
        ))
    ));
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "external replacement\n"
    );

    // Case 2: External rename (target disappeared) -> BG save MUST refuse without recreating.
    let moved = dir.join("b02_moved.txt");
    std::fs::rename(&target, &moved).unwrap();
    let momiji_app::CommandResult::SaveRequested(job2) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveJob");
    };
    let bytes2 = job2.bytes_to_write().unwrap();
    let done2 = job2.run_with_bytes(bytes2);
    assert!(app.complete_save(done2).is_err());
    assert!(!target.exists());

    // Case 3: Symlink placed at target path -> BG save MUST refuse (UnsafePath / FileChanged).
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&moved, &target).unwrap();
        let momiji_app::CommandResult::SaveRequested(job3) = app
            .dispatch(view, CommandId::Save, CommandArgs::None)
            .unwrap()
        else {
            panic!("expected SaveJob");
        };
        let bytes3 = job3.bytes_to_write().unwrap();
        let done3 = job3.run_with_bytes(bytes3);
        assert!(app.complete_save(done3).is_err());
        assert_eq!(
            std::fs::read_to_string(&moved).unwrap(),
            "external replacement\n"
        );
    }

    // Case 4: Save As to new local path updates cached `(dev, ino)` to the new file.
    let new_local = dir.join("b02_saved_as.txt");
    let momiji_app::CommandResult::SaveRequested(job4) = app
        .dispatch(
            view,
            CommandId::SaveAs,
            CommandArgs::SaveAs(new_local.clone()),
        )
        .unwrap()
    else {
        panic!("expected SaveJob");
    };
    let bytes4 = job4.bytes_to_write().unwrap();
    let done4 = job4.run_with_bytes(bytes4);
    app.complete_save(done4).expect("Save As succeeds");
    let (new_p, new_id) = app
        .document_arbitration_path_and_identity(view)
        .unwrap()
        .unwrap();
    assert_eq!(new_p, new_local.as_path());
    assert_ne!(new_id, cached_id);

    let _ = std::fs::remove_dir_all(&dir);
}

/// B-03 (MEDIUM): Even when ALL network body save slots (active 2 + finishing 8) are saturated,
/// local APFS saves still succeed immediately without touching the network coordinator.
#[test]
fn p8_6_2b_b03_saturated_network_workers_never_block_local_save() {
    let dir = unique_temp_dir("b03_local_iso");
    let local_file = dir.join("local_ok.txt");
    std::fs::write(&local_file, "local v1\n").unwrap();

    let net_coord = BoundedNetworkIoCoordinator::new_network_body_save();
    let mut stalled = Vec::new();
    for _ in 0..NETWORK_BODY_SAVE_MAX_FINISHING {
        let l = net_coord
            .try_acquire(1024 * 1024)
            .expect("acquire net slot");
        assert!(net_coord.mark_logical_timeout(l.id()));
        stalled.push(l);
    }
    assert_eq!(
        net_coord.snapshot().finishing,
        NETWORK_BODY_SAVE_MAX_FINISHING
    );
    assert_eq!(
        net_coord.try_acquire(1024).err(),
        Some(NetworkSlotReject::FinishingLimitReached)
    );

    // Local save path does not depend on network coordinator and completes cleanly.
    let mut app = App::new();
    let opened = OpenDocument::load(&local_file, None).unwrap();
    let doc_id = app.attach_opened(opened).unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("[LOCAL_OK] ".into()),
    )
    .unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveJob");
    };
    let bytes = job.bytes_to_write().unwrap();
    let done = job.run_with_bytes(bytes);
    app.complete_save(done)
        .expect("local save completes while network workers saturated");
    assert!(
        std::fs::read_to_string(&local_file)
            .unwrap()
            .contains("[LOCAL_OK]")
    );

    // Work C: cancel_all signals all active/timed-out leases without releasing slots prematurely.
    net_coord.cancel_all();
    assert_eq!(
        net_coord.snapshot().finishing,
        NETWORK_BODY_SAVE_MAX_FINISHING
    );
    assert!(
        stalled
            .iter()
            .all(momiji_app::mount_runtime::BoundedIoLease::is_cancelled)
    );
    drop(stalled);
    assert_eq!(net_coord.snapshot().finishing, 0);
    assert_eq!(net_coord.snapshot().reserved_bytes, 0);

    // Verify active cap enforcement independently.
    let mut active_leases = Vec::new();
    for _ in 0..NETWORK_BODY_SAVE_MAX_ACTIVE {
        active_leases.push(net_coord.try_acquire(4096).unwrap());
    }
    assert_eq!(
        net_coord.try_acquire(4096).err(),
        Some(NetworkSlotReject::ActiveLimitReached)
    );
    drop(active_leases);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A-04 + A-01/A-02: Non-blocking `SessionStore::restore_without_disk_probe` succeeds with zero
/// disk probes on disconnected/non-existent SMB paths, and `normalize_lexical_path` + zero-syscall
/// `LiveDocumentRegistry` arbitration handle equivalent spellings cleanly.
#[test]
fn p8_6_2b_a04_nonblocking_session_restore_and_lexical_arbitration() {
    let dir = unique_temp_dir("a04_session");
    let store = SessionStore::new(&dir).unwrap();
    let disconnected_smb = PathBuf::from("/nonexistent/disconnected/smb/share/doc.txt");
    let local_ok = dir.join("local_tab.txt");
    std::fs::write(&local_ok, "hello\n").unwrap();

    let state = SessionState {
        clean_exit: true,
        active_tab: 0,
        window: WindowRect {
            x: 100,
            y: 100,
            width: 1000,
            height: 700,
        },
        tabs: vec![
            SessionTab {
                doc_id: "d1".into(),
                path: Some(disconnected_smb.clone()),
                display_mode: "text".into(),
                split_ratio_pct: 50,
                caret_byte: 0,
                selection_start: 0,
                selection_end: 0,
                scroll_y: 0,
                recovery_doc_id: None,
                is_large_file: false,
            },
            SessionTab {
                doc_id: "d2".into(),
                path: Some(local_ok.clone()),
                display_mode: "text".into(),
                split_ratio_pct: 50,
                caret_byte: 0,
                selection_start: 0,
                selection_end: 0,
                scroll_y: 0,
                recovery_doc_id: None,
                is_large_file: false,
            },
        ],
        diff_tabs: vec![],
        folder_compare_tabs: vec![],
    };
    store.save(&state).unwrap();

    let display = WindowRect {
        x: 0,
        y: 0,
        width: 1440,
        height: 900,
    };
    let restored = store
        .restore_without_disk_probe(display, 64 * 1024 * 1024)
        .unwrap()
        .expect("restored session");
    assert_eq!(restored.tabs.len(), 2);
    // Neither tab was synchronously probed on the startup thread (deferred to BG workers).
    assert_eq!(
        restored.tabs[0].status,
        momiji_storage::RestoredTabStatus::Ready
    );
    assert_eq!(
        restored.tabs[1].status,
        momiji_storage::RestoredTabStatus::Ready
    );

    // Lexical normalization collapses `.`, `..`, and root-leading `/../` with zero syscalls.
    let p1 = PathBuf::from("/Volumes/Share/dir/./sub/../doc.txt");
    let p2 = PathBuf::from("/Volumes/Share/dir/doc.txt");
    assert_eq!(normalize_lexical_path(&p1), normalize_lexical_path(&p2));
    assert_eq!(
        normalize_lexical_path(std::path::Path::new("/../foo/bar.txt")),
        std::path::absolute("/foo/bar.txt").unwrap()
    );

    let reg = LiveDocumentRegistry::new();
    reg.record_observed_conflict_with_identity(&p1, None);
    reg.try_begin_document_mutation_with_identity(&p2, None, DocumentMutationKind::Edit)
        .expect("zero-syscall mutation arbitration succeeds");

    let _ = std::fs::remove_dir_all(&dir);
}
