// SPDX-License-Identifier: Apache-2.0

//! Phase 5-FINAL-R1 automated verification tests:
//! - B-FINAL-01: Independent Text vs Outline display settings & persistence
//! - B-FINAL-02: Safe atomic settings save/load (SafeDir, LoadedFile, schema version, symlink,
//!   external modification conflict, permission denied, unknown key preservation)
//! - S41 (AT-S41): Safe lazy File Tree (SafeDir, symlink/cycle refusal, permission denied,
//!   external delete/rename refresh, exclude/hidden, Japanese/Unicode/spaces,
//!   2,500+ file scan performance & cooperative cancellation)

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use momiji_app::file_tree::{
    FileTreeEntryKind, FileTreeError, FileTreeModel, FileTreeOptions, scan_directory_safe,
};
use momiji_app::settings::{
    CompatibilityProfile, FILE_TREE_EXCLUDE_KEY, FILE_TREE_ROOT_KEY, FILE_TREE_SHOW_HIDDEN_KEY,
    OUTLINE_HIGHLIGHT_CURRENT_LINE_KEY, OUTLINE_SHOW_EOF_KEY, OUTLINE_SHOW_LINE_NUMBERS_KEY,
    OUTLINE_SHOW_NEWLINES_KEY, OUTLINE_SHOW_RULER_KEY, OUTLINE_SHOW_WHITESPACE_KEY,
    OperatingSystem, ResolvedSettings, SETTINGS_SCHEMA_VERSION, SHOW_NEWLINES_KEY, SHOW_RULER_KEY,
    SHOW_WHITESPACE_KEY, SettingsFileError, SettingsLayer, SettingsLayers,
};
use momiji_storage::SaveError;

fn temp_dir(label: &str) -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = base.join(format!(
        "momiji-p5r1-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ---------------------------------------------------------------------------
// B-FINAL-01: Independent Text vs Outline display settings
// ---------------------------------------------------------------------------

#[test]
fn bfinal01_text_and_outline_display_settings_are_independent_and_persisted() {
    let dir = temp_dir("bfinal01");
    let path = dir.join("settings.toml");

    // Defaults: Text ON, Outline ruler/visible marks OFF (line numbers & current line ON).
    let defaults = ResolvedSettings::resolve(
        OperatingSystem::MacOs,
        CompatibilityProfile::Momiji,
        SettingsLayers::default(),
    );
    assert!(defaults.show_ruler.value);
    assert!(defaults.show_whitespace.value);
    assert!(defaults.show_newlines.value);
    assert!(!defaults.outline_show_ruler.value);
    assert!(!defaults.outline_show_whitespace.value);
    assert!(!defaults.outline_show_newlines.value);
    assert!(!defaults.outline_show_eof.value);
    assert!(defaults.outline_show_line_numbers.value);
    assert!(defaults.outline_highlight_current_line.value);

    // Explicitly enable ruler/newlines in Outline while disabling them in Text; persist & reload.
    let mut entries = BTreeMap::new();
    entries.insert(SHOW_RULER_KEY.into(), "false".into());
    entries.insert(SHOW_WHITESPACE_KEY.into(), "false".into());
    entries.insert(SHOW_NEWLINES_KEY.into(), "false".into());
    entries.insert(OUTLINE_SHOW_RULER_KEY.into(), "true".into());
    entries.insert(OUTLINE_SHOW_WHITESPACE_KEY.into(), "true".into());
    entries.insert(OUTLINE_SHOW_NEWLINES_KEY.into(), "true".into());
    entries.insert(OUTLINE_SHOW_EOF_KEY.into(), "false".into());
    entries.insert(OUTLINE_SHOW_LINE_NUMBERS_KEY.into(), "false".into());
    entries.insert(OUTLINE_HIGHLIGHT_CURRENT_LINE_KEY.into(), "true".into());
    entries.insert(FILE_TREE_ROOT_KEY.into(), "/tmp/example".into());
    entries.insert(FILE_TREE_SHOW_HIDDEN_KEY.into(), "true".into());
    entries.insert(FILE_TREE_EXCLUDE_KEY.into(), ".git,dist".into());
    let layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, entries).expect("layer");

    let (_, mut handle) = SettingsLayer::load_checked(&path).expect("missing handle");
    layer.save_checked(&mut handle).expect("save checked");

    let (reloaded, _) = SettingsLayer::load_checked(&path).expect("reload checked");
    let reloaded = reloaded.expect("settings present");
    let resolved = ResolvedSettings::resolve(
        OperatingSystem::MacOs,
        CompatibilityProfile::Momiji,
        SettingsLayers {
            user: Some(&reloaded),
            ..Default::default()
        },
    );
    assert!(!resolved.show_ruler.value);
    assert!(!resolved.show_whitespace.value);
    assert!(!resolved.show_newlines.value);
    assert!(resolved.outline_show_ruler.value);
    assert!(resolved.outline_show_whitespace.value);
    assert!(resolved.outline_show_newlines.value);
    assert!(!resolved.outline_show_eof.value);
    assert!(!resolved.outline_show_line_numbers.value);
    assert!(resolved.outline_highlight_current_line.value);
    assert_eq!(
        resolved.file_tree_root.value.as_deref(),
        Some("/tmp/example")
    );
    assert!(resolved.file_tree_show_hidden.value);
    assert_eq!(resolved.file_tree_exclude.value, ".git,dist");

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// B-FINAL-02: Safe settings persistence
// ---------------------------------------------------------------------------

#[test]
fn bfinal02_settings_safe_save_roundtrip_and_unknown_key_preservation() {
    let dir = temp_dir("bfinal02-roundtrip");
    let path = dir.join("settings.toml");

    let initial =
        "schema_version = 1\n\"editor.font_size\" = 18\n\"custom.plugin.flag\" = \"keep_me\"\n";
    fs::write(&path, initial).expect("seed settings");

    let (loaded, mut handle) = SettingsLayer::load_checked(&path).expect("load checked");
    let mut layer = loaded.expect("layer");
    assert_eq!(
        layer
            .entries()
            .get("custom.plugin.flag")
            .map(String::as_str),
        Some("keep_me")
    );
    layer
        .entries_mut()
        .insert(OUTLINE_SHOW_RULER_KEY.into(), "true".into());
    layer.save_checked(&mut handle).expect("atomic save");

    let saved_text = fs::read_to_string(&path).expect("read saved");
    assert!(saved_text.starts_with("schema_version = 1\n"));
    assert!(saved_text.contains("\"custom.plugin.flag\" = \"keep_me\""));
    assert!(saved_text.contains("\"outline.show_ruler\" = true"));

    // No stray temporary files left in directory
    let file_count = fs::read_dir(&dir).expect("readdir").count();
    assert_eq!(file_count, 1, "must not leave temp files behind");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bfinal02_settings_refuses_future_schema_version_without_overwriting() {
    let dir = temp_dir("bfinal02-future");
    let path = dir.join("settings.toml");
    let future_content = "schema_version = 99\n\"future.feature\" = true\n";
    fs::write(&path, future_content).expect("write future settings");

    let err = SettingsLayer::load_checked(&path).expect_err("must reject v99");
    assert!(
        matches!(err, SettingsFileError::UnsupportedSchemaVersion(99)),
        "unexpected error: {err}"
    );
    // File must remain byte-for-byte untouched
    assert_eq!(fs::read_to_string(&path).expect("read"), future_content);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn bfinal02_settings_refuses_symlink_file_and_symlink_parent() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("bfinal02-symlink");
    let victim = dir.join("victim.txt");
    fs::write(&victim, "DO_NOT_OVERWRITE").expect("write victim");

    // 1. Symlink settings file
    let link_settings = dir.join("settings.toml");
    symlink(&victim, &link_settings).expect("symlink file");
    let err = SettingsLayer::load_checked(&link_settings).expect_err("refuse symlink file");
    assert!(matches!(err, SettingsFileError::UnsafePath(_)));
    assert_eq!(
        fs::read_to_string(&victim).expect("read"),
        "DO_NOT_OVERWRITE"
    );

    // 2. Symlink parent directory
    let real_parent = dir.join("real_parent");
    fs::create_dir_all(&real_parent).expect("create real parent");
    let link_parent = dir.join("link_parent");
    symlink(&real_parent, &link_parent).expect("symlink dir");
    let via_link = link_parent.join("settings.toml");
    let err = SettingsLayer::load_checked(&via_link).expect_err("refuse symlink parent");
    assert!(matches!(err, SettingsFileError::UnsafePath(_)));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bfinal02_settings_detects_external_modification_and_preserves_disk() {
    let dir = temp_dir("bfinal02-conflict");
    let path = dir.join("settings.toml");
    fs::write(&path, "schema_version = 1\n\"editor.font_size\" = 15\n").expect("seed");

    let (loaded, mut handle) = SettingsLayer::load_checked(&path).expect("load");
    let mut layer = loaded.expect("layer");

    // External writer modifies settings file with different size/content
    let external = "schema_version = 1\n\"editor.font_size\" = 24\n\"external.key\" = \"kept\"\n";
    fs::write(&path, external).expect("external modify");

    layer
        .entries_mut()
        .insert("editor.font_size".into(), "18".into());
    let err = layer
        .save_checked(&mut handle)
        .expect_err("must detect external modification");
    assert!(
        matches!(err, SettingsFileError::Save(SaveError::Conflict(_))),
        "expected Conflict, got {err}"
    );
    assert_eq!(fs::read_to_string(&path).expect("read"), external);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn bfinal02_settings_reports_permission_denied_cleanly() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("bfinal02-perm");
    let ro_dir = dir.join("readonly");
    fs::create_dir_all(&ro_dir).expect("create ro_dir");
    let path = ro_dir.join("settings.toml");
    fs::write(&path, "schema_version = 1\n\"editor.font_size\" = 15\n").expect("seed");

    let (loaded, mut handle) = SettingsLayer::load_checked(&path).expect("load");
    let mut layer = loaded.expect("layer");
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).expect("chmod 555");

    layer
        .entries_mut()
        .insert("editor.font_size".into(), "20".into());
    let res = layer.save_checked(&mut handle);
    // Restore permissions before assertions so cleanup always succeeds
    let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755));
    assert!(res.is_err(), "save into read-only dir must fail cleanly");
    assert_eq!(
        fs::read_to_string(&path).expect("read"),
        "schema_version = 1\n\"editor.font_size\" = 15\n"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// S41 (AT-S41): Safe lazy File Tree
// ---------------------------------------------------------------------------

#[test]
fn s41_file_tree_lazy_expand_japanese_unicode_spaces_and_root_switch() {
    let dir = temp_dir("s41-basic");
    let root_a = dir.join("プロジェクト A");
    let sub = root_a.join("日本語 フォルダ");
    fs::create_dir_all(&sub).expect("create sub");
    fs::write(root_a.join("README.md"), "# テスト\n").expect("write readme");
    fs::write(sub.join("ノート 01.txt"), "本文").expect("write note");

    let root_b = dir.join("project_b");
    fs::create_dir_all(&root_b).expect("create root_b");
    fs::write(root_b.join("other.rs"), "fn main() {}\n").expect("write other");

    let mut model = FileTreeModel::default();
    model.set_root(Some(root_a.clone()));
    model.refresh_all_sync(None).expect("scan root_a");

    // Lazy: child dir is not expanded yet
    let rows = model.visible_rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].name, "日本語 フォルダ");
    assert_eq!(rows[0].kind, FileTreeEntryKind::Directory);
    assert_eq!(rows[1].name, "README.md");
    assert_eq!(rows[1].kind, FileTreeEntryKind::File);

    // Expand Japanese/space directory and verify nested file path resolution
    let rel_sub = PathBuf::from("日本語 フォルダ");
    model.expand(rel_sub.clone());
    let sub_scan = scan_directory_safe(&root_a, &rel_sub, &model.options, None).expect("scan sub");
    model.apply_scan_result(sub_scan);

    let rows_expanded = model.visible_rows();
    assert_eq!(rows_expanded.len(), 3);
    assert_eq!(rows_expanded[1].depth, 1);
    assert_eq!(rows_expanded[1].name, "ノート 01.txt");
    let open_path = model
        .resolve_open_path(&rows_expanded[1].rel_path)
        .expect("open path");
    assert_eq!(open_path, sub.join("ノート 01.txt"));
    assert!(model.resolve_open_path(&rel_sub).is_none());

    // Switch root cleanly
    model.set_root(Some(root_b.clone()));
    model.refresh_all_sync(None).expect("scan root_b");
    let rows_b = model.visible_rows();
    assert_eq!(rows_b.len(), 1);
    assert_eq!(rows_b[0].name, "other.rs");

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn s41_file_tree_rejects_symlink_root_and_skips_symlink_cycles() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("s41-symlink");
    let real_root = dir.join("real_root");
    let sub = real_root.join("sub");
    fs::create_dir_all(&sub).expect("create sub");
    fs::write(real_root.join("safe.txt"), "ok").expect("write safe");

    // Symlink cycle back to root and symlink to outside file
    symlink(&real_root, sub.join("cycle_to_root")).expect("symlink cycle");
    let outside = dir.join("outside_secret.txt");
    fs::write(&outside, "secret").expect("write outside");
    symlink(&outside, real_root.join("escape.txt")).expect("symlink outside");

    // 1. Symlink root must be rejected
    let link_root = dir.join("link_root");
    symlink(&real_root, &link_root).expect("symlink root");
    let err = scan_directory_safe(&link_root, Path::new(""), &FileTreeOptions::default(), None)
        .expect_err("symlink root refused");
    assert!(matches!(err, FileTreeError::SymlinkRoot));

    // 2. Traversal via ".." must be rejected
    let err = scan_directory_safe(
        &real_root,
        Path::new(".."),
        &FileTreeOptions::default(),
        None,
    )
    .expect_err("parent traversal refused");
    assert!(matches!(err, FileTreeError::InvalidRelativePath));

    // 3. Symlink child is marked SymlinkSkipped and cannot be opened or descended into
    let mut model = FileTreeModel::default();
    model.set_root(Some(real_root.clone()));
    model.expand(PathBuf::from("sub"));
    model.refresh_all_sync(None).expect("refresh");

    let rows = model.visible_rows();
    let cycle_row = rows
        .iter()
        .find(|r| r.name == "cycle_to_root")
        .expect("cycle entry visible as skipped");
    assert_eq!(cycle_row.kind, FileTreeEntryKind::SymlinkSkipped);
    assert!(model.resolve_open_path(&cycle_row.rel_path).is_none());

    let escape_row = rows
        .iter()
        .find(|r| r.name == "escape.txt")
        .expect("escape entry visible as skipped");
    assert_eq!(escape_row.kind, FileTreeEntryKind::SymlinkSkipped);
    assert!(model.resolve_open_path(&escape_row.rel_path).is_none());

    let err_descend = scan_directory_safe(
        &real_root,
        Path::new("sub/cycle_to_root"),
        &FileTreeOptions::default(),
        None,
    )
    .expect_err("must refuse descending into symlink component");
    assert!(matches!(err_descend, FileTreeError::SymlinkComponent(_)));

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn s41_file_tree_handles_permission_denied_and_external_delete_rename() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("s41-perm-ext");
    let locked = dir.join("locked_dir");
    fs::create_dir_all(&locked).expect("create locked");
    fs::write(dir.join("alpha.txt"), "a").expect("write alpha");
    fs::write(dir.join("beta.txt"), "b").expect("write beta");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod 000");

    let mut model = FileTreeModel::default();
    model.set_root(Some(dir.clone()));
    model.expand(PathBuf::from("locked_dir"));
    let refresh_res = model.refresh_all_sync(None);
    // Restore permissions promptly
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));
    refresh_res.expect("refresh must not fail when child dir is unreadable");
    assert!(
        model
            .permission_denied_dirs
            .contains(Path::new("locked_dir")),
        "unreadable child must be recorded cleanly"
    );

    // Select alpha.txt, then externally rename alpha -> gamma and delete beta
    model.selected = Some(PathBuf::from("alpha.txt"));
    fs::rename(dir.join("alpha.txt"), dir.join("gamma.txt")).expect("rename");
    fs::remove_file(dir.join("beta.txt")).expect("remove");

    model
        .refresh_all_sync(None)
        .expect("refresh after ext change");
    assert!(
        model.selected.is_none(),
        "stale selection for renamed/deleted file must be pruned"
    );
    let names: Vec<String> = model.visible_rows().into_iter().map(|r| r.name).collect();
    assert!(names.contains(&"gamma.txt".to_owned()));
    assert!(!names.contains(&"alpha.txt".to_owned()));
    assert!(!names.contains(&"beta.txt".to_owned()));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn s41_file_tree_exclude_and_hidden_toggle() {
    let dir = temp_dir("s41-exclude");
    fs::create_dir_all(dir.join(".git")).expect("create .git");
    fs::create_dir_all(dir.join("target")).expect("create target");
    fs::create_dir_all(dir.join("src")).expect("create src");
    fs::write(dir.join(".env"), "SECRET=1").expect("write .env");
    fs::write(dir.join("Cargo.toml"), "[package]").expect("write cargo");

    let mut model = FileTreeModel::default();
    model.set_root(Some(dir.clone()));
    model.refresh_all_sync(None).expect("scan default");
    let default_names: Vec<String> = model.visible_rows().into_iter().map(|r| r.name).collect();
    assert_eq!(default_names, vec!["src", "Cargo.toml"]);

    model.options.show_hidden = true;
    model.refresh_all_sync(None).expect("scan with hidden");
    let hidden_names: Vec<String> = model.visible_rows().into_iter().map(|r| r.name).collect();
    assert!(hidden_names.contains(&".env".to_owned()));
    assert!(!hidden_names.contains(&".git".to_owned()));
    assert!(!hidden_names.contains(&"target".to_owned()));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn s41_file_tree_large_2500_files_performance_and_cooperative_cancel() {
    let dir = temp_dir("s41-perf");
    for i in 0..2_500 {
        fs::write(dir.join(format!("file_{i:04}.txt")), "").expect("create file");
    }

    let opts = FileTreeOptions::default();
    let started = Instant::now();
    let res = scan_directory_safe(&dir, Path::new(""), &opts, None).expect("scan 2500");
    let elapsed = started.elapsed();
    assert!(!res.cancelled);
    assert_eq!(res.entries.len(), 2_500);
    assert!(
        elapsed.as_millis() < 2_000,
        "2,500-file scan took too long: {elapsed:?}"
    );

    // Cooperative cancellation
    let cancel = AtomicBool::new(true);
    let cancelled =
        scan_directory_safe(&dir, Path::new(""), &opts, Some(&cancel)).expect("cancel scan");
    assert!(cancelled.cancelled);
    assert!(cancelled.entries.is_empty());
    cancel.store(false, Ordering::Relaxed);

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Nami2000-style title (line 0) + body (line 1+) outline editing
// ---------------------------------------------------------------------------

#[test]
fn nami2000_implicit_root_preserves_plain_and_empty_documents() {
    use momiji_core::outline::{OutlineParseMode, parse_outline};
    use momiji_core::{Document, FileType};

    // 1. Plain text without structural headings -> implicit root with line 0 as title
    let plain = Document::new("メモの表題\n2行目の本文\n3行目\n");
    let snap = plain.snapshot();
    let rev_before = snap.revision();
    let tree =
        parse_outline(&snap, FileType::PlainText, OutlineParseMode::Auto).with_implicit_root(&snap);
    assert_eq!(snap.revision(), rev_before);
    assert_eq!(tree.nodes.len(), 1);
    assert_eq!(tree.nodes[0].title, "メモの表題");
    assert!(tree.nodes[0].marker.is_empty());
    assert_eq!(tree.nodes[0].title_range.start.0, 0);
    assert_eq!(tree.nodes[0].body_range.end.0, snap.byte_len());

    // 2. Empty document -> implicit root with empty title (displayed as "無題" in UI)
    let empty = Document::new("");
    let empty_snap = empty.snapshot();
    let empty_tree = parse_outline(&empty_snap, FileType::PlainText, OutlineParseMode::Auto)
        .with_implicit_root(&empty_snap);
    assert_eq!(empty_tree.nodes.len(), 1);
    assert!(empty_tree.nodes[0].title.is_empty());
}

#[test]
fn nami2000_blank_sibling_child_and_empty_title_preserve_hierarchy_and_undo() {
    use momiji_core::outline::{
        OutlineParseMode, parse_outline, plan_add_blank_child, plan_add_blank_sibling,
    };
    use momiji_core::{BytePos, Document, FileType};

    // Start from plain text, add blank child -> single atomic Transaction promotes root & adds `## `
    let mut doc = Document::new("最初の章\n最初の本文\n");
    let snap0 = doc.snapshot();
    let tree0 = parse_outline(&snap0, FileType::PlainText, OutlineParseMode::Auto)
        .with_implicit_root(&snap0);
    let planned_child = plan_add_blank_child(&snap0, &tree0, 0).expect("plan blank child");
    doc.apply(planned_child.transaction, snap0.revision())
        .expect("apply child");

    let snap1 = doc.snapshot();
    let text1 = snap1
        .text(BytePos(0)..BytePos(snap1.byte_len()))
        .expect("text1");
    assert_eq!(text1, "# 最初の章\n最初の本文\n## \n");

    // Empty-title child (`## \n`) must still be parsed as a child node under `# 最初の章`
    let tree1 = parse_outline(
        &snap1,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    assert_eq!(tree1.nodes.len(), 2);
    assert_eq!(tree1.nodes[0].title, "最初の章");
    assert_eq!(tree1.nodes[1].title, "");
    assert_eq!(tree1.nodes[1].parent, Some(0));
    assert_eq!(tree1.nodes[1].level, 2);

    // Add blank sibling of child (level 2)
    let planned_sib = plan_add_blank_sibling(&snap1, &tree1, Some(1)).expect("plan blank sibling");
    doc.apply(planned_sib.transaction, snap1.revision())
        .expect("apply sibling");
    let snap2 = doc.snapshot();
    let tree2 = parse_outline(
        &snap2,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    assert_eq!(tree2.nodes.len(), 3);
    assert_eq!(tree2.nodes[2].parent, Some(0));
    assert_eq!(tree2.nodes[2].level, 2);

    // Undo twice restores original plain text byte-for-byte
    doc.undo().expect("undo sibling");
    doc.undo().expect("undo child");
    let snap_undone = doc.snapshot();
    let undone_text = snap_undone
        .text(BytePos(0)..BytePos(snap_undone.byte_len()))
        .expect("undone");
    assert_eq!(undone_text, "最初の章\n最初の本文\n");
}
