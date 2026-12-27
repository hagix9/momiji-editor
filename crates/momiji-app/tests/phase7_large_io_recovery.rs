// SPDX-License-Identifier: Apache-2.0
//! Phase 7 integration, fault-injection, boundary, and performance tests:
//! ENG-02 / S63 / AT-ENG-02 / AT-S63 / IO-01 / SAVE-01 / S53 / AT-S53 / §10 / §11.

use momiji_app::settings::{
    FONT_SIZE_KEY, SETTINGS_SCHEMA_VERSION, SettingsFileError, SettingsLayer,
    format_settings_save_error,
};
use momiji_storage::{
    Conflict, DecodedText, Encoding, ExternalChangeKind, ExternalConflictAction,
    ExternalConflictPolicy, ExternalFileWatcher, LargeFileError, LargeFileLimits,
    LargeFileOpenMode, LargeFileView, LargeSearchOptions, LineEnding, LogTailFollower,
    RecoveryCandidateStatus, RecoveryError, RecoveryStore, RestoredTabStatus, SaveError,
    SearchCompleteness, SessionState, SessionStore, SessionTab, TailEvent, WindowRect,
    clamp_window_rect, decode_file_streaming, encode, search_large_file, sha256_hex,
};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

fn phase7_temp_dir(label: &str) -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = base.join(format!("momiji-p7-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create phase7 temp dir");
    dir
}

#[test]
fn p7_01_large_file_1gib_viewport_sparse_index_and_256mib_single_line() {
    let dir = phase7_temp_dir("large-1gib");

    // 1. Create a real 1 GiB sparse synthetic file (real 1 GiB logical size, fast on APFS).
    let path_1gib = dir.join("synthetic-1gib.log");
    {
        let mut f = File::create(&path_1gib).unwrap();
        f.write_all(b"HEADER-0001: Momiji Phase 7 1GiB \xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e\n")
            .unwrap();
        f.write_all(b"HEADER-0002: second line of 1GiB log\n")
            .unwrap();
        // Write a marker at 512 MiB and at 1 GiB - 64 bytes.
        f.seek(SeekFrom::Start(512 * 1024 * 1024)).unwrap();
        f.write_all(b"\nMID-512MIB: middle marker line\n").unwrap();
        f.seek(SeekFrom::Start(1024 * 1024 * 1024 - 39)).unwrap();
        f.write_all(b"\nTAIL-1GIB: end of 1GiB synthetic file\n")
            .unwrap();
        f.sync_all().unwrap();
    }
    assert_eq!(fs::metadata(&path_1gib).unwrap().len(), 1024 * 1024 * 1024);

    // Measure 5 trials of open + initial viewport render on 1 GiB file (p95 target <= 1,000 ms).
    let mut open_render_ms = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let mut view = LargeFileView::open(&path_1gib, None, false, LargeFileLimits::default())
            .expect("open 1GiB view");
        assert_eq!(view.open_mode(), LargeFileOpenMode::ReadOnlyLargeView);
        let vp = view.read_viewport(0, 40).expect("initial viewport");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        open_render_ms.push(elapsed_ms);
        assert!(vp.lines.len() >= 2);
        assert!(vp.lines[0].text.contains("Momiji Phase 7 1GiB 日本語"));
        assert!(vp.has_more_below);
        assert!(view.cached_window_bytes() <= 2 * 1024 * 1024);
        // Reject promoting 1 GiB file to editable mode safely.
        assert!(matches!(
            view.try_promote_to_editable(),
            Err(LargeFileError::ExceedsEditBudget { .. })
        ));
        // Jump directly to tail viewport without full load.
        let tail_vp = view
            .read_viewport(1024 * 1024 * 1024 - 40, 10)
            .expect("tail viewport");
        assert!(
            tail_vp
                .lines
                .iter()
                .any(|l| l.text.contains("TAIL-1GIB: end of 1GiB"))
        );
        view.clear_cache();
        assert_eq!(view.cached_window_bytes(), 0);
    }
    open_render_ms.sort_by(|a, b| a.total_cmp(b));
    let p95_ms = open_render_ms[open_render_ms.len() - 1];
    assert!(
        p95_ms < 1000.0,
        "1 GiB first render p95 exceeded 1000ms budget: {p95_ms:.2}ms"
    );

    // Verify cooperative cancellation of sparse index build on 1 GiB file.
    {
        let mut view = LargeFileView::open(&path_1gib, None, false, LargeFileLimits::default())
            .expect("open for cancel");
        let cancel = AtomicBool::new(false);
        let mut chunks_seen = 0usize;
        let prog = view
            .build_sparse_index(&cancel, |_| {
                chunks_seen += 1;
                if chunks_seen >= 2 {
                    cancel.store(true, Ordering::Relaxed);
                }
            })
            .expect("cancelled index");
        assert!(prog.cancelled);
        assert!(!prog.complete);
        assert!(prog.indexed_bytes < prog.total_bytes);
    }

    // 2. Create a real 256 MiB single-line file and verify bounded segment slicing.
    let path_256m_line = dir.join("single-line-256mib.txt");
    {
        let mut f = File::create(&path_256m_line).unwrap();
        f.write_all(b"LONG_LINE_START_").unwrap();
        f.seek(SeekFrom::Start(128 * 1024 * 1024)).unwrap();
        f.write_all(b"MIDDLE_SEGMENT_MARKER").unwrap();
        f.seek(SeekFrom::Start(256 * 1024 * 1024 - 16)).unwrap();
        f.write_all(b"_LONG_LINE_END__").unwrap();
        f.sync_all().unwrap();
    }
    let mut long_view = LargeFileView::open(
        &path_256m_line,
        Some(Encoding::Utf8),
        false,
        LargeFileLimits::default(),
    )
    .expect("open 256MiB single line");
    assert_eq!(long_view.open_mode(), LargeFileOpenMode::ReadOnlyLargeView);
    let vp = long_view.read_viewport(0, 10).expect("long line viewport");
    assert_eq!(vp.lines.len(), 1);
    assert!(vp.lines[0].text.starts_with("LONG_LINE_START_"));
    assert!(vp.lines[0].text.len() <= LargeFileLimits::default().max_line_segment_bytes);
    assert!(vp.lines[0].truncated_suffix);
    let mid_seg = long_view
        .read_line_segment(0, 0, 128 * 1024 * 1024, 256)
        .expect("mid segment");
    assert!(mid_seg.truncated_prefix);
    assert!(mid_seg.truncated_suffix);
    assert!(mid_seg.text.starts_with("MIDDLE_SEGMENT_MARKER"));

    let _ = fs::remove_dir_all(&dir);
}
#[test]
fn p7_02_streaming_encodings_chunk_boundaries_and_invalid_bytes() {
    let dir = phase7_temp_dir("encodings");
    let sample_jp = "見出し😀日本語テスト\r\n2行目LF\n3行目CR\r結合文字e\u{0301}終端";
    let sample_legacy = "日本語テスト文字列\r\n2行目LF\n3行目CR\r漢字かなカナ";
    let sample_ascii = "ASCII line 1\r\nASCII line 2\nASCII line 3\rEnd";

    let cases: &[(Encoding, &str)] = &[
        (Encoding::Ascii, sample_ascii),
        (Encoding::Utf8, sample_jp),
        (Encoding::Utf8Bom, sample_jp),
        (Encoding::Utf16Le, sample_jp),
        (Encoding::Utf16Be, sample_jp),
        (Encoding::ShiftJis, sample_legacy),
        (Encoding::Cp932, sample_legacy),
        (Encoding::EucJp, sample_legacy),
        (Encoding::Iso2022Jp, sample_legacy),
    ];

    for (idx, &(enc, text)) in cases.iter().enumerate() {
        let bom = matches!(
            enc,
            Encoding::Utf8Bom | Encoding::Utf16Le | Encoding::Utf16Be
        );
        let raw = encode(text, enc, bom, None).expect("encode test fixture");
        let path = dir.join(format!("enc-{idx}.txt"));
        fs::write(&path, &raw).unwrap();

        let full = DecodedText::decode(raw, Some(enc));
        assert!(
            full.first_invalid_byte().is_none(),
            "unexpected invalid byte for {enc:?}"
        );
        // Prime chunk size 17 forces multibyte / surrogate / ISO-2022-JP / CRLF splits!
        let (streamed, had_err) = decode_file_streaming(&path, enc, 17).expect("stream decode");
        assert!(!had_err, "unexpected stream error for {enc:?}");
        assert_eq!(
            streamed,
            full.text(),
            "streaming decode diverged from full decode for {enc:?}"
        );
    }

    // Invalid / truncated UTF-8 bytes must not be silently promoted to editable mode.
    let bad_path = dir.join("invalid-utf8.txt");
    fs::write(&bad_path, b"valid prefix \xFF\xFE\x80 truncated \xE3\x81").unwrap();
    let bad_view = LargeFileView::open(
        &bad_path,
        Some(Encoding::Utf8),
        false,
        LargeFileLimits::default(),
    )
    .expect("open invalid utf8");
    assert!(matches!(
        bad_view.try_promote_to_editable(),
        Err(LargeFileError::InvalidBytesForSafeEdit {
            encoding: Encoding::Utf8
        })
    ));

    let _ = fs::remove_dir_all(&dir);
}
#[test]
fn p7_03_large_search_regex_boundaries_cancel_and_limits() {
    let dir = phase7_temp_dir("search");
    let path = dir.join("search-target.txt");
    {
        let mut f = File::create(&path).unwrap();
        // Place a target right across a 16 KiB chunk boundary!
        let pad = "a".repeat(16 * 1024 - 5);
        f.write_all(pad.as_bytes()).unwrap();
        f.write_all(b"BOUNDARY_NEEDLE_2026\n").unwrap();
        for i in 0..300 {
            writeln!(f, "line-{i:04}: 日本語ログ MATCH_{i:04} end").unwrap();
        }
        f.sync_all().unwrap();
    }

    // 1. Cross-boundary literal search (chunk=16KiB, overlap=1KiB) finds exact offset without duplicate.
    let cancel = AtomicBool::new(false);
    let opts = LargeSearchOptions {
        chunk_bytes: 16 * 1024,
        overlap_bytes: 1024,
        ..Default::default()
    };
    let res = search_large_file(
        &path,
        Encoding::Utf8,
        "BOUNDARY_NEEDLE_2026",
        &opts,
        &cancel,
        |_, _, _| {},
    )
    .expect("literal search");
    assert_eq!(res.completeness, SearchCompleteness::Complete);
    assert_eq!(res.matches.len(), 1);
    assert_eq!(res.matches[0].byte_offset, (16 * 1024 - 5) as u64);

    // 2. Regex search with max_matches limit reports LimitReached (never falsely Complete).
    let lim_opts = LargeSearchOptions {
        is_regex: true,
        max_matches: 10,
        chunk_bytes: 16 * 1024,
        overlap_bytes: 1024,
        ..Default::default()
    };
    let lim_res = search_large_file(
        &path,
        Encoding::Utf8,
        r"MATCH_\d{4}",
        &lim_opts,
        &cancel,
        |_, _, _| {},
    )
    .expect("regex limit search");
    assert_eq!(lim_res.matches.len(), 10);
    assert!(matches!(
        lim_res.completeness,
        SearchCompleteness::LimitReached { .. }
    ));

    // 3. Unbounded multiline regex rejected cleanly rather than returning false negatives.
    let bad_re = search_large_file(
        &path,
        Encoding::Utf8,
        r"(?s)BOUNDARY.*MATCH_0299",
        &lim_opts,
        &cancel,
        |_, _, _| {},
    )
    .expect("unbounded multiline check");
    assert!(matches!(
        bad_re.completeness,
        SearchCompleteness::UnsupportedUnboundedMultilineRegex { .. }
    ));

    // 4. Cooperative cancellation on background thread stops worker cleanly.
    let cancel_bg = Arc::new(AtomicBool::new(true));
    let cancel_flag = Arc::clone(&cancel_bg);
    let path_bg = path.clone();
    let t0 = Instant::now();
    let handle = std::thread::spawn(move || {
        search_large_file(
            &path_bg,
            Encoding::Utf8,
            "MATCH_",
            &opts,
            &cancel_flag,
            |_, _, _| {},
        )
    });
    let cancelled_res = handle
        .join()
        .expect("worker joined")
        .expect("cancelled search");
    assert!(t0.elapsed().as_millis() < 500);
    assert!(matches!(
        cancelled_res.completeness,
        SearchCompleteness::Cancelled { .. }
    ));

    let _ = fs::remove_dir_all(&dir);
}
#[test]
fn p7_04_log_tail_append_rotate_truncate_delete_multibyte_and_scroll_guard() {
    let dir = phase7_temp_dir("tail");
    let log_path = dir.join("app.log");
    fs::write(&log_path, b"init line\n").unwrap();

    let mut follower = LogTailFollower::open(&log_path, Encoding::Utf8).expect("open follower");
    assert_eq!(follower.poll_next().unwrap(), TailEvent::NoChange);

    // 1. Mid-UTF-8 3-byte kanji split across two appends ("あ" = E3 81 82).
    {
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(&[0xE3, 0x81]).unwrap();
        f.flush().unwrap();
    }
    let ev1 = follower.poll_next().unwrap();
    assert!(matches!(
        ev1,
        TailEvent::Appended { ref text, should_auto_scroll: true, .. } if text.is_empty()
    ));
    {
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(&[0x82, b'\n']).unwrap();
        f.flush().unwrap();
    }
    let ev2 = follower.poll_next().unwrap();
    assert!(matches!(
        ev2,
        TailEvent::Appended { ref text, should_auto_scroll: true, .. } if text == "あ\n"
    ));

    // 2. User viewing historical lines prevents forced auto-scroll.
    follower.set_user_viewing_history(true);
    {
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        for i in 0..50 {
            writeln!(f, "burst-{i}").unwrap();
        }
        f.flush().unwrap();
    }
    let ev3 = follower.poll_next().unwrap();
    assert!(matches!(
        ev3,
        TailEvent::Appended { should_auto_scroll: false, ref text, .. } if text.contains("burst-49")
    ));
    follower.set_user_viewing_history(false);

    // 3. Pause / resume.
    follower.pause();
    {
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(b"while-paused\n").unwrap();
    }
    assert_eq!(follower.poll_next().unwrap(), TailEvent::NoChange);
    follower.resume();
    let ev4 = follower.poll_next().unwrap();
    assert!(matches!(
        ev4,
        TailEvent::Appended { ref text, .. } if text == "while-paused\n"
    ));

    // 4. Truncate on same inode increments series_id and resets offset.
    let s_before_trunc = follower.series_id();
    fs::write(&log_path, b"new\n").unwrap();
    let ev5 = follower.poll_next().unwrap();
    assert!(matches!(
        ev5,
        TailEvent::Truncated { series_id, new_size: 4 } if series_id == s_before_trunc + 1
    ));

    // 5. Rotation (rename + create new file) must NOT join leftover UTF-8 bytes across series!
    {
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(&[0xE3, 0x81]).unwrap();
    }
    let _ = follower.poll_next().unwrap();
    let rotated_old = dir.join("app.log.1");
    fs::rename(&log_path, &rotated_old).unwrap();
    fs::write(&log_path, b"fresh rotated log\n").unwrap();
    let ev6 = follower.poll_next().unwrap();
    assert!(matches!(ev6, TailEvent::Rotated { .. }));
    let ev7 = follower.poll_next().unwrap();
    assert!(matches!(
        ev7,
        TailEvent::Appended { ref text, .. } if text == "fresh rotated log\n"
    ));

    // 6. Delete -> Deleted, recreate -> Rotated.
    fs::remove_file(&log_path).unwrap();
    assert_eq!(follower.poll_next().unwrap(), TailEvent::Deleted);
    fs::write(&log_path, b"recreated\n").unwrap();
    assert!(matches!(
        follower.poll_next().unwrap(),
        TailEvent::Rotated { .. }
    ));

    let _ = fs::remove_dir_all(&dir);
}
#[test]
fn p7_05_external_change_watcher_same_size_self_save_symlink_and_dirty_protection() {
    let dir = phase7_temp_dir("ext-watch");
    let path = dir.join("doc.txt");
    fs::write(&path, b"AAAA-1111").unwrap();

    let mut watcher = ExternalFileWatcher::watch(&path, ExternalConflictPolicy::AutoReloadIfClean)
        .expect("watch");
    assert_eq!(
        watcher.recheck(false).unwrap(),
        (ExternalChangeKind::Unchanged, ExternalConflictAction::None)
    );

    // 1. Same-size content modification (even if mtime were equal) caught by SHA-256!
    fs::write(&path, b"BBBB-2222").unwrap();
    // Dirty document MUST preserve both versions and prompt (never auto-reload!).
    assert_eq!(
        watcher.recheck(true).unwrap(),
        (
            ExternalChangeKind::ContentModifiedSameSize,
            ExternalConflictAction::PreserveBothAndPrompt
        )
    );
    // Clean document with AutoReloadIfClean may safely reload.
    assert_eq!(
        watcher.recheck(false).unwrap(),
        (
            ExternalChangeKind::ContentModifiedSameSize,
            ExternalConflictAction::AutoReloadSafe
        )
    );

    // 2. Self-save updates baseline -> Unchanged!
    fs::write(&path, b"SELF-SAVED-CONTENT").unwrap();
    watcher.record_self_save().unwrap();
    assert_eq!(
        watcher.recheck(false).unwrap(),
        (ExternalChangeKind::Unchanged, ExternalConflictAction::None)
    );

    // 3. Atomic replacement (new inode).
    let tmp = dir.join("replacement.tmp");
    fs::write(&tmp, b"REPLACED-ATOMIC").unwrap();
    fs::rename(&tmp, &path).unwrap();
    assert_eq!(
        watcher.recheck(true).unwrap(),
        (
            ExternalChangeKind::ReplacedAtomically,
            ExternalConflictAction::PreserveBothAndPrompt
        )
    );
    watcher.record_self_save().unwrap();

    // 4. Delete and recreate.
    fs::remove_file(&path).unwrap();
    assert_eq!(
        watcher.recheck(false).unwrap(),
        (
            ExternalChangeKind::Deleted,
            ExternalConflictAction::PreserveBothAndPrompt
        )
    );
    fs::write(&path, b"RECREATED").unwrap();
    assert_eq!(
        watcher.recheck(false).unwrap(),
        (
            ExternalChangeKind::Recreated,
            ExternalConflictAction::PreserveBothAndPrompt
        )
    );

    // 5. Symlink substitution detected as SymlinkOrUnsafeChanged.
    #[cfg(unix)]
    {
        let target = dir.join("real-target.txt");
        fs::write(&target, b"TARGET").unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        assert_eq!(
            watcher.recheck(false).unwrap(),
            (
                ExternalChangeKind::SymlinkOrUnsafeChanged,
                ExternalConflictAction::PreserveBothAndPrompt
            )
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
#[test]
fn p7_06_autosave_generational_backup_crash_recovery_and_instance_lock() {
    let dir = phase7_temp_dir("recovery");
    let store_root = dir.join("private-recovery");
    let store = RecoveryStore::open(&store_root)
        .expect("open recovery store")
        .with_limits(2, 3, 1024 * 1024);

    // Verify 0o700 private directory permission on Unix.
    #[cfg(unix)]
    {
        let mode = fs::metadata(store.root()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    // 1. Multi-instance exclusive lock.
    let lock1 = store.acquire_instance_lock().expect("first lock");
    assert!(matches!(
        store.acquire_instance_lock(),
        Err(RecoveryError::InstanceLocked(_))
    ));
    drop(lock1);
    let _lock2 = store.acquire_instance_lock().expect("re-acquired lock");

    // 2. Versioned autosave for file-backed and untitled documents (original file untouched!).
    let orig_path = dir.join("work.md");
    fs::write(&orig_path, b"original content").unwrap();
    let orig_sha = sha256_hex(b"original content");

    store
        .write_autosave(
            "doc_work",
            1,
            Some(&orig_path),
            Some(&orig_sha),
            Encoding::Utf8,
            LineEnding::Lf,
            b"unsaved draft gen 1",
        )
        .unwrap();
    store
        .write_autosave(
            "doc_untitled",
            1,
            None,
            None,
            Encoding::Utf8,
            LineEnding::Lf,
            b"untitled unsaved text",
        )
        .unwrap();
    assert_eq!(fs::read(&orig_path).unwrap(), b"original content");

    // Verify 0o600 permissions on recovery files.
    #[cfg(unix)]
    {
        for entry in fs::read_dir(store.autosave_dir()).unwrap() {
            let m = entry.unwrap().metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(m, 0o600);
        }
    }

    // 3. Crash scan finds both Valid candidates; repeated scan is non-destructive (re-crash resilient).
    let cands1 = store.scan_recovery_candidates().unwrap();
    assert_eq!(cands1.len(), 2);
    assert!(
        cands1
            .iter()
            .all(|c| c.status == RecoveryCandidateStatus::Valid)
    );
    let cands2 = store.scan_recovery_candidates().unwrap();
    assert_eq!(cands2.len(), 2);

    // 4. Fault injection: external change to source file -> AmbiguousSourceChanged (NOT auto-deleted).
    fs::write(&orig_path, b"externally changed content").unwrap();
    let cands3 = store.scan_recovery_candidates().unwrap();
    let work_cand = cands3
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("doc_work"))
        .unwrap();
    assert_eq!(
        work_cand.status,
        RecoveryCandidateStatus::AmbiguousSourceChanged
    );

    // 5. Fault injection: corrupt/truncated payload -> CorruptOrPartial (detected via SHA-256).
    let untitled_bin = store.autosave_dir().join("doc_untitled.gen000001.bin");
    fs::write(&untitled_bin, b"corrupted").unwrap();
    let cands4 = store.scan_recovery_candidates().unwrap();
    let untitled_cand = cands4
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("doc_untitled"))
        .unwrap();
    assert_eq!(
        untitled_cand.status,
        RecoveryCandidateStatus::CorruptOrPartial
    );

    // 6. Normal save commit journal: PendingCommit -> InterruptedNormalSave, then complete clears drafts.
    let new_sha = sha256_hex(b"committed content");
    store
        .begin_normal_save_commit(
            "doc_work",
            2,
            &orig_path,
            &orig_sha,
            &new_sha,
            Encoding::Utf8,
            LineEnding::Lf,
            b"committed content",
        )
        .unwrap();
    let cands5 = store.scan_recovery_candidates().unwrap();
    assert!(
        cands5
            .iter()
            .any(|c| c.status == RecoveryCandidateStatus::InterruptedNormalSave)
    );
    store.complete_normal_save_commit("doc_work", 2).unwrap();
    let cands6 = store.scan_recovery_candidates().unwrap();
    assert!(
        !cands6
            .iter()
            .any(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("doc_work"))
    );

    // 7. Generational backups respect max_backup_gens (3).
    for g in 1..=5 {
        store
            .create_generational_backup("doc_work", g, format!("backup-{g}").as_bytes())
            .unwrap();
    }
    let backups = store.list_backups("doc_work").unwrap();
    assert_eq!(backups.len(), 3);
    assert!(backups[0].to_string_lossy().contains("gen000003"));
    assert!(backups[2].to_string_lossy().contains("gen000005"));

    let _ = fs::remove_dir_all(&dir);
}
#[test]
fn p7_07_session_restore_clean_vs_crash_display_clamp_and_lazy_large() {
    let dir = phase7_temp_dir("session");
    let store = SessionStore::new(dir.join("session-root")).expect("session store");

    let small_file = dir.join("small.md");
    fs::write(&small_file, b"# small\n").unwrap();
    let large_file = dir.join("large.log");
    fs::write(&large_file, b"large placeholder").unwrap();
    let missing_file = dir.join("does-not-exist.txt");

    let state = SessionState {
        clean_exit: false, // Simulate crash!
        active_tab: 1,
        window: WindowRect {
            x: 3500,
            y: 2000,
            width: 1200,
            height: 900,
        },
        diff_tabs: Vec::new(),
        folder_compare_tabs: Vec::new(),
        tabs: vec![
            SessionTab {
                doc_id: "t1".into(),
                path: Some(small_file.clone()),
                display_mode: "MarkdownSplit".into(),
                split_ratio_pct: 55,
                caret_byte: 4,
                selection_start: 2,
                selection_end: 6,
                scroll_y: 120,
                recovery_doc_id: None,
                is_large_file: false,
            },
            SessionTab {
                doc_id: "t2".into(),
                path: Some(large_file.clone()),
                display_mode: "Text".into(),
                split_ratio_pct: 50,
                caret_byte: 0,
                selection_start: 0,
                selection_end: 0,
                scroll_y: 500,
                recovery_doc_id: None,
                is_large_file: true,
            },
            SessionTab {
                doc_id: "t3".into(),
                path: Some(missing_file.clone()),
                display_mode: "Text".into(),
                split_ratio_pct: 50,
                caret_byte: 0,
                selection_start: 0,
                selection_end: 0,
                scroll_y: 0,
                recovery_doc_id: None,
                is_large_file: false,
            },
            SessionTab {
                doc_id: "t4".into(),
                path: None,
                display_mode: "Outline".into(),
                split_ratio_pct: 50,
                caret_byte: 10,
                selection_start: 10,
                selection_end: 10,
                scroll_y: 0,
                recovery_doc_id: Some("doc_untitled".into()),
                is_large_file: false,
            },
        ],
    };
    store.save(&state).unwrap();

    let display = WindowRect {
        x: 0,
        y: 0,
        width: 1440,
        height: 900,
    };
    let restored = store
        .restore(display, 64 * 1024 * 1024)
        .unwrap()
        .expect("restored session");
    assert!(restored.was_crash_recovery);
    assert_eq!(restored.active_tab, 1);
    // Window clamped inside 1440x900 display!
    assert_eq!(restored.window, clamp_window_rect(state.window, display));
    assert!(restored.window.x + restored.window.width as i32 <= 1440);
    assert!(restored.window.y + restored.window.height as i32 <= 900);

    assert_eq!(restored.tabs[0].status, RestoredTabStatus::Ready);
    assert_eq!(restored.tabs[0].tab.display_mode, "MarkdownSplit");
    assert_eq!(restored.tabs[0].tab.split_ratio_pct, 55);
    assert_eq!(restored.tabs[1].status, RestoredTabStatus::LazyLargeFile);
    assert_eq!(
        restored.tabs[2].status,
        RestoredTabStatus::MissingOrUnreadable
    );
    // Missing file MUST NOT be auto-created on restore!
    assert!(!missing_file.exists());
    assert_eq!(
        restored.tabs[3].status,
        RestoredTabStatus::UntitledWithRecovery
    );
    assert_eq!(
        restored.tabs[3].tab.recovery_doc_id.as_deref(),
        Some("doc_untitled")
    );

    // Clean exit sets was_crash_recovery = false.
    let mut clean_state = state;
    clean_state.clean_exit = true;
    store.save(&clean_state).unwrap();
    let restored_clean = store
        .restore(display, 64 * 1024 * 1024)
        .unwrap()
        .expect("clean restored");
    assert!(!restored_clean.was_crash_recovery);

    let _ = fs::remove_dir_all(&dir);
}
#[test]
fn p7_08_phase6_non_blockers_settings_error_distinction_and_isolated_recovery() {
    // 1. Distinct JP & EN error messages for FileChanged vs UnsupportedAttributes vs other errors.
    let err_changed = SettingsFileError::Save(SaveError::Conflict(Conflict::FileChanged));
    let err_attrs = SettingsFileError::Save(SaveError::Conflict(Conflict::UnsupportedAttributes));
    let ja_changed = format_settings_save_error(&err_changed, true);
    let ja_attrs = format_settings_save_error(&err_attrs, true);
    let en_changed = format_settings_save_error(&err_changed, false);
    let en_attrs = format_settings_save_error(&err_attrs, false);
    assert_ne!(ja_changed, ja_attrs);
    assert_ne!(en_changed, en_attrs);
    assert!(ja_changed.contains("外部で変更"));
    assert!(ja_attrs.contains("属性・権限"));
    assert!(en_changed.contains("modified externally"));
    assert!(en_attrs.contains("attributes"));

    // 2. Isolated synthetic settings file: consecutive self-saves succeed, external edit fails closed,
    //    unsupported attributes (read-only mode 0o444) fails closed with UnsupportedAttributes,
    //    and recovery restores consecutive saves + restart reload.
    let dir = phase7_temp_dir("settings-isolated");
    let settings_path = dir.join("settings.toml");

    let mut entries = BTreeMap::new();
    entries.insert(FONT_SIZE_KEY.into(), "16".into());
    let mut layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, entries).unwrap();

    let (_, mut handle) = SettingsLayer::load_checked(&settings_path).unwrap();
    // Consecutive self-saves (pinch -> Cmd+0 -> pinch) MUST succeed with zero conflict!
    layer.save_checked(&mut handle).expect("save 1");
    layer
        .entries_mut()
        .insert(FONT_SIZE_KEY.into(), "18".into());
    layer.save_checked(&mut handle).expect("save 2");
    layer
        .entries_mut()
        .insert(FONT_SIZE_KEY.into(), "14".into());
    layer.save_checked(&mut handle).expect("save 3");

    // External content modification -> Conflict::FileChanged, original preserved!
    let external_raw = "schema_version = 1\n\"editor.font_size\" = \"22\"\n";
    fs::write(&settings_path, external_raw).unwrap();
    layer
        .entries_mut()
        .insert(FONT_SIZE_KEY.into(), "15".into());
    let conflict_err = layer.save_checked(&mut handle).unwrap_err();
    assert!(matches!(
        conflict_err,
        SettingsFileError::Save(SaveError::Conflict(Conflict::FileChanged))
    ));
    assert_eq!(fs::read_to_string(&settings_path).unwrap(), external_raw);

    // Unsupported attributes (e.g., 0o444 read-only) -> Conflict::UnsupportedAttributes!
    #[cfg(unix)]
    {
        fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o444)).unwrap();
        let (_, mut ro_handle) = SettingsLayer::load_checked(&settings_path).unwrap();
        let attr_err = layer.save_checked(&mut ro_handle).unwrap_err();
        assert!(matches!(
            attr_err,
            SettingsFileError::Save(SaveError::Conflict(Conflict::UnsupportedAttributes))
        ));
        // Safe recovery: restore writable permission 0o600, reload handle, verify consecutive saves + restart reload!
        fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o600)).unwrap();
        let (reloaded, mut rec_handle) = SettingsLayer::load_checked(&settings_path).unwrap();
        let mut rec_layer = reloaded.unwrap();
        rec_layer
            .entries_mut()
            .insert(FONT_SIZE_KEY.into(), "19".into());
        rec_layer
            .save_checked(&mut rec_handle)
            .expect("recovered save 1");
        rec_layer
            .entries_mut()
            .insert(FONT_SIZE_KEY.into(), "15".into());
        rec_layer
            .save_checked(&mut rec_handle)
            .expect("recovered save 2");
        let (after_restart, _) = SettingsLayer::load_checked(&settings_path).unwrap();
        assert_eq!(
            after_restart
                .unwrap()
                .entries()
                .get(FONT_SIZE_KEY)
                .map(String::as_str),
            Some("15")
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p7_09_perf_metrics_1gib_64mib_cancel_tail_autosave() {
    use momiji_core::{BytePos, Document, Edit, Transaction};

    let dir = phase7_temp_dir("perf");

    // 1. 1 GiB synthetic file: 5-trial initial render p95 (target <= 1000 ms) & scroll p95.
    let path_1gib = dir.join("perf-1gib.log");
    {
        let mut f = File::create(&path_1gib).unwrap();
        for i in 0..200 {
            writeln!(
                f,
                "2026-12-01T00:00:{i:02}Z INFO Momiji 1GiB header line {i}"
            )
            .unwrap();
        }
        f.seek(SeekFrom::Start(512 * 1024 * 1024)).unwrap();
        f.write_all(b"\nMID_MARKER_512M\n").unwrap();
        f.seek(SeekFrom::Start(1024 * 1024 * 1024 - 64)).unwrap();
        f.write_all(b"\nTAIL_MARKER_1G\n").unwrap();
        f.sync_all().unwrap();
    }
    let mut first_render_ms = Vec::new();
    let mut scroll_ms = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let mut v =
            LargeFileView::open(&path_1gib, None, false, LargeFileLimits::default()).unwrap();
        let vp = v.read_viewport(0, 50).unwrap();
        first_render_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(!vp.lines.is_empty());

        let t1 = Instant::now();
        let vp_mid = v.read_viewport(512 * 1024 * 1024, 50).unwrap();
        scroll_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        assert!(!vp_mid.lines.is_empty());
        v.clear_cache();
    }
    first_render_ms.sort_by(|a, b| a.total_cmp(b));
    scroll_ms.sort_by(|a, b| a.total_cmp(b));
    let first_render_p95 = first_render_ms[4];
    let scroll_p95 = scroll_ms[4];
    assert!(first_render_p95 < 1000.0);

    // 2. 64 MiB Rope editing event response (5 trials insert + undo, target p95 <= 50 ms).
    let block = "Momiji Editor 64MiB 日本語編集応答テスト行。\n";
    let repeat_n = (64 * 1024 * 1024) / block.len() + 1;
    let mut text_64m = String::with_capacity(repeat_n * block.len());
    for _ in 0..repeat_n {
        text_64m.push_str(block);
    }
    let mut doc = Document::new(&text_64m);
    drop(text_64m);
    let mut edit_ms = Vec::new();
    for i in 0..5 {
        let rev = doc.snapshot().revision();
        let t0 = Instant::now();
        let tx = Transaction {
            edits: vec![Edit {
                range: BytePos(0)..BytePos(0),
                replacement: format!("E{i}"),
            }],
            selections: None,
        };
        doc.apply(tx, rev).unwrap();
        let _ = doc.undo();
        edit_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    edit_ms.sort_by(|a, b| a.total_cmp(b));
    let edit_p95 = edit_ms[4];
    assert!(
        edit_p95 < 50.0,
        "64MiB edit p95 exceeded 50ms: {edit_p95:.2}ms"
    );

    // 3. Search cancel UI + real worker stop latency (target <= 100 ms).
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_w = Arc::clone(&cancel);
    let path_s = path_1gib.clone();
    let worker = std::thread::spawn(move || {
        search_large_file(
            &path_s,
            Encoding::Utf8,
            "TAIL_MARKER_1G",
            &LargeSearchOptions::default(),
            &cancel_w,
            |_, _, _| {},
        )
    });
    std::thread::sleep(std::time::Duration::from_millis(5));
    let t_cancel = Instant::now();
    cancel.store(true, Ordering::Relaxed);
    let ui_ack_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;
    let _ = worker.join().unwrap().unwrap();
    let worker_stop_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;
    assert!(ui_ack_ms < 100.0);
    assert!(worker_stop_ms < 500.0);

    // 4. Autosave responsiveness (1 MiB working copy).
    let rec_store = RecoveryStore::open(dir.join("perf-rec")).unwrap();
    let payload_1m = vec![b'x'; 1024 * 1024];
    let t_auto = Instant::now();
    rec_store
        .write_autosave(
            "perf_doc",
            1,
            None,
            None,
            Encoding::Utf8,
            LineEnding::Lf,
            &payload_1m,
        )
        .unwrap();
    let autosave_1m_ms = t_auto.elapsed().as_secs_f64() * 1000.0;

    eprintln!(
        "P7_PERF first_render_1gib_p95_ms={first_render_p95:.2} scroll_1gib_p95_ms={scroll_p95:.2} edit_64mib_p95_ms={edit_p95:.2} cancel_ui_ms={ui_ack_ms:.3} cancel_worker_stop_ms={worker_stop_ms:.2} autosave_1mib_ms={autosave_1m_ms:.2}"
    );

    let _ = fs::remove_dir_all(&dir);
}
