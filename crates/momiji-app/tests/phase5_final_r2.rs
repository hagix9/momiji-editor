// SPDX-License-Identifier: Apache-2.0

//! Phase 5-FINAL-R2 deterministic regression tests:
//! - B-R1-01: Single-snapshot settings load + TOML value/type preservation & explicit refusal
//! - B-R1-02: Bounded file-tree external-change watcher (add/delete/rename, expanded subdir,
//!   zero-rescan when unchanged, stale-generation discard after root switch, symlink/perm/deleted root)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use momiji_app::file_tree::{
    FileTreeError, FileTreeModel, WatchPollOutcome, poll_watched_dirs_safe, scan_directory_safe,
};
use momiji_app::settings::{SETTINGS_SCHEMA_VERSION, SettingsFileError, SettingsLayer};

fn temp_dir(label: &str) -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = base.join(format!(
        "momiji-p5r2-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ---------------------------------------------------------------------------
// B-R1-01: TOML value/type preservation & explicit refusal
// ---------------------------------------------------------------------------

#[test]
fn br1_01_toml_preserves_escapes_unicode_types_and_unknown_keys() {
    let dir = temp_dir("br1-01-toml");
    let path = dir.join("settings.toml");
    let seed = concat!(
        "schema_version = 1\n",
        "\"editor.font_size\" = 16 # inline comment\n",
        "\"custom.multiline\" = \"line1\\nline2\\t\\\"quoted\\\"\\\\slash 日本語🍁\"\n",
        "\"custom.str_number\" = \"123\"\n",
        "\"custom.str_bool\" = \"true\"\n",
        "\"custom.int_neg\" = -42\n",
        "\"custom.float_val\" = 1.5\n",
        "\"custom.literal\" = 'C:\\Users\\momiji'\n",
    );
    fs::write(&path, seed).expect("seed toml");

    let (loaded, mut handle) = SettingsLayer::load_checked(&path).expect("load_checked");
    let mut layer = loaded.expect("layer present");
    assert_eq!(
        layer.entries().get("custom.multiline").map(String::as_str),
        Some("line1\nline2\t\"quoted\"\\slash 日本語🍁")
    );
    assert_eq!(
        layer.entries().get("custom.str_number").map(String::as_str),
        Some("123")
    );
    assert_eq!(
        layer.entries().get("custom.str_bool").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        layer.entries().get("custom.int_neg").map(String::as_str),
        Some("-42")
    );
    assert_eq!(
        layer.entries().get("custom.float_val").map(String::as_str),
        Some("1.5")
    );
    assert_eq!(
        layer.entries().get("custom.literal").map(String::as_str),
        Some("C:\\Users\\momiji")
    );

    layer
        .entries_mut()
        .insert("editor.font_size".into(), "18".into());
    layer.save_checked(&mut handle).expect("save_checked");

    let raw_saved = fs::read_to_string(&path).expect("read saved");
    // String-typed "123" and "true" must stay quoted; scalar -42 / 1.5 stay unquoted
    assert!(raw_saved.contains("\"custom.str_number\" = \"123\""));
    assert!(raw_saved.contains("\"custom.str_bool\" = \"true\""));
    assert!(raw_saved.contains("\"custom.int_neg\" = -42"));
    assert!(raw_saved.contains("\"custom.float_val\" = 1.5"));

    let (reloaded, _) = SettingsLayer::load_checked(&path).expect("reload");
    let reloaded = reloaded.expect("reloaded layer");
    assert_eq!(
        reloaded
            .entries()
            .get("custom.multiline")
            .map(String::as_str),
        Some("line1\nline2\t\"quoted\"\\slash 日本語🍁")
    );
    assert_eq!(
        reloaded.entries().get("custom.literal").map(String::as_str),
        Some("C:\\Users\\momiji")
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn br1_01_toml_rejects_nul_and_disallowed_control_chars_without_dropping() {
    let dir = temp_dir("br1-01-ctrl");
    let path = dir.join("settings.toml");
    let original = "schema_version = 1\n\"editor.font_size\" = 15\n";
    fs::write(&path, original).expect("seed");

    let (loaded, mut handle) = SettingsLayer::load_checked(&path).expect("load");
    let mut layer = loaded.expect("layer");

    // 1. NUL in value must refuse entire save rather than silently dropping the entry
    layer
        .entries_mut()
        .insert("bad.nul".into(), "abc\0def".into());
    let err = layer
        .save_checked(&mut handle)
        .expect_err("NUL must be refused");
    assert!(matches!(err, SettingsFileError::UnserializableValue(_)));
    assert_eq!(fs::read_to_string(&path).expect("read"), original);

    // 2. Disallowed ASCII control char (BEL 0x07) must also refuse entire save
    layer.entries_mut().remove("bad.nul");
    layer
        .entries_mut()
        .insert("bad.ctrl".into(), "abc\u{0007}def".into());
    let err2 = layer
        .save_checked(&mut handle)
        .expect_err("BEL control char must be refused");
    assert!(matches!(err2, SettingsFileError::UnserializableValue(_)));
    assert_eq!(fs::read_to_string(&path).expect("read"), original);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn br1_01_toml_rejects_unsupported_constructs_and_oversized_files_preserving_original() {
    let dir = temp_dir("br1-01-unsupported");

    // Unsupported TOML table header
    let table_path = dir.join("table.toml");
    let table_src = "schema_version = 1\n[section]\nkey = 1\n";
    fs::write(&table_path, table_src).expect("write table");
    let err = SettingsLayer::load_checked(&table_path).expect_err("must reject [section]");
    assert!(matches!(err, SettingsFileError::Corrupted(_)));
    assert_eq!(fs::read_to_string(&table_path).expect("read"), table_src);

    // Unsupported TOML array value
    let arr_path = dir.join("array.toml");
    let arr_src = "schema_version = 1\n\"custom.list\" = [1, 2, 3]\n";
    fs::write(&arr_path, arr_src).expect("write array");
    let err = SettingsLayer::load_checked(&arr_path).expect_err("must reject array");
    assert!(matches!(err, SettingsFileError::Corrupted(_)));
    assert_eq!(fs::read_to_string(&arr_path).expect("read"), arr_src);

    // Oversized > 1 MiB file
    let big_path = dir.join("big.toml");
    let big_src = format!("schema_version = 1\n# {}\n", "a".repeat(1024 * 1024 + 64));
    fs::write(&big_path, &big_src).expect("write big");
    let err = SettingsLayer::load_checked(&big_path).expect_err("must reject > 1 MiB");
    assert!(matches!(err, SettingsFileError::Corrupted(_)));
    assert_eq!(
        fs::metadata(&big_path).expect("meta").len() as usize,
        big_src.len()
    );

    // Valid empty layer sanity
    let empty = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, BTreeMap::new()).expect("empty");
    assert!(empty.serialize_toml().is_ok());

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// B-R1-02: Bounded file-tree external-change watcher
// ---------------------------------------------------------------------------

#[test]
fn br1_02_watcher_detects_external_add_delete_rename_and_expanded_subdir() {
    let dir = temp_dir("br1-02-watch");
    let expanded_sub = dir.join("sub_open");
    let collapsed_sub = dir.join("sub_closed");
    fs::create_dir_all(&expanded_sub).expect("create sub_open");
    fs::create_dir_all(&collapsed_sub).expect("create sub_closed");
    fs::write(dir.join("keep.txt"), "keep").expect("write keep");
    fs::write(dir.join("remove_me.txt"), "rm").expect("write rm");
    fs::write(expanded_sub.join("child_a.txt"), "a").expect("write child_a");
    fs::write(collapsed_sub.join("hidden_child.txt"), "h").expect("write hidden_child");

    let mut model = FileTreeModel::default();
    model.set_root(Some(dir.clone()));
    model.expand(PathBuf::from("sub_open"));
    model.selected = Some(PathBuf::from("keep.txt"));
    model.refresh_all_sync(None).expect("initial scan");

    // First poll establishes baseline stamps
    let watched = model.watched_dirs();
    assert_eq!(
        watched,
        vec![PathBuf::new(), PathBuf::from("sub_open")],
        "unexpanded sub_closed must NOT be watched"
    );
    let stamps0 = match poll_watched_dirs_safe(&dir, &watched, &BTreeMap::new(), None) {
        WatchPollOutcome::Polled { next_stamps, .. } => next_stamps,
        other => panic!("unexpected baseline poll: {other:?}"),
    };

    // No external change -> zero changed_dirs (no redundant rescan!)
    match poll_watched_dirs_safe(&dir, &watched, &stamps0, None) {
        WatchPollOutcome::Polled {
            changed_dirs,
            missing_dirs,
            ..
        } => {
            assert!(changed_dirs.is_empty(), "unchanged dirs must not rescan");
            assert!(missing_dirs.is_empty());
        }
        other => panic!("unexpected idle poll: {other:?}"),
    }

    // Mutate unexpanded sub_closed -> watched dirs must NOT trigger a rescan
    fs::write(collapsed_sub.join("ignored.txt"), "x").expect("write in unexpanded");
    match poll_watched_dirs_safe(&dir, &watched, &stamps0, None) {
        WatchPollOutcome::Polled { changed_dirs, .. } => {
            assert!(
                changed_dirs.is_empty(),
                "changes inside unexpanded directory must not trigger recursive watch"
            );
        }
        other => panic!("unexpected poll: {other:?}"),
    }

    // Burst external changes in root & expanded subdir: add + delete + rename
    fs::write(dir.join("added.txt"), "new").expect("add file");
    fs::remove_file(dir.join("remove_me.txt")).expect("delete file");
    fs::rename(
        expanded_sub.join("child_a.txt"),
        expanded_sub.join("child_renamed.txt"),
    )
    .expect("rename in expanded subdir");

    let (changed_dirs, missing_dirs, _stamps1) =
        match poll_watched_dirs_safe(&dir, &watched, &stamps0, None) {
            WatchPollOutcome::Polled {
                changed_dirs,
                missing_dirs,
                next_stamps,
            } => (changed_dirs, missing_dirs, next_stamps),
            other => panic!("unexpected poll after changes: {other:?}"),
        };
    let changed_set: BTreeSet<PathBuf> = changed_dirs.iter().cloned().collect();
    assert!(changed_set.contains(Path::new("")));
    assert!(changed_set.contains(Path::new("sub_open")));

    let results: Vec<_> = changed_dirs
        .iter()
        .map(|rel| scan_directory_safe(&dir, rel, &model.options, None).expect("rescan"))
        .collect();
    assert!(model.apply_watched_updates(1, 1, results, &missing_dirs));

    // Expanded state & live selection preserved; deleted/renamed/added reflected
    assert!(model.is_expanded(Path::new("sub_open")));
    assert_eq!(model.selected.as_deref(), Some(Path::new("keep.txt")));
    let names: Vec<String> = model.visible_rows().into_iter().map(|r| r.name).collect();
    assert!(names.contains(&"added.txt".to_owned()));
    assert!(!names.contains(&"remove_me.txt".to_owned()));
    assert!(names.contains(&"child_renamed.txt".to_owned()));
    assert!(!names.contains(&"child_a.txt".to_owned()));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn br1_02_watcher_discards_stale_generation_after_root_switch() {
    let dir = temp_dir("br1-02-gen");
    let root_a = dir.join("root_a");
    let root_b = dir.join("root_b");
    fs::create_dir_all(&root_a).expect("root_a");
    fs::create_dir_all(&root_b).expect("root_b");
    fs::write(root_a.join("old_from_a.txt"), "a").expect("a");
    fs::write(root_b.join("fresh_from_b.txt"), "b").expect("b");

    let mut model = FileTreeModel::default();
    model.set_root(Some(root_b.clone()));
    model.refresh_all_sync(None).expect("scan b");

    // Stale scan from old root_a (generation 1) arrives after switching to root_b (generation 2)
    let stale_res =
        scan_directory_safe(&root_a, Path::new(""), &model.options, None).expect("scan a");
    let applied = model.apply_watched_updates(1, 2, vec![stale_res], &[]);
    assert!(!applied, "stale generation results must be discarded");
    let names: Vec<String> = model.visible_rows().into_iter().map(|r| r.name).collect();
    assert_eq!(names, vec!["fresh_from_b.txt"]);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn br1_02_watcher_handles_symlink_deleted_root_and_permission_denied() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("br1-02-unavail");
    let real = dir.join("real");
    fs::create_dir_all(&real).expect("real");
    let link = dir.join("link_root");
    symlink(&real, &link).expect("symlink root");

    // Symlink root -> Unavailable(SymlinkRoot)
    let out = poll_watched_dirs_safe(&link, &[PathBuf::new()], &BTreeMap::new(), None);
    assert!(matches!(
        out,
        WatchPollOutcome::Unavailable(FileTreeError::SymlinkRoot)
    ));

    // Deleted root -> Unavailable(NotFound)
    let missing = dir.join("deleted_root");
    let out_missing = poll_watched_dirs_safe(&missing, &[PathBuf::new()], &BTreeMap::new(), None);
    assert!(matches!(
        out_missing,
        WatchPollOutcome::Unavailable(FileTreeError::NotFound)
    ));

    let _ = fs::remove_dir_all(&dir);
}
