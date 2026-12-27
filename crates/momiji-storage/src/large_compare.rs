// SPDX-License-Identifier: Apache-2.0

//! Bounded, read-only comparison of raw file bytes. Reports the first differing
//! byte; text normalization and edit hunks belong to the editable comparison.

use crate::os_meta::{self, OsMetadata as Metadata};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use crate::folder_compare::FolderMemoryBudget;
use crate::{FileIdentity, SafeDir, SafeReadError};

const CHUNK_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LargeComparison {
    Identical,
    Different { first_byte: u64 },
    Cancelled,
}

/// Common observation of one comparison source. It is captured once at the
/// moment a file is opened for preview or scanning and reused for every later
/// generation check, so a preview and a compare worker can prove they observed
/// the same object. `ctime` is zero on platforms where it is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileObservation {
    pub identity: FileIdentity,
    pub nlink: u64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}

impl FileObservation {
    pub fn from_metadata(meta: &Metadata) -> Self {
        let (nlink, ctime, ctime_nsec) = (meta.nlink(), meta.ctime(), meta.ctime_nsec());
        Self {
            identity: FileIdentity::from_metadata(meta),
            nlink,
            ctime,
            ctime_nsec,
        }
    }

    /// Comparison sources must stay single-link regular files.
    pub fn is_safe_regular_file(&self) -> bool {
        self.nlink == 1
    }
}

/// Result of a scan bound to the observation used for both source files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedComparison {
    pub outcome: LargeComparison,
    pub left: FileObservation,
    pub right: FileObservation,
}

#[derive(Debug)]
pub enum LargeCompareError {
    Io(io::Error),
    Open(SafeReadError),
    Changed,
    Budget,
}

impl std::fmt::Display for LargeCompareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "cannot read comparison file: {err}"),
            Self::Open(err) => write!(f, "cannot safely open comparison file: {err}"),
            Self::Changed => f.write_str("comparison file changed during the scan"),
            Self::Budget => f.write_str("comparison memory budget exceeded"),
        }
    }
}

impl std::error::Error for LargeCompareError {}

impl From<io::Error> for LargeCompareError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SafeReadError> for LargeCompareError {
    fn from(err: SafeReadError) -> Self {
        Self::Open(err)
    }
}

struct ObservedFile<'a> {
    path: &'a Path,
    file: File,
    baseline: Metadata,
    observation: FileObservation,
}

impl<'a> ObservedFile<'a> {
    fn open(path: &'a Path, expected: Option<FileObservation>) -> Result<Self, LargeCompareError> {
        let file = open_comparison_file(path)?;
        let baseline = os_meta::file_metadata(&file)?;
        let observation = FileObservation::from_metadata(&baseline);
        if let Some(expected) = expected
            && (expected != observation || !observation.is_safe_regular_file())
        {
            // The preview (or the previous generation) observed a different
            // object. Never let a scan verdict describe bytes we did not bind.
            return Err(LargeCompareError::Changed);
        }
        let observed = Self {
            path,
            file,
            baseline,
            observation,
        };
        observed.revalidate()?;
        Ok(observed)
    }

    fn revalidate(&self) -> Result<(), LargeCompareError> {
        let fd = os_meta::file_metadata(&self.file)?;
        let named = os_meta::symlink_metadata(self.path).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => LargeCompareError::Changed,
            _ => err.into(),
        })?;
        if same_observation(&self.baseline, &fd) && same_observation(&self.baseline, &named) {
            Ok(())
        } else {
            Err(LargeCompareError::Changed)
        }
    }
}

pub(crate) fn open_comparison_file(path: &Path) -> Result<File, LargeCompareError> {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    crate::mount::refuse_known_network(path)?;
    let absolute = std::path::absolute(path)?;
    let parent = absolute.parent().ok_or(LargeCompareError::Changed)?;
    let name = absolute.file_name().ok_or(LargeCompareError::Changed)?;
    let dir = SafeDir::open_root(parent).map_err(read_error_to_comparison)?;
    let (file, meta) = dir
        .open_file_nofollow(name)
        .map_err(read_error_to_comparison)?;
    if meta.nlink > 1 {
        return Err(LargeCompareError::Changed);
    }
    Ok(file)
}

fn read_error_to_comparison(err: SafeReadError) -> LargeCompareError {
    match &err {
        SafeReadError::Symlink | SafeReadError::SpecialFile => LargeCompareError::Changed,
        SafeReadError::Io(io_err)
            if matches!(
                io_err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            LargeCompareError::Changed
        }
        _ => LargeCompareError::Open(err),
    }
}

pub(crate) fn same_observation(before: &Metadata, after: &Metadata) -> bool {
    if !after.is_file() || FileIdentity::from_metadata(before) != FileIdentity::from_metadata(after)
    {
        return false;
    }
    after.nlink() == 1
        && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec())
}

/// Re-observes `path` using the same safe, no-follow open as comparison scans.
/// The descriptor and the current path entry must describe one single-link
/// regular file. Used to invalidate a finished verdict after external changes.
pub fn observe_file(path: &Path) -> Result<FileObservation, LargeCompareError> {
    let absolute = std::path::absolute(path)?;
    let file = open_comparison_file(path)?;
    let fd = FileObservation::from_metadata(&os_meta::file_metadata(&file)?);
    let named_meta = os_meta::symlink_metadata(&absolute).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => LargeCompareError::Changed,
        _ => err.into(),
    })?;
    let named = FileObservation::from_metadata(&named_meta);
    if fd != named || !fd.is_safe_regular_file() {
        return Err(LargeCompareError::Changed);
    }
    Ok(fd)
}

/// Compares bytes in fixed-size chunks under the shared reserve-before-allocate
/// contract, binding both files to the observations captured when their previews
/// were loaded. Progress counts the common prefix verified so far, against the
/// shorter input. A cancelled scan has no equality or difference verdict.
pub fn compare_large_files_observed(
    left_path: &Path,
    right_path: &Path,
    expected: [Option<FileObservation>; 2],
    budget: &dyn FolderMemoryBudget,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64),
) -> Result<ObservedComparison, LargeCompareError> {
    let mut left = ObservedFile::open(left_path, expected[0])?;
    let mut right = ObservedFile::open(right_path, expected[1])?;
    let left_observation = left.observation;
    let right_observation = right.observation;
    if cancel.load(Ordering::Relaxed) {
        return Ok(ObservedComparison {
            outcome: LargeComparison::Cancelled,
            left: left_observation,
            right: right_observation,
        });
    }
    let lengths = (left.baseline.len(), right.baseline.len());
    let common_len = lengths.0.min(lengths.1);
    let _scratch = budget
        .try_reserve(2 * CHUNK_BYTES)
        .ok_or(LargeCompareError::Budget)?;
    let mut lb = vec![0; CHUNK_BYTES];
    let mut rb = vec![0; CHUNK_BYTES];

    let mut offset = 0;
    progress(0, common_len);
    let outcome = loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(ObservedComparison {
                outcome: LargeComparison::Cancelled,
                left: left_observation,
                right: right_observation,
            });
        }
        if offset == common_len {
            break if lengths.0 == lengths.1 {
                LargeComparison::Identical
            } else {
                LargeComparison::Different { first_byte: offset }
            };
        }
        let amount = (common_len - offset).min(CHUNK_BYTES as u64) as usize;
        for (file, buf) in [(&mut left.file, &mut lb), (&mut right.file, &mut rb)] {
            file.read_exact(&mut buf[..amount]).map_err(|err| {
                if err.kind() == io::ErrorKind::UnexpectedEof {
                    LargeCompareError::Changed
                } else {
                    err.into()
                }
            })?;
        }
        if lb[..amount] != rb[..amount] {
            let index = lb[..amount]
                .iter()
                .zip(&rb[..amount])
                .position(|(l, r)| l != r)
                .expect("the buffer comparison established a mismatch");
            break LargeComparison::Different {
                first_byte: offset + index as u64,
            };
        }
        offset += amount as u64;
        progress(offset, common_len);
    };
    left.revalidate()?;
    right.revalidate()?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(ObservedComparison {
            outcome: LargeComparison::Cancelled,
            left: left_observation,
            right: right_observation,
        });
    }
    Ok(ObservedComparison {
        outcome,
        left: left_observation,
        right: right_observation,
    })
}

/// Compatibility wrapper that scans without a bound preview observation.
pub fn compare_large_files(
    left_path: &Path,
    right_path: &Path,
    budget: &dyn FolderMemoryBudget,
    cancel: &AtomicBool,
    progress: impl FnMut(u64, u64),
) -> Result<LargeComparison, LargeCompareError> {
    compare_large_files_observed(
        left_path,
        right_path,
        [None, None],
        budget,
        cancel,
        progress,
    )
    .map(|observed| observed.outcome)
}
