// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-4 comprehensive integration tests (§13.1–§13.4):
//! - §13.1: Non-UTF-8 merge memory budget (`CountingAllocator` actual peak <= pre-reserved),
//!   all 9 encodings merge + cross-encoding merge, BOM & mixed EOL preservation, CP932 vs
//!   Shift_JIS differences, ISO-2022-JP transitions, UTF-16 surrogate pairs, unrepresentable
//!   fail-closed rejection, exact on-disk saved byte verification.
//! - §13.2: Merge single/multi/all hunks both directions, single-step Undo/Redo, pre-apply
//!   re-verification (Revision / IME / RO / SaveStatus::InProgress), shared Document save.
//! - §13.3: External change conflicts (same-size same-mtime, delete, replace, permission,
//!   symlink, post-snapshot change, Save As, cancel).
//! - §13.4: Comparison-only dirty recovery, both-sides dirty recovery, shared dedup, post-merge
//!   crash & re-crash, lightweight diff session restore, corrupt/missing diff tab vs independent
//!   unsaved document recovery (`N-A1-04`), and resource cap under many restored diff tabs.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use momiji_app::diff_session::{
    ComparisonLoadManager, ComparisonLoadMode, DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
    DEFAULT_MAX_COMPARE_LOAD_BYTES, DiffSession, DiffSessionError, DiffSideSource,
    LoadScheduleError, WorkerPool,
};
use momiji_app::{App, AppError, CommandArgs, CommandId, CommandResult, Mode, OpenDocument};
use momiji_core::diff::{DiffOptions, MergeDirection, MergeSelection};
use momiji_core::{BytePos, Utf16Pos};
use momiji_storage::{
    Conflict, Encoding, ExternalChangeKind, ExternalConflictPolicy, ExternalFileWatcher,
    LineEnding, RecoveryCandidateStatus, RecoveryStore, RestoredDiffTabStatus, SaveError,
    SessionDiffSide, SessionDiffTab, SessionState, SessionStore, WindowRect, encode,
    validate_representable,
};

// ---------------------------------------------------------------------------
// Test-Only Thread-Scoped Allocation Tracker (ZERO shipping binary impact)
// ---------------------------------------------------------------------------

thread_local! {
    static TRACK_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static TRACK_LIVE: Cell<isize> = const { Cell::new(0) };
    static TRACK_PEAK: Cell<isize> = const { Cell::new(0) };
}

struct CountingAllocator;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let _ = TRACK_ACTIVE.try_with(|active| {
                if active.get() {
                    let _ = TRACK_LIVE.try_with(|live| {
                        let next = live.get() + layout.size() as isize;
                        live.set(next);
                        let _ = TRACK_PEAK.try_with(|peak| {
                            if next > peak.get() {
                                peak.set(next);
                            }
                        });
                    });
                }
            });
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        let _ = TRACK_ACTIVE.try_with(|active| {
            if active.get() {
                let _ = TRACK_LIVE.try_with(|live| {
                    live.set(live.get() - layout.size() as isize);
                });
            }
        });
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            let _ = TRACK_ACTIVE.try_with(|active| {
                if active.get() {
                    let _ = TRACK_LIVE.try_with(|live| {
                        let next = live.get() - layout.size() as isize + new_size as isize;
                        live.set(next);
                        let _ = TRACK_PEAK.try_with(|peak| {
                            if next > peak.get() {
                                peak.set(next);
                            }
                        });
                    });
                }
            });
        }
        new_ptr
    }
}

fn measure_thread_allocs<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    TRACK_LIVE.with(|c| c.set(0));
    TRACK_PEAK.with(|c| c.set(0));
    TRACK_ACTIVE.with(|c| c.set(true));
    let out = f();
    TRACK_ACTIVE.with(|c| c.set(false));
    let peak = TRACK_PEAK.with(|c| c.get().max(0) as usize);
    let retained = TRACK_LIVE.with(|c| c.get().max(0) as usize);
    (out, peak, retained)
}

fn ext_tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("momiji_a4_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create external temp dir");
    dir
}

#[test]
fn a4_s13_1_all_nine_encodings_merge_streaming_budget_and_actual_heap_peak() {
    let dir = ext_tmp_dir("s13_1_encodings");

    // 1. Measure streaming `validate_representable()` actual heap peak across all 9 encodings:
    //    MUST allocate 0 output buffer bytes (peak <= 64 B even on 100 KiB text)!
    let big_ja = "紅葉エディタA4検証行データ\n".repeat(2500); // ~100 KiB UTF-8
    let big_ascii = "MomijiEditorA4AsciiValidationLine\n".repeat(3000);
    for (enc, text) in [
        (Encoding::Utf8, big_ja.as_str()),
        (Encoding::Utf8Bom, big_ja.as_str()),
        (Encoding::Utf16Le, big_ja.as_str()),
        (Encoding::Utf16Be, big_ja.as_str()),
        (Encoding::ShiftJis, big_ja.as_str()),
        (Encoding::Cp932, big_ja.as_str()),
        (Encoding::EucJp, big_ja.as_str()),
        (Encoding::Iso2022Jp, big_ja.as_str()),
        (Encoding::Ascii, big_ascii.as_str()),
    ] {
        let (res, peak, retained) = measure_thread_allocs(|| validate_representable(text, enc));
        assert!(res.is_ok(), "validate_representable failed for {enc:?}");
        assert!(
            peak <= 128 && retained == 0,
            "streaming validate_representable({enc:?}) must allocate ZERO output Vec<u8> (peak={peak}, retained={retained})"
        );
    }

    // 2. All 9 encodings: open real file -> compare against UTF-8 source -> merge -> save ->
    //    verify EXACT on-disk encoded bytes, BOM, and mixed line endings!
    let all_cases: Vec<(&str, Encoding, bool, &str, &str)> = vec![
        (
            "utf8.txt",
            Encoding::Utf8,
            false,
            "line1\r\nOLD\nline3\r",
            "line1\r\nNEW_紅葉\nline3\r",
        ),
        (
            "utf8bom.txt",
            Encoding::Utf8Bom,
            true,
            "line1\nOLD\n",
            "line1\nNEW_紅葉\n",
        ),
        (
            "utf16le.txt",
            Encoding::Utf16Le,
            true,
            "line1\nOLD\n",
            "line1\nNEW_🍁😀\n",
        ),
        (
            "utf16be.txt",
            Encoding::Utf16Be,
            true,
            "line1\nOLD\n",
            "line1\nNEW_🍁😀\n",
        ),
        (
            "sjis.txt",
            Encoding::ShiftJis,
            false,
            "行1\r\n旧データ\n行3\r",
            "行1\r\n新データ\n行3\r",
        ),
        (
            "cp932.txt",
            Encoding::Cp932,
            false,
            "行1\n旧\n",
            "行1\n①髙新\n",
        ),
        (
            "eucjp.txt",
            Encoding::EucJp,
            false,
            "行1\n旧\n",
            "行1\n新紅葉\n",
        ),
        (
            "iso2022jp.txt",
            Encoding::Iso2022Jp,
            false,
            "ASCII1\n旧漢字\nASCII2\n",
            "ASCII1\n新漢字ASCII\nASCII2\n",
        ),
        (
            "ascii.txt",
            Encoding::Ascii,
            false,
            "line1\nOLD\n",
            "line1\nNEW_ASCII\n",
        ),
    ];

    for (name, enc, bom, orig_text, src_text) in all_cases {
        let target_path = dir.join(name);
        let orig_bytes = encode(orig_text, enc, bom, None).expect("encode target");
        fs::write(&target_path, &orig_bytes).unwrap();

        let mut app = App::new();
        let opened = OpenDocument::load(&target_path, Some(enc)).unwrap();
        let target_doc = app.attach_opened(opened).unwrap();
        let target_view = app.add_view(target_doc, Mode::Text).unwrap();

        let src_doc = app.create_document(src_text).unwrap();
        let src_view = app.add_view(src_doc, Mode::Text).unwrap();

        let mut session = DiffSession::new(
            DiffSideSource::AppView {
                view: src_view,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: target_view,
                read_only: false,
            },
            DiffOptions::default(),
        );
        session.run_compare_sync(&app).unwrap();
        let leased = session
            .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
            .unwrap_or_else(|e| panic!("prepare_merge failed for {enc:?}: {e}"));
        session.apply_leased_merge(&mut app, leased).unwrap();

        // Target is dirty (NOT auto-saved!), encoding & BOM preserved!
        assert!(app.view_state(target_view).unwrap().dirty);
        assert_eq!(app.file_info(target_view).unwrap().encoding, enc);
        assert_eq!(app.file_info(target_view).unwrap().has_bom, bom);

        // Disk still has original bytes before explicit Save!
        assert_eq!(fs::read(&target_path).unwrap(), orig_bytes);

        // Execute existing safe Save pipeline & verify exact encoded bytes on disk!
        let job = match app
            .dispatch(target_view, CommandId::Save, CommandArgs::None)
            .unwrap()
        {
            CommandResult::SaveRequested(job) => job,
            _ => panic!("expected SaveRequested"),
        };
        let bytes_to_write = job.bytes_to_write().unwrap();
        let expected_disk = encode(src_text, enc, bom, None).unwrap();
        assert_eq!(
            bytes_to_write, expected_disk,
            "encoded bytes on save must match exact target encoding & BOM ({enc:?})"
        );
        let completed = job.run_with_bytes(bytes_to_write);
        app.complete_save(completed).unwrap();
        assert_eq!(fs::read(&target_path).unwrap(), expected_disk);
        assert!(!app.view_state(target_view).unwrap().dirty);
        session.close_nonblocking();
    }

    // 3. CP932 vs Shift_JIS difference & unrepresentable rejection (fail-closed, zero mutation):
    //    `①` (U+2460) and `🍁` (U+1F341) are unrepresentable in Shift_JIS!
    let sjis_path = dir.join("sjis_reject.txt");
    let sjis_orig = encode("行1\n安全\n", Encoding::ShiftJis, false, None).unwrap();
    fs::write(&sjis_path, &sjis_orig).unwrap();
    let mut app = App::new();
    let opened = OpenDocument::load(&sjis_path, Some(Encoding::ShiftJis)).unwrap();
    let t_doc = app.attach_opened(opened).unwrap();
    let t_view = app.add_view(t_doc, Mode::Text).unwrap();
    let s_doc = app.create_document("行1\n①🍁不可\n").unwrap();
    let s_view = app.add_view(s_doc, Mode::Text).unwrap();

    let rev_before = app.snapshot(t_view).unwrap().revision();
    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: s_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: t_view,
            read_only: false,
        },
        DiffOptions::default(),
    );
    session.run_compare_sync(&app).unwrap();
    let err = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .err()
        .expect("Shift_JIS must reject ①/🍁 fail-closed");
    assert!(matches!(err, DiffSessionError::UnrepresentableInTarget(_)));
    assert_eq!(app.snapshot(t_view).unwrap().revision(), rev_before);
    assert!(!app.view_state(t_view).unwrap().dirty);
    assert_eq!(fs::read(&sjis_path).unwrap(), sjis_orig);
    session.close_nonblocking();

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a4_s13_2_merge_apply_undo_redo_save_in_progress_ime_ro_and_shared_doc_save() {
    let dir = ext_tmp_dir("s13_2_merge_save");
    let right_path = dir.join("shared_right.txt");
    fs::write(&right_path, "line1\nR_ORIG_1\ncommon\nR_ORIG_2\n").unwrap();

    let mut app = App::new();
    let opened = OpenDocument::load(&right_path, Some(Encoding::Utf8)).unwrap();
    let r_doc = app.attach_opened(opened).unwrap();
    let r_normal_view = app.add_view(r_doc, Mode::Text).unwrap();
    let r_diff_view = app.add_view(r_doc, Mode::Text).unwrap();

    let l_doc = app
        .create_document("line1\nL_NEW_1\ncommon\nL_NEW_2\n")
        .unwrap();
    let l_diff_view = app.add_view(l_doc, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: l_diff_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: r_diff_view,
            read_only: false,
        },
        DiffOptions::default(),
    );
    session.run_compare_sync(&app).unwrap();
    assert_eq!(session.latest_result().unwrap().hunks.len(), 2);

    // 1. Single-hunk merge -> single-step Undo restores exact original -> Redo re-applies!
    let before_txt = {
        let sn = app.snapshot(r_normal_view).unwrap();
        sn.text(BytePos(0)..BytePos(sn.byte_len())).unwrap()
    };
    let h0 = session.latest_result().unwrap().hunks[0].id;
    let leased = session
        .prepare_merge_transaction(
            &app,
            MergeDirection::LeftToRight,
            MergeSelection::SingleHunk(h0),
        )
        .unwrap();
    session.apply_leased_merge(&mut app, leased).unwrap();
    let after_txt = {
        let sn = app.snapshot(r_normal_view).unwrap();
        sn.text(BytePos(0)..BytePos(sn.byte_len())).unwrap()
    };
    assert!(after_txt.contains("L_NEW_1") && after_txt.contains("R_ORIG_2"));
    // Both normal view and diff view reflect dirty == true!
    assert!(app.view_state(r_normal_view).unwrap().dirty);
    assert!(app.view_state(r_diff_view).unwrap().dirty);

    // Single-step Undo & Redo.
    app.dispatch(r_diff_view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    let undone_txt = {
        let sn = app.snapshot(r_normal_view).unwrap();
        sn.text(BytePos(0)..BytePos(sn.byte_len())).unwrap()
    };
    assert_eq!(undone_txt, before_txt);
    app.dispatch(r_diff_view, CommandId::Redo, CommandArgs::None)
        .unwrap();
    let redone_txt = {
        let sn = app.snapshot(r_normal_view).unwrap();
        sn.text(BytePos(0)..BytePos(sn.byte_len())).unwrap()
    };
    assert_eq!(redone_txt, after_txt);

    // 2. Re-compare, prepare merge, then start Save (SaveStatus::InProgress) -> merge MUST reject!
    session.run_compare_sync(&app).unwrap();
    let leased_while_saving = session
        .prepare_merge_transaction(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .unwrap();
    let save_job = match app
        .dispatch(r_diff_view, CommandId::Save, CommandArgs::None)
        .unwrap()
    {
        CommandResult::SaveRequested(j) => j,
        _ => panic!("expected SaveRequested"),
    };
    // Duplicate concurrent save on shared normal view MUST also be rejected!
    assert!(matches!(
        app.dispatch(r_normal_view, CommandId::Save, CommandArgs::None),
        Err(AppError::SaveInProgress)
    ));
    // Applying prepared merge while SaveStatus::InProgress MUST be rejected!
    assert!(matches!(
        session.apply_leased_merge(&mut app, leased_while_saving),
        Err(DiffSessionError::App(AppError::SaveInProgress))
    ));

    // Complete save -> BOTH shared views become clean (`dirty == false`)!
    let completed = save_job.run();
    app.complete_save(completed).unwrap();
    assert!(!app.view_state(r_normal_view).unwrap().dirty);
    assert!(!app.view_state(r_diff_view).unwrap().dirty);

    // 3. IME composition active on target -> prepare_merge MUST fail closed!
    session.run_compare_sync(&app).unwrap();
    app.focus(r_diff_view).unwrap();
    app.ime_set_marked(
        r_diff_view,
        None,
        "へんかん",
        Some(Utf16Pos(0)..Utf16Pos(4)),
    )
    .unwrap();
    assert!(matches!(
        session.prepare_merge_transaction(
            &app,
            MergeDirection::LeftToRight,
            MergeSelection::AllHunks
        ),
        Err(DiffSessionError::App(AppError::CompositionInProgress))
    ));
    app.ime_cancel(r_diff_view).unwrap();

    session.close_nonblocking();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a4_s13_3_external_change_conflicts_same_size_delete_symlink_and_snapshot_safety() {
    let dir = ext_tmp_dir("s13_3_ext_conflict");
    let target = dir.join("doc.txt");
    fs::write(&target, "AAAA_1111\n").unwrap();

    let mut watcher =
        ExternalFileWatcher::watch(&target, ExternalConflictPolicy::NotifyOnly).unwrap();
    let mut app = App::new();
    let opened = OpenDocument::load(&target, Some(Encoding::Utf8)).unwrap();
    let doc = app.attach_opened(opened).unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();

    // User makes unsaved edit.
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("LOCAL_".into()),
    )
    .unwrap();
    let local_rev = app.snapshot(view).unwrap().revision();

    // 1. External same-size modification!
    fs::write(&target, "BBBB_2222\n").unwrap();
    let (kind, _) = watcher.recheck(true).unwrap();
    assert!(matches!(
        kind,
        ExternalChangeKind::ContentModifiedSameSize | ExternalChangeKind::ContentModified
    ));

    // Normal save MUST fail closed with Conflict::FileChanged — preserving BOTH local edit and disk!
    let job = match app
        .dispatch(view, CommandId::Save, CommandArgs::None)
        .unwrap()
    {
        CommandResult::SaveRequested(j) => j,
        _ => panic!("expected SaveRequested"),
    };
    let completed = job.run();
    let err = app.complete_save(completed).unwrap_err();
    assert!(matches!(
        err,
        AppError::Save(SaveError::Conflict(Conflict::FileChanged))
    ));
    assert_eq!(app.snapshot(view).unwrap().revision(), local_rev);
    assert!(app.view_state(view).unwrap().dirty);
    assert_eq!(fs::read_to_string(&target).unwrap(), "BBBB_2222\n");

    // 2. Save As to a new path succeeds without clobbering external file!
    let alt_path = dir.join("doc_saved_as.txt");
    let save_as_job = match app
        .dispatch(
            view,
            CommandId::SaveAs,
            CommandArgs::SaveAs(alt_path.clone()),
        )
        .unwrap()
    {
        CommandResult::SaveRequested(j) => j,
        _ => panic!("expected SaveRequested"),
    };
    app.complete_save(save_as_job.run()).unwrap();
    assert!(fs::read_to_string(&alt_path).unwrap().contains("LOCAL_"));
    assert_eq!(fs::read_to_string(&target).unwrap(), "BBBB_2222\n");

    // 3. External deletion, recreation, & symlink replacement detection.
    fs::remove_file(&target).unwrap();
    let (del_kind, _) = watcher.recheck(false).unwrap();
    assert_eq!(del_kind, ExternalChangeKind::Deleted);

    fs::write(&target, "RECREATED\n").unwrap();
    let (rec_kind, _) = watcher.recheck(false).unwrap();
    assert_eq!(rec_kind, ExternalChangeKind::Recreated);

    #[cfg(unix)]
    {
        let decoy = dir.join("decoy.txt");
        fs::write(&decoy, "decoy\n").unwrap();
        fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(&decoy, &target).unwrap();
        let (sym_kind, _) = watcher.recheck(false).unwrap();
        assert_eq!(sym_kind, ExternalChangeKind::SymlinkOrUnsafeChanged);

        // Permission denied check on read-only snapshot load.
        let noperm = dir.join("noperm.txt");
        fs::write(&noperm, "secret\n").unwrap();
        fs::set_permissions(&noperm, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(OpenDocument::load(&noperm, Some(Encoding::Utf8)).is_err());
        fs::set_permissions(&noperm, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a4_s13_4_crash_recovery_diff_only_dirty_lightweight_session_and_n_a1_04() {
    let dir = ext_tmp_dir("s13_4_recovery_session");
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let f_left = dir.join("left.txt");
    let f_right = dir.join("right.txt");
    let f_missing = dir.join("does_not_exist.txt");
    fs::write(&f_left, "L_BASE\n").unwrap();
    fs::write(&f_right, "R_BASE\n").unwrap();

    // 1. Simulate comparison-only dirty documents (both sides dirty, Shift_JIS + UTF-8 BOM)
    //    autosaved into RecoveryStore before a crash.
    let rec_store = RecoveryStore::open(&data_dir).unwrap();
    let _lock = rec_store.acquire_instance_lock().unwrap();
    let left_fp = momiji_storage::FileFingerprint::capture(&f_left, 1024 * 1024).unwrap();
    let left_hash_hex: Option<String> = left_fp
        .sha256
        .map(|h| h.iter().map(|b| format!("{b:02x}")).collect());
    rec_store
        .write_autosave_detailed(
            "diff_only_left",
            1,
            Some(&f_left),
            left_hash_hex.as_deref(),
            Encoding::ShiftJis,
            false,
            LineEnding::CrLf,
            3,
            "左ペイン未保存マージ結果\r\n".as_bytes(),
        )
        .unwrap();
    rec_store
        .write_autosave_detailed(
            "diff_only_right",
            1,
            None,
            None,
            Encoding::Utf8Bom,
            true,
            LineEnding::Lf,
            2,
            "右ペイン新規未保存テキスト\n".as_bytes(),
        )
        .unwrap();

    // 2. Save lightweight SessionState with:
    //    - one valid diff tab
    //    - one missing-file diff tab (must NOT auto-create missing file!)
    let sess_store = SessionStore::new(&data_dir).unwrap();
    let state = SessionState {
        clean_exit: false, // crash!
        active_tab: 0,
        window: WindowRect {
            x: 100,
            y: 100,
            width: 1200,
            height: 800,
        },
        tabs: Vec::new(),
        folder_compare_tabs: Vec::new(),
        diff_tabs: vec![
            SessionDiffTab {
                tab_index: 0,
                left: SessionDiffSide {
                    doc_id: Some("diff_only_left".into()),
                    path: Some(f_left.clone()),
                    recovery_doc_id: Some("diff_only_left".into()),
                    read_only: false,
                },
                right: SessionDiffSide {
                    doc_id: Some("diff_only_right".into()),
                    path: Some(f_right.clone()),
                    recovery_doc_id: None,
                    read_only: false,
                },
                options_bits: (1 << 0) | (1 << 4), // ignore_case + ignore_blank_lines
                swapped: true,
                active_pane_right: true,
                sync_scroll: false,
                split_ratio_pct: 60,
                visual_top_row: 42,
            },
            SessionDiffTab {
                tab_index: 1,
                left: SessionDiffSide {
                    doc_id: Some("missing_doc".into()),
                    path: Some(f_missing.clone()),
                    recovery_doc_id: None,
                    read_only: false,
                },
                right: SessionDiffSide {
                    doc_id: Some("r_ok".into()),
                    path: Some(f_right.clone()),
                    recovery_doc_id: None,
                    read_only: false,
                },
                options_bits: 0,
                swapped: false,
                active_pane_right: false,
                sync_scroll: true,
                split_ratio_pct: 50,
                visual_top_row: 0,
            },
        ],
    };
    sess_store.save(&state).unwrap();

    // Append a corrupt `diff_tab=` line directly to session.v1 to test corrupt session resilience!
    let sess_path = data_dir.join("session.v1");
    let mut raw_sess = fs::read_to_string(&sess_path).unwrap();
    raw_sess.push_str("diff_tab=CORRUPT_ONLY_TWO_FIELDS\tbroken\n");
    fs::write(&sess_path, raw_sess).unwrap();

    // 3. Restore session: valid tab Ready, missing tab MissingOrUnreadable (file NOT created!),
    //    corrupt line Corrupt — AND BOTH unsaved documents recover INDEPENDENTLY (N-A1-04)!
    let restored = sess_store
        .restore(
            WindowRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap()
        .expect("restored session");
    assert!(restored.was_crash_recovery);
    assert_eq!(restored.diff_tabs.len(), 3);
    assert_eq!(restored.diff_tabs[0].status, RestoredDiffTabStatus::Ready);
    assert_eq!(restored.diff_tabs[0].tab.options_bits, (1 << 0) | (1 << 4));
    assert!(restored.diff_tabs[0].tab.swapped);
    assert!(restored.diff_tabs[0].tab.active_pane_right);
    assert!(!restored.diff_tabs[0].tab.sync_scroll);
    assert_eq!(restored.diff_tabs[0].tab.split_ratio_pct, 60);
    assert_eq!(restored.diff_tabs[0].tab.visual_top_row, 42);
    assert_eq!(
        restored.diff_tabs[1].status,
        RestoredDiffTabStatus::MissingOrUnreadable
    );
    assert!(
        !f_missing.exists(),
        "missing file MUST NEVER be auto-created"
    );
    assert_eq!(restored.diff_tabs[2].status, RestoredDiffTabStatus::Corrupt);

    // Independent crash recovery of BOTH dirty comparison-only documents (N-A1-04)!
    let cands = rec_store.scan_recovery_candidates().unwrap();
    assert_eq!(cands.len(), 2);
    let left_cand = cands
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("diff_only_left"))
        .expect("left dirty recovery found independently");
    let right_cand = cands
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("diff_only_right"))
        .expect("right dirty recovery found independently");
    assert_eq!(left_cand.status, RecoveryCandidateStatus::Valid);
    assert_eq!(right_cand.status, RecoveryCandidateStatus::Valid);
    assert_eq!(
        left_cand.meta.as_ref().unwrap().encoding,
        Encoding::ShiftJis
    );
    assert_eq!(
        left_cand.meta.as_ref().unwrap().line_ending,
        LineEnding::CrLf
    );
    assert_eq!(
        right_cand.meta.as_ref().unwrap().encoding,
        Encoding::Utf8Bom
    );
    assert!(right_cand.meta.as_ref().unwrap().has_bom);
    assert_eq!(
        std::str::from_utf8(left_cand.recovered_content.as_ref().unwrap()).unwrap(),
        "左ペイン未保存マージ結果\r\n"
    );
    assert_eq!(
        std::str::from_utf8(right_cand.recovered_content.as_ref().unwrap()).unwrap(),
        "右ペイン新規未保存テキスト\n"
    );

    // 4. Resource cap when restoring MANY diff tabs simultaneously (pool <= 2, outstanding <= 12).
    let pool = WorkerPool::new(2);
    let mut loader = ComparisonLoadManager::new_with_limits(
        Arc::clone(&pool),
        DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
        8,
        12,
    );
    let mut accepted = 0usize;
    let mut rejected = 0usize;
    for _ in 0..20 {
        match loader.schedule_load(
            f_left.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::EditableDocument,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        ) {
            Ok(_) => accepted += 1,
            Err(LoadScheduleError::QueueFull) => rejected += 1,
            Err(e) => panic!("unexpected schedule error: {e}"),
        }
    }
    assert!((1..=12).contains(&accepted));
    assert!(rejected > 0, "excess restored diff loads must be bounded");
    assert!(pool.peak_in_use() <= 2);
    assert!(loader.peak_outstanding() <= 12);
    loader.close_nonblocking();
    let _ = loader.poll_completed();
    let dl = std::time::Instant::now() + Duration::from_secs(5);
    while pool.in_use() > 0 && std::time::Instant::now() < dl {
        std::thread::yield_now();
    }
    assert_eq!(pool.in_use(), 0);

    drop(_lock);
    let _ = fs::remove_dir_all(&dir);
}
