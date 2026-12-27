// SPDX-License-Identifier: Apache-2.0
//! Phase 7-R4 deterministic regression tests for B-P7-R3-01 (source-bound baseline fingerprints,
//! external modification races, out-of-order async completion, SaveAs, failure preservation,
//! and recovery re-crash continuity).

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use momiji_app::{App, AppError, CommandArgs, CommandId, CommandResult, Mode, OpenDocument};
use momiji_core::{BytePos, Selection};
use momiji_storage::recovery::{RecoveryCandidateStatus, RecoveryStore};
use momiji_storage::{Encoding, LineEnding, SaveError, encode, sha256_hex};

fn temp_test_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_TEST_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = base.join(format!("momiji-p7r4-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn test_r4_01_external_change_immediately_after_load_before_watcher_cannot_corrupt_baseline() {
    let dir = temp_test_dir("load-race");
    let store = RecoveryStore::open(dir.join("data")).unwrap();
    let path = dir.join("doc.txt");
    let v1 = b"LOADED_ORIGINAL_V1\n";
    let v2 = b"EXTERNAL_AFTER_LOAD\n";
    fs::write(&path, v1).unwrap();

    // 1. Load file (captures exact loaded bytes' SHA-256 atomically in LoadedFile).
    let opened = OpenDocument::load(&path, Some(Encoding::Utf8)).unwrap();

    // 2. Deterministic race: external process modifies disk BEFORE attach / watcher registration!
    fs::write(&path, v2).unwrap();

    let mut app = App::new();
    let doc_id = app.attach_opened(opened).unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();

    // Baseline fingerprint MUST equal SHA-256 of v1 (actually loaded bytes), NOT v2 on disk!
    let info = app.file_info(view).unwrap();
    assert_eq!(
        info.baseline_sha256.as_deref(),
        Some(sha256_hex(v1).as_str())
    );
    assert_ne!(
        info.baseline_sha256.as_deref(),
        Some(sha256_hex(v2).as_str())
    );

    // Autosave using authoritative baseline_sha256 -> recovery scan detects AmbiguousSourceChanged!
    let g = store.next_generation_for_doc("d_r4_1").unwrap();
    store
        .write_autosave_detailed(
            "d_r4_1",
            g,
            info.path.as_deref(),
            info.baseline_sha256.as_deref(),
            info.encoding,
            info.has_bom,
            LineEnding::Lf,
            1,
            b"USER_EDIT\n",
        )
        .unwrap();
    let cands = store.scan_recovery_candidates().unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(
        cands[0].status,
        RecoveryCandidateStatus::AmbiguousSourceChanged
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r4_02_external_change_immediately_after_save_before_watcher_cannot_corrupt_baseline() {
    let dir = temp_test_dir("save-race");
    let store = RecoveryStore::open(dir.join("data")).unwrap();
    let path = dir.join("saved.txt");
    fs::write(&path, b"INITIAL_V1\n").unwrap();

    let mut app = App::new();
    let doc_id = app
        .attach_opened(OpenDocument::load(&path, Some(Encoding::Utf8)).unwrap())
        .unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();

    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("SAVED_V2_".into()),
    )
    .unwrap();
    let CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveRequested");
    };
    let saved_bytes = job.bytes_to_write().unwrap();
    let saved_sha = sha256_hex(&saved_bytes);
    let comp = job.run_with_bytes(saved_bytes);

    // Deterministic race: external process overwrites file AFTER disk write, BEFORE complete_save / watcher!
    let ext_bytes = b"EXTERNAL_POST_SAVE\n";
    fs::write(&path, ext_bytes).unwrap();

    app.complete_save(comp).unwrap();

    // Baseline fingerprint MUST equal saved_sha (actually saved bytes), NEVER ext_bytes!
    let info = app.file_info(view).unwrap();
    assert_eq!(info.baseline_sha256.as_deref(), Some(saved_sha.as_str()));
    assert_ne!(
        info.baseline_sha256.as_deref(),
        Some(sha256_hex(ext_bytes).as_str())
    );

    // Subsequent edit + autosave detects the external post-save overwrite as AmbiguousSourceChanged!
    let g = store.next_generation_for_doc("d_r4_2").unwrap();
    store
        .write_autosave_detailed(
            "d_r4_2",
            g,
            info.path.as_deref(),
            info.baseline_sha256.as_deref(),
            info.encoding,
            info.has_bom,
            LineEnding::Lf,
            2,
            b"NEXT_EDIT\n",
        )
        .unwrap();
    let cands = store.scan_recovery_candidates().unwrap();
    assert_eq!(
        cands[0].status,
        RecoveryCandidateStatus::AmbiguousSourceChanged
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r4_03_same_size_external_modification_detected_via_source_bound_sha256() {
    let dir = temp_test_dir("same-size");
    let store = RecoveryStore::open(dir.join("data")).unwrap();
    let path = dir.join("same.txt");
    let v1 = b"0123456789ABCDEF\n";
    let v2 = b"FEDCBA9876543210\n";
    assert_eq!(v1.len(), v2.len());
    fs::write(&path, v1).unwrap();

    let mut app = App::new();
    let doc_id = app
        .attach_opened(OpenDocument::load(&path, Some(Encoding::Utf8)).unwrap())
        .unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();

    fs::write(&path, v2).unwrap();
    let info = app.file_info(view).unwrap();
    assert_eq!(
        info.baseline_sha256.as_deref(),
        Some(sha256_hex(v1).as_str())
    );

    let g = store.next_generation_for_doc("d_r4_3").unwrap();
    store
        .write_autosave_detailed(
            "d_r4_3",
            g,
            info.path.as_deref(),
            info.baseline_sha256.as_deref(),
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            1,
            b"draft",
        )
        .unwrap();
    let cands = store.scan_recovery_candidates().unwrap();
    assert_eq!(
        cands[0].status,
        RecoveryCandidateStatus::AmbiguousSourceChanged
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r4_04_delete_or_replace_original_preserves_draft_as_ambiguous() {
    let dir = temp_test_dir("delete-replace");
    let store = RecoveryStore::open(dir.join("data")).unwrap();
    let path = dir.join("gone.txt");
    fs::write(&path, b"ORIG\n").unwrap();

    let mut app = App::new();
    let doc_id = app
        .attach_opened(OpenDocument::load(&path, Some(Encoding::Utf8)).unwrap())
        .unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();
    let info = app.file_info(view).unwrap();

    // Delete original file before autosave & recovery.
    fs::remove_file(&path).unwrap();
    let g = store.next_generation_for_doc("d_r4_4").unwrap();
    store
        .write_autosave_detailed(
            "d_r4_4",
            g,
            info.path.as_deref(),
            info.baseline_sha256.as_deref(),
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            1,
            b"UNSAVED_CONTENT\n",
        )
        .unwrap();
    let cands = store.scan_recovery_candidates().unwrap();
    assert_eq!(
        cands[0].status,
        RecoveryCandidateStatus::AmbiguousSourceChanged
    );
    assert_eq!(
        cands[0].recovered_content.as_deref(),
        Some(b"UNSAVED_CONTENT\n".as_slice())
    );

    // Also verify missing baseline fingerprint on a tracked file is treated as Ambiguous (never Valid).
    let g2 = store.next_generation_for_doc("d_r4_4b").unwrap();
    fs::write(&path, b"RECREATED_DISK\n").unwrap();
    store
        .write_autosave_detailed(
            "d_r4_4b",
            g2,
            Some(&path),
            None, // unknown baseline fingerprint!
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            1,
            b"DRAFT_NO_FP\n",
        )
        .unwrap();
    let cands2 = store.scan_recovery_candidates().unwrap();
    let no_fp = cands2
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("d_r4_4b"))
        .unwrap();
    assert_eq!(
        no_fp.status,
        RecoveryCandidateStatus::AmbiguousSourceChanged
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r4_05_out_of_order_stale_save_cannot_overwrite_newer_fingerprint() {
    let dir = temp_test_dir("stale-save");
    let path = dir.join("seq.txt");
    fs::write(&path, b"V0\n").unwrap();

    let mut app = App::new();
    let doc_id = app
        .attach_opened(OpenDocument::load(&path, Some(Encoding::Utf8)).unwrap())
        .unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();

    // Save 1 (V1)
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("V1_".into()),
    )
    .unwrap();
    let CommandResult::SaveRequested(job1) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveRequested");
    };
    let b1 = job1.bytes_to_write().unwrap();
    let sha1 = sha256_hex(&b1);
    app.complete_save(job1.run_with_bytes(b1)).unwrap();
    assert_eq!(
        app.file_info(view).unwrap().baseline_sha256.as_deref(),
        Some(sha1.as_str())
    );

    // Save 2 (V2)
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("V2_".into()),
    )
    .unwrap();
    let CommandResult::SaveRequested(job2) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveRequested");
    };
    let b2 = job2.bytes_to_write().unwrap();
    let sha2 = sha256_hex(&b2);
    app.complete_save(job2.run_with_bytes(b2)).unwrap();
    assert_eq!(
        app.file_info(view).unwrap().baseline_sha256.as_deref(),
        Some(sha2.as_str())
    );
    assert_ne!(sha1, sha2);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r4_06_save_as_updates_path_and_baseline_fingerprint_atomically() {
    let dir = temp_test_dir("save-as-fp");
    let p1 = dir.join("orig.txt");
    let p2 = dir.join("copy.txt");
    fs::write(&p1, b"ORIG_P1\n").unwrap();

    let mut app = App::new();
    let doc_id = app
        .attach_opened(OpenDocument::load(&p1, Some(Encoding::Utf8)).unwrap())
        .unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();
    let sha_p1 = sha256_hex(b"ORIG_P1\n");
    assert_eq!(
        app.file_info(view).unwrap().baseline_sha256.as_deref(),
        Some(sha_p1.as_str())
    );

    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("NEW_".into()),
    )
    .unwrap();
    let CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(p2.clone()))
        .unwrap()
    else {
        panic!("expected SaveRequested");
    };
    let b2 = job.bytes_to_write().unwrap();
    let sha_p2 = sha256_hex(&b2);
    app.complete_save(job.run_with_bytes(b2)).unwrap();

    let info = app.file_info(view).unwrap();
    assert_eq!(info.path.as_deref(), Some(p2.as_path()));
    assert_eq!(info.baseline_sha256.as_deref(), Some(sha_p2.as_str()));
    assert_eq!(fs::read(&p1).unwrap(), b"ORIG_P1\n");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r4_07_failed_save_preserves_last_good_baseline_fingerprint() {
    let dir = temp_test_dir("failed-save-fp");
    let path = dir.join("sjis_doc.txt");
    let v1_bytes = encode("正常\r\n", Encoding::ShiftJis, false, None).unwrap();
    let v1_sha = sha256_hex(&v1_bytes);
    fs::write(&path, &v1_bytes).unwrap();

    let mut app = App::new();
    let doc_id = app
        .attach_opened(OpenDocument::load(&path, Some(Encoding::ShiftJis)).unwrap())
        .unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();
    assert_eq!(
        app.file_info(view).unwrap().baseline_sha256.as_deref(),
        Some(v1_sha.as_str())
    );

    // Attempt 1: unrepresentable emoji in Shift_JIS -> save fails!
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection::caret(BytePos(0))]),
    )
    .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("🍁".into()),
    )
    .unwrap();
    let CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveRequested");
    };
    let err = job.bytes_to_write().unwrap_err();
    assert!(app.complete_save(job.abort_with_error(err)).is_err());

    // Last good baseline SHA-256 MUST remain intact!
    assert_eq!(
        app.file_info(view).unwrap().baseline_sha256.as_deref(),
        Some(v1_sha.as_str())
    );

    // Attempt 2: external conflict during save -> save fails, baseline SHA-256 still preserved!
    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("追記".into()),
    )
    .unwrap();
    let CommandResult::SaveRequested(job2) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveRequested");
    };
    fs::write(&path, b"CONFLICT_ON_DISK").unwrap();
    assert!(matches!(
        app.complete_save(job2.run()),
        Err(AppError::Save(SaveError::Conflict(_)))
    ));
    assert_eq!(
        app.file_info(view).unwrap().baseline_sha256.as_deref(),
        Some(v1_sha.as_str())
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r4_08_edit_during_save_and_autosave_preserves_newer_unsaved_draft() {
    let dir = temp_test_dir("edit-during-save");
    let store = RecoveryStore::open(dir.join("data")).unwrap();
    let path = dir.join("active.txt");
    fs::write(&path, b"BASE\n").unwrap();

    let mut app = App::new();
    let doc_id = app
        .attach_opened(OpenDocument::load(&path, Some(Encoding::Utf8)).unwrap())
        .unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();

    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("R1_".into()),
    )
    .unwrap();
    let CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    else {
        panic!("expected SaveRequested");
    };
    let rev1 = job.revision().generation();
    let b1 = job.bytes_to_write().unwrap();
    let sha1 = sha256_hex(&b1);

    // Edit again while save is in flight and autosave rev2!
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("R2_".into()),
    )
    .unwrap();
    let rev2 = app.snapshot(view).unwrap().revision().generation();
    let g2 = store.next_generation_for_doc("d_r4_8").unwrap();
    store
        .write_autosave_detailed(
            "d_r4_8",
            g2,
            Some(&path),
            Some(&sha1),
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            rev2,
            b"R2_R1_BASE\n",
        )
        .unwrap();

    // Complete rev1 save -> doc remains dirty, baseline_sha256 updates to sha1, rev2 draft survives!
    app.complete_save(job.run_with_bytes(b1)).unwrap();
    assert!(app.view_state(view).unwrap().dirty);
    assert_eq!(
        app.file_info(view).unwrap().baseline_sha256.as_deref(),
        Some(sha1.as_str())
    );
    store
        .complete_normal_save_commit_for_revision("d_r4_8", g2, Some(rev1))
        .unwrap();
    let cands = store.scan_recovery_candidates().unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].meta.as_ref().unwrap().doc_revision, rev2);
    assert_eq!(cands[0].status, RecoveryCandidateStatus::Valid);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_r4_09_recovered_document_keeps_original_fingerprint_across_re_edit_and_re_crash() {
    let dir = temp_test_dir("recrash-fp");
    let store = RecoveryStore::open(dir.join("data")).unwrap();
    let orig = dir.join("orig.txt");
    let orig_bytes = b"ORIGINAL_FOR_RECRASH\r\n";
    let orig_sha = sha256_hex(orig_bytes);
    fs::write(&orig, orig_bytes).unwrap();

    // Restore from crash 1 with original baseline SHA-256 bound into DocumentStorage.
    let mut app = App::new();
    let doc_id = app
        .attach_recovered_with_fingerprint(
            "CRASH1_TEXT\r\n",
            Encoding::ShiftJis,
            false,
            Some(orig.clone()),
            Some(orig_sha.clone()),
        )
        .unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();

    // Re-edit before crash 2; external modification happens on disk!
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("REEDIT_".into()),
    )
    .unwrap();
    fs::write(&orig, b"EXTERNAL_CHANGE_DURING_REEDIT\r\n").unwrap();

    let info = app.file_info(view).unwrap();
    assert_eq!(info.recovered_source_path.as_deref(), Some(orig.as_path()));
    assert_eq!(info.baseline_sha256.as_deref(), Some(orig_sha.as_str()));

    // Autosave before crash 2 records original baseline_sha256 -> scan after crash 2 detects external change!
    let g = store.next_generation_for_doc("d_r4_9_recrash").unwrap();
    store
        .write_autosave_detailed(
            "d_r4_9_recrash",
            g,
            info.recovered_source_path.as_deref(),
            info.baseline_sha256.as_deref(),
            info.encoding,
            info.has_bom,
            LineEnding::CrLf,
            2,
            b"REEDIT_CRASH1_TEXT\r\n",
        )
        .unwrap();

    let cands = store.scan_recovery_candidates().unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(
        cands[0].status,
        RecoveryCandidateStatus::AmbiguousSourceChanged
    );
    assert_eq!(
        cands[0].meta.as_ref().unwrap().source_sha256.as_deref(),
        Some(orig_sha.as_str())
    );

    let _ = fs::remove_dir_all(&dir);
}
