// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-6-R1 verification suite (B-A6-01).
//!
//! These tests are deterministic: they do not rely on `sleep` races. They bind
//! a preview observation, mutate or replace the path, and assert that a scan
//! refuses to produce a verdict for a different object. They also verify that a
//! finished verdict can be invalidated by re-observing the path.

use std::fs::{self, File, FileTimes};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use momiji_storage::folder_compare::{FolderMemoryBudget, FolderMemoryLease};
use momiji_storage::large_compare::{
    FileObservation, LargeCompareError, LargeComparison, compare_large_files_observed, observe_file,
};

struct TestBudget;

impl FolderMemoryBudget for TestBudget {
    fn try_reserve(&self, bytes: usize) -> Option<FolderMemoryLease> {
        Some(FolderMemoryLease::new(bytes, ()))
    }
}

struct NoBudget;

impl FolderMemoryBudget for NoBudget {
    fn try_reserve(&self, _bytes: usize) -> Option<FolderMemoryLease> {
        None
    }
}

fn make_temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!(
        "momiji-a6-r1-{label}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn observe(path: &Path) -> FileObservation {
    observe_file(path).expect("observe comparison file")
}

fn scan(
    left: &Path,
    right: &Path,
    expected: [Option<FileObservation>; 2],
) -> Result<momiji_storage::large_compare::ObservedComparison, LargeCompareError> {
    let cancel = AtomicBool::new(false);
    compare_large_files_observed(left, right, expected, &TestBudget, &cancel, |_, _| {})
}

#[test]
fn identical_files_bind_the_preview_observation() {
    let root = make_temp_dir("identical");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    fs::write(&left, b"same bytes\n").unwrap();
    fs::write(&right, b"same bytes\n").unwrap();
    let expected = [Some(observe(&left)), Some(observe(&right))];

    let observed = scan(&left, &right, expected).expect("scan unchanged files");
    assert_eq!(observed.outcome, LargeComparison::Identical);
    assert_eq!(
        [observed.left, observed.right],
        [expected[0].unwrap(), expected[1].unwrap()]
    );
    assert_eq!(observe(&left), expected[0].unwrap());
    assert_eq!(observe(&right), expected[1].unwrap());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn first_difference_uses_the_bound_preview_generation() {
    let root = make_temp_dir("different");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    fs::write(&left, b"abcXdef\n").unwrap();
    fs::write(&right, b"abcYdef\n").unwrap();
    let expected = [Some(observe(&left)), Some(observe(&right))];

    let observed = scan(&left, &right, expected).expect("scan changed files");
    assert_eq!(
        observed.outcome,
        LargeComparison::Different { first_byte: 3 }
    );
    assert_eq!(observed.left, expected[0].unwrap());
    assert_eq!(observed.right, expected[1].unwrap());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn replacement_after_preview_is_rejected() {
    let root = make_temp_dir("replace-after-preview");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    fs::write(&left, b"preview-left\n").unwrap();
    fs::write(&right, b"preview-right\n").unwrap();
    let expected = [Some(observe(&left)), Some(observe(&right))];

    // Replace the left path with a different file before the compare worker
    // starts. A verdict for the new bytes must not be reported as the preview's.
    fs::write(&left, b"replacement-left\n").unwrap();
    let outcome = scan(&left, &right, expected);
    assert!(matches!(outcome, Err(LargeCompareError::Changed)));

    // The original file bytes were not modified by the failed scan.
    assert_eq!(fs::read(&left).unwrap(), b"replacement-left\n");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn same_size_and_preserved_mtime_content_change_is_rejected() {
    let root = make_temp_dir("same-size-mtime");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    fs::write(&left, b"AAAA\n").unwrap();
    fs::write(&right, b"AAAA\n").unwrap();
    let expected = [Some(observe(&left)), Some(observe(&right))];
    let original_mtime = fs::metadata(&left).unwrap().modified().unwrap();

    fs::write(&left, b"BBBB\n").unwrap();
    let file = File::options().write(true).open(&left).unwrap();
    file.set_times(FileTimes::new().set_modified(original_mtime))
        .unwrap();

    let outcome = scan(&left, &right, expected);
    assert!(matches!(outcome, Err(LargeCompareError::Changed)));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn delete_and_recreate_is_rejected() {
    let root = make_temp_dir("delete-recreate");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    fs::write(&left, b"before\n").unwrap();
    fs::write(&right, b"before\n").unwrap();
    let expected = [Some(observe(&left)), Some(observe(&right))];

    fs::remove_file(&left).unwrap();
    fs::write(&left, b"after!\n").unwrap();

    let outcome = scan(&left, &right, expected);
    assert!(matches!(outcome, Err(LargeCompareError::Changed)));
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn symlink_substitution_is_rejected() {
    use std::os::unix::fs::symlink;

    let root = make_temp_dir("symlink");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    let target = root.join("target.bin");
    fs::write(&left, b"before\n").unwrap();
    fs::write(&right, b"before\n").unwrap();
    fs::write(&target, b"before\n").unwrap();
    let expected = [Some(observe(&left)), Some(observe(&right))];

    fs::remove_file(&left).unwrap();
    symlink(&target, &left).unwrap();

    assert!(matches!(
        observe_file(&left),
        Err(LargeCompareError::Changed)
    ));
    assert!(matches!(
        scan(&left, &right, expected),
        Err(LargeCompareError::Changed)
    ));
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn hardlinked_source_is_rejected() {
    let root = make_temp_dir("hardlink");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    let link = root.join("link.bin");
    fs::write(&left, b"bytes\n").unwrap();
    fs::write(&right, b"bytes\n").unwrap();
    fs::hard_link(&left, &link).unwrap();

    assert!(matches!(
        observe_file(&left),
        Err(LargeCompareError::Changed)
    ));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn post_scan_external_change_invalidates_the_observation() {
    let root = make_temp_dir("post-scan");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    fs::write(&left, b"stable-bytes\n").unwrap();
    fs::write(&right, b"stable-bytes\n").unwrap();
    let observed = scan(&left, &right, [None, None]).expect("initial scan");
    assert_eq!(observed.outcome, LargeComparison::Identical);
    assert_eq!(observe_file(&left).unwrap(), observed.left);
    assert_eq!(observe_file(&right).unwrap(), observed.right);

    fs::write(&left, b"external-change\n").unwrap();
    assert_ne!(observe_file(&left).unwrap(), observed.left);
    assert_eq!(observe_file(&right).unwrap(), observed.right);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn budget_failure_reports_no_verdict() {
    let root = make_temp_dir("budget");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    fs::write(&left, b"left\n").unwrap();
    fs::write(&right, b"right\n").unwrap();
    let cancel = AtomicBool::new(false);
    let result =
        compare_large_files_observed(&left, &right, [None, None], &NoBudget, &cancel, |_, _| {});
    assert!(matches!(result, Err(LargeCompareError::Budget)));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn missing_file_reports_changed() {
    let root = make_temp_dir("missing");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    fs::write(&left, b"left\n").unwrap();
    fs::write(&right, b"right\n").unwrap();
    let expected = [Some(observe(&left)), Some(observe(&right))];
    fs::remove_file(&left).unwrap();
    assert!(matches!(
        scan(&left, &right, expected),
        Err(LargeCompareError::Changed)
    ));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn cancelled_scan_has_no_verdict() {
    let root = make_temp_dir("cancel");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    let payload = vec![b'a'; 1024 * 1024];
    {
        let mut file = File::create(&left).unwrap();
        file.write_all(&payload).unwrap();
    }
    fs::write(&right, vec![b'a'; 1024 * 1024]).unwrap();
    let cancel = AtomicBool::new(true);
    let observed =
        compare_large_files_observed(&left, &right, [None, None], &TestBudget, &cancel, |_, _| {})
            .expect("cancelled scan still reports observations");
    assert_eq!(observed.outcome, LargeComparison::Cancelled);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn observation_is_stable_across_repeated_reads() {
    let root = make_temp_dir("stable");
    let path = root.join("stable.bin");
    fs::write(&path, b"unchanged\n").unwrap();
    let first = observe(&path);
    let second = observe(&path);
    let third = observe(&path);
    assert_eq!(first, second);
    assert_eq!(second, third);
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn modification_during_scan_is_rejected() {
    use std::os::unix::fs::FileExt;
    use std::sync::atomic::AtomicBool;

    let root = make_temp_dir("mid-scan");
    let left = root.join("left.bin");
    let right = root.join("right.bin");
    let payload = vec![b'A'; 4 * 1024 * 1024];
    fs::write(&left, &payload).unwrap();
    fs::write(&right, &payload).unwrap();
    let expected = [Some(observe(&left)), Some(observe(&right))];

    let mut mutated = false;
    let cancel = AtomicBool::new(false);
    let result = compare_large_files_observed(
        &left,
        &right,
        expected,
        &TestBudget,
        &cancel,
        |done, total| {
            // Deterministically mutate after the first verified chunk, while the
            // scan is still running. The final revalidation must reject the run.
            if !mutated && done > 0 && done < total {
                mutated = true;
                let file = std::fs::OpenOptions::new().write(true).open(&left).unwrap();
                file.write_at(b"B", 0).unwrap();
            }
        },
    );
    assert!(mutated, "the scan must have reached the mutation point");
    assert!(matches!(result, Err(LargeCompareError::Changed)));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn scroll_read_after_external_change_is_rejected() {
    use momiji_storage::{LargeFileLimits, LargeFileView};

    let root = make_temp_dir("scroll-change");
    let path = root.join("view.bin");
    fs::write(&path, vec![b'A'; 2 * 1024 * 1024]).unwrap();
    let mut view = LargeFileView::open_comparison(&path, LargeFileLimits::default()).unwrap();
    view.read_comparison_viewport(0, 30).expect("initial view");
    fs::write(&path, vec![b'B'; 2 * 1024 * 1024]).unwrap();
    assert!(
        view.read_comparison_viewport(1024, 30).is_err(),
        "a scroll read after an external change must not return a viewport"
    );
    let _ = fs::remove_dir_all(root);
}

// ---------------------------------------------------------------------------
// B-A6-03: many-hunk ordering / dedup / selection isolation / undo-redo.
// ---------------------------------------------------------------------------

#[test]
fn many_hunks_sort_dedup_selection_isolation_and_undo_redo() {
    use momiji_app::diff_session::{DiffSession, DiffSideSource};
    use momiji_app::{App, CommandArgs, CommandId, Mode};
    use momiji_core::diff::{DiffOptions, MergeDirection, MergeSelection};

    const LINES: usize = 4_000;
    let mut left_text = String::new();
    let mut right_text = String::new();
    for index in 0..LINES {
        if index % 2 == 0 {
            let line = format!("base {index}\n");
            left_text.push_str(&line);
            right_text.push_str(&line);
        } else {
            left_text.push_str(&format!("L{index}\n"));
            right_text.push_str(&format!("R{index}\n"));
        }
    }

    let mut app = App::new();
    let left_doc = app.create_document(&left_text).unwrap();
    let right_doc = app.create_document(&right_text).unwrap();
    let left_view = app.add_view(left_doc, Mode::Text).unwrap();
    let right_view = app.add_view(right_doc, Mode::Text).unwrap();
    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: left_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: right_view,
            read_only: false,
        },
        DiffOptions::default(),
    );
    session.run_compare_sync(&app).unwrap();
    let hunks = session.latest_result().expect("many hunks").hunks.clone();
    assert!(hunks.len() >= LINES / 2 - 1);

    let text_of = |app: &App, view: momiji_app::ViewId| {
        let snapshot = app.snapshot(view).unwrap();
        snapshot
            .text(momiji_core::BytePos(0)..momiji_core::BytePos(snapshot.byte_len()))
            .unwrap()
    };

    // 1. Half of the hunks, reversed and with duplicates: only the selected odd
    //    lines change; unselected odd lines remain byte-identical.
    let selected_hunk = hunks[0].clone();
    let unselected_hunk = hunks[1].clone();
    let right_lines_before: Vec<String> = right_text.lines().map(str::to_owned).collect();
    let selected_before = right_lines_before[selected_hunk.right_lines.start].clone();
    let unselected_before = right_lines_before[unselected_hunk.right_lines.start].clone();

    let mut subset: Vec<usize> = hunks.iter().step_by(2).map(|hunk| hunk.id).collect();
    subset.reverse();
    let duplicate_prefix: Vec<usize> = subset.iter().copied().take(8).collect();
    subset.extend(duplicate_prefix);
    let leased = session
        .prepare_merge_transaction(
            &app,
            MergeDirection::LeftToRight,
            MergeSelection::MultipleHunks(subset),
        )
        .unwrap();
    session.apply_leased_merge(&mut app, leased).unwrap();
    let after_subset = text_of(&app, right_view);
    let right_lines_after: Vec<String> = after_subset.lines().map(str::to_owned).collect();
    assert_eq!(
        right_lines_after[unselected_hunk.right_lines.start],
        unselected_before
    );
    assert_ne!(
        right_lines_after[selected_hunk.right_lines.start],
        selected_before
    );
    assert!(right_lines_after[selected_hunk.right_lines.start].starts_with('L'));

    // 2. Undo restores the original and redo re-applies the same selection.
    app.dispatch(right_view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    assert_eq!(text_of(&app, right_view), right_text);
    app.dispatch(right_view, CommandId::Redo, CommandArgs::None)
        .unwrap();
    assert_eq!(text_of(&app, right_view), after_subset);

    // 3. All hunks (again reversed and duplicated) in the opposite direction.
    app.dispatch(right_view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    session.run_compare_sync(&app).unwrap();
    let mut all_ids: Vec<usize> = session
        .latest_result()
        .unwrap()
        .hunks
        .iter()
        .map(|hunk| hunk.id)
        .rev()
        .collect();
    all_ids.extend(all_ids.iter().copied().take(3).collect::<Vec<_>>());
    let leased = session
        .prepare_merge_transaction(
            &app,
            MergeDirection::RightToLeft,
            MergeSelection::MultipleHunks(all_ids),
        )
        .unwrap();
    session.apply_leased_merge(&mut app, leased).unwrap();
    assert_eq!(text_of(&app, left_view), right_text);

    session.close();
    assert_eq!(session.memory_usage().reserved_bytes, 0);
}

// ---------------------------------------------------------------------------
// B-A6-03: representative non-UTF-8 saves through the shared Document/View path.
// ---------------------------------------------------------------------------

#[test]
fn shared_view_direct_edit_saves_cp932_and_utf16_bytes() {
    use momiji_app::{App, CommandArgs, CommandId, CommandResult, Mode, OpenDocument};
    use momiji_storage::{Encoding, encode};

    let root = make_temp_dir("save-encodings");

    // CP932 (Shift_JIS) with CRLF.
    let cp932 = root.join("cp932.txt");
    let cp932_original = "古い\r\n";
    fs::write(
        &cp932,
        encode(cp932_original, Encoding::ShiftJis, false, None).unwrap(),
    )
    .unwrap();
    let mut app = App::new();
    let doc = app
        .attach_opened(OpenDocument::load(&cp932, Some(Encoding::ShiftJis)).unwrap())
        .unwrap();
    let primary = app.add_view(doc, Mode::Text).unwrap();
    let shared = app.add_view(doc, Mode::Text).unwrap();
    assert_eq!(app.document_view_count(doc), 2);
    app.dispatch(
        primary,
        CommandId::ReplaceSelection,
        CommandArgs::Text("新".into()),
    )
    .unwrap();
    // Both views of the shared Document see the edit.
    let shared_text = {
        let snapshot = app.snapshot(shared).unwrap();
        snapshot
            .text(momiji_core::BytePos(0)..momiji_core::BytePos(snapshot.byte_len()))
            .unwrap()
    };
    assert_eq!(shared_text, "新古い\r\n");
    let job = match app
        .dispatch(shared, CommandId::Save, CommandArgs::None)
        .unwrap()
    {
        CommandResult::SaveRequested(job) => job,
        _ => panic!("expected SaveRequested"),
    };
    app.complete_save(job.run()).expect("CP932 save");
    let expected = encode("新古い\r\n", Encoding::ShiftJis, false, None).unwrap();
    assert_eq!(fs::read(&cp932).unwrap(), expected);

    // UTF-16LE with BOM, CRLF preserved.
    let utf16 = root.join("utf16.txt");
    fs::write(
        &utf16,
        encode("前\r\n", Encoding::Utf16Le, true, None).unwrap(),
    )
    .unwrap();
    let doc16 = app
        .attach_opened(OpenDocument::load(&utf16, None).unwrap())
        .unwrap();
    let view16 = app.add_view(doc16, Mode::Text).unwrap();
    app.dispatch(
        view16,
        CommandId::ReplaceSelection,
        CommandArgs::Text("後".into()),
    )
    .unwrap();
    let job = match app
        .dispatch(view16, CommandId::Save, CommandArgs::None)
        .unwrap()
    {
        CommandResult::SaveRequested(job) => job,
        _ => panic!("expected SaveRequested"),
    };
    app.complete_save(job.run()).expect("UTF-16 save");
    let expected16 = encode("後前\r\n", Encoding::Utf16Le, true, None).unwrap();
    assert_eq!(fs::read(&utf16).unwrap(), expected16);

    // Undo/Redo keeps the shared Document consistent and saveable.
    app.dispatch(view16, CommandId::Undo, CommandArgs::None)
        .unwrap();
    let undone = {
        let snapshot = app.snapshot(view16).unwrap();
        snapshot
            .text(momiji_core::BytePos(0)..momiji_core::BytePos(snapshot.byte_len()))
            .unwrap()
    };
    assert_eq!(undone, "前\r\n");
    app.dispatch(view16, CommandId::Redo, CommandArgs::None)
        .unwrap();
    let redone = {
        let snapshot = app.snapshot(view16).unwrap();
        snapshot
            .text(momiji_core::BytePos(0)..momiji_core::BytePos(snapshot.byte_len()))
            .unwrap()
    };
    assert_eq!(redone, "後前\r\n");
    let _ = fs::remove_dir_all(root);
}
