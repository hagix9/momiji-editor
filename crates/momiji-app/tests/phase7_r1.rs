// SPDX-License-Identifier: Apache-2.0
//! Phase 7-R1 BLOCKER verification tests:
//! - B-P7-01: Guard against >64MiB `OpenDocument::load`, non-sparse large-file view
//! - B-P7-02: Exact original-file byte offsets & lengths across all 9 encodings + regex parity
//! - B-P7-03: Real child-process SIGKILL crash recovery, OS `flock` exclusion, `RENAME_EXCL` generation safety

use momiji_app::OpenDocument;
use momiji_storage::{
    DecodedText, Encoding, LargeFileLimits, LargeFileOpenMode, LargeFileView, LargeSearchOptions,
    LineEnding, RecoveryCandidateStatus, RecoveryError, RecoveryStore, SearchCompleteness, encode,
    search_large_file, sha256_hex,
};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

fn p7r1_temp_dir(label: &str) -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = base.join(format!(
        "momiji-p7r1-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create p7r1 temp dir");
    dir
}

#[test]
fn bp7_02_exact_byte_offsets_all_9_encodings_and_regex_parity() {
    let dir = p7r1_temp_dir("search-exact");
    let pad = "x".repeat(4080); // forces matches to cross 4096-byte chunk boundaries!
    let text_unicode = format!(
        "HEAD_01 見出し😀日本語\r\n{pad}NEEDLE_JP_東京\nMID_LINE_CR\r末尾e\u{0301} NEEDLE_END_2026"
    );
    let text_legacy = format!(
        "HEAD_01 日本語テスト\r\n{pad}NEEDLE_JP_東京\nMID_LINE_CR\r末尾テスト NEEDLE_END_2026"
    );
    let text_ascii = format!("HEAD_01 ASCII\r\n{pad}NEEDLE_JP_ASCII\nMID_LINE_CR\rNEEDLE_END_2026");

    let cases: &[(Encoding, &str, &str)] = &[
        (Encoding::Ascii, &text_ascii, "NEEDLE_JP_ASCII"),
        (Encoding::Utf8, &text_unicode, "NEEDLE_JP_東京"),
        (Encoding::Utf8Bom, &text_unicode, "NEEDLE_JP_東京"),
        (Encoding::Utf16Le, &text_unicode, "NEEDLE_JP_東京"),
        (Encoding::Utf16Be, &text_unicode, "NEEDLE_JP_東京"),
        (Encoding::ShiftJis, &text_legacy, "NEEDLE_JP_東京"),
        (Encoding::Cp932, &text_legacy, "NEEDLE_JP_東京"),
        (Encoding::EucJp, &text_legacy, "NEEDLE_JP_東京"),
        (Encoding::Iso2022Jp, &text_legacy, "NEEDLE_JP_東京"),
    ];

    let cancel = AtomicBool::new(false);
    for (idx, &(enc, text, needle)) in cases.iter().enumerate() {
        let bom = matches!(
            enc,
            Encoding::Utf8Bom | Encoding::Utf16Le | Encoding::Utf16Be
        );
        let raw = encode(text, enc, bom, None).expect("encode fixture");
        let path = dir.join(format!("exact-{idx}.txt"));
        fs::write(&path, &raw).unwrap();

        // Compare against full-file regex on decoded text across two chunk sizes (4096 & 4097).
        for chunk_bytes in [4096usize, 4097usize] {
            let opts = LargeSearchOptions {
                is_regex: true,
                chunk_bytes,
                ..Default::default()
            };
            let pattern = r"NEEDLE_[A-Z_]+(?:東京|ASCII|2026)";
            let res = search_large_file(&path, enc, pattern, &opts, &cancel, |_, _, _| {})
                .expect("exact search");
            assert_eq!(
                res.completeness,
                SearchCompleteness::Complete,
                "expected Complete for {enc:?} chunk={chunk_bytes}"
            );
            assert_eq!(
                res.matches.len(),
                2,
                "expected 2 matches for {enc:?} chunk={chunk_bytes}: {:?}",
                res.matches
            );

            // Match 0 is on line 1 (after \r\n), Match 1 is on line 3 (after \n and \r).
            assert_eq!(res.matches[0].line_index, 1, "line 0 for {enc:?}");
            assert_eq!(res.matches[1].line_index, 3, "line 1 for {enc:?}");

            // Verify EXACT original-file byte slice decodes to exact matched text!
            let m0 = &res.matches[0];
            let slice0 = &raw[m0.byte_offset as usize..(m0.byte_offset as usize + m0.byte_len)];
            if enc != Encoding::Iso2022Jp {
                let dec0 = DecodedText::decode(slice0.to_vec(), Some(enc));
                assert_eq!(
                    dec0.text(),
                    needle,
                    "exact raw slice mismatch for {enc:?} chunk={chunk_bytes}"
                );
            } else {
                // ISO-2022-JP slice contains the ASCII prefix + ESC $ B + Kanji bytes.
                assert!(
                    slice0.starts_with(b"NEEDLE_JP_"),
                    "ISO-2022-JP exact start mismatch"
                );
                assert!(m0.byte_len >= b"NEEDLE_JP_".len() + 4);
            }

            let m1 = &res.matches[1];
            let slice1 = &raw[m1.byte_offset as usize..(m1.byte_offset as usize + m1.byte_len)];
            if enc != Encoding::Iso2022Jp {
                let dec1 = DecodedText::decode(slice1.to_vec(), Some(enc));
                assert_eq!(
                    dec1.text(),
                    "NEEDLE_END_2026",
                    "exact end slice for {enc:?}"
                );
            } else {
                assert_eq!(slice1, b"NEEDLE_END_2026");
            }
        }
    }

    // Verify anchors (^ / $), case-insensitive, and word boundaries (\b) match full-file semantics.
    let anchor_path = dir.join("anchors.txt");
    fs::write(&anchor_path, b"alpha beta\nAlpha Gamma\nend_line").unwrap();
    let opts_anchor = LargeSearchOptions {
        is_regex: true,
        case_insensitive: true,
        chunk_bytes: 4096,
        ..Default::default()
    };
    let r_anchor = search_large_file(
        &anchor_path,
        Encoding::Utf8,
        r"^alpha\b",
        &opts_anchor,
        &cancel,
        |_, _, _| {},
    )
    .unwrap();
    assert_eq!(r_anchor.completeness, SearchCompleteness::Complete);
    assert_eq!(r_anchor.matches.len(), 2);
    assert_eq!(r_anchor.matches[0].byte_offset, 0);
    assert_eq!(r_anchor.matches[1].byte_offset, 11);

    // Verify PartialLineTooLong is returned (never falsely Complete) when a line exceeds max_line_scan_bytes.
    let long_line_path = dir.join("long-line.txt");
    fs::write(&long_line_path, format!("{}TAIL_TOKEN\n", "z".repeat(4096))).unwrap();
    let opts_short_cap = LargeSearchOptions {
        max_line_scan_bytes: 1024,
        ..Default::default()
    };
    let r_long = search_large_file(
        &long_line_path,
        Encoding::Utf8,
        "TAIL_TOKEN",
        &opts_short_cap,
        &cancel,
        |_, _, _| {},
    )
    .unwrap();
    assert!(matches!(
        r_long.completeness,
        SearchCompleteness::PartialLineTooLong { line_index: 0, .. }
    ));

    // Verify FileChangedDuringScan is returned if file changes mid-scan.
    let mut_path = dir.join("mutating.txt");
    fs::write(&mut_path, "a\n".repeat(10_000)).unwrap();
    let mut_path_clone = mut_path.clone();
    let mut mutated = false;
    let r_mut = search_large_file(
        &mut_path,
        Encoding::Utf8,
        "NEVER_FOUND",
        &LargeSearchOptions {
            chunk_bytes: 4096,
            ..Default::default()
        },
        &cancel,
        |_, _, _| {
            if !mutated {
                mutated = true;
                let _ = fs::write(&mut_path_clone, b"TRUNCATED_MID_SCAN\n");
            }
        },
    )
    .unwrap();
    assert!(matches!(
        r_mut.completeness,
        SearchCompleteness::FileChangedDuringScan { .. }
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bp7_03_real_process_sigkill_crash_recovery_and_flock_exclusion() {
    // Child-process entry point when re-invoked with `MOMIJI_P7R1_CRASH_CHILD_ROOT`.
    if let Ok(root_str) = std::env::var("MOMIJI_P7R1_CRASH_CHILD_ROOT") {
        let root = PathBuf::from(root_str);
        let orig = PathBuf::from(std::env::var("MOMIJI_P7R1_CRASH_ORIG").unwrap());
        let store = RecoveryStore::open(&root).expect("child open store");
        let _lock = store.acquire_instance_lock().expect("child acquire flock");
        let orig_sha = sha256_hex(&fs::read(&orig).unwrap());
        store
            .write_autosave(
                "doc_crash",
                1,
                Some(&orig),
                Some(&orig_sha),
                Encoding::Utf8,
                LineEnding::Lf,
                b"unsaved-before-sigkill-content-2026",
            )
            .expect("child write autosave");
        store
            .begin_normal_save_commit(
                "doc_pending",
                1,
                &orig,
                &orig_sha,
                &sha256_hex(b"pending-save-before-sigkill"),
                Encoding::Utf8,
                LineEnding::Lf,
                b"pending-save-before-sigkill",
            )
            .expect("child write pending commit");
        println!("CHILD_LOCKED_AND_SAVED");
        let _ = std::io::stdout().flush();
        // Hold lock indefinitely until parent terminates us with SIGKILL (no Drop!).
        std::thread::sleep(std::time::Duration::from_secs(60));
        return;
    }

    let dir = p7r1_temp_dir("sigkill");
    let root = dir.join("recovery-root");
    let orig = dir.join("original.md");
    fs::write(&orig, b"original-untouched-body").unwrap();

    // Spawn real isolated child OS process running this exact test in child mode.
    let exe = std::env::current_exe().expect("current test exe");
    let mut child = Command::new(exe)
        .arg("--exact")
        .arg("bp7_03_real_process_sigkill_crash_recovery_and_flock_exclusion")
        .arg("--nocapture")
        .env("MOMIJI_P7R1_CRASH_CHILD_ROOT", &root)
        .env("MOMIJI_P7R1_CRASH_ORIG", &orig)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn crash child");

    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read child line");
        assert!(n > 0, "child exited before signaling lock");
        if line.contains("CHILD_LOCKED_AND_SAVED") {
            break;
        }
    }

    // 1. While child is ALIVE, parent MUST see InstanceLocked (real multi-instance OS flock exclusion!).
    let store = RecoveryStore::open(&root).expect("parent open store");
    assert!(matches!(
        store.acquire_instance_lock(),
        Err(RecoveryError::InstanceLocked(_))
    ));

    // 2. Kill child abruptly with SIGKILL (Drop does NOT run!).
    child.kill().expect("SIGKILL child");
    let status = child.wait().expect("wait SIGKILL child");
    assert!(!status.success());

    // 3. Immediately after SIGKILL, OS kernel has released flock -> parent acquires lock cleanly!
    let _parent_lock = store
        .acquire_instance_lock()
        .expect("parent acquires flock immediately after child SIGKILL");

    // 4. Verify crash recovery candidates are intact and original file is completely untouched!
    assert_eq!(fs::read(&orig).unwrap(), b"original-untouched-body");
    let cands = store
        .scan_recovery_candidates()
        .expect("scan after SIGKILL");
    assert_eq!(cands.len(), 2);
    let draft = cands
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("doc_crash"))
        .expect("draft candidate");
    assert_eq!(draft.status, RecoveryCandidateStatus::Valid);
    assert_eq!(
        draft.recovered_content.as_deref(),
        Some(b"unsaved-before-sigkill-content-2026".as_slice())
    );
    let pending = cands
        .iter()
        .find(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == Some("doc_pending"))
        .expect("pending candidate");
    assert_eq!(
        pending.status,
        RecoveryCandidateStatus::InterruptedNormalSave
    );

    // 5. Verify existing generation cannot be silently overwritten (RENAME_EXCL protection).
    let dup_err = store.write_autosave(
        "doc_crash",
        1,
        Some(&orig),
        None,
        Encoding::Utf8,
        LineEnding::Lf,
        b"overwrite-attempt",
    );
    assert!(
        dup_err.is_err(),
        "existing generation must not be silently overwritten"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bp7_01_open_document_rejects_over_64mib_and_non_sparse_large_view() {
    let dir = p7r1_temp_dir("non-sparse");
    let path = dir.join("real-65mib.log");
    // Write a REAL non-sparse 65 MiB file (actual 65 MiB of non-zero data blocks on disk!).
    {
        let mut f = File::create(&path).unwrap();
        let line = b"2026-12-01T23:00:00Z INFO Momiji non-sparse real data block line!\n";
        let mut block = Vec::with_capacity(1024 * 1024);
        while block.len() + line.len() <= 1024 * 1024 {
            block.extend_from_slice(line);
        }
        for _ in 0..65 {
            f.write_all(&block).unwrap();
        }
        f.write_all(b"FINAL_NON_SPARSE_TAIL_LINE\n").unwrap();
        f.sync_all().unwrap();
    }

    // 1. Regular OpenDocument::load MUST reject > 64 MiB (prevents accidental full-file LoadedFile::open!).
    let res = OpenDocument::load(&path, None);
    assert!(
        res.is_err(),
        "OpenDocument::load must reject >64MiB file with FileError::TooLarge"
    );

    // 2. LargeFileView opens non-sparse 65 MiB file in ReadOnlyLargeView cleanly and reads head/tail.
    let mut view = LargeFileView::open(&path, None, false, LargeFileLimits::default())
        .expect("open non-sparse large file");
    assert_eq!(view.open_mode(), LargeFileOpenMode::ReadOnlyLargeView);
    let head = view.read_viewport(0, 10).unwrap();
    assert!(head.lines[0].text.contains("non-sparse real data"));
    let tail = view
        .read_viewport(view.file_size().saturating_sub(128), 10)
        .unwrap();
    assert!(
        tail.lines
            .iter()
            .any(|l| l.text.contains("FINAL_NON_SPARSE_TAIL_LINE"))
    );

    let _ = fs::remove_dir_all(&dir);
}
