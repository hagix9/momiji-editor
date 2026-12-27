// SPDX-License-Identifier: Apache-2.0

//! Multi-file / folder Grep search (Phase 4-3, remediated in Phase 4-R1 & Phase 4-R2).
//!
//! Runs off the GUI thread with cooperative cancellation, directory-FD relative
//! traversal (`SafeDir`: `openat` + `O_NOFOLLOW | O_DIRECTORY` / `O_NOFOLLOW | O_NONBLOCK`
//! and `fdopendir` on macOS via `momiji-storage`), parent-directory-swap containment,
//! special-file rejection, streaming size-cap enforcement during reads, binary file
//! skipping, permission-denied isolation, and line-oriented deduplicated matching
//! shared with `momiji-core::search::SearchQuery::extract_lines`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::SystemTime;

use momiji_core::search::{ExtractMode, SearchError, SearchOptions, SearchQuery};
use momiji_core::{Document, LineIndex};
use momiji_storage::{
    DecodedText, DirEntryKind, Encoding, LargeSearchOptions, SafeDir, SafeReadError,
    SearchCompleteness, detect, read_regular_file_limited, search_large_file,
};

pub const DEFAULT_GREP_MAX_RESULTS: usize = 2_000;
pub const DEFAULT_GREP_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const PREVIEW_MAX_BYTES: usize = 240;

#[derive(Clone, Debug)]
pub struct GrepRequest {
    pub root: PathBuf,
    pub file_pattern: String,
    pub exclude_patterns: Vec<String>,
    pub recursive: bool,
    pub pattern: String,
    pub options: SearchOptions,
    pub max_results: usize,
    pub max_file_bytes: u64,
    /// When true, files exceeding `max_file_bytes` are searched via bounded-memory
    /// streaming `search_large_file` instead of being skipped or loaded in full.
    pub stream_large_files: bool,
}

impl GrepRequest {
    pub fn new(root: PathBuf, pattern: String, options: SearchOptions) -> Self {
        Self {
            root,
            file_pattern: String::new(),
            exclude_patterns: vec![
                ".git".into(),
                "target".into(),
                "node_modules".into(),
                ".DS_Store".into(),
            ],
            recursive: true,
            pattern,
            options,
            max_results: DEFAULT_GREP_MAX_RESULTS,
            max_file_bytes: DEFAULT_GREP_MAX_FILE_BYTES,
            stream_large_files: false,
        }
    }
}

#[derive(Clone, Default)]
pub struct GrepControl {
    cancelled: Arc<AtomicBool>,
    files_scanned: Arc<AtomicUsize>,
    matches_found: Arc<AtomicUsize>,
}

impl GrepControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn cancel_flag(&self) -> &AtomicBool {
        &self.cancelled
    }

    pub fn progress(&self) -> (usize, usize) {
        (
            self.files_scanned.load(Ordering::Relaxed),
            self.matches_found.load(Ordering::Relaxed),
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrepMatch {
    pub path: PathBuf,
    pub line: LineIndex,
    pub byte_offset: usize,
    pub preview: String,
    pub encoding: Encoding,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GrepSummary {
    pub matches: Vec<GrepMatch>,
    pub files_scanned: usize,
    pub files_skipped_binary: usize,
    pub files_skipped_symlink: usize,
    pub files_skipped_special: usize,
    pub files_skipped_large: usize,
    /// Large files whose streaming scan ended early (cancelled, limit reached, file changed, or partial).
    pub files_partial_large: usize,
    pub permission_errors: usize,
    pub io_errors: usize,
    pub truncated: bool,
    pub cancelled: bool,
}

impl GrepSummary {
    /// Files and folders that should have been searched and were not: in use by another
    /// program, without permission, on a network location, or too large.
    pub fn not_searched(&self) -> usize {
        self.permission_errors + self.io_errors + self.files_skipped_large
    }
}

fn truncate_preview(text: &str) -> String {
    if text.len() <= PREVIEW_MAX_BYTES {
        return text.to_owned();
    }
    let mut end = PREVIEW_MAX_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn record_safe_read_error(summary: &mut GrepSummary, err: SafeReadError) {
    match err {
        SafeReadError::Symlink => summary.files_skipped_symlink += 1,
        SafeReadError::SpecialFile => summary.files_skipped_special += 1,
        SafeReadError::TooLarge => summary.files_skipped_large += 1,
        SafeReadError::PermissionDenied => summary.permission_errors += 1,
        SafeReadError::Io(_) => summary.io_errors += 1,
    }
}

fn scan_bytes(
    path: &Path,
    bytes: Vec<u8>,
    modified: Option<SystemTime>,
    query: &SearchQuery,
    request: &GrepRequest,
    control: &GrepControl,
    summary: &mut GrepSummary,
) -> Result<(), SearchError> {
    if looks_binary(&bytes) {
        summary.files_skipped_binary += 1;
        return Ok(());
    }
    summary.files_scanned += 1;
    control.files_scanned.fetch_add(1, Ordering::Relaxed);

    let decoded = DecodedText::decode(bytes, None);
    let encoding = decoded.encoding();
    let doc = Document::new(&decoded.text());
    let snapshot = doc.snapshot();

    let remaining = request.max_results.saturating_sub(summary.matches.len());
    let extracted = query.extract_lines(
        &snapshot,
        None,
        ExtractMode::MatchingLines,
        remaining,
        usize::MAX,
        Some(control.cancel_flag()),
    )?;

    for line in extracted.lines {
        let first_offset = line
            .match_ranges
            .first()
            .map_or(line.range.start.0, |r| line.range.start.0 + r.start);
        summary.matches.push(GrepMatch {
            path: path.to_path_buf(),
            line: line.line,
            byte_offset: first_offset,
            preview: truncate_preview(&line.text),
            encoding,
            modified,
        });
        control.matches_found.fetch_add(1, Ordering::Relaxed);
    }
    if extracted.cancelled {
        summary.cancelled = true;
    } else if extracted.truncated {
        summary.truncated = true;
    }
    Ok(())
}

/// Streams a file larger than `request.max_file_bytes` via `search_large_file` without loading
/// the full file into memory, preserving cooperative cancellation and completeness semantics.
fn scan_large_file_streaming(
    path: &Path,
    request: &GrepRequest,
    control: &GrepControl,
    summary: &mut GrepSummary,
) {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        summary.io_errors += 1;
        return;
    };
    let modified = f.metadata().ok().and_then(|m| m.modified().ok());
    let mut sample = [0u8; 8 * 1024];
    let n = f.read(&mut sample).unwrap_or(0);
    if looks_binary(&sample[..n]) {
        summary.files_skipped_binary += 1;
        return;
    }
    let encoding = detect(&sample[..n]).suggested;
    summary.files_scanned += 1;
    control.files_scanned.fetch_add(1, Ordering::Relaxed);

    let remaining = request.max_results.saturating_sub(summary.matches.len());
    if remaining == 0 {
        summary.truncated = true;
        summary.files_partial_large += 1;
        return;
    }
    let opts = LargeSearchOptions {
        is_regex: request.options.regex,
        case_insensitive: !request.options.case_sensitive,
        max_matches: remaining,
        ..Default::default()
    };
    match search_large_file(
        path,
        encoding,
        &request.pattern,
        &opts,
        control.cancel_flag(),
        |_, _, _| {},
    ) {
        Ok(res) => {
            for m in res.matches {
                if summary.matches.len() >= request.max_results {
                    summary.truncated = true;
                    break;
                }
                summary.matches.push(GrepMatch {
                    path: path.to_path_buf(),
                    line: LineIndex(m.line_index as usize),
                    byte_offset: m.byte_offset as usize,
                    preview: truncate_preview(&m.preview),
                    encoding,
                    modified,
                });
                control.matches_found.fetch_add(1, Ordering::Relaxed);
            }
            match res.completeness {
                SearchCompleteness::Complete => {}
                SearchCompleteness::Cancelled { .. } => {
                    summary.cancelled = true;
                    summary.files_partial_large += 1;
                }
                SearchCompleteness::LimitReached { .. }
                | SearchCompleteness::FileChangedDuringScan { .. }
                | SearchCompleteness::PartialLineTooLong { .. }
                | SearchCompleteness::UnsupportedUnboundedMultilineRegex { .. } => {
                    summary.truncated = true;
                    summary.files_partial_large += 1;
                }
            }
        }
        Err(_) => {
            summary.io_errors += 1;
        }
    }
}

/// Runs a multi-file Grep search synchronously (intended for background thread execution).
pub fn run_grep(request: &GrepRequest, control: &GrepControl) -> Result<GrepSummary, SearchError> {
    let query = SearchQuery::compile(&request.pattern, request.options)?;
    let mut summary = GrepSummary::default();
    let include_globs: Vec<&str> = request
        .file_pattern
        .split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    // B-R1-06: Open the search root safely as a directory FD (preserving /var and /tmp
    // aliases on macOS while refusing symlinks at every non-alias component).
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    if momiji_storage::known_network_mount(&request.root).is_some() {
        summary.io_errors += 1;
        return Ok(summary);
    }
    let net_below = momiji_storage::network_mount_points_under(&request.root);
    let root_dir = match SafeDir::open_root(&request.root) {
        Ok(dir) => dir,
        Err(SafeReadError::SpecialFile) => {
            // Root might be a single regular file rather than a directory.
            match read_regular_file_limited(&request.root, request.max_file_bytes) {
                Ok((bytes, modified)) => {
                    scan_bytes(
                        &request.root,
                        bytes,
                        modified,
                        &query,
                        request,
                        control,
                        &mut summary,
                    )?;
                }
                Err(SafeReadError::TooLarge) if request.stream_large_files => {
                    scan_large_file_streaming(&request.root, request, control, &mut summary);
                }
                Err(err) => record_safe_read_error(&mut summary, err),
            }
            return Ok(summary);
        }
        // A folder that is itself a link is refused: say so, as for one without permission.
        Err(SafeReadError::Symlink) => {
            summary.files_skipped_symlink += 1;
            summary.io_errors += 1;
            return Ok(summary);
        }
        Err(err) => {
            record_safe_read_error(&mut summary, err);
            return Ok(summary);
        }
    };

    // Stack of `(display_path, SafeDir)` traversed strictly relative to each open FD.
    let mut stack = vec![(request.root.clone(), root_dir)];

    while let Some((dir_path, dir)) = stack.pop() {
        if control.is_cancelled() {
            summary.cancelled = true;
            break;
        }
        if summary.matches.len() >= request.max_results {
            summary.truncated = true;
            break;
        }
        let entries = match dir.read_entries() {
            Ok(entries) => entries,
            Err(err) => {
                record_safe_read_error(&mut summary, err);
                continue;
            }
        };

        let mut subdirs = Vec::new();
        for (name, kind) in entries {
            if control.is_cancelled() {
                summary.cancelled = true;
                break;
            }
            if summary.matches.len() >= request.max_results {
                summary.truncated = true;
                break;
            }
            let child_path = dir_path.join(&name);
            match kind {
                DirEntryKind::Symlink => {
                    summary.files_skipped_symlink += 1;
                }
                DirEntryKind::Special => {
                    summary.files_skipped_special += 1;
                }
                DirEntryKind::Dir => {
                    if !request.recursive {
                        continue;
                    }
                    if is_excluded(&child_path, &request.exclude_patterns) {
                        continue;
                    }
                    // Phase 8-6-NAS-FREEZE: never enter a share mounted below the root.
                    if momiji_storage::is_under_any(&child_path, &net_below) {
                        summary.io_errors += 1;
                        continue;
                    }
                    match dir.open_subdir(&name) {
                        Ok(sub) => subdirs.push((child_path, sub)),
                        Err(err) => record_safe_read_error(&mut summary, err),
                    }
                }
                DirEntryKind::File => {
                    if is_excluded(&child_path, &request.exclude_patterns) {
                        continue;
                    }
                    if !include_globs.is_empty() && !matches_any_glob(&child_path, &include_globs) {
                        continue;
                    }
                    match dir.read_file_limited(&name, request.max_file_bytes) {
                        Ok((bytes, modified)) => {
                            scan_bytes(
                                &child_path,
                                bytes,
                                modified,
                                &query,
                                request,
                                control,
                                &mut summary,
                            )?;
                            if summary.cancelled || summary.truncated {
                                break;
                            }
                        }
                        Err(SafeReadError::TooLarge) if request.stream_large_files => {
                            scan_large_file_streaming(&child_path, request, control, &mut summary);
                            if summary.cancelled || summary.truncated {
                                break;
                            }
                        }
                        Err(err) => record_safe_read_error(&mut summary, err),
                    }
                }
            }
        }
        if summary.cancelled || summary.truncated {
            break;
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }
    Ok(summary)
}

fn looks_binary(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return false;
    }
    let sample = &bytes[..bytes.len().min(8192)];
    sample.contains(&0)
}

fn is_excluded(path: &Path, excludes: &[String]) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    excludes.iter().any(|pat| wildcard_match(pat, name))
}

fn matches_any_glob(path: &Path, globs: &[&str]) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    globs.iter().any(|pat| wildcard_match(pat, name))
}

/// Simple `*` and `?` filename wildcard matcher. On Windows it ignores case, as file names do.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let chars = |s: &str| -> Vec<char> {
        if cfg!(windows) {
            s.chars().flat_map(char::to_lowercase).collect()
        } else {
            s.chars().collect()
        }
    };
    let (p, t) = (chars(pattern), chars(text));
    let (mut pi, mut ti) = (0, 0);
    let mut star = None;
    let mut match_ti = 0;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn a_file_filter_follows_the_case_rule_of_the_system() {
        assert!(wildcard_match("*.txt", "a.txt"));
        assert_eq!(wildcard_match("*.txt", "README.TXT"), cfg!(windows));
        assert!(!wildcard_match("*.txt", "a.md"));
    }

    /// Another program holds the file so that nobody else can read it.
    #[cfg(windows)]
    #[test]
    fn a_file_in_use_is_counted_as_not_searched() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("momiji-grep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("free.txt"), "needle").unwrap();
        std::fs::write(dir.join("held.txt"), "needle").unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join("held.txt"))
            .unwrap();
        let request = GrepRequest::new(dir.clone(), "needle".to_owned(), Default::default());
        let summary = run_grep(&request, &GrepControl::default()).unwrap();
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((summary.matches.len(), summary.not_searched()), (1, 1));
    }
}
