// SPDX-License-Identifier: Apache-2.0

//! S41: Safe, lazy, non-blocking File Tree model built on `momiji-storage::SafeDir`.
//!
//! Security & safety invariants:
//! - Only accesses directories explicitly chosen by the user (no Full Disk Access required).
//! - Uses `SafeDir::open_root` + `SafeDir::open_child` + `SafeDir::read_dir` to reject symlinks
//!   and path traversal (`..`), preventing symlink cycles and root escapes by construction.
//! - Handles permission-denied subdirectories gracefully without crashing or panicking.
//! - Supports cooperative cancellation via `AtomicBool` for large directories.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use momiji_storage::{DirEntryKind, SafeDir, SafeReadError};

use crate::settings::DEFAULT_FILE_TREE_EXCLUDE;

pub const DEFAULT_MAX_ENTRIES_PER_DIR: usize = 5_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileTreeOptions {
    pub show_hidden: bool,
    pub exclude_names: Vec<String>,
    pub max_entries_per_dir: usize,
}

impl Default for FileTreeOptions {
    fn default() -> Self {
        Self {
            show_hidden: false,
            exclude_names: parse_exclude_list(DEFAULT_FILE_TREE_EXCLUDE),
            max_entries_per_dir: DEFAULT_MAX_ENTRIES_PER_DIR,
        }
    }
}

pub fn parse_exclude_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub fn format_exclude_list(names: &[String]) -> String {
    names.join(",")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileTreeEntryKind {
    Directory,
    File,
    SymlinkSkipped,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScannedEntry {
    pub rel_path: PathBuf,
    pub name: String,
    pub kind: FileTreeEntryKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirScanResult {
    pub rel_dir: PathBuf,
    pub entries: Vec<ScannedEntry>,
    pub truncated: bool,
    pub cancelled: bool,
    pub permission_denied: bool,
}

#[derive(Debug)]
pub enum FileTreeError {
    SymlinkRoot,
    SymlinkComponent(PathBuf),
    InvalidRelativePath,
    PermissionDenied,
    NotFound,
    Io(std::io::Error),
}

impl fmt::Display for FileTreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SymlinkRoot => write!(f, "refused symlink root directory"),
            Self::SymlinkComponent(p) => {
                write!(f, "refused symlink directory component: {}", p.display())
            }
            Self::InvalidRelativePath => write!(f, "invalid relative path component"),
            Self::PermissionDenied => write!(f, "permission denied"),
            Self::NotFound => write!(f, "directory not found"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for FileTreeError {}

fn is_excluded(name: &str, options: &FileTreeOptions) -> bool {
    if !options.show_hidden && name.starts_with('.') {
        return true;
    }
    options
        .exclude_names
        .iter()
        .any(|ex| ex == name || (cfg!(windows) && ex.to_lowercase() == name.to_lowercase()))
}

/// Safely scans a single directory (`root / rel_dir`) one level deep using `SafeDir`.
///
/// - Rejects symlink roots and symlink path components (prevents cycles & root escape).
/// - Never descends into symlink children; records them as `FileTreeEntryKind::SymlinkSkipped`
///   only when not excluded, and refuses to expand or open them.
/// - Checks `cancel` periodically so large directories can be cancelled cooperatively.
pub fn scan_directory_safe(
    root: &Path,
    rel_dir: &Path,
    options: &FileTreeOptions,
    cancel: Option<&AtomicBool>,
) -> Result<DirScanResult, FileTreeError> {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    momiji_storage::refuse_known_network(root).map_err(FileTreeError::Io)?;
    // Also a share mounted below the (local) root.
    momiji_storage::refuse_known_network(&root.join(rel_dir)).map_err(FileTreeError::Io)?;
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(DirScanResult {
            rel_dir: rel_dir.to_path_buf(),
            entries: Vec::new(),
            truncated: false,
            cancelled: true,
            permission_denied: false,
        });
    }

    if std::fs::symlink_metadata(root).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(FileTreeError::SymlinkRoot);
    }

    let mut dir = SafeDir::open_root(root).map_err(|e| match e {
        SafeReadError::Symlink => FileTreeError::SymlinkRoot,
        SafeReadError::PermissionDenied => FileTreeError::PermissionDenied,
        SafeReadError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => {
            FileTreeError::PermissionDenied
        }
        SafeReadError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
            FileTreeError::NotFound
        }
        SafeReadError::Io(io) => FileTreeError::Io(io),
        _ => FileTreeError::InvalidRelativePath,
    })?;

    for comp in rel_dir.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                dir = match dir.open_subdir(seg) {
                    Ok(child) => child,
                    Err(SafeReadError::Symlink) => {
                        return Err(FileTreeError::SymlinkComponent(rel_dir.to_path_buf()));
                    }
                    Err(SafeReadError::PermissionDenied) => {
                        return Ok(DirScanResult {
                            rel_dir: rel_dir.to_path_buf(),
                            entries: Vec::new(),
                            truncated: false,
                            cancelled: false,
                            permission_denied: true,
                        });
                    }
                    Err(SafeReadError::Io(io))
                        if io.kind() == std::io::ErrorKind::PermissionDenied =>
                    {
                        return Ok(DirScanResult {
                            rel_dir: rel_dir.to_path_buf(),
                            entries: Vec::new(),
                            truncated: false,
                            cancelled: false,
                            permission_denied: true,
                        });
                    }
                    Err(SafeReadError::Io(io)) if io.kind() == std::io::ErrorKind::NotFound => {
                        return Err(FileTreeError::NotFound);
                    }
                    Err(SafeReadError::Io(io)) => {
                        if std::fs::symlink_metadata(root.join(rel_dir))
                            .is_ok_and(|m| m.file_type().is_symlink())
                        {
                            return Err(FileTreeError::SymlinkComponent(rel_dir.to_path_buf()));
                        }
                        return Err(FileTreeError::Io(io));
                    }
                    Err(_) => {
                        if std::fs::symlink_metadata(root.join(rel_dir))
                            .is_ok_and(|m| m.file_type().is_symlink())
                        {
                            return Err(FileTreeError::SymlinkComponent(rel_dir.to_path_buf()));
                        }
                        return Err(FileTreeError::InvalidRelativePath);
                    }
                };
            }
            _ => return Err(FileTreeError::InvalidRelativePath),
        }
    }

    let raw_entries = match dir.read_entries() {
        Ok(list) => list,
        Err(SafeReadError::PermissionDenied) => {
            return Ok(DirScanResult {
                rel_dir: rel_dir.to_path_buf(),
                entries: Vec::new(),
                truncated: false,
                cancelled: false,
                permission_denied: true,
            });
        }
        Err(SafeReadError::Io(io)) if io.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok(DirScanResult {
                rel_dir: rel_dir.to_path_buf(),
                entries: Vec::new(),
                truncated: false,
                cancelled: false,
                permission_denied: true,
            });
        }
        Err(SafeReadError::Io(io)) => return Err(FileTreeError::Io(io)),
        Err(_) => return Err(FileTreeError::InvalidRelativePath),
    };

    let mut entries = Vec::new();
    let mut truncated = false;
    let limit = options.max_entries_per_dir.max(1);
    for (idx, (raw_name, raw_kind)) in raw_entries.into_iter().enumerate() {
        if idx % 64 == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(DirScanResult {
                rel_dir: rel_dir.to_path_buf(),
                entries: Vec::new(),
                truncated: false,
                cancelled: true,
                permission_denied: false,
            });
        }
        let name = raw_name.to_string_lossy().into_owned();
        if name.is_empty() || name == "." || name == ".." || is_excluded(&name, options) {
            continue;
        }
        let kind = match raw_kind {
            DirEntryKind::Dir => FileTreeEntryKind::Directory,
            DirEntryKind::File => FileTreeEntryKind::File,
            DirEntryKind::Symlink => FileTreeEntryKind::SymlinkSkipped,
            DirEntryKind::Special => continue,
        };
        if entries.len() >= limit {
            truncated = true;
            break;
        }
        let rel_path = if rel_dir.as_os_str().is_empty() {
            PathBuf::from(&raw_name)
        } else {
            rel_dir.join(&raw_name)
        };
        entries.push(ScannedEntry {
            rel_path,
            name,
            kind,
        });
    }

    entries.sort_by(|a, b| {
        let rank = |k: FileTreeEntryKind| match k {
            FileTreeEntryKind::Directory => 0u8,
            FileTreeEntryKind::File => 1u8,
            FileTreeEntryKind::SymlinkSkipped => 2u8,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(DirScanResult {
        rel_dir: rel_dir.to_path_buf(),
        entries,
        truncated,
        cancelled: false,
        permission_denied: false,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileTreeRow {
    pub rel_path: PathBuf,
    pub name: String,
    pub kind: FileTreeEntryKind,
    pub depth: usize,
    pub expanded: bool,
    pub permission_denied: bool,
    pub truncated: bool,
}

#[derive(Clone, Debug, Default)]
pub struct FileTreeModel {
    pub root: Option<PathBuf>,
    pub options: FileTreeOptions,
    pub expanded: BTreeSet<PathBuf>,
    pub children: BTreeMap<PathBuf, Vec<ScannedEntry>>,
    pub permission_denied_dirs: BTreeSet<PathBuf>,
    pub truncated_dirs: BTreeSet<PathBuf>,
    pub selected: Option<PathBuf>,
    pub last_error: Option<String>,
}

impl FileTreeModel {
    pub fn set_root(&mut self, root: Option<PathBuf>) {
        self.root = root;
        self.expanded.clear();
        self.children.clear();
        self.permission_denied_dirs.clear();
        self.truncated_dirs.clear();
        self.selected = None;
        self.last_error = None;
    }

    pub fn apply_scan_result(&mut self, result: DirScanResult) {
        if result.cancelled {
            return;
        }
        if result.permission_denied {
            self.permission_denied_dirs.insert(result.rel_dir.clone());
            self.children.insert(result.rel_dir, Vec::new());
            return;
        }
        self.permission_denied_dirs.remove(&result.rel_dir);
        if result.truncated {
            self.truncated_dirs.insert(result.rel_dir.clone());
        } else {
            self.truncated_dirs.remove(&result.rel_dir);
        }
        self.children.insert(result.rel_dir, result.entries);
        self.prune_stale_state();
    }

    /// Removes expanded/selected entries that no longer exist in loaded parent directories
    /// (e.g. after external file deletion or rename + refresh).
    pub fn prune_stale_state(&mut self) {
        let mut live_paths = BTreeSet::new();
        live_paths.insert(PathBuf::new());
        for list in self.children.values() {
            for e in list {
                live_paths.insert(e.rel_path.clone());
            }
        }
        self.expanded
            .retain(|p| p.as_os_str().is_empty() || live_paths.contains(p));
        if let Some(sel) = &self.selected
            && !live_paths.contains(sel)
        {
            self.selected = None;
        }
    }

    pub fn is_expanded(&self, rel_path: &Path) -> bool {
        self.expanded.contains(rel_path)
    }

    pub fn expand(&mut self, rel_path: PathBuf) {
        self.expanded.insert(rel_path);
    }

    pub fn collapse(&mut self, rel_path: &Path) {
        self.expanded.remove(rel_path);
    }

    pub fn visible_rows(&self) -> Vec<FileTreeRow> {
        let mut rows = Vec::new();
        self.collect_rows(Path::new(""), 0, &mut rows);
        rows
    }

    fn collect_rows(&self, dir: &Path, depth: usize, out: &mut Vec<FileTreeRow>) {
        let Some(entries) = self.children.get(dir) else {
            return;
        };
        for entry in entries {
            let expanded = entry.kind == FileTreeEntryKind::Directory
                && self.expanded.contains(&entry.rel_path);
            out.push(FileTreeRow {
                rel_path: entry.rel_path.clone(),
                name: entry.name.clone(),
                kind: entry.kind,
                depth,
                expanded,
                permission_denied: self.permission_denied_dirs.contains(&entry.rel_path),
                truncated: self.truncated_dirs.contains(&entry.rel_path),
            });
            if expanded {
                self.collect_rows(&entry.rel_path, depth + 1, out);
            }
        }
    }

    pub fn select_relative(&mut self, delta: isize) -> Option<PathBuf> {
        let rows = self.visible_rows();
        if rows.is_empty() {
            self.selected = None;
            return None;
        }
        let cur_idx = self
            .selected
            .as_ref()
            .and_then(|sel| rows.iter().position(|r| &r.rel_path == sel));
        let next_idx = match cur_idx {
            Some(i) => {
                let target = (i as isize + delta).clamp(0, rows.len() as isize - 1);
                target as usize
            }
            None => {
                if delta >= 0 {
                    0
                } else {
                    rows.len() - 1
                }
            }
        };
        let next = rows[next_idx].rel_path.clone();
        self.selected = Some(next.clone());
        Some(next)
    }

    /// Resolves a regular file entry to its full path under `root`.
    /// Returns `None` for directories, symlink entries, or when no root is set.
    pub fn resolve_open_path(&self, rel_path: &Path) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        let parent = rel_path.parent().unwrap_or(Path::new(""));
        let entry = self
            .children
            .get(parent)?
            .iter()
            .find(|e| e.rel_path == rel_path)?;
        if entry.kind != FileTreeEntryKind::File {
            return None;
        }
        Some(root.join(rel_path))
    }

    /// Synchronously refreshes the root and all currently expanded directories (useful for
    /// tests and deterministic reloads).
    pub fn refresh_all_sync(&mut self, cancel: Option<&AtomicBool>) -> Result<(), FileTreeError> {
        let Some(root) = self.root.clone() else {
            return Ok(());
        };
        let root_res = scan_directory_safe(&root, Path::new(""), &self.options, cancel)?;
        self.children.clear();
        self.permission_denied_dirs.clear();
        self.truncated_dirs.clear();
        self.apply_scan_result(root_res);

        let expanded_list: Vec<PathBuf> = self.expanded.iter().cloned().collect();
        for dir in expanded_list {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break;
            }
            match scan_directory_safe(&root, &dir, &self.options, cancel) {
                Ok(res) => self.apply_scan_result(res),
                Err(FileTreeError::NotFound) => {
                    self.expanded.remove(&dir);
                }
                Err(_) => {}
            }
        }
        self.prune_stale_state();
        Ok(())
    }

    /// Returns the bounded list of watched directories: the root (`""`) plus currently
    /// expanded subdirectories only (never unbounded recursive traversal).
    pub fn watched_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::with_capacity(1 + self.expanded.len());
        dirs.push(PathBuf::new());
        for d in &self.expanded {
            if !d.as_os_str().is_empty() {
                dirs.push(d.clone());
            }
        }
        dirs
    }

    /// Applies debounced watcher scan results only when `result_generation == active_generation`,
    /// preserving expanded/selected state and pruning deleted items safely (B-R1-02).
    pub fn apply_watched_updates(
        &mut self,
        result_generation: u64,
        active_generation: u64,
        results: Vec<DirScanResult>,
        missing_dirs: &[PathBuf],
    ) -> bool {
        if result_generation != active_generation {
            return false;
        }
        let mut changed = false;
        for missing in missing_dirs {
            if self.expanded.remove(missing) {
                changed = true;
            }
            if self.children.remove(missing).is_some() {
                changed = true;
            }
        }
        for res in results {
            if !res.cancelled {
                self.apply_scan_result(res);
                changed = true;
            }
        }
        if changed {
            self.prune_stale_state();
        }
        changed
    }
}

/// Lightweight metadata + name-hash stamp for a single watched directory (B-R1-02).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirWatchStamp {
    pub modified: Option<SystemTime>,
    pub entry_count: usize,
    pub names_hash: u64,
    pub permission_denied: bool,
}

#[derive(Debug)]
pub enum WatchPollOutcome {
    /// Watcher polled cleanly; `changed_dirs` lists only directories whose contents/metadata
    /// changed since `prev_stamps`, and `missing_dirs` lists expanded dirs that disappeared.
    Polled {
        changed_dirs: Vec<PathBuf>,
        missing_dirs: Vec<PathBuf>,
        next_stamps: BTreeMap<PathBuf, DirWatchStamp>,
    },
    /// Root directory is unavailable (deleted, symlinked, or permission denied); manual refresh
    /// remains available and the UI can notify the user.
    Unavailable(FileTreeError),
    Cancelled,
}

fn fnv1a_entry_hash(entries: &[(std::ffi::OsString, DirEntryKind)]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for (name, kind) in entries {
        for &b in name.as_encoded_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        let tag = match kind {
            DirEntryKind::Dir => 1u64,
            DirEntryKind::File => 2u64,
            DirEntryKind::Symlink => 3u64,
            DirEntryKind::Special => 4u64,
        };
        h ^= tag;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Polls ONLY `watched_dirs` (root + expanded subdirectories) safely via `SafeDir`,
/// returning only directories that changed since `prev_stamps`. Never recursively traverses
/// unexpanded directories and honors `cancel` cooperatively (B-R1-02).
pub fn poll_watched_dirs_safe(
    root: &Path,
    watched_dirs: &[PathBuf],
    prev_stamps: &BTreeMap<PathBuf, DirWatchStamp>,
    cancel: Option<&AtomicBool>,
) -> WatchPollOutcome {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return WatchPollOutcome::Cancelled;
    }
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    if let Err(e) = momiji_storage::refuse_known_network(root) {
        return WatchPollOutcome::Unavailable(FileTreeError::Io(e));
    }
    if std::fs::symlink_metadata(root).is_ok_and(|m| m.file_type().is_symlink()) {
        return WatchPollOutcome::Unavailable(FileTreeError::SymlinkRoot);
    }
    let root_dir = match SafeDir::open_root(root) {
        Ok(d) => d,
        Err(SafeReadError::Symlink) => {
            return WatchPollOutcome::Unavailable(FileTreeError::SymlinkRoot);
        }
        Err(SafeReadError::PermissionDenied) => {
            return WatchPollOutcome::Unavailable(FileTreeError::PermissionDenied);
        }
        Err(SafeReadError::Io(io)) if io.kind() == std::io::ErrorKind::PermissionDenied => {
            return WatchPollOutcome::Unavailable(FileTreeError::PermissionDenied);
        }
        Err(SafeReadError::Io(io)) if io.kind() == std::io::ErrorKind::NotFound => {
            return WatchPollOutcome::Unavailable(FileTreeError::NotFound);
        }
        Err(SafeReadError::Io(io)) => {
            return WatchPollOutcome::Unavailable(FileTreeError::Io(io));
        }
        Err(_) => return WatchPollOutcome::Unavailable(FileTreeError::InvalidRelativePath),
    };

    let mut changed_dirs = Vec::new();
    let mut missing_dirs = Vec::new();
    let mut next_stamps = BTreeMap::new();

    for rel in watched_dirs {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return WatchPollOutcome::Cancelled;
        }
        let target_path = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        // Phase 8-6-NAS-FREEZE: a watched directory on a share mounted below
        // the root is never polled.
        if momiji_storage::known_network_mount(&target_path).is_some() {
            continue;
        }
        let modified = std::fs::symlink_metadata(&target_path)
            .ok()
            .and_then(|m| m.modified().ok());

        // Open relative subdirectory safely via SafeDir
        let open_res: Result<Option<SafeDir>, FileTreeError> = if rel.as_os_str().is_empty() {
            Ok(None)
        } else {
            let mut cur_opt: Option<SafeDir> = None;
            let mut err_opt: Option<FileTreeError> = None;
            for comp in rel.components() {
                match comp {
                    Component::CurDir => continue,
                    Component::Normal(seg) => {
                        let parent_ref = cur_opt.as_ref().unwrap_or(&root_dir);
                        match parent_ref.open_subdir(seg) {
                            Ok(child) => cur_opt = Some(child),
                            Err(SafeReadError::PermissionDenied) => {
                                err_opt = Some(FileTreeError::PermissionDenied);
                                break;
                            }
                            Err(SafeReadError::Io(io))
                                if io.kind() == std::io::ErrorKind::PermissionDenied =>
                            {
                                err_opt = Some(FileTreeError::PermissionDenied);
                                break;
                            }
                            Err(SafeReadError::Io(io))
                                if io.kind() == std::io::ErrorKind::NotFound =>
                            {
                                err_opt = Some(FileTreeError::NotFound);
                                break;
                            }
                            Err(SafeReadError::Symlink) => {
                                err_opt = Some(FileTreeError::SymlinkComponent(rel.clone()));
                                break;
                            }
                            Err(_) => {
                                err_opt = Some(FileTreeError::InvalidRelativePath);
                                break;
                            }
                        }
                    }
                    _ => {
                        err_opt = Some(FileTreeError::InvalidRelativePath);
                        break;
                    }
                }
            }
            if let Some(e) = err_opt {
                Err(e)
            } else {
                Ok(cur_opt)
            }
        };

        let stamp = match open_res {
            Ok(sub_opt) => {
                let dir_ref = sub_opt.as_ref().unwrap_or(&root_dir);
                match dir_ref.read_entries() {
                    Ok(mut entries) => {
                        entries.sort_by(|a, b| a.0.cmp(&b.0));
                        DirWatchStamp {
                            modified,
                            entry_count: entries.len(),
                            names_hash: fnv1a_entry_hash(&entries),
                            permission_denied: false,
                        }
                    }
                    Err(SafeReadError::PermissionDenied) => DirWatchStamp {
                        modified,
                        entry_count: 0,
                        names_hash: 0,
                        permission_denied: true,
                    },
                    Err(SafeReadError::Io(io))
                        if io.kind() == std::io::ErrorKind::PermissionDenied =>
                    {
                        DirWatchStamp {
                            modified,
                            entry_count: 0,
                            names_hash: 0,
                            permission_denied: true,
                        }
                    }
                    Err(_) => {
                        missing_dirs.push(rel.clone());
                        continue;
                    }
                }
            }
            Err(FileTreeError::PermissionDenied) => DirWatchStamp {
                modified,
                entry_count: 0,
                names_hash: 0,
                permission_denied: true,
            },
            Err(FileTreeError::NotFound | FileTreeError::SymlinkComponent(_)) => {
                missing_dirs.push(rel.clone());
                continue;
            }
            Err(_) => continue,
        };

        if prev_stamps.get(rel) != Some(&stamp) {
            changed_dirs.push(rel.clone());
        }
        next_stamps.insert(rel.clone(), stamp);
    }

    WatchPollOutcome::Polled {
        changed_dirs,
        missing_dirs,
        next_stamps,
    }
}
