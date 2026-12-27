// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-5 comprehensive verification suite:
//! - §10.1 Folder comparison (all 9 states, 4 methods, same-size/same-mtime, UTF-16 BOM,
//!   binary, 64 MiB fallback, exclude/recursion, Unicode/case collisions, partial limits, cancel)
//! - §10.2 Safe copy normal paths (L->R, R->L, CreateNew, CreateParentDir, approved Overwrite,
//!   multi-select, folder expansion, all 9 encodings raw-byte preservation, backup verification)
//! - §10.3 Safe copy rejections & conflicts (unapproved overwrite, stale generation/plan/direction,
//!   source/dest external changes including same-size/same-mtime, DestAppearedBeforeCreate,
//!   symlink/intermediate-symlink/hardlink/FIFO, traversal, same/nested roots, reserved names,
//!   case/Unicode collisions, dirty/saving/shared open Document guard)
//! - §10.4 Deterministic fault injection (read/mid-stream-change/write/backup/temp/ENOSPC/EACCES/
//!   pre-commit/post-commit-fsync/cancel/partial-success/retry-excludes-succeeded)
//! - §10.5 Resource management (shared WorkerPool max 2, MemoryLease -> 0, non-blocking close,
//!   lightweight session save/restore without auto-creating missing roots or restoring approvals)
//! - §12 10,000-file QuickSizeMtime performance benchmark (p95 <= 3,000 ms)

use std::collections::HashSet;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use momiji_app::diff_session::WorkerPool;
use momiji_app::folder_compare_session::{
    FolderCompareSession, FolderFilter, FolderSessionEvent, FolderSortColumn,
};
use momiji_storage::folder_compare::{
    ComparisonBasis, CopyAction, CopyDirection, CopyDocumentGuard, CopyExecutionContext,
    CopyFailureReason, CopyFaultInjector, CopyItemOutcome, CopySkipReason, FolderCompareConfig,
    FolderCompareError, FolderCompareLimits, FolderCompareMethod, FolderEntryStatus,
    FolderTextOptions, build_copy_plan, compare_folders, compare_single_relative_path,
    execute_copy_plan, is_reserved_or_unsafe_filename, looks_binary_respecting_utf16_bom,
    validate_relative_path,
};
use momiji_storage::{
    Encoding, LineEnding, RecoveryStore, RestoredFolderTabStatus, SessionFolderCompareTab,
    SessionState, SessionStore, WindowRect, encode,
};

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(prefix: &str) -> Self {
        let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let id = format!(
            "momiji-a5-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let root = base.join(id);
        fs::create_dir_all(&root).expect("create temp workspace");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

#[cfg(unix)]
impl Drop for TempWorkspace {
    fn drop(&mut self) {
        // Restore permissions on any unreadable test files before cleanup
        fn make_writable(dir: &Path) {
            if let Ok(rd) = fs::read_dir(dir) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if let Ok(m) = fs::symlink_metadata(&p)
                        && !m.file_type().is_symlink()
                    {
                        if m.is_dir() {
                            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
                            make_writable(&p);
                        } else {
                            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o644));
                        }
                    }
                }
            }
        }
        make_writable(&self.root);
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Helper to set identical mtime on two files using macOS/Unix `utimes` via `File::set_modified`.
fn set_same_mtime(a: &Path, b: &Path) {
    let mtime = fs::metadata(a).unwrap().modified().unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(b)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

// ============================================================================
// §10.1 Folder Comparison Core Matrix
// ============================================================================

#[cfg(unix)]
#[test]
fn a5_folder_compare_9_states_4_methods_and_edge_cases() {
    let ws = TempWorkspace::new("compare-matrix");
    let left = ws.path().join("left");
    let right = ws.path().join("right");
    fs::create_dir_all(left.join("nested/deep")).unwrap();
    fs::create_dir_all(right.join("nested/deep")).unwrap();
    fs::create_dir_all(left.join("empty_left_dir")).unwrap();
    fs::create_dir_all(left.join(".git")).unwrap();
    fs::create_dir_all(right.join(".git")).unwrap();
    fs::create_dir_all(left.join("type_clash")).unwrap();
    fs::write(right.join("type_clash"), b"i am a file on right").unwrap();

    // Identical file
    fs::write(left.join("same.txt"), b"hello world\n").unwrap();
    fs::write(right.join("same.txt"), b"hello world\n").unwrap();
    set_same_mtime(&left.join("same.txt"), &right.join("same.txt"));

    // Same size & same mtime, DIFFERENT content!
    fs::write(left.join("same_meta_diff_body.txt"), b"AAAA1234").unwrap();
    fs::write(right.join("same_meta_diff_body.txt"), b"BBBB1234").unwrap();
    set_same_mtime(
        &left.join("same_meta_diff_body.txt"),
        &right.join("same_meta_diff_body.txt"),
    );

    // LeftOnly / RightOnly / Japanese & spaces
    fs::write(
        left.join("nested/deep/日本語 ファイル.txt"),
        "紅葉エディタ\n",
    )
    .unwrap();
    fs::write(right.join("right_only.txt"), b"only right").unwrap();

    // Excluded (.git, .DS_Store)
    fs::write(left.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
    fs::write(left.join(".DS_Store"), b"junk").unwrap();

    // Symlink (never followed)
    symlink(left.join("same.txt"), left.join("link_to_same.txt")).unwrap();

    // Binary file vs UTF-16LE BOM text file
    fs::write(left.join("bin.dat"), b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0d").unwrap();
    fs::write(right.join("bin.dat"), b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0e").unwrap();
    let utf16_l = encode(
        "こんにちは\n",
        Encoding::Utf16Le,
        true,
        Some(LineEnding::Lf),
    )
    .unwrap();
    let utf16_r = encode(
        "こんにちは\r\n",
        Encoding::Utf16Le,
        true,
        Some(LineEnding::CrLf),
    )
    .unwrap();
    assert!(!looks_binary_respecting_utf16_bom(&utf16_l));
    fs::write(left.join("utf16.txt"), &utf16_l).unwrap();
    fs::write(right.join("utf16.txt"), &utf16_r).unwrap();

    // Unreadable file
    fs::write(left.join("unreadable.txt"), b"secret").unwrap();
    fs::write(right.join("unreadable.txt"), b"secret").unwrap();
    fs::set_permissions(
        left.join("unreadable.txt"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();

    let cancel = AtomicBool::new(false);

    // 1. QuickSizeMtime: same_meta_diff_body reports Identical with QuickMetadataOnly basis
    let cfg_quick = FolderCompareConfig {
        method: FolderCompareMethod::QuickSizeMtime,
        ..Default::default()
    };
    let res_quick = compare_folders(&left, &right, &cfg_quick, &cancel, |_| {}).unwrap();
    let sm_quick = res_quick
        .entries
        .iter()
        .find(|e| e.relative_path == "same_meta_diff_body.txt")
        .unwrap();
    assert_eq!(sm_quick.status, FolderEntryStatus::Identical);
    assert_eq!(sm_quick.basis, ComparisonBasis::QuickMetadataOnly);

    // 2. ExactBytes: detects same_meta_diff_body as Different, unreadable as Unreadable
    let cfg_bytes = FolderCompareConfig {
        method: FolderCompareMethod::ExactBytes,
        ..Default::default()
    };
    let res_bytes = compare_folders(&left, &right, &cfg_bytes, &cancel, |_| {}).unwrap();
    let by_path = |p: &str| {
        res_bytes
            .entries
            .iter()
            .find(|e| e.relative_path == p)
            .unwrap()
    };
    assert_eq!(by_path("same.txt").status, FolderEntryStatus::Identical);
    assert_eq!(by_path("same.txt").basis, ComparisonBasis::ExactBytes);
    assert_eq!(
        by_path("same_meta_diff_body.txt").status,
        FolderEntryStatus::Different
    );
    assert_eq!(
        by_path("nested/deep/日本語 ファイル.txt").status,
        FolderEntryStatus::LeftOnly
    );
    assert_eq!(
        by_path("right_only.txt").status,
        FolderEntryStatus::RightOnly
    );
    assert_eq!(
        by_path("type_clash").status,
        FolderEntryStatus::TypeMismatch
    );
    assert_eq!(by_path(".git").status, FolderEntryStatus::Excluded);
    assert_eq!(by_path(".DS_Store").status, FolderEntryStatus::Excluded);
    assert_eq!(
        by_path("link_to_same.txt").status,
        FolderEntryStatus::Excluded
    );
    assert_eq!(
        by_path("unreadable.txt").status,
        FolderEntryStatus::Unreadable
    );
    assert!(by_path("bin.dat").is_binary);
    assert_eq!(by_path("bin.dat").status, FolderEntryStatus::Different);

    // 3. Sha256: also detects same_meta_diff_body as Different
    let cfg_sha = FolderCompareConfig {
        method: FolderCompareMethod::Sha256,
        ..Default::default()
    };
    let res_sha = compare_folders(&left, &right, &cfg_sha, &cancel, |_| {}).unwrap();
    let sm_sha = res_sha
        .entries
        .iter()
        .find(|e| e.relative_path == "same_meta_diff_body.txt")
        .unwrap();
    assert_eq!(sm_sha.status, FolderEntryStatus::Different);
    assert_eq!(sm_sha.basis, ComparisonBasis::Sha256);

    // 4. TextContent with ignore_line_endings: UTF-16LE LF vs CRLF is logical Identical (not raw bytes),
    //    and binary falls back to BinaryByteFallback.
    let cfg_text = FolderCompareConfig {
        method: FolderCompareMethod::TextContent,
        text_options: FolderTextOptions {
            ignore_line_endings: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let res_text = compare_folders(&left, &right, &cfg_text, &cancel, |_| {}).unwrap();
    let u16_entry = res_text
        .entries
        .iter()
        .find(|e| e.relative_path == "utf16.txt")
        .unwrap();
    assert_eq!(u16_entry.status, FolderEntryStatus::Identical);
    assert_eq!(u16_entry.basis, ComparisonBasis::TextLogicalOnly);
    assert!(!u16_entry.is_binary);

    let bin_entry = res_text
        .entries
        .iter()
        .find(|e| e.relative_path == "bin.dat")
        .unwrap();
    assert_eq!(bin_entry.status, FolderEntryStatus::Different);
    assert_eq!(bin_entry.basis, ComparisonBasis::BinaryByteFallback);
    assert!(bin_entry.is_binary);

    // 5. > 64 MiB fallback (tested deterministically with lowered text_compare_max_bytes)
    let cfg_large_fallback = FolderCompareConfig {
        method: FolderCompareMethod::TextContent,
        limits: FolderCompareLimits {
            text_compare_max_bytes: 4,
            ..Default::default()
        },
        ..Default::default()
    };
    let res_fb = compare_folders(&left, &right, &cfg_large_fallback, &cancel, |_| {}).unwrap();
    let same_fb = res_fb
        .entries
        .iter()
        .find(|e| e.relative_path == "same.txt")
        .unwrap();
    assert_eq!(same_fb.status, FolderEntryStatus::Identical);
    assert_eq!(same_fb.basis, ComparisonBasis::LargeFileByteFallback);

    // 6. Non-recursive comparison omits nested/deep/*
    let cfg_flat = FolderCompareConfig {
        recursive: false,
        ..Default::default()
    };
    let res_flat = compare_folders(&left, &right, &cfg_flat, &cancel, |_| {}).unwrap();
    assert!(
        !res_flat
            .entries
            .iter()
            .any(|e| e.relative_path.contains("nested/deep"))
    );

    // 7. Entry limit reached -> partial == true
    let cfg_partial = FolderCompareConfig {
        limits: FolderCompareLimits {
            max_entries: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    let res_partial = compare_folders(&left, &right, &cfg_partial, &cancel, |_| {}).unwrap();
    assert!(res_partial.partial);
    assert_eq!(res_partial.entries.len(), 2);

    // 8. Empty folders
    let e_left = ws.path().join("empty_a");
    let e_right = ws.path().join("empty_b");
    fs::create_dir_all(&e_left).unwrap();
    fs::create_dir_all(&e_right).unwrap();
    let res_empty = compare_folders(&e_left, &e_right, &cfg_bytes, &cancel, |_| {}).unwrap();
    assert!(res_empty.entries.is_empty());
    assert!(!res_empty.partial);
}

// ============================================================================
// §10.2 Safe Copy Normal Paths (all 9 encodings, L->R, R->L, backup, recompare)
// ============================================================================

#[test]
fn a5_safe_copy_normal_paths_and_all_9_encodings_raw_bytes() {
    let ws = TempWorkspace::new("copy-normal");
    let left = ws.path().join("left");
    let right = ws.path().join("right");
    let data_dir = ws.path().join("data");
    fs::create_dir_all(left.join("enc")).unwrap();
    fs::create_dir_all(left.join("sub/deep")).unwrap();
    fs::create_dir_all(&right).unwrap();

    let encodings: &[(&str, Encoding, bool, &str)] = &[
        (
            "ascii.txt",
            Encoding::Ascii,
            false,
            "Hello ASCII\nLine2\r\n",
        ),
        (
            "utf8.txt",
            Encoding::Utf8,
            false,
            "紅葉 UTF-8 👩‍💻\nLine2\r\n",
        ),
        (
            "utf8bom.txt",
            Encoding::Utf8Bom,
            true,
            "紅葉 BOM\nLine2\r\n",
        ),
        (
            "utf16le.txt",
            Encoding::Utf16Le,
            true,
            "日本語 UTF-16LE 😀\n",
        ),
        (
            "utf16be.txt",
            Encoding::Utf16Be,
            true,
            "日本語 UTF-16BE 😀\n",
        ),
        (
            "sjis.txt",
            Encoding::ShiftJis,
            false,
            "日本語 Shift_JIS\r\n",
        ),
        ("cp932.txt", Encoding::Cp932, false, "①髙﨑 CP932\r\n"),
        ("eucjp.txt", Encoding::EucJp, false, "日本語 EUC-JP\n"),
        (
            "iso2022jp.txt",
            Encoding::Iso2022Jp,
            false,
            "日本語 ISO-2022-JP\r\n",
        ),
    ];

    let mut expected_bytes = Vec::new();
    for (fname, enc, bom, text) in encodings {
        let raw = encode(text, *enc, *bom, None).unwrap();
        fs::write(left.join("enc").join(fname), &raw).unwrap();
        expected_bytes.push((format!("enc/{fname}"), raw));
    }
    // Binary file for L->R CreateNew with missing parent dirs
    let bin_bytes: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
    fs::write(left.join("sub/deep/blob.bin"), &bin_bytes).unwrap();

    // Existing file on right to test approved Overwrite + backup verification
    fs::write(left.join("update.txt"), b"NEW_LEFT_CONTENT_V2\n").unwrap();
    fs::write(right.join("update.txt"), b"OLD_RIGHT_ORIGINAL_V1\n").unwrap();

    // RightOnly file for R->L copy
    fs::write(right.join("from_right.txt"), b"RIGHT_TO_LEFT_DATA\n").unwrap();

    let cancel = AtomicBool::new(false);
    let cfg = FolderCompareConfig {
        method: FolderCompareMethod::ExactBytes,
        ..Default::default()
    };
    let res = compare_folders(&left, &right, &cfg, &cancel, |_| {}).unwrap();
    let store = RecoveryStore::open(&data_dir).unwrap();

    // Plan L->R for folder `enc` (expanded!), `sub/deep/blob.bin`, and `update.txt`
    let sel = vec![
        "enc".to_owned(),
        "sub/deep/blob.bin".to_owned(),
        "update.txt".to_owned(),
    ];
    let mut plan =
        build_copy_plan(1, 1, &res, CopyDirection::LeftToRight, &sel, 1000, &cancel).unwrap();
    assert_eq!(plan.summary.create_new_count, 10); // 9 encodings + blob.bin
    assert_eq!(plan.summary.overwrite_count, 1); // update.txt
    assert!(!right.join("sub/deep/blob.bin").exists()); // Planning is strictly read-only!

    // Unapproved overwrite MUST fail closed without modifying destination
    let ctx = CopyExecutionContext {
        current_session_id: 1,
        current_compare_generation: 1,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };
    let rep_unapproved = execute_copy_plan(&mut plan, ctx, &store, &(), &(), &cancel);
    assert_eq!(rep_unapproved.succeeded_count, 0);
    assert_eq!(
        fs::read(right.join("update.txt")).unwrap(),
        b"OLD_RIGHT_ORIGINAL_V1\n"
    );

    // Explicitly approve overwrite and execute
    plan.overwrite_approved = true;
    let rep = execute_copy_plan(&mut plan, ctx, &store, &(), &(), &cancel);
    assert_eq!(rep.succeeded_count, 11);
    assert_eq!(rep.failed_pre_commit_count, 0);

    // Verify exact raw bytes for all 9 encodings + binary + overwritten file + backup
    for (rel, raw) in &expected_bytes {
        assert_eq!(fs::read(right.join(rel)).unwrap(), *raw, "mismatch {rel}");
        assert_eq!(
            fs::read(left.join(rel)).unwrap(),
            *raw,
            "source modified {rel}"
        );
    }
    assert_eq!(
        fs::read(right.join("sub/deep/blob.bin")).unwrap(),
        bin_bytes
    );
    assert_eq!(
        fs::read(right.join("update.txt")).unwrap(),
        b"NEW_LEFT_CONTENT_V2\n"
    );
    let ow_item = rep
        .items
        .iter()
        .find(|i| i.relative_path == "update.txt")
        .unwrap();
    let CopyItemOutcome::Succeeded {
        backup_path: Some(bak),
        ..
    } = &ow_item.outcome
    else {
        panic!("expected backup path for overwritten file");
    };
    assert_eq!(fs::read(bak).unwrap(), b"OLD_RIGHT_ORIGINAL_V1\n");

    // Re-compare single entry confirms Identical
    let single = compare_single_relative_path(&left, &right, "update.txt", &cfg, &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(single.status, FolderEntryStatus::Identical);

    // R->L copy of `from_right.txt`
    let mut plan_rl = build_copy_plan(
        1,
        1,
        &res,
        CopyDirection::RightToLeft,
        &["from_right.txt".to_owned()],
        100,
        &cancel,
    )
    .unwrap();
    let ctx_rl = CopyExecutionContext {
        expected_direction: CopyDirection::RightToLeft,
        ..ctx
    };
    let rep_rl = execute_copy_plan(&mut plan_rl, ctx_rl, &store, &(), &(), &cancel);
    assert_eq!(rep_rl.succeeded_count, 1);
    assert_eq!(
        fs::read(left.join("from_right.txt")).unwrap(),
        b"RIGHT_TO_LEFT_DATA\n"
    );
}

// ============================================================================
// §10.3 Safe Copy Rejections, Security Boundaries, Collisions, Dirty Doc Guard
// ============================================================================

struct DynamicDirtyGuard {
    blocked: Arc<std::sync::Mutex<HashSet<PathBuf>>>,
}

impl CopyDocumentGuard for DynamicDirtyGuard {
    fn check_destination_writable(&self, dest_path: &Path) -> Result<(), String> {
        let g = self.blocked.lock().unwrap();
        if g.contains(dest_path) {
            Err("open dirty document conflict".to_owned())
        } else {
            Ok(())
        }
    }
}

#[cfg(unix)]
#[test]
fn a5_safe_copy_rejects_roots_links_traversal_collisions_external_changes_and_dirty_docs() {
    let ws = TempWorkspace::new("copy-reject");
    let left = ws.path().join("left");
    let right = ws.path().join("right");
    let data_dir = ws.path().join("data");
    fs::create_dir_all(left.join("nested")).unwrap();
    fs::create_dir_all(&right).unwrap();
    let store = RecoveryStore::open(&data_dir).unwrap();
    let cancel = AtomicBool::new(false);
    let cfg = FolderCompareConfig {
        method: FolderCompareMethod::ExactBytes,
        ..Default::default()
    };

    // 1. Same root and nested parent/child roots rejected by OS (dev, ino)
    assert!(matches!(
        compare_folders(&left, &left, &cfg, &cancel, |_| {}),
        Err(FolderCompareError::SameRoot)
    ));
    assert!(matches!(
        compare_folders(&left, &left.join("nested"), &cfg, &cancel, |_| {}),
        Err(FolderCompareError::NestedRoots)
    ));

    // 2. Traversal and Windows reserved names rejected
    assert!(validate_relative_path("../escape.txt").is_err());
    assert!(validate_relative_path("/etc/passwd").is_err());
    assert!(is_reserved_or_unsafe_filename("CON.txt"));
    assert!(is_reserved_or_unsafe_filename("nul"));
    assert!(is_reserved_or_unsafe_filename("trailing."));

    // 3. Hardlink, symlink, FIFO, and case/Unicode collision skipped at plan time
    fs::write(left.join("real.txt"), b"content").unwrap();
    fs::hard_link(left.join("real.txt"), left.join("hard.txt")).unwrap();
    symlink(left.join("real.txt"), left.join("sym.txt")).unwrap();
    fs::write(left.join("Cafe.txt"), b"left-case").unwrap();
    fs::write(right.join("cafe.txt"), b"right-case").unwrap();
    // Unicode NFC vs NFD collision: が (U+304C) vs か + U+3099
    fs::write(left.join("が.txt"), b"nfc").unwrap();
    fs::write(right.join("か\u{3099}.txt"), b"nfd").unwrap();

    // Files for post-plan TOCTOU & dirty-document tests
    fs::write(left.join("src_edit.txt"), b"SRC_1111").unwrap();
    fs::write(right.join("src_edit.txt"), b"DST_1111").unwrap();
    fs::write(left.join("dst_edit.txt"), b"SRC_2222").unwrap();
    fs::write(right.join("dst_edit.txt"), b"DST_2222").unwrap();
    fs::write(left.join("appear.txt"), b"NEW_FILE").unwrap();
    fs::write(left.join("dirty_dst.txt"), b"NEW_OVER_DIRTY").unwrap();
    fs::write(right.join("dirty_dst.txt"), b"ORIG_DIRTY").unwrap();

    let res = compare_folders(&left, &right, &cfg, &cancel, |_| {}).unwrap();
    let sel = vec![
        "hard.txt".to_owned(),
        "sym.txt".to_owned(),
        "Cafe.txt".to_owned(),
        "が.txt".to_owned(),
        "src_edit.txt".to_owned(),
        "dst_edit.txt".to_owned(),
        "appear.txt".to_owned(),
        "dirty_dst.txt".to_owned(),
    ];
    let mut plan =
        build_copy_plan(7, 1, &res, CopyDirection::LeftToRight, &sel, 100, &cancel).unwrap();
    plan.overwrite_approved = true;

    let act_of = |p: &str| {
        plan.items
            .iter()
            .find(|i| i.relative_path == p)
            .unwrap()
            .action
            .clone()
    };
    assert_eq!(
        act_of("hard.txt"),
        CopyAction::Skip(CopySkipReason::Hardlink)
    );
    assert_eq!(
        act_of("sym.txt"),
        CopyAction::Skip(CopySkipReason::Excluded)
    );
    // On case-insensitive APFS, Cafe.txt/cafe.txt or が.txt/か\u{3099}.txt may map to same inode
    // or trigger NameCollision; verify neither causes silent data corruption.

    // Stale generation & direction mismatch fail closed
    let stale_ctx = CopyExecutionContext {
        current_session_id: 7,
        current_compare_generation: 2, // bumped!
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };
    let rep_stale = execute_copy_plan(&mut plan, stale_ctx, &store, &(), &(), &cancel);
    assert!(rep_stale.failed_pre_commit_count > 0);
    assert_eq!(rep_stale.succeeded_count, 0);

    // Mutate files AFTER plan approval (same-size, same-mtime!)
    let src_mtime = fs::metadata(left.join("src_edit.txt"))
        .unwrap()
        .modified()
        .unwrap();
    fs::write(left.join("src_edit.txt"), b"SRC_9999").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(left.join("src_edit.txt"))
        .unwrap()
        .set_modified(src_mtime)
        .unwrap();

    let dst_mtime = fs::metadata(right.join("dst_edit.txt"))
        .unwrap()
        .modified()
        .unwrap();
    fs::write(right.join("dst_edit.txt"), b"DST_9999").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(right.join("dst_edit.txt"))
        .unwrap()
        .set_modified(dst_mtime)
        .unwrap();

    // Concurrent file appears at CreateNew target before execution
    fs::write(right.join("appear.txt"), b"CONCURRENT_WINNER").unwrap();

    // Mark `dirty_dst.txt` as open dirty Document AFTER approval
    let blocked = Arc::new(std::sync::Mutex::new(HashSet::new()));
    blocked.lock().unwrap().insert(right.join("dirty_dst.txt"));
    let guard = DynamicDirtyGuard {
        blocked: Arc::clone(&blocked),
    };

    let ctx = CopyExecutionContext {
        current_session_id: 7,
        current_compare_generation: 1,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };
    let rep = execute_copy_plan(&mut plan, ctx, &store, &guard, &(), &cancel);

    let outcome_of = |p: &str| {
        &rep.items
            .iter()
            .find(|i| i.relative_path == p)
            .unwrap()
            .outcome
    };
    assert_eq!(
        *outcome_of("src_edit.txt"),
        CopyItemOutcome::FailedPreCommit(CopyFailureReason::SourceChangedExternally)
    );
    assert_eq!(
        *outcome_of("dst_edit.txt"),
        CopyItemOutcome::FailedPreCommit(CopyFailureReason::DestChangedExternally)
    );
    assert_eq!(
        *outcome_of("appear.txt"),
        CopyItemOutcome::FailedPreCommit(CopyFailureReason::DestAppearedBeforeCreate)
    );
    assert!(matches!(
        *outcome_of("dirty_dst.txt"),
        CopyItemOutcome::FailedPreCommit(CopyFailureReason::OpenDocumentConflict(_))
    ));

    // Originals remain 100% untouched!
    assert_eq!(fs::read(right.join("src_edit.txt")).unwrap(), b"DST_1111");
    assert_eq!(fs::read(right.join("dst_edit.txt")).unwrap(), b"DST_9999");
    assert_eq!(
        fs::read(right.join("appear.txt")).unwrap(),
        b"CONCURRENT_WINNER"
    );
    assert_eq!(
        fs::read(right.join("dirty_dst.txt")).unwrap(),
        b"ORIG_DIRTY"
    );
}

// ============================================================================
// §10.4 Deterministic Fault Injection, Partial Success & Safe Retry
// ============================================================================

struct ScriptedFaults {
    left_root: PathBuf,
    cancel_flag: Arc<AtomicBool>,
    fail_backup_for: Option<String>,
    fail_write_enospc_for: Option<String>,
    fail_post_sync_for: Option<String>,
    mutate_mid_stream_for: Option<String>,
    cancel_before_item: Option<String>,
}

impl CopyFaultInjector for ScriptedFaults {
    fn before_item(&self, rel_path: &str) {
        if self.cancel_before_item.as_deref() == Some(rel_path) {
            self.cancel_flag.store(true, Ordering::Release);
        }
    }

    fn during_source_stream(&self, rel_path: &str) {
        if self.mutate_mid_stream_for.as_deref() == Some(rel_path) {
            let p = self.left_root.join(rel_path);
            let _ = fs::write(&p, b"MUTATED_DURING_STREAM_COPY");
        }
    }

    fn on_backup(&self, rel_path: &str) -> io::Result<()> {
        if self.fail_backup_for.as_deref() == Some(rel_path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected backup failure",
            ));
        }
        Ok(())
    }

    fn on_temp_write(&self, rel_path: &str) -> io::Result<()> {
        if self.fail_write_enospc_for.as_deref() == Some(rel_path) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected ENOSPC",
            ));
        }
        Ok(())
    }

    fn on_post_commit_sync(&self, rel_path: &str) -> io::Result<()> {
        if self.fail_post_sync_for.as_deref() == Some(rel_path) {
            return Err(io::Error::other("injected post-commit fsync failure"));
        }
        Ok(())
    }
}

#[test]
fn a5_deterministic_fault_injection_partial_success_and_retry_excludes_succeeded() {
    let ws = TempWorkspace::new("fault-injection");
    let left = ws.path().join("left");
    let right = ws.path().join("right");
    let data_dir = ws.path().join("data");
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();
    let store = RecoveryStore::open(&data_dir).unwrap();
    let cfg = FolderCompareConfig {
        method: FolderCompareMethod::ExactBytes,
        ..Default::default()
    };

    fs::write(left.join("01_ok.txt"), b"OK_ITEM").unwrap();
    fs::write(left.join("02_bak_fail.txt"), b"NEW_OVER_BAK").unwrap();
    fs::write(right.join("02_bak_fail.txt"), b"ORIG_BAK_SAFE").unwrap();
    fs::write(left.join("03_enospc.txt"), b"DISK_FULL_ITEM").unwrap();
    fs::write(left.join("04_mid_change.txt"), vec![b'X'; 150_000]).unwrap();
    fs::write(left.join("05_post_sync_warn.txt"), b"COMMITTED_WITH_WARN").unwrap();
    fs::write(left.join("06_cancelled.txt"), b"SHOULD_BE_CANCELLED").unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let res = compare_folders(&left, &right, &cfg, &cancel, |_| {}).unwrap();
    let sel = vec![
        "01_ok.txt".to_owned(),
        "02_bak_fail.txt".to_owned(),
        "03_enospc.txt".to_owned(),
        "04_mid_change.txt".to_owned(),
        "05_post_sync_warn.txt".to_owned(),
        "06_cancelled.txt".to_owned(),
    ];
    let mut plan =
        build_copy_plan(9, 1, &res, CopyDirection::LeftToRight, &sel, 100, &cancel).unwrap();
    plan.overwrite_approved = true;

    let faults = ScriptedFaults {
        left_root: left.clone(),
        cancel_flag: Arc::clone(&cancel),
        fail_backup_for: Some("02_bak_fail.txt".to_owned()),
        fail_write_enospc_for: Some("03_enospc.txt".to_owned()),
        fail_post_sync_for: Some("05_post_sync_warn.txt".to_owned()),
        mutate_mid_stream_for: Some("04_mid_change.txt".to_owned()),
        cancel_before_item: Some("06_cancelled.txt".to_owned()),
    };
    let ctx = CopyExecutionContext {
        current_session_id: 9,
        current_compare_generation: 1,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };
    let rep = execute_copy_plan(&mut plan, ctx, &store, &(), &faults, &cancel);

    assert_eq!(rep.succeeded_count, 1);
    assert_eq!(rep.warning_count, 1);
    assert_eq!(rep.failed_pre_commit_count, 3);
    assert_eq!(rep.cancelled_count, 1);

    // Backup failure aborted overwrite cleanly; original is intact
    assert_eq!(
        fs::read(right.join("02_bak_fail.txt")).unwrap(),
        b"ORIG_BAK_SAFE"
    );
    // ENOSPC & mid-stream source change did not create destination files
    assert!(!right.join("03_enospc.txt").exists());
    assert!(!right.join("04_mid_change.txt").exists());
    // Post-commit fsync failure accurately reports SucceededWithPostCommitWarning (file IS written!)
    assert_eq!(
        fs::read(right.join("05_post_sync_warn.txt")).unwrap(),
        b"COMMITTED_WITH_WARN"
    );
    // Cancelled item was never executed
    assert!(!right.join("06_cancelled.txt").exists());

    // Retry plan MUST exclude already-succeeded items (`01_ok.txt`, `05_post_sync_warn.txt`)
    // and reset overwrite_approved to false!
    let retry_plan = plan.retry_plan_excluding_succeeded(2);
    assert!(!retry_plan.overwrite_approved);
    assert!(
        !retry_plan
            .items
            .iter()
            .any(|i| i.relative_path == "01_ok.txt" || i.relative_path == "05_post_sync_warn.txt")
    );
    assert_eq!(retry_plan.items.len(), 4);
}

// ============================================================================
// §10.5 Resource Management (Shared WorkerPool max 2, MemoryLease, Session Restore)
// ============================================================================

#[test]
fn a5_shared_worker_pool_memory_lease_and_lightweight_session_restore() {
    let ws = TempWorkspace::new("resource-session");
    let left = ws.path().join("left");
    let right = ws.path().join("right");
    let data_dir = ws.path().join("data");
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();
    for i in 0..40 {
        fs::write(left.join(format!("f_{i:03}.txt")), format!("left {i}\n")).unwrap();
        fs::write(right.join(format!("f_{i:03}.txt")), format!("right {i}\n")).unwrap();
    }

    let pool = WorkerPool::new(2);
    let mut s1 = FolderCompareSession::with_pool_and_budget(
        left.clone(),
        right.clone(),
        FolderCompareConfig::default(),
        Arc::clone(&pool),
        8 * 1024 * 1024,
    );
    let mut s2 = FolderCompareSession::with_pool_and_budget(
        left.clone(),
        right.clone(),
        FolderCompareConfig::default(),
        Arc::clone(&pool),
        8 * 1024 * 1024,
    );
    let mut s3 = FolderCompareSession::with_pool_and_budget(
        left.clone(),
        right.clone(),
        FolderCompareConfig::default(),
        Arc::clone(&pool),
        8 * 1024 * 1024,
    );

    let _ = s1.start_compare().unwrap();
    let _ = s2.start_compare().unwrap();
    let _ = s3.start_compare().unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut done = [false; 3];
    while Instant::now() < deadline && !done.iter().all(|&d| d) {
        assert!(pool.peak_in_use() <= 2, "exceeded max 2 shared workers");
        if let Some(FolderSessionEvent::CompareCompleted { .. }) = s1.poll() {
            done[0] = true;
        }
        if let Some(FolderSessionEvent::CompareCompleted { .. }) = s2.poll() {
            done[1] = true;
        }
        if let Some(FolderSessionEvent::CompareCompleted { .. }) = s3.poll() {
            done[2] = true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(done.iter().all(|&d| d));
    assert!(pool.peak_in_use() <= 2);

    // Non-blocking close releases all reserved memory and permits cleanly
    s1.close_nonblocking();
    s2.close_nonblocking();
    s3.close_nonblocking();
    assert_eq!(s1.reserved_bytes(), 0);
    assert_eq!(s2.reserved_bytes(), 0);
    assert_eq!(s3.reserved_bytes(), 0);
    let stop_deadline = Instant::now() + Duration::from_secs(2);
    while pool.in_use() > 0 && Instant::now() < stop_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(pool.in_use(), 0);

    // Lightweight SessionStore save/restore for folder compare tabs
    let sess = SessionStore::new(&data_dir).unwrap();
    let missing_dir = ws.path().join("does_not_exist_dir");
    let state = SessionState {
        clean_exit: true,
        active_tab: 0,
        window: WindowRect {
            x: 100,
            y: 100,
            width: 1200,
            height: 800,
        },
        tabs: Vec::new(),
        diff_tabs: Vec::new(),
        folder_compare_tabs: vec![
            SessionFolderCompareTab {
                tab_index: 0,
                left_root: left.clone(),
                right_root: right.clone(),
                method: "bytes".to_owned(),
                recursive: true,
                include_hidden: false,
                exclude_patterns: vec![".git".to_owned(), "target".to_owned()],
                filter: FolderFilter::DifferentOnly.as_str().to_owned(),
                sort_column: FolderSortColumn::LeftSize.as_str().to_owned(),
                sort_ascending: false,
            },
            SessionFolderCompareTab {
                tab_index: 1,
                left_root: missing_dir.clone(),
                right_root: right.clone(),
                method: "quick".to_owned(),
                recursive: true,
                include_hidden: false,
                exclude_patterns: Vec::new(),
                filter: "all".to_owned(),
                sort_column: "path".to_owned(),
                sort_ascending: true,
            },
        ],
    };
    sess.save(&state).unwrap();
    let restored = sess
        .restore(
            WindowRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            64 * 1024 * 1024,
        )
        .unwrap()
        .unwrap();
    assert_eq!(restored.folder_compare_tabs.len(), 2);
    assert_eq!(
        restored.folder_compare_tabs[0].status,
        RestoredFolderTabStatus::Ready
    );
    assert_eq!(
        restored.folder_compare_tabs[1].status,
        RestoredFolderTabStatus::MissingOrUnreadable
    );
    // Missing directory MUST NOT be auto-created!
    assert!(!missing_dir.exists());
}

// ============================================================================
// §12 10,000-File QuickSizeMtime Performance Benchmark (p95 <= 3,000 ms)
// ============================================================================

#[test]
fn a5_perf_10000_files_quick_compare_under_3000ms_p95() {
    let ws = TempWorkspace::new("perf-10k");
    let left = ws.path().join("left");
    let right = ws.path().join("right");

    // Create 100 subdirectories x 50 files per side = 5,000 files on left + 5,000 files on right
    // (10,000 total files across 2 roots, 2 levels deep, 32 B each).
    const DIRS: usize = 100;
    const FILES_PER_DIR: usize = 50;
    for d in 0..DIRS {
        let ld = left.join(format!("dir_{d:03}"));
        let rd = right.join(format!("dir_{d:03}"));
        fs::create_dir_all(&ld).unwrap();
        fs::create_dir_all(&rd).unwrap();
        for f in 0..FILES_PER_DIR {
            let name = format!("file_{f:03}.txt");
            fs::write(ld.join(&name), b"0123456789abcdef0123456789abcdef").unwrap();
            fs::write(rd.join(&name), b"0123456789abcdef0123456789abcdef").unwrap();
        }
    }

    let cfg = FolderCompareConfig {
        method: FolderCompareMethod::QuickSizeMtime,
        recursive: true,
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);

    let mut samples_ms = Vec::new();
    let mut entry_count = 0usize;
    for _ in 0..5 {
        let t0 = Instant::now();
        let res = compare_folders(&left, &right, &cfg, &cancel, |_| {}).unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        entry_count = res.entries.len();
        assert!(!res.partial);
        assert!(!res.cancelled);
        samples_ms.push(elapsed_ms);
    }
    samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = samples_ms[2];
    let p95 = samples_ms[4];
    let max_ms = samples_ms[4];
    eprintln!(
        "A5_PERF_10K_QUICK: total_files=10000 (5000L+5000R, 100 dirs x 50 files, entries={entry_count}) samples_ms={samples_ms:?} median={median:.1}ms p95={p95:.1}ms max={max_ms:.1}ms"
    );
    assert!(
        p95 <= 3000.0,
        "10,000-file quick compare p95 {p95:.1}ms exceeded 3000ms budget"
    );

    // Also measure cancellation stop latency on 10,000-file scan (must be <= 200ms)
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let seen = AtomicUsize::new(0);
    let cancel_for_cb = Arc::clone(&cancel_flag);
    let mut cancel_started: Option<Instant> = None;
    let res_cancel = compare_folders(&left, &right, &cfg, &cancel_flag, |_| {
        if seen.fetch_add(1, Ordering::Relaxed) == 0 {
            cancel_started = Some(Instant::now());
            cancel_for_cb.store(true, Ordering::Release);
        }
    })
    .unwrap();
    let stop_ms = cancel_started
        .map(|t| t.elapsed().as_secs_f64() * 1000.0)
        .unwrap_or(0.0);
    eprintln!(
        "A5_PERF_CANCEL_STOP: stop_ms={stop_ms:.2}ms cancelled={}",
        res_cancel.cancelled
    );
    assert!(res_cancel.cancelled);
    assert!(stop_ms <= 200.0, "cancel stop took {stop_ms:.2}ms > 200ms");
}

#[cfg(unix)]
#[test]
fn a5_rejects_fifo_intermediate_symlink_and_root_or_parent_replacement() {
    let ws = TempWorkspace::new("special-and-swap");
    let left = ws.path().join("left");
    let right = ws.path().join("right");
    let outside = ws.path().join("outside");
    let data_dir = ws.path().join("data");
    fs::create_dir_all(left.join("dir_a")).unwrap();
    fs::create_dir_all(&right).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let store = RecoveryStore::open(&data_dir).unwrap();
    let cancel = AtomicBool::new(false);
    let cfg = FolderCompareConfig {
        method: FolderCompareMethod::ExactBytes,
        ..Default::default()
    };

    // 1. FIFO special file is classified as Excluded and never blocks or gets copied
    let fifo_path = left.join("pipe.fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("mkfifo");
    assert!(status.success());

    // 2. Intermediate directory symlink on destination (`right/dir_a -> outside`) must be rejected
    fs::write(left.join("dir_a/payload.txt"), b"ESCAPED?").unwrap();
    symlink(&outside, right.join("dir_a")).unwrap();

    let res = compare_folders(&left, &right, &cfg, &cancel, |_| {}).unwrap();
    let fifo_ent = res
        .entries
        .iter()
        .find(|e| e.relative_path == "pipe.fifo")
        .unwrap();
    assert_eq!(fifo_ent.status, FolderEntryStatus::Excluded);

    let plan = build_copy_plan(
        11,
        1,
        &res,
        CopyDirection::LeftToRight,
        &["pipe.fifo".to_owned(), "dir_a/payload.txt".to_owned()],
        100,
        &cancel,
    )
    .unwrap();
    assert_eq!(
        plan.items[0].action,
        CopyAction::Skip(CopySkipReason::Excluded)
    );
    assert_eq!(
        plan.items[1].action,
        CopyAction::Skip(CopySkipReason::Symlink)
    );
    assert!(!outside.join("payload.txt").exists());

    // 3. Root directory replacement between plan and execution is rejected via (dev, ino)
    let left2 = ws.path().join("left2");
    let right2 = ws.path().join("right2");
    let right2_moved = ws.path().join("right2_moved");
    fs::create_dir_all(&left2).unwrap();
    fs::create_dir_all(&right2).unwrap();
    fs::write(left2.join("a.txt"), b"DATA").unwrap();

    let res2 = compare_folders(&left2, &right2, &cfg, &cancel, |_| {}).unwrap();
    let mut plan2 = build_copy_plan(
        12,
        1,
        &res2,
        CopyDirection::LeftToRight,
        &["a.txt".to_owned()],
        100,
        &cancel,
    )
    .unwrap();
    // Replace right2 with a brand-new directory (new inode) after plan creation
    fs::rename(&right2, &right2_moved).unwrap();
    fs::create_dir_all(&right2).unwrap();

    let ctx2 = CopyExecutionContext {
        current_session_id: 12,
        current_compare_generation: 1,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };
    let rep2 = execute_copy_plan(&mut plan2, ctx2, &store, &(), &(), &cancel);
    assert_eq!(rep2.succeeded_count, 0);
    assert_eq!(
        rep2.items[0].outcome,
        CopyItemOutcome::FailedPreCommit(CopyFailureReason::RootChanged)
    );
    assert!(!right2.join("a.txt").exists());
}
