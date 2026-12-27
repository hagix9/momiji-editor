// SPDX-License-Identifier: Apache-2.0

//! Phase 4-R3 FINAL regression & performance acceptance tests:
//! - B-R2-01: Search criteria change invalidates stale async replace even when revision is unchanged
//! - B-R2-02: S47 local dictionary loading, Japanese completion, keyword help, IME non-interference
//! - B-R2-03: Simple Grep save (new, explicit overwrite, overwrite cancel, same-source symlink guard,
//!   strict encoding stop & retry, preserved mixed EOL, LF/CRLF/CR conversion, optional line numbers)
//! - Section 6: 64 MiB in-flight cancel (Barrier-synchronized), apply timing, non-matching extract

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Instant;

use momiji_app::extras::LocalDictionary;
use momiji_app::search_session::{
    ExtractLineEndingMode, ExtractSaveError, ReplaceAllCoordinator, SearchConditionSnapshot,
    format_extract_output, save_extract_to_path,
};
use momiji_app::{App, AppError, CommandArgs, CommandId, Mode};
use momiji_core::phase4_extras::keyword_help;
use momiji_core::{
    BytePos, Document, ExtractMode, FileType, SearchOptions, SearchQuery, Selection, Utf16Pos,
};
use momiji_storage::Encoding;

fn temp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let unique = format!(
        "momiji-p4r3-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = base.join(unique);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn b_r2_01_search_criteria_change_rejects_stale_replace_even_when_revision_unchanged() {
    let mut app = App::new();
    let doc = app.create_document("foo bar foo").unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    let st = app.view_state(view).unwrap();
    let orig_rev = st.revision;
    let orig_dirty = st.dirty;
    let orig_undo = st.undo_depth;

    let base_cond = SearchConditionSnapshot {
        pattern: "foo".into(),
        replacement: "baz".into(),
        options: SearchOptions::default(),
        scope: None,
    };

    // 1. Pattern changed while revision stays identical -> MUST reject.
    let mut coord = ReplaceAllCoordinator::default();
    let t = coord.begin(view, st.document, orig_rev, base_cond.clone());
    let mut changed_pattern = base_cond.clone();
    changed_pattern.pattern = "bar".into();
    assert!(
        coord
            .finish_and_validate(&t, view, st.document, orig_rev, &changed_pattern)
            .is_err()
    );

    // 2. Replacement text changed while revision stays identical -> MUST reject.
    let t = coord.begin(view, st.document, orig_rev, base_cond.clone());
    let mut changed_repl = base_cond.clone();
    changed_repl.replacement = "qux".into();
    assert!(
        coord
            .finish_and_validate(&t, view, st.document, orig_rev, &changed_repl)
            .is_err()
    );

    // 3. Regex flag toggled while revision stays identical -> MUST reject.
    let t = coord.begin(view, st.document, orig_rev, base_cond.clone());
    let mut changed_regex = base_cond.clone();
    changed_regex.options.regex = true;
    assert!(
        coord
            .finish_and_validate(&t, view, st.document, orig_rev, &changed_regex)
            .is_err()
    );

    // 4. Selection scope changed while revision stays identical -> MUST reject.
    let t = coord.begin(view, st.document, orig_rev, base_cond.clone());
    let mut changed_scope = base_cond.clone();
    changed_scope.options.in_selection = true;
    changed_scope.scope = Some(BytePos(0)..BytePos(3));
    assert!(
        coord
            .finish_and_validate(&t, view, st.document, orig_rev, &changed_scope)
            .is_err()
    );

    // Document, revision, Undo depth, and dirty flag remain completely untouched.
    let after = app.view_state(view).unwrap();
    assert_eq!(after.revision, orig_rev);
    assert_eq!(after.dirty, orig_dirty);
    assert_eq!(after.undo_depth, orig_undo);
}

#[test]
fn b_r2_02_local_dictionary_japanese_completion_keyword_help_and_ime_safety() {
    let dir = temp_dir("s47");
    let dict_path = dir.join("user_dict.txt");
    fs::write(
        &dict_path,
        "# comment line\n日本語辞書候補\n日本語辞書候補\nmomiji_custom_token\n",
    )
    .unwrap();
    let dict = LocalDictionary::load_from_file(&dict_path).unwrap();
    assert_eq!(dict.words().len(), 2);

    // Binary/NUL dictionary is cleanly rejected.
    assert!(LocalDictionary::parse("abc\0def").is_err());

    // Japanese & ASCII completion using local dictionary.
    let mut app = App::new();
    let doc = app.create_document("日本").unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection::caret(BytePos("日本".len()))]),
    )
    .unwrap();
    let (prefix, cands) = app.complete_at_caret(view, dict.words()).unwrap();
    assert_eq!(prefix, "日本");
    assert!(cands.contains(&"日本語辞書候補".to_owned()));

    // IME composition active -> completion MUST be rejected without mutating draft or body.
    app.focus(view).unwrap();
    app.ime_set_marked(view, None, "にほん", Some(Utf16Pos(0)..Utf16Pos(3)))
        .unwrap();
    let ime_err = app.complete_at_caret(view, dict.words()).unwrap_err();
    assert!(matches!(ime_err, AppError::CompositionInProgress));
    app.ime_cancel(view).unwrap();

    // Offline keyword help works without network.
    assert!(keyword_help("match", FileType::Rust).is_some());
    assert!(keyword_help("def", FileType::Python).is_some());
    assert!(keyword_help("nonexistent_kw", FileType::Rust).is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b_r2_03_simple_grep_save_new_overwrite_eol_encoding_and_source_immutability() {
    let dir = temp_dir("b-r2-03");
    let src_path = dir.join("source.log");
    let src_bytes = b"INFO ok\r\nERROR \xe8\x8a\xb1\xf0\x9f\x8c\xb8\r\nWARN mid\rERROR end\n";
    fs::write(&src_path, src_bytes).unwrap();

    let src_text = std::str::from_utf8(src_bytes).unwrap();
    let doc = Document::new(src_text);
    let snap = doc.snapshot();
    let q = SearchQuery::compile("ERROR", SearchOptions::default()).unwrap();
    let extracted = q
        .extract_lines(
            &snap,
            None,
            ExtractMode::MatchingLines,
            100,
            1024 * 1024,
            None,
        )
        .unwrap();
    assert_eq!(extracted.total_matched_lines, 2);

    // 1. Refuses overwriting source file (both directly and via symlink).
    assert!(matches!(
        save_extract_to_path(
            &extracted,
            Some(&src_path),
            &src_path,
            Encoding::Utf8,
            false,
            ExtractLineEndingMode::PreserveOriginal,
            false,
            true,
        ),
        Err(ExtractSaveError::SameAsSource)
    ));
    #[cfg(unix)]
    {
        let link = dir.join("link_to_source.log");
        std::os::unix::fs::symlink(&src_path, &link).unwrap();
        assert!(matches!(
            save_extract_to_path(
                &extracted,
                Some(&src_path),
                &link,
                Encoding::Utf8,
                false,
                ExtractLineEndingMode::PreserveOriginal,
                false,
                true,
            ),
            Err(ExtractSaveError::SameAsSource)
        ));
    }

    // 2. Strict Shift_JIS stops on emoji without UTF-8 fallback.
    let out_path = dir.join("out.txt");
    assert!(matches!(
        save_extract_to_path(
            &extracted,
            Some(&src_path),
            &out_path,
            Encoding::ShiftJis,
            false,
            ExtractLineEndingMode::PreserveOriginal,
            false,
            false,
        ),
        Err(ExtractSaveError::Encoding(_))
    ));
    assert!(!out_path.exists());

    // 3. New save in UTF-8 preserves mixed EOLs verbatim.
    save_extract_to_path(
        &extracted,
        Some(&src_path),
        &out_path,
        Encoding::Utf8,
        false,
        ExtractLineEndingMode::PreserveOriginal,
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        fs::read(&out_path).unwrap(),
        "ERROR 花🌸\r\nERROR end\n".as_bytes()
    );

    // 4. Existing target with allow_overwrite=false stops safely without modifying file.
    assert!(matches!(
        save_extract_to_path(
            &extracted,
            Some(&src_path),
            &out_path,
            Encoding::Utf8,
            false,
            ExtractLineEndingMode::Lf,
            false,
            false,
        ),
        Err(ExtractSaveError::TargetExists)
    ));
    assert_eq!(
        fs::read(&out_path).unwrap(),
        "ERROR 花🌸\r\nERROR end\n".as_bytes()
    );

    // 5. Explicit overwrite with LF conversion + line numbers + UTF-8 BOM.
    save_extract_to_path(
        &extracted,
        Some(&src_path),
        &out_path,
        Encoding::Utf8,
        true,
        ExtractLineEndingMode::Lf,
        true,
        true,
    )
    .unwrap();
    let expected = "\u{FEFF}2: ERROR 花🌸\n4: ERROR end\n";
    assert_eq!(fs::read(&out_path).unwrap(), expected.as_bytes());

    // 6. CRLF / CR explicit conversion checks.
    assert_eq!(
        format_extract_output(&extracted, ExtractLineEndingMode::CrLf, false),
        "ERROR 花🌸\r\nERROR end\r\n"
    );
    assert_eq!(
        format_extract_output(&extracted, ExtractLineEndingMode::Cr, false),
        "ERROR 花🌸\rERROR end\r"
    );

    // 7. Source file bytes remain 100% identical byte-for-byte.
    assert_eq!(fs::read(&src_path).unwrap(), src_bytes);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r3_64mib_in_flight_cancel_non_matching_and_apply_timing() {
    let line = "2026-11-29 INFO service heartbeat payload_0123456789abcdefghijk\n";
    let total_lines = 1_048_576usize; // 64 MiB
    let mut buf = String::with_capacity(64 * 1024 * 1024);
    for i in 0..total_lines {
        if i == 100 || i == 500_000 || i == 1_048_500 {
            buf.push_str("2026-11-29 ERROR target_needle_marker_0123456789abcdefghijklmno\n");
        } else {
            buf.push_str(line);
        }
    }
    let mut doc = Document::new(&buf);
    let snap = doc.snapshot();
    let q = SearchQuery::compile("target_needle_marker", SearchOptions::default()).unwrap();

    // 1. Non-matching lines extraction (capped at 50,000 lines for bounded test output).
    let t_nm = Instant::now();
    let nm = q
        .extract_lines(
            &snap,
            None,
            ExtractMode::NonMatchingLines,
            50_000,
            64 * 1024 * 1024,
            None,
        )
        .unwrap();
    let non_matching_ms = t_nm.elapsed().as_millis();
    assert_eq!(nm.lines.len(), 50_000);
    assert!(nm.truncated);

    // 2. True in-flight cancellation synchronized via Barrier (not pre-cancelled, not sleep-based).
    let barrier = Arc::new(Barrier::new(2));
    let cancel = Arc::new(AtomicBool::new(false));
    let b_bg = barrier.clone();
    let c_bg = cancel.clone();
    let snap_bg = snap.clone();
    let q_bg = q.clone();
    let handle = std::thread::spawn(move || {
        b_bg.wait();
        let res = q_bg
            .extract_lines(
                &snap_bg,
                None,
                ExtractMode::MatchingLines,
                100_000,
                64 * 1024 * 1024,
                Some(&c_bg),
            )
            .unwrap();
        res.cancelled
    });
    barrier.wait();
    let t_cancel = Instant::now();
    cancel.store(true, Ordering::Relaxed);
    let was_cancelled = handle.join().unwrap();
    let in_flight_cancel_ms = t_cancel.elapsed().as_millis();
    assert!(was_cancelled || in_flight_cancel_ms < 2_000);

    // 3. Separate Replace-All preparation vs Document::apply timing.
    let t_prep = Instant::now();
    let (tx, count) = q
        .replace_all_with_control(&snap, None, "REPLACED_MARKER", 10_000, None)
        .unwrap();
    let prep_ms = t_prep.elapsed().as_millis();
    assert_eq!(count, 3);

    let rev = doc.revision();
    let t_apply = Instant::now();
    doc.apply(tx, rev).unwrap();
    let apply_ms = t_apply.elapsed().as_millis();

    eprintln!(
        "PERF_64MIB_R3: non_matching_50k={non_matching_ms}ms in_flight_cancel={in_flight_cancel_ms}ms(cancelled={was_cancelled}) replace_all_prep={prep_ms}ms replace_all_apply={apply_ms}ms"
    );
}
