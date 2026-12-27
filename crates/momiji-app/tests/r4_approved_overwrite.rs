// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R4 E-01 regression on the real `App::prepare_approved_conflict_overwrite`
//! streaming path.

use std::path::PathBuf;

use momiji_app::{App, CommandArgs, CommandId, Mode, OpenDocument, SaveStatus};
use momiji_storage::FileFingerprint;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "momiji-r4-overwrite-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open_edited(tag: &str) -> (App, momiji_app::ViewId, PathBuf) {
    let dir = temp_dir(tag);
    let path = dir.join("doc.txt");
    std::fs::write(&path, b"BASE\n").unwrap();
    let mut app = App::new();
    let opened = OpenDocument::load(&path, None).unwrap();
    let document = app.attach_opened(opened).unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("NEW ".into()),
    )
    .unwrap();
    (app, view, path)
}

#[test]
fn r4_approved_conflict_overwrite_streams_new_generation() {
    let (mut app, view, path) = open_edited("ok");
    std::fs::write(&path, b"EXTERNAL\n").unwrap();
    let approved = FileFingerprint::capture(&path, u64::MAX).unwrap();
    let state = app.view_state(view).unwrap();
    let job = app
        .prepare_approved_conflict_overwrite(view, state.document, state.revision, approved)
        .unwrap();
    app.complete_save(job.run_streaming())
        .expect("approved save");
    assert_eq!(std::fs::read(&path).unwrap(), b"NEW BASE\n");
    let state = app.view_state(view).unwrap();
    assert_eq!(state.save, SaveStatus::Saved);
    assert!(!state.dirty);
}

#[test]
fn r4_approved_conflict_overwrite_rejects_change_after_approval_before_job() {
    let (mut app, view, path) = open_edited("before-job");
    std::fs::write(&path, b"EXTERNAL\n").unwrap();
    let approved = FileFingerprint::capture(&path, u64::MAX).unwrap();
    std::fs::write(&path, b"CHANGED AFTER APPROVAL\n").unwrap();
    let state = app.view_state(view).unwrap();
    let job = app
        .prepare_approved_conflict_overwrite(view, state.document, state.revision, approved)
        .unwrap();
    assert!(app.complete_save(job.run_streaming()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"CHANGED AFTER APPROVAL\n");
    let state = app.view_state(view).unwrap();
    assert!(state.dirty);
    assert_eq!(state.save, SaveStatus::Conflicted);
}

#[test]
fn r4_approved_conflict_overwrite_rejects_change_after_job_created() {
    let (mut app, view, path) = open_edited("after-job");
    std::fs::write(&path, b"EXTERNAL\n").unwrap();
    let approved = FileFingerprint::capture(&path, u64::MAX).unwrap();
    let state = app.view_state(view).unwrap();
    let job = app
        .prepare_approved_conflict_overwrite(view, state.document, state.revision, approved)
        .unwrap();
    std::fs::write(&path, b"CHANGED AFTER JOB\n").unwrap();
    assert!(app.complete_save(job.run_streaming()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"CHANGED AFTER JOB\n");
    assert!(app.view_state(view).unwrap().dirty);
}

#[test]
fn r4_approved_conflict_overwrite_preserves_snapshot_and_later_edits() {
    let (mut app, view, path) = open_edited("later-edit");
    std::fs::write(&path, b"EXTERNAL\n").unwrap();
    let approved = FileFingerprint::capture(&path, u64::MAX).unwrap();
    let state = app.view_state(view).unwrap();
    let job = app
        .prepare_approved_conflict_overwrite(view, state.document, state.revision, approved)
        .unwrap();
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![momiji_core::Selection::caret(momiji_core::BytePos(0))]),
    )
    .unwrap();
    app.dispatch(
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("LATER ".into()),
    )
    .unwrap();
    app.complete_save(job.run_streaming())
        .expect("save snapshot");
    assert_eq!(std::fs::read(&path).unwrap(), b"NEW BASE\n");
    let state = app.view_state(view).unwrap();
    assert!(state.dirty, "later edit must remain unsaved");
    assert_eq!(
        app.snapshot(view).unwrap().chunks().collect::<String>(),
        "LATER NEW BASE\n"
    );
}
