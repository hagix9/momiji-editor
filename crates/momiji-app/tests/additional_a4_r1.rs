// SPDX-License-Identifier: Apache-2.0
//! Additional Phase A-4-R1 Integration & Safety Tests:
//! - B-A4-01: Approved conflict replace (`SaveTarget::ApprovedConflictReplace`) &
//!   safe discard-and-reload (`App::discard_and_reload_opened`) contracts.
//! - B-A4-02: Mixed-order session persistence, shared Document identity, N-A1-04,
//!   and isolated real-process SIGKILL crash + restart recovery (§3.7).

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use momiji_app::{App, AppError, CommandArgs, CommandId, CommandResult, Mode, OpenDocument};
use momiji_core::Utf16Pos;
use momiji_storage::{
    Conflict, Encoding, FileFingerprint, LineEnding, LoadedFile, RecoveryCandidateStatus,
    RecoveryStore, RestoredDiffTabStatus, SaveError, SessionDiffSide, SessionDiffTab, SessionState,
    SessionStore, SessionTab, WindowRect, encode,
};

fn ext_tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("momiji-a4-r1-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create isolated external temp dir");
    #[cfg(unix)]
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 700");
    dir
}

#[test]
fn b_a4_01_approved_conflict_replace_and_discard_reload_safety_contracts() {
    let dir = ext_tmp_dir("b_a4_01_contracts");
    let target = dir.join("shared_doc.txt");
    let orig_sjis = encode("初期行1\r\n初期行2\r\n", Encoding::ShiftJis, false, None).unwrap();
    fs::write(&target, &orig_sjis).unwrap();

    // Open with explicit Shift_JIS and attach TWO independent views sharing ONE Document
    // (simulating normal tab + comparison tab pane).
    let mut app = App::new();
    let doc_id = app
        .attach_opened(OpenDocument::load(&target, Some(Encoding::ShiftJis)).unwrap())
        .unwrap();
    let v_normal = app.add_view(doc_id, Mode::Text).unwrap();
    let v_diff = app.add_view(doc_id, Mode::Text).unwrap();
    assert_eq!(app.document_view_count(doc_id), 2);

    // Local unsaved edit via diff view.
    let initial_rev = app.snapshot(v_diff).unwrap().revision();
    app.dispatch(
        v_diff,
        CommandId::ReplaceSelection,
        CommandArgs::Text("ローカル未保存_".into()),
    )
    .unwrap();
    let edited_rev = app.snapshot(v_diff).unwrap().revision();
    assert!(app.view_state(v_normal).unwrap().dirty);
    assert!(app.view_state(v_diff).unwrap().dirty);

    // External same-size modification on disk!
    let ext_sjis = encode(
        "外部変更1\r\n外部変更2\r\n",
        Encoding::ShiftJis,
        false,
        None,
    )
    .unwrap();
    fs::write(&target, &ext_sjis).unwrap();
    let ext_fp_1 = FileFingerprint::capture(&target, u64::MAX).unwrap();
    assert!(ext_fp_1.sha256.is_some());

    // 1. Ordinary Save MUST fail with Conflict::FileChanged.
    let ordinary_job = match app
        .dispatch(v_diff, CommandId::Save, CommandArgs::None)
        .unwrap()
    {
        CommandResult::SaveRequested(j) => j,
        _ => panic!("expected SaveRequested"),
    };
    let ordinary_err = app.complete_save(ordinary_job.run());
    assert!(matches!(
        ordinary_err,
        Err(AppError::Save(SaveError::Conflict(Conflict::FileChanged)))
    ));

    // 2. Approved conflict overwrite with STALE revision MUST fail closed.
    assert!(matches!(
        app.prepare_approved_conflict_overwrite(v_diff, doc_id, initial_rev, ext_fp_1.clone()),
        Err(AppError::StaleSave)
    ));

    // 3. Approved conflict overwrite while IME composition is active MUST fail closed.
    app.focus(v_diff).unwrap();
    app.ime_set_marked(v_diff, None, "へんかん", Some(Utf16Pos(0)..Utf16Pos(4)))
        .unwrap();
    assert!(matches!(
        app.prepare_approved_conflict_overwrite(v_diff, doc_id, edited_rev, ext_fp_1.clone()),
        Err(AppError::CompositionInProgress)
    ));
    app.ime_cancel(v_diff).unwrap();

    // 4. Approved conflict overwrite when disk changes AGAIN (same-size!) after approval MUST fail closed!
    let job_stale_disk = app
        .prepare_approved_conflict_overwrite(v_diff, doc_id, edited_rev, ext_fp_1.clone())
        .unwrap();
    let ext_sjis_2 = encode(
        "外部再改1\r\n外部再改2\r\n",
        Encoding::ShiftJis,
        false,
        None,
    )
    .unwrap();
    assert_eq!(ext_sjis.len(), ext_sjis_2.len());
    fs::write(&target, &ext_sjis_2).unwrap();
    let err_disk_rechanged = app.complete_save(job_stale_disk.run());
    assert!(matches!(
        err_disk_rechanged,
        Err(AppError::Save(SaveError::Conflict(Conflict::FileChanged)))
    ));
    // Disk MUST still contain ext_sjis_2 untouched!
    assert_eq!(fs::read(&target).unwrap(), ext_sjis_2);

    // 5. Backup failure before overwrite MUST leave disk untouched.
    let rec_dir = dir.join("rec_ro");
    fs::create_dir_all(&rec_dir).unwrap();
    let rec_store = RecoveryStore::open(&rec_dir).unwrap();
    let _lock = rec_store.acquire_instance_lock().unwrap();
    // Make backups dir read-only (Windows: a file in its place) so that the backup fails.
    let backups_dir = rec_dir.join("backups");
    fs::create_dir_all(&backups_dir).unwrap();
    #[cfg(windows)]
    {
        fs::remove_dir(&backups_dir).unwrap();
        fs::write(&backups_dir, b"").unwrap();
    }
    #[cfg(unix)]
    fs::set_permissions(&backups_dir, fs::Permissions::from_mode(0o500)).unwrap();
    assert!(
        rec_store
            .backup_original_file_before_overwrite("doc1", &target)
            .is_err()
    );
    assert_eq!(fs::read(&target).unwrap(), ext_sjis_2);
    #[cfg(unix)]
    fs::set_permissions(&backups_dir, fs::Permissions::from_mode(0o700)).unwrap();
    #[cfg(windows)]
    {
        fs::remove_file(&backups_dir).unwrap();
        fs::create_dir(&backups_dir).unwrap();
    }

    // 6. Symlink & hardlink targets MUST be rejected by `save_with_approved_disk_fingerprint`.
    let sym_path = dir.join("sym_target.txt");
    let decoy = dir.join("decoy.txt");
    fs::write(&decoy, "decoy\n").unwrap();
    let mut loaded_for_sym = LoadedFile::open(&decoy, Some(Encoding::Utf8)).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&decoy, &sym_path).unwrap();
        let sym_fp = FileFingerprint::capture(&sym_path, u64::MAX).unwrap();
        assert!(sym_fp.is_symlink);
        assert!(matches!(
            loaded_for_sym.save_with_approved_disk_fingerprint(b"bad", &sym_fp),
            Err(SaveError::Conflict(Conflict::FileChanged))
        ));
    }
    #[cfg(windows)]
    {
        fs::hard_link(&decoy, &sym_path).unwrap();
        let linked = FileFingerprint::capture(&sym_path, u64::MAX).unwrap();
        assert!(
            loaded_for_sym
                .save_with_approved_disk_fingerprint(b"bad", &linked)
                .is_err()
        );
        fs::remove_file(&sym_path).unwrap();
    }
    // Unverified sha256: None MUST also be rejected.
    let mut fp_no_sha = FileFingerprint::capture(&target, u64::MAX).unwrap();
    fp_no_sha.sha256 = None;
    assert!(matches!(
        loaded_for_sym.save_with_approved_disk_fingerprint(b"bad", &fp_no_sha),
        Err(SaveError::Conflict(Conflict::FileChanged))
    ));

    // 7. Approved conflict overwrite with matching latest disk fingerprint SUCCEEDS + backups original!
    let ext_fp_2 = FileFingerprint::capture(&target, u64::MAX).unwrap();
    let (backup_path, orig_sha) = rec_store
        .backup_original_file_before_overwrite("doc1", &target)
        .unwrap();
    assert!(backup_path.exists());
    assert_eq!(fs::read(&backup_path).unwrap(), ext_sjis_2);
    assert!(!orig_sha.is_empty());

    let approved_job = app
        .prepare_approved_conflict_overwrite(v_diff, doc_id, edited_rev, ext_fp_2)
        .unwrap();
    // Concurrent save while InProgress MUST be rejected!
    assert!(matches!(
        app.dispatch(v_normal, CommandId::Save, CommandArgs::None),
        Err(AppError::SaveInProgress)
    ));
    app.complete_save(approved_job.run()).unwrap();
    assert!(!app.view_state(v_normal).unwrap().dirty);
    assert!(!app.view_state(v_diff).unwrap().dirty);
    let saved_disk = fs::read(&target).unwrap();
    let expected_saved = encode(
        "ローカル未保存_初期行1\r\n初期行2\r\n",
        Encoding::ShiftJis,
        false,
        None,
    )
    .unwrap();
    assert_eq!(saved_disk, expected_saved);

    // 8. Discard & Reload: failure preserves unsaved edits & Undo/Redo; success updates BOTH shared views!
    app.dispatch(
        v_normal,
        CommandId::ReplaceSelection,
        CommandArgs::Text("破棄予定_".into()),
    )
    .unwrap();
    let dirty_rev = app.snapshot(v_normal).unwrap().revision();
    let disk_new = encode("再読込後テキスト\r\n", Encoding::ShiftJis, false, None).unwrap();
    fs::write(&target, &disk_new).unwrap();
    let loaded_new = OpenDocument::load(&target, Some(Encoding::ShiftJis)).unwrap();

    // Wrong revision -> fail-closed, unsaved edit & Undo intact!
    assert!(matches!(
        app.discard_and_reload_opened(v_normal, doc_id, edited_rev, loaded_new),
        Err(AppError::ReloadWouldDiscardChanges)
    ));
    let txt_still = app.snapshot(v_diff).unwrap();
    let still_str = txt_still
        .text(momiji_core::BytePos(0)..momiji_core::BytePos(txt_still.byte_len()))
        .unwrap();
    assert!(still_str.contains("破棄予定_"));

    // Matching revision -> succeeds and updates BOTH shared views (normal + diff) cleanly!
    let loaded_new2 = OpenDocument::load(&target, Some(Encoding::ShiftJis)).unwrap();
    app.discard_and_reload_opened(v_normal, doc_id, dirty_rev, loaded_new2)
        .unwrap();
    assert!(!app.view_state(v_normal).unwrap().dirty);
    assert!(!app.view_state(v_diff).unwrap().dirty);
    let reloaded_snap = app.snapshot(v_diff).unwrap();
    let reloaded_str = reloaded_snap
        .text(momiji_core::BytePos(0)..momiji_core::BytePos(reloaded_snap.byte_len()))
        .unwrap();
    assert_eq!(reloaded_str, "再読込後テキスト\r\n");

    let _ = fs::remove_dir_all(&dir);
}

/// Isolated real-process SIGKILL crash & restart recovery test (§3.7):
/// Spawns a dedicated child process of this test binary under an isolated `MOMIJI_DATA_DIR`,
/// writes comparison-only dirty documents (Shift_JIS CRLF + UTF-8 BOM mixed EOL) via `RecoveryStore`
/// and a lightweight `SessionState` containing a broken/missing diff tab, kills the child with
/// `SIGKILL`, then restarts recovery in the parent process and verifies:
/// - Instance lock is cleanly recovered after SIGKILL
/// - Missing diff tab file is NEVER auto-created
/// - Unsaved comparison-only documents recover independently (N-A1-04) with exact encoding, BOM,
///   mixed line endings, text, and untouched original disk files.
#[test]
fn b_a4_02_isolated_real_process_sigkill_crash_and_restart_recovery() {
    if let Ok(child_data_dir) = std::env::var("MOMIJI_A4_R1_CRASH_CHILD_DIR") {
        // === CHILD PROCESS BODY ===
        let data_dir = PathBuf::from(&child_data_dir);
        let work_dir = data_dir.parent().unwrap();
        let orig_sjis_path = work_dir.join("orig_sjis.txt");
        let missing_path = work_dir.join("never_create_missing.txt");

        let rec = RecoveryStore::open(&data_dir).expect("child open recovery");
        let _lock = rec.acquire_instance_lock().expect("child acquire lock");

        let orig_fp = FileFingerprint::capture(&orig_sjis_path, u64::MAX).unwrap();
        let orig_sha_hex = orig_fp
            .sha256
            .map(|h| h.iter().map(|b| format!("{b:02x}")).collect::<String>());

        // Gen 1 (older) & Gen 2 (latest valid) for Shift_JIS CRLF comparison-only dirty doc
        rec.write_autosave_detailed(
            "diff_doc_sjis",
            1,
            Some(&orig_sjis_path),
            orig_sha_hex.as_deref(),
            Encoding::ShiftJis,
            false,
            LineEnding::CrLf,
            2,
            "旧世代テキスト\r\n".as_bytes(),
        )
        .unwrap();
        rec.write_autosave_detailed(
            "diff_doc_sjis",
            2,
            Some(&orig_sjis_path),
            orig_sha_hex.as_deref(),
            Encoding::ShiftJis,
            false,
            LineEnding::CrLf,
            3,
            "最新世代Shift_JIS未保存\r\n2行目\r\n".as_bytes(),
        )
        .unwrap();
        // Untitled UTF-8 BOM mixed line-ending comparison-only dirty doc
        rec.write_autosave_detailed(
            "diff_doc_untitled_bom",
            1,
            None,
            None,
            Encoding::Utf8Bom,
            true,
            LineEnding::Lf,
            4,
            "無題BOM混在1\r\n無題BOM混在2\n無題BOM混在3\r".as_bytes(),
        )
        .unwrap();

        let sess = SessionStore::new(&data_dir).expect("child open session");
        let st = SessionState {
            clean_exit: false,
            active_tab: 1,
            window: WindowRect {
                x: 50,
                y: 50,
                width: 1100,
                height: 750,
            },
            folder_compare_tabs: Vec::new(),
            tabs: vec![SessionTab {
                doc_id: "diff_doc_sjis".into(),
                path: Some(orig_sjis_path.clone()),
                display_mode: "Text".into(),
                split_ratio_pct: 50,
                caret_byte: 0,
                selection_start: 0,
                selection_end: 0,
                scroll_y: 0,
                recovery_doc_id: None,
                is_large_file: false,
            }],
            diff_tabs: vec![SessionDiffTab {
                tab_index: 1,
                left: SessionDiffSide {
                    doc_id: Some("diff_doc_sjis".into()),
                    path: Some(orig_sjis_path.clone()),
                    recovery_doc_id: Some("diff_doc_sjis".into()),
                    read_only: false,
                },
                right: SessionDiffSide {
                    doc_id: None,
                    path: Some(missing_path),
                    recovery_doc_id: None,
                    read_only: false,
                },
                options_bits: 1 << 0,
                swapped: true,
                active_pane_right: false,
                sync_scroll: false,
                split_ratio_pct: 60,
                visual_top_row: 12,
            }],
        };
        sess.save(&st).expect("child save session");

        // Signal parent that autosave + session are durably flushed, then wait for SIGKILL.
        fs::write(work_dir.join("child.ready"), b"READY").unwrap();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    // === PARENT PROCESS BODY ===
    let dir = ext_tmp_dir("sigkill_recovery");
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let orig_sjis_path = dir.join("orig_sjis.txt");
    let orig_sjis_bytes = encode("ディスク原本\r\n", Encoding::ShiftJis, false, None).unwrap();
    fs::write(&orig_sjis_path, &orig_sjis_bytes).unwrap();
    let missing_path = dir.join("never_create_missing.txt");

    let exe = std::env::current_exe().expect("current test binary");
    let mut child = Command::new(exe)
        .arg("--exact")
        .arg("b_a4_02_isolated_real_process_sigkill_crash_and_restart_recovery")
        .arg("--nocapture")
        .env("MOMIJI_A4_R1_CRASH_CHILD_DIR", &data_dir)
        .env("MOMIJI_DATA_DIR", &data_dir)
        .spawn()
        .expect("spawn isolated crash test child");

    let ready_flag = dir.join("child.ready");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready_flag.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "Crash test child timed out before ready"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // Terminate ONLY our isolated child process with SIGKILL (simulating abrupt crash).
    child.kill().expect("SIGKILL isolated child");
    let status = child.wait().expect("reap isolated child");
    assert!(!status.success(), "SIGKILL child must exit abnormally");

    // === RESTART PHASE IN PARENT ===
    let rec = RecoveryStore::open(&data_dir).expect("reopen recovery after SIGKILL");
    let _lock = rec
        .acquire_instance_lock()
        .expect("stale lock from SIGKILL child MUST be recovered cleanly");

    let sess = SessionStore::new(&data_dir).expect("reopen session");
    let restored = sess
        .restore(
            WindowRect {
                x: 0,
                y: 0,
                width: 1280,
                height: 800,
            },
            64 * 1024 * 1024,
        )
        .unwrap()
        .expect("session must restore");
    assert!(restored.was_crash_recovery);
    assert_eq!(restored.diff_tabs.len(), 1);
    assert_eq!(
        restored.diff_tabs[0].status,
        RestoredDiffTabStatus::MissingOrUnreadable
    );
    assert!(
        !missing_path.exists(),
        "Missing file in diff tab MUST NEVER be auto-created on restart"
    );

    // N-A1-04: Even though diff tab failed to restore, BOTH unsaved documents recover independently!
    let cands = rec.scan_recovery_candidates().unwrap();
    let sjis_latest = cands
        .iter()
        .filter(|c| {
            c.status == RecoveryCandidateStatus::Valid
                && c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("diff_doc_sjis")
        })
        .max_by_key(|c| c.meta.as_ref().map(|m| m.generation).unwrap_or(0))
        .expect("latest valid Shift_JIS recovery candidate");
    assert_eq!(sjis_latest.meta.as_ref().unwrap().generation, 2);
    assert_eq!(
        sjis_latest.meta.as_ref().unwrap().encoding,
        Encoding::ShiftJis
    );
    assert_eq!(
        sjis_latest.meta.as_ref().unwrap().line_ending,
        LineEnding::CrLf
    );
    assert_eq!(
        std::str::from_utf8(sjis_latest.recovered_content.as_ref().unwrap()).unwrap(),
        "最新世代Shift_JIS未保存\r\n2行目\r\n"
    );

    let bom_cand = cands
        .iter()
        .find(|c| {
            c.status == RecoveryCandidateStatus::Valid
                && c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("diff_doc_untitled_bom")
        })
        .expect("untitled UTF-8 BOM mixed-EOL recovery candidate");
    assert_eq!(bom_cand.meta.as_ref().unwrap().encoding, Encoding::Utf8Bom);
    assert!(bom_cand.meta.as_ref().unwrap().has_bom);
    assert_eq!(
        std::str::from_utf8(bom_cand.recovered_content.as_ref().unwrap()).unwrap(),
        "無題BOM混在1\r\n無題BOM混在2\n無題BOM混在3\r"
    );

    // Original disk file MUST be 100% untouched!
    assert_eq!(fs::read(&orig_sjis_path).unwrap(), orig_sjis_bytes);

    let _ = fs::remove_dir_all(&dir);
}
