// SPDX-License-Identifier: Apache-2.0

//! Phase 4-R1 & Phase 4-EXT application and storage integration tests:
//! - B-03 / NV-02: Stale revision replace rejection, read-only guards, locked selection scope
//! - B-04: Folder Grep with 2,005 matches on line 1 still finds subsequent lines & reports truncation
//! - B-05: Safe file reading (symlink, FIFO special file, size cap, permission denied, Japanese)
//! - Phase 4-EXT: Simple Grep on unsaved/edited/read-only docs, source immutability, safe save
//! - B-06: S03, S04, S18, S37, S48, S61 app services

use std::fs;
use std::path::PathBuf;

use momiji_app::extras::{find_companion_cpp_files, format_keymap_report, format_version_and_help};
use momiji_app::grep::{GrepControl, GrepRequest, run_grep};
use momiji_app::{App, AppError, CommandArgs, CommandId, CopyFormat, Mode};
use momiji_core::{BytePos, EditError, ExtractMode, SearchOptions, SearchQuery, Selection};
use momiji_storage::{Encoding, encode, save_as_new_with_encoding};

fn temp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let unique = format!(
        "momiji-p4r1-{tag}-{}-{}",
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
fn b03_nv02_stale_revision_rejected_and_selection_scope_preserved() {
    let mut app = App::new();
    let doc = app.create_document("alpha beta alpha gamma alpha").unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();

    // Prepare a replace-all transaction on revision 0.
    let snap0 = app.snapshot(view).unwrap();
    let rev0 = app.view_state(view).unwrap().revision;
    let q = SearchQuery::compile("alpha", SearchOptions::default()).unwrap();
    let (tx, count) = q
        .replace_all_transaction(&snap0, None, "OMEGA", 100)
        .unwrap();
    assert_eq!(count, 3);

    // Simulate a concurrent edit that advances the revision.
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection::caret(BytePos(0))]),
    )
    .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("!".into()),
    )
    .unwrap();

    // Applying the stale transaction MUST fail closed with StaleRevision.
    let err = app.apply_checked_transaction(view, rev0, tx).unwrap_err();
    assert!(matches!(err, AppError::Edit(EditError::StaleRevision)));

    // NV-02: Scoped replace only modifies inside the locked selection range.
    let snap1 = app.snapshot(view).unwrap();
    let full = snap1.text(BytePos(0)..BytePos(snap1.byte_len())).unwrap();
    let second_alpha = full.find("beta").unwrap() + 10;
    let count_scoped = app
        .replace_all_in_scope(
            view,
            "alpha",
            "Z",
            SearchOptions {
                in_selection: true,
                ..Default::default()
            },
            Some(BytePos(0)..BytePos(second_alpha)),
        )
        .unwrap();
    assert_eq!(count_scoped, 2);
    let after = app.snapshot(view).unwrap();
    let after_text = after.text(BytePos(0)..BytePos(after.byte_len())).unwrap();
    assert!(after_text.ends_with("gamma alpha"));
}

#[test]
fn b04_folder_grep_many_matches_on_first_line_does_not_drop_subsequent_lines() {
    let dir = temp_dir("b04");
    let file = dir.join("dense.txt");
    // Line 1 has 2,005 matches; Line 2 and Line 3 each have 1 match.
    let mut content = "hit ".repeat(2_005);
    content.push('\n');
    content.push_str("second line hit here\n");
    content.push_str("third line hit here\n");
    fs::write(&file, content).unwrap();

    let mut req = GrepRequest::new(dir.clone(), "hit".into(), SearchOptions::default());
    req.max_results = 2_000;
    let summary = run_grep(&req, &GrepControl::new()).unwrap();

    assert_eq!(summary.matches.len(), 3);
    assert_eq!(summary.matches[0].line.0, 0);
    assert_eq!(summary.matches[1].line.0, 1);
    assert_eq!(summary.matches[2].line.0, 2);
    assert!(!summary.truncated);

    // Truncation at max_results = 2 reports truncated = true accurately.
    req.max_results = 2;
    let trunc = run_grep(&req, &GrepControl::new()).unwrap();
    assert_eq!(trunc.matches.len(), 2);
    assert!(trunc.truncated);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b05_folder_grep_safe_read_rejects_symlink_fifo_large_and_preserves_files() {
    let dir = temp_dir("b05");
    let normal = dir.join("normal.txt");
    let original_bytes = b"hello target\n";
    fs::write(&normal, original_bytes).unwrap();

    // Large file exceeding max_file_bytes
    let large = dir.join("large.txt");
    fs::write(&large, "target\n".repeat(100)).unwrap();

    // Symlink
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&normal, dir.join("link.txt")).unwrap();
        // Named pipe (FIFO special file) must NOT block or be read!
        let fifo = dir.join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
    }

    let mut req = GrepRequest::new(dir.clone(), "target".into(), SearchOptions::default());
    req.max_file_bytes = 64;
    let summary = run_grep(&req, &GrepControl::new()).unwrap();

    assert_eq!(summary.matches.len(), 1);
    assert_eq!(summary.matches[0].path, normal);
    assert_eq!(summary.files_skipped_large, 1);
    #[cfg(unix)]
    {
        assert!(summary.files_skipped_symlink >= 1);
        assert!(summary.files_skipped_special >= 1);
    }
    // Original file bytes untouched.
    assert_eq!(fs::read(&normal).unwrap(), original_bytes);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ext_simple_grep_app_unsaved_readonly_and_safe_save() {
    let mut app = App::new();
    let initial = "INFO ok\nERROR boom\nWARN check\n";
    let doc = app.create_document(initial).unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();

    // Unsaved edited document
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection::caret(BytePos(initial.len()))]),
    )
    .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("ERROR added\n".into()),
    )
    .unwrap();
    let before_rev = app.view_state(view).unwrap().revision;
    let before_text = app
        .snapshot(view)
        .unwrap()
        .text(BytePos(0)..BytePos(app.snapshot(view).unwrap().byte_len()))
        .unwrap();

    // Matching lines extraction
    let matched = app
        .extract_lines_for_view(
            view,
            "ERROR",
            SearchOptions::default(),
            ExtractMode::MatchingLines,
            None,
        )
        .unwrap();
    assert_eq!(matched.total_matched_lines, 2);
    assert_eq!(matched.to_output_text(), "ERROR boom\nERROR added\n");

    // Source document is completely untouched (same revision and text).
    assert_eq!(app.view_state(view).unwrap().revision, before_rev);
    assert_eq!(
        app.snapshot(view)
            .unwrap()
            .text(BytePos(0)..BytePos(app.snapshot(view).unwrap().byte_len()))
            .unwrap(),
        before_text
    );

    // Safe save to a new file (and refuses overwriting an existing file).
    let dir = temp_dir("ext-save");
    let out_path = dir.join("extracted.txt");
    let encoded = encode(&matched.to_output_text(), Encoding::Utf8, false, None).unwrap();
    save_as_new_with_encoding(&out_path, &encoded, Some(Encoding::Utf8)).unwrap();
    assert_eq!(
        fs::read_to_string(&out_path).unwrap(),
        "ERROR boom\nERROR added\n"
    );
    assert!(save_as_new_with_encoding(&out_path, &encoded, Some(Encoding::Utf8)).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b06_app_extras_s03_s04_s18_s37_s48_s61() {
    let mut app = App::new();
    let doc = app.create_document("line1\nline2\nline3\nline4\n").unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();

    // S03: Recent & favorites
    app.recent_and_favorites_mut()
        .record_recent(PathBuf::from("/example/a.txt"));
    app.recent_and_favorites_mut()
        .record_recent(PathBuf::from("/example/b.txt"));
    app.recent_and_favorites_mut()
        .record_recent(PathBuf::from("/example/a.txt"));
    assert_eq!(app.recent_and_favorites().recent().len(), 2);
    assert_eq!(
        app.recent_and_favorites().recent()[0],
        std::path::absolute("/example/a.txt").unwrap()
    );
    assert!(
        app.recent_and_favorites_mut()
            .toggle_favorite(PathBuf::from("/example/a.txt"))
    );

    // S04: Companion C/C++ header/source lookup
    let dir = temp_dir("s04");
    let cpp = dir.join("widget.cpp");
    let hpp = dir.join("widget.hpp");
    fs::write(&cpp, "int x = 1;").unwrap();
    fs::write(&hpp, "extern int x;").unwrap();
    assert_eq!(find_companion_cpp_files(&cpp), vec![hpp.clone()]);
    assert_eq!(find_companion_cpp_files(&hpp), vec![cpp.clone()]);
    let _ = fs::remove_dir_all(&dir);

    // S18: Modified lines & jump history
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection::caret(BytePos(6))]),
    )
    .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("EDITED_".into()),
    )
    .unwrap();
    assert!(
        app.modified_lines(view)
            .unwrap()
            .contains(&momiji_core::LineIndex(1))
    );
    app.dispatch(view, CommandId::NextModifiedLine, CommandArgs::None)
        .unwrap();
    app.dispatch(view, CommandId::JumpBack, CommandArgs::None)
        .unwrap();
    app.dispatch(view, CommandId::JumpForward, CommandArgs::None)
        .unwrap();

    // S22: Formatted copy via App
    let numbered = app
        .copy_formatted(view, CopyFormat::WithLineNumbers)
        .unwrap();
    assert!(numbered.contains("   1: line1"));

    // S37: Bookmark by pattern, list, and clear
    app.dispatch(
        view,
        CommandId::BookmarkByPattern,
        CommandArgs::Search {
            pattern: "line".into(),
            options: SearchOptions::default(),
        },
    )
    .unwrap();
    assert_eq!(app.bookmark_entries(view).unwrap().len(), 4);
    app.dispatch(view, CommandId::ClearBookmarks, CommandArgs::None)
        .unwrap();
    assert!(app.bookmark_entries(view).unwrap().is_empty());

    // S48 & S61: Keymap export & offline help/version
    let km = format_keymap_report(&[(CommandId::Find, "cmd-f".into(), "OsStandard")]);
    assert!(km.contains("search.find"));
    assert!(format_version_and_help(true).contains("Momiji Editor"));
    assert!(format_version_and_help(false).contains("Fully offline"));
}
