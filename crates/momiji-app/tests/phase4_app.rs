// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use momiji_app::grep::{GrepControl, GrepRequest, run_grep};
use momiji_app::settings::{
    CompatibilityProfile, CompatibilityStatus, HIGHLIGHT_CURRENT_LINE_KEY, Issue,
    MATCH_BRACKETS_KEY, OperatingSystem, ResolvedSettings, SETTINGS_SCHEMA_VERSION,
    SHOW_WHITESPACE_KEY, SYNTAX_HIGHLIGHT_KEY, SettingsLayer, SettingsLayers, Source,
};
use momiji_app::{App, AppError, CommandArgs, CommandId, CommandResult, Mode};
use momiji_core::{BytePos, EditError, FileType, LineIndex, SearchOptions, Selection};
use momiji_storage::{Encoding, encode};

fn body(app: &App, view: momiji_app::ViewId) -> String {
    app.snapshot(view).unwrap().chunks().collect()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!(
            "momiji-p4-test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn app_dispatches_phase4_edit_navigation_bookmark_and_search_commands() {
    let mut app = App::new();
    let doc = app.create_document("alpha\nbeta\ngamma\n").unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    app.focus(view).unwrap();

    // Bookmark line 2 ("gamma") and verify it follows line duplication above it
    app.dispatch(view, CommandId::GotoLine, CommandArgs::Line(3))
        .unwrap();
    app.dispatch(view, CommandId::ToggleBookmark, CommandArgs::None)
        .unwrap();
    assert_eq!(app.bookmarks(view).unwrap(), vec![LineIndex(2)]);

    app.dispatch(view, CommandId::GotoLine, CommandArgs::Line(1))
        .unwrap();
    app.dispatch(view, CommandId::DuplicateLines, CommandArgs::None)
        .unwrap();
    assert_eq!(body(&app, view), "alpha\nalpha\nbeta\ngamma\n");
    assert_eq!(app.bookmarks(view).unwrap(), vec![LineIndex(3)]);

    // NextBookmark jumps to line 3 ("gamma")
    app.dispatch(view, CommandId::NextBookmark, CommandArgs::None)
        .unwrap();
    let head = app.view_state(view).unwrap().selections[0].head;
    assert_eq!(
        app.snapshot(view).unwrap().byte_to_line(head).unwrap(),
        LineIndex(3)
    );

    // Search + ReplaceAll + History + Undo
    let res = app
        .dispatch(
            view,
            CommandId::ReplaceAll,
            CommandArgs::Replace {
                pattern: "alpha".into(),
                replacement: "ALPHA".into(),
                options: SearchOptions::default(),
            },
        )
        .unwrap();
    assert!(matches!(res, CommandResult::Count(2)));
    assert_eq!(body(&app, view), "ALPHA\nALPHA\nbeta\ngamma\n");
    assert_eq!(app.search_history(), &["alpha".to_owned()]);
    assert_eq!(app.replace_history(), &["ALPHA".to_owned()]);

    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    assert_eq!(body(&app, view), "alpha\nalpha\nbeta\ngamma\n");

    // FileType cycle does not alter document content or dirty state
    let before_rev = app.view_state(view).unwrap().revision;
    assert_eq!(app.file_type(view).unwrap(), FileType::PlainText);
    app.dispatch(view, CommandId::CycleFileType, CommandArgs::None)
        .unwrap();
    assert_eq!(app.file_type(view).unwrap(), FileType::Rust);
    assert_eq!(app.view_state(view).unwrap().revision, before_rev);
}

#[test]
fn read_only_document_allows_search_and_rejects_replace() {
    let dir = TempDir::new("ro-search");
    let path = dir.0.join("invalid.txt");
    fs::write(&path, [b'f', b'o', b'o', 0xff, b'b', b'a', b'r']).unwrap();
    let opened = momiji_app::OpenDocument::load(path, Some(Encoding::Utf8)).unwrap();
    let mut app = App::new();
    let doc = app.attach_opened(opened).unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    app.focus(view).unwrap();
    assert!(app.view_state(view).unwrap().read_only);

    let found = app
        .dispatch(
            view,
            CommandId::FindNext,
            CommandArgs::Search {
                pattern: "foo".into(),
                options: SearchOptions {
                    wrap_around: true,
                    ..Default::default()
                },
            },
        )
        .unwrap();
    assert!(matches!(found, CommandResult::Count(1)));

    let err = app.dispatch(
        view,
        CommandId::ReplaceAll,
        CommandArgs::Replace {
            pattern: "foo".into(),
            replacement: "baz".into(),
            options: SearchOptions::default(),
        },
    );
    assert!(matches!(err, Err(AppError::Edit(EditError::ReadOnly))));
}

#[test]
fn grep_handles_japanese_encodings_exclusions_binary_symlinks_permissions_and_cancel() {
    let dir = TempDir::new("grep");
    let sub = dir.0.join("sub");
    let ignored = dir.0.join("target");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&ignored).unwrap();

    // UTF-8 Japanese file
    fs::write(dir.0.join("a.rs"), "fn main() { // 東京タワー\n}\n").unwrap();
    // CP932 / Shift_JIS Japanese file
    let sjis = encode("東京メトロ\r\n", Encoding::Cp932, false, None).unwrap();
    fs::write(sub.join("b.txt"), sjis).unwrap();
    // Excluded directory file
    fs::write(ignored.join("ignored.rs"), "東京 ignored\n").unwrap();
    // Binary file containing NUL bytes
    fs::write(dir.0.join("bin.dat"), "abc\0\0東京\0xyz".as_bytes()).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // Symlink loop pointing back to root must be skipped safely
        symlink(&dir.0, dir.0.join("loop")).unwrap();
    }

    let req = GrepRequest::new(dir.0.clone(), "東京".into(), SearchOptions::default());
    let control = GrepControl::new();
    let summary = run_grep(&req, &control).unwrap();
    assert!(!summary.cancelled);
    assert_eq!(summary.matches.len(), 2);
    assert_eq!(summary.files_skipped_binary, 1);
    #[cfg(unix)]
    assert_eq!(summary.files_skipped_symlink, 1);

    // File pattern filter (*.rs only)
    let mut rs_req = req.clone();
    rs_req.file_pattern = "*.rs".into();
    let rs_summary = run_grep(&rs_req, &GrepControl::new()).unwrap();
    assert_eq!(rs_summary.matches.len(), 1);
    assert!(rs_summary.matches[0].path.ends_with("a.rs"));

    // Pre-cancelled control stops immediately with 0 matches
    let cancel = GrepControl::new();
    cancel.cancel();
    let cancelled = run_grep(&req, &cancel).unwrap();
    assert!(cancelled.cancelled);
    assert!(cancelled.matches.is_empty());

    // Permission denied file does not abort grep
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.0.join("secret.txt");
        fs::write(&locked, "東京 secret").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let perm_summary = run_grep(&req, &GrepControl::new()).unwrap();
        assert_eq!(perm_summary.permission_errors, 1);
        assert_eq!(perm_summary.matches.len(), 2);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn settings_resolve_phase4_display_keys_and_sakura_unmeasured_status() {
    let mut user = BTreeMap::new();
    user.insert(SHOW_WHITESPACE_KEY.into(), "true".into());
    user.insert(HIGHLIGHT_CURRENT_LINE_KEY.into(), "false".into());
    user.insert(MATCH_BRACKETS_KEY.into(), "true".into());
    user.insert(SYNTAX_HIGHLIGHT_KEY.into(), "false".into());
    user.insert("keys.search.find".into(), "Cmd+Alt+F".into()); // conflicts with Replace
    let user_layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, user).unwrap();

    let resolved = ResolvedSettings::resolve(
        OperatingSystem::MacOs,
        CompatibilityProfile::Sakura,
        SettingsLayers {
            user: Some(&user_layer),
            ..Default::default()
        },
    );
    assert_eq!(resolved.compatibility, CompatibilityStatus::Unmeasured);
    assert!(resolved.show_whitespace.value);
    assert_eq!(resolved.show_whitespace.source, Source::User);
    assert!(!resolved.highlight_current_line.value);
    assert!(!resolved.syntax_highlight.value);
    assert!(
        resolved
            .diagnostics
            .iter()
            .any(|d| { d.key == "keys.search.find" && d.issue == Issue::ConflictingShortcut })
    );
}

#[test]
fn phase4_selection_and_conversion_keep_utf8_boundaries() {
    let mut app = App::new();
    let doc = app.create_document("前😀abc後").unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    app.focus(view).unwrap();
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(app.snapshot(view).unwrap().byte_len()),
        }]),
    )
    .unwrap();
    app.dispatch(view, CommandId::TransformUppercase, CommandArgs::None)
        .unwrap();
    assert_eq!(body(&app, view), "前😀ABC後");
}
