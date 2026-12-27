// SPDX-License-Identifier: Apache-2.0

//! Provider-neutral sync-folder support for Additional Phase 8-2.
//!
//! This module deliberately contains no cloud API, no network client and no
//! background executor. It provides the safety checks, state vocabulary and
//! bounded conflict-candidate scan that the app layer uses.

use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Maximum number of configured sync roots.
pub const MAX_SYNC_ROOTS: usize = 8;
/// Maximum UTF-8 bytes for a configured sync-root path.
pub const MAX_SYNC_PATH_BYTES: usize = 4096;
/// Maximum entries examined by one explicit conflict-candidate scan.
pub const MAX_CONFLICT_SCAN_ENTRIES: usize = 256;
/// Maximum conflict candidates returned by one explicit scan.
pub const MAX_CONFLICT_CANDIDATES: usize = 32;

/// User-facing service label. This is descriptive only: Momiji never infers
/// the provider from a folder name or path.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SyncService {
    #[default]
    Other,
    GoogleDrive,
    ICloudDrive,
    OneDrive,
    Dropbox,
    Nextcloud,
}

impl SyncService {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Other => "other",
            Self::GoogleDrive => "google-drive",
            Self::ICloudDrive => "icloud-drive",
            Self::OneDrive => "onedrive",
            Self::Dropbox => "dropbox",
            Self::Nextcloud => "nextcloud",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "google-drive" => Self::GoogleDrive,
            "icloud-drive" => Self::ICloudDrive,
            "onedrive" => Self::OneDrive,
            "dropbox" => Self::Dropbox,
            "nextcloud" => Self::Nextcloud,
            _ => Self::Other,
        }
    }

    pub const fn label(self, japanese: bool) -> &'static str {
        match (self, japanese) {
            (Self::Other, true) => "その他",
            (Self::Other, false) => "Other",
            (Self::GoogleDrive, _) => "Google Drive",
            (Self::ICloudDrive, true) => "iCloud Drive",
            (Self::ICloudDrive, false) => "iCloud Drive",
            (Self::OneDrive, _) => "OneDrive",
            (Self::Dropbox, _) => "Dropbox",
            (Self::Nextcloud, _) => "Nextcloud",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Other => Self::GoogleDrive,
            Self::GoogleDrive => Self::ICloudDrive,
            Self::ICloudDrive => Self::OneDrive,
            Self::OneDrive => Self::Dropbox,
            Self::Dropbox => Self::Nextcloud,
            Self::Nextcloud => Self::Other,
        }
    }
}

/// Stable directory identity captured at registration/recheck time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyncDirIdentity {
    pub device: u64,
    pub inode: u64,
}

impl SyncDirIdentity {
    pub const fn is_known(self) -> bool {
        self.device != 0 || self.inode != 0
    }
}

/// One configured sync root. The path stored here is the user-visible path;
/// `canonical` is the validated real path used for containment checks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncRoot {
    pub path: PathBuf,
    pub canonical: PathBuf,
    pub display_name: String,
    pub service: SyncService,
    pub enabled: bool,
    pub identity: SyncDirIdentity,
}

impl SyncRoot {
    /// Component-based containment check. This never uses string prefix
    /// matching, so `/sync/foo2` is not inside `/sync/foo`.
    pub fn contains(&self, path: &Path) -> bool {
        if !path.is_absolute() {
            return false;
        }
        path.starts_with(&self.canonical) || path.starts_with(&self.path)
    }

    pub fn label(&self) -> String {
        if self.display_name.is_empty() {
            self.canonical
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("sync")
                .to_owned()
        } else {
            self.display_name.clone()
        }
    }
}

/// Result of validating a candidate sync root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedSyncRoot {
    pub path: PathBuf,
    pub canonical: PathBuf,
    pub identity: SyncDirIdentity,
}

/// Why a sync root was refused or became unavailable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SyncRootError {
    Empty,
    NotAbsolute,
    TooLong,
    Missing,
    NotDirectory,
    SymlinkRoot,
    UnsafePrivateOverlap { protected: PathBuf },
    OverlapsExistingRoot { existing: PathBuf },
    DuplicateRoot,
    Replaced,
    TimedOut,
    PermissionDenied,
    Io(String),
}

impl SyncRootError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::NotAbsolute => "not-absolute",
            Self::TooLong => "too-long",
            Self::Missing => "missing",
            Self::NotDirectory => "not-directory",
            Self::SymlinkRoot => "symlink-root",
            Self::UnsafePrivateOverlap { .. } => "private-overlap",
            Self::OverlapsExistingRoot { .. } => "root-overlap",
            Self::DuplicateRoot => "duplicate",
            Self::Replaced => "replaced",
            Self::TimedOut => "timed-out",
            Self::PermissionDenied => "permission-denied",
            Self::Io(_) => "io",
        }
    }

    pub fn message(&self, japanese: bool) -> String {
        match self {
            Self::Empty => {
                if japanese {
                    "同期ルートが空です".into()
                } else {
                    "Empty sync root".into()
                }
            }
            Self::NotAbsolute => {
                if japanese {
                    "絶対パスを指定してください".into()
                } else {
                    "An absolute path is required".into()
                }
            }
            Self::TooLong => {
                if japanese {
                    "パスが長すぎます".into()
                } else {
                    "Path is too long".into()
                }
            }
            Self::Missing => {
                if japanese {
                    "フォルダが見つかりません".into()
                } else {
                    "Folder not found".into()
                }
            }
            Self::NotDirectory => {
                if japanese {
                    "フォルダではありません".into()
                } else {
                    "Not a folder".into()
                }
            }
            Self::SymlinkRoot => {
                if japanese {
                    "シンボリックリンクのルートは登録できません".into()
                } else {
                    "A symlink cannot be used as a sync root".into()
                }
            }
            Self::UnsafePrivateOverlap { protected } => {
                if japanese {
                    format!(
                        "私有データ領域（{}）と重複するため登録できません",
                        protected.display()
                    )
                } else {
                    format!("Refused: overlaps private data ({})", protected.display())
                }
            }
            Self::OverlapsExistingRoot { existing } => {
                if japanese {
                    format!(
                        "既存の同期ルート（{}）と重複または入れ子です",
                        existing.display()
                    )
                } else {
                    format!("Overlaps existing sync root ({})", existing.display())
                }
            }
            Self::DuplicateRoot => {
                if japanese {
                    "同じ同期ルートが既に登録されています".into()
                } else {
                    "Sync root already registered".into()
                }
            }
            Self::Replaced => {
                if japanese {
                    "同期ルートが置換された可能性があります。再確認してください".into()
                } else {
                    "Sync root may have been replaced; recheck required".into()
                }
            }
            Self::TimedOut => {
                if japanese {
                    "同期確認が期限を超えました。再確認してください".into()
                } else {
                    "Sync check timed out; check again".into()
                }
            }
            Self::PermissionDenied => {
                if japanese {
                    "アクセス権がありません".into()
                } else {
                    "Permission denied".into()
                }
            }
            Self::Io(message) => message.clone(),
        }
    }
}

impl fmt::Display for SyncRootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message(false).as_str())
    }
}

fn metadata_identity(meta: &crate::os_meta::OsMetadata) -> SyncDirIdentity {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    SyncDirIdentity {
        device: meta.dev(),
        inode: meta.ino(),
    }
}

fn normalize_absolute(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => out.push(component.as_os_str()),
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
        }
    }
    Some(out)
}

fn canonical_or_lexical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| normalize_absolute(path).unwrap_or_else(|| path.to_path_buf()))
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Conservative upper bound for the usable size of one heap allocation of
/// `len` requested bytes on the supported macOS allocator.
///
/// macOS returns memory in page-granular blocks for these sizes (even a
/// 1000-byte request is reported as 4096 bytes by `malloc_size`), so rounding
/// the request up to 16 KiB is a justified upper bound. It is a reservation
/// bound, not an estimate of the request size.
pub const fn allocation_upper_bound(len: usize) -> usize {
    if len == 0 {
        0
    } else if len <= 16 * 1024 {
        len.saturating_add(len / 4).saturating_add(64)
    } else {
        let page = 16 * 1024;
        len.saturating_add(page - 1) / page * page + page
    }
}

/// Upper bound for one contiguous vector buffer. The allocator may serve a
/// small vector buffer from a larger zone quantum (observed up to 4x), so the
/// page-rounded request is multiplied for small buffers.
pub const fn allocation_upper_bound_vec(bytes: usize) -> usize {
    if bytes == 0 {
        0
    } else {
        let page = 16 * 1024;
        let rounded = bytes.saturating_add(page - 1) / page * page;
        if bytes <= 64 * 1024 {
            rounded.saturating_mul(4)
        } else {
            rounded.saturating_add(2 * page)
        }
    }
}

/// Bytes held by the heap block at `ptr`, which was requested with `requested` bytes.
///
/// macOS measures the block. Elsewhere there is no safe way to ask the allocator about an
/// arbitrary pointer (`HeapSize` is undefined for one that is not the start of a block), so the
/// request is counted, rounded up to the 16-byte grain. It is never 0 for a real allocation: a 0 here would switch every memory budget off.
#[cfg(target_os = "macos")]
fn usable_size(ptr: *const u8, _requested: usize) -> usize {
    if ptr.is_null() {
        0
    } else {
        unsafe { libc::malloc_size(ptr.cast()) }
    }
}

#[cfg(not(target_os = "macos"))]
fn usable_size(_ptr: *const u8, requested: usize) -> usize {
    if requested == 0 {
        0
    } else {
        requested.div_ceil(16).saturating_mul(16)
    }
}

/// Actual heap bytes retained by a string buffer (0 for empty). Takes the `String`, not a
/// `str`: the capacity is what is held.
#[allow(clippy::ptr_arg)]
pub fn allocated_size_str(value: &String) -> usize {
    if value.is_empty() {
        0
    } else {
        usable_size(value.as_ptr(), value.capacity())
    }
}

/// Actual heap bytes retained by a path buffer (0 for empty).
#[allow(clippy::ptr_arg)]
pub fn allocated_size_path(value: &PathBuf) -> usize {
    if value.as_os_str().is_empty() {
        0
    } else {
        usable_size(
            value.as_os_str().as_encoded_bytes().as_ptr(),
            value.capacity(),
        )
    }
}

/// Actual heap bytes retained by a vector buffer (0 for empty).
pub fn allocated_size_vec<T>(value: &Vec<T>) -> usize {
    let requested = value.capacity().saturating_mul(std::mem::size_of::<T>());
    if requested == 0 {
        0
    } else {
        usable_size(value.as_ptr().cast(), requested)
    }
}

/// Returns the protected path overlapping `canonical`, if any. The document
/// path must already be canonicalized.
pub fn protected_overlap(canonical: &Path, protected: &[PathBuf]) -> Option<PathBuf> {
    protected.iter().find_map(|path| {
        let path = canonical_or_lexical(path);
        overlaps(canonical, &path).then_some(path)
    })
}

/// Validates a candidate root against private paths and existing roots.
/// Canonicalization resolves parent symlinks; the final component itself must
/// not be a symlink. This function does filesystem metadata I/O and must be
/// called from the app's background executor, never the GUI thread.
pub fn validate_sync_root(
    candidate: &Path,
    protected_paths: &[PathBuf],
    existing: &[SyncRoot],
) -> Result<ValidatedSyncRoot, SyncRootError> {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    if crate::mount::known_network_mount(candidate).is_some() {
        return Err(SyncRootError::Io(
            "network location (not supported)".to_owned(),
        ));
    }
    if candidate.as_os_str().is_empty() {
        return Err(SyncRootError::Empty);
    }
    if candidate.as_os_str().len() > MAX_SYNC_PATH_BYTES {
        return Err(SyncRootError::TooLong);
    }
    if !candidate.is_absolute() {
        return Err(SyncRootError::NotAbsolute);
    }
    let symlink_meta =
        std::fs::symlink_metadata(candidate).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => SyncRootError::Missing,
            std::io::ErrorKind::PermissionDenied => SyncRootError::PermissionDenied,
            _ => SyncRootError::Io(error.to_string()),
        })?;
    if symlink_meta.file_type().is_symlink() {
        return Err(SyncRootError::SymlinkRoot);
    }
    if !symlink_meta.is_dir() {
        return Err(SyncRootError::NotDirectory);
    }
    let canonical = std::fs::canonicalize(candidate).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => SyncRootError::Missing,
        std::io::ErrorKind::PermissionDenied => SyncRootError::PermissionDenied,
        _ => SyncRootError::Io(error.to_string()),
    })?;
    if canonical.as_os_str().len() > MAX_SYNC_PATH_BYTES {
        return Err(SyncRootError::TooLong);
    }
    let meta = crate::os_meta::metadata(&canonical).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => SyncRootError::Missing,
        std::io::ErrorKind::PermissionDenied => SyncRootError::PermissionDenied,
        _ => SyncRootError::Io(error.to_string()),
    })?;
    if !meta.is_dir() {
        return Err(SyncRootError::NotDirectory);
    }

    for protected in protected_paths {
        let protected = canonical_or_lexical(protected);
        if overlaps(&canonical, &protected) {
            return Err(SyncRootError::UnsafePrivateOverlap { protected });
        }
    }

    for root in existing {
        let same_identity = root.identity.is_known() && metadata_identity(&meta) == root.identity;
        if canonical == root.canonical
            || same_identity
            || canonical == canonical_or_lexical(&root.path)
        {
            return Err(SyncRootError::DuplicateRoot);
        }
        if overlaps(&canonical, &root.canonical)
            || overlaps(&canonical, &canonical_or_lexical(&root.path))
        {
            return Err(SyncRootError::OverlapsExistingRoot {
                existing: root.canonical.clone(),
            });
        }
    }

    Ok(ValidatedSyncRoot {
        path: candidate.to_path_buf(),
        canonical,
        identity: metadata_identity(&meta),
    })
}

/// Revalidates an already-registered root, including replacement detection.
pub fn revalidate_sync_root(
    root: &SyncRoot,
    protected_paths: &[PathBuf],
    others: &[SyncRoot],
) -> Result<ValidatedSyncRoot, SyncRootError> {
    let validated = validate_sync_root(&root.path, protected_paths, others)?;
    if root.identity.is_known() && validated.identity != root.identity {
        return Err(SyncRootError::Replaced);
    }
    Ok(validated)
}

/// Resolves the real path used for sync membership checks. Existing files
/// (including a symlink) are canonicalized. A not-yet-created Save As target
/// is resolved from its nearest existing ancestor and the remaining normal
/// components. `..` in the unresolved suffix and resolution failures are
/// fail-closed.
pub fn resolve_document_path(path: &Path) -> Result<PathBuf, SyncRootError> {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    if crate::mount::known_network_mount(path).is_some() {
        return Err(SyncRootError::Io(
            "network location (not supported)".to_owned(),
        ));
    }
    if path.as_os_str().is_empty() {
        return Err(SyncRootError::Empty);
    }
    if !path.is_absolute() {
        return Err(SyncRootError::NotAbsolute);
    }
    if path.as_os_str().len() > MAX_SYNC_PATH_BYTES {
        return Err(SyncRootError::TooLong);
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => std::fs::canonicalize(path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => SyncRootError::Missing,
            std::io::ErrorKind::PermissionDenied => SyncRootError::PermissionDenied,
            _ => SyncRootError::Io(error.to_string()),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            resolve_missing_from_ancestor(path)
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(SyncRootError::PermissionDenied)
        }
        Err(error) => Err(SyncRootError::Io(error.to_string())),
    }
}

#[cfg(unix)]
fn resolve_missing_from_ancestor(path: &Path) -> Result<PathBuf, SyncRootError> {
    use std::os::unix::ffi::OsStrExt;

    const MAX_COMPONENTS: usize = MAX_SYNC_PATH_BYTES / 2 + 1;
    let original = path.as_os_str().as_bytes();
    let mut missing: Vec<(usize, usize)> = Vec::with_capacity(MAX_COMPONENTS);
    let mut cursor = path;
    loop {
        match std::fs::symlink_metadata(cursor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cursor.file_name() else {
                    return Err(SyncRootError::Missing);
                };
                let name_bytes = name.as_bytes();
                if name_bytes == b"." || name_bytes == b".." {
                    return Err(SyncRootError::Io("unresolved path contains . or ..".into()));
                }
                let start = original.len().saturating_sub(name_bytes.len());
                missing.push((start, start + name_bytes.len()));
                let Some(parent) = cursor.parent() else {
                    return Err(SyncRootError::Missing);
                };
                cursor = parent;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(SyncRootError::PermissionDenied);
            }
            Err(error) => return Err(SyncRootError::Io(error.to_string())),
        }
    }
    let canonical = std::fs::canonicalize(cursor).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => SyncRootError::Missing,
        std::io::ErrorKind::PermissionDenied => SyncRootError::PermissionDenied,
        _ => SyncRootError::Io(error.to_string()),
    })?;
    let mut resolved = PathBuf::with_capacity(MAX_SYNC_PATH_BYTES + 2);
    resolved.push(canonical);
    for (start, end) in missing.into_iter().rev() {
        resolved.push(Path::new(std::ffi::OsStr::from_bytes(
            &original[start..end],
        )));
    }
    Ok(resolved)
}

#[cfg(not(unix))]
fn resolve_missing_from_ancestor(path: &Path) -> Result<PathBuf, SyncRootError> {
    let mut suffix = Vec::new();
    let mut cursor = path;
    loop {
        match std::fs::symlink_metadata(cursor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cursor.file_name() else {
                    return Err(SyncRootError::Missing);
                };
                suffix.push(name.to_os_string());
                let Some(parent) = cursor.parent() else {
                    return Err(SyncRootError::Missing);
                };
                cursor = parent;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(SyncRootError::PermissionDenied);
            }
            Err(error) => return Err(SyncRootError::Io(error.to_string())),
        }
    }
    let mut resolved = std::fs::canonicalize(cursor).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => SyncRootError::Missing,
        std::io::ErrorKind::PermissionDenied => SyncRootError::PermissionDenied,
        _ => SyncRootError::Io(error.to_string()),
    })?;
    for component in suffix.into_iter().rev() {
        let name = Path::new(&component);
        if name
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(SyncRootError::Io("unresolved path contains . or ..".into()));
        }
        resolved.push(name);
    }
    Ok(resolved)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConflictScanOutcome {
    pub candidates: Vec<PathBuf>,
    pub truncated: bool,
}

/// Returns conflict-copy candidates in one directory. This is an explicit,
/// bounded helper: it does not recurse, read file content, or materialize
/// online-only files. `truncated` means the scan or candidate cap was reached;
/// an empty candidate list with `truncated=true` does not prove there are none.
/// Resolved real path and optional owning root identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DocumentResolution {
    pub canonical: PathBuf,
    pub root: Option<(u64, SyncDirIdentity)>,
}

/// Revalidates the identity and private-region safety of a registered root
/// without re-checking other roots. Used by document-membership resolution
/// where duplicate/nesting was already enforced at registration.
pub fn revalidate_root_identity(
    root: &SyncRoot,
    protected: &[PathBuf],
) -> Result<ValidatedSyncRoot, SyncRootError> {
    if root.path.as_os_str().len() > MAX_SYNC_PATH_BYTES || !root.path.is_absolute() {
        return Err(SyncRootError::TooLong);
    }
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    if crate::mount::known_network_mount(&root.path).is_some() {
        return Err(SyncRootError::Io(
            "network location (not supported)".to_owned(),
        ));
    }
    let symlink_meta =
        std::fs::symlink_metadata(&root.path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => SyncRootError::Missing,
            std::io::ErrorKind::PermissionDenied => SyncRootError::PermissionDenied,
            _ => SyncRootError::Io(error.to_string()),
        })?;
    if symlink_meta.file_type().is_symlink() || !symlink_meta.is_dir() {
        return Err(SyncRootError::Replaced);
    }
    let canonical = std::fs::canonicalize(&root.path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => SyncRootError::Missing,
        std::io::ErrorKind::PermissionDenied => SyncRootError::PermissionDenied,
        _ => SyncRootError::Io(error.to_string()),
    })?;
    let meta = crate::os_meta::metadata(&canonical).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => SyncRootError::Missing,
        std::io::ErrorKind::PermissionDenied => SyncRootError::PermissionDenied,
        _ => SyncRootError::Io(error.to_string()),
    })?;
    if !meta.is_dir() {
        return Err(SyncRootError::NotDirectory);
    }
    let identity = metadata_identity(&meta);
    if root.identity.is_known() && identity != root.identity {
        return Err(SyncRootError::Replaced);
    }
    if let Some(protected) = protected_overlap(&canonical, protected) {
        return Err(SyncRootError::UnsafePrivateOverlap { protected });
    }
    Ok(ValidatedSyncRoot {
        path: root.path.clone(),
        canonical,
        identity,
    })
}

/// Resolves a document and verifies current root identity, replacement and
/// private-region separation in one background step. A validation failure for
/// a root whose registered tree contains the document is fail-closed and is
/// not downgraded to "not managed".
pub fn resolve_document_membership(
    path: &Path,
    roots: &[(u64, SyncRoot)],
    protected: &[PathBuf],
) -> Result<DocumentResolution, SyncRootError> {
    let canonical = resolve_document_path(path)?;
    if let Some(protected) = protected_overlap(&canonical, protected) {
        return Err(SyncRootError::UnsafePrivateOverlap { protected });
    }
    let mut best: Option<(usize, u64, SyncDirIdentity)> = None;
    for (id, root) in roots.iter().filter(|(_, root)| root.enabled) {
        let registered_match =
            canonical.starts_with(&root.canonical) || canonical.starts_with(&root.path);
        match revalidate_root_identity(root, protected) {
            Ok(validated) => {
                if canonical.starts_with(&validated.canonical) {
                    let length = validated.canonical.as_os_str().len();
                    if best
                        .as_ref()
                        .is_none_or(|(existing, _, _)| length > *existing)
                    {
                        best = Some((length, *id, validated.identity));
                    }
                }
            }
            Err(error) => {
                if registered_match {
                    return Err(error);
                }
            }
        }
    }
    Ok(DocumentResolution {
        canonical,
        root: best.map(|(_, root_id, identity)| (root_id, identity)),
    })
}

pub fn scan_conflict_candidates(
    directory: &Path,
    base_name: &str,
    max: usize,
) -> std::io::Result<ConflictScanOutcome> {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    crate::mount::refuse_known_network(directory)?;
    let max = max.min(MAX_CONFLICT_CANDIDATES);
    let Some(stem) = Path::new(base_name).file_stem().and_then(|s| s.to_str()) else {
        return Ok(ConflictScanOutcome {
            candidates: Vec::new(),
            truncated: false,
        });
    };
    if stem.is_empty() || max == 0 {
        return Ok(ConflictScanOutcome {
            candidates: Vec::with_capacity(max),
            truncated: false,
        });
    }
    let mut out = Vec::with_capacity(max);
    let mut scanned = 0usize;
    let mut truncated = false;
    let entries = std::fs::read_dir(directory)?;
    for entry in entries {
        if scanned >= MAX_CONFLICT_SCAN_ENTRIES {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        scanned += 1;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == base_name {
            continue;
        }
        let Some(candidate_stem) = Path::new(name).file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let marker = contains_ascii_ci(name.as_bytes(), b"conflicted copy")
            || contains_ascii_ci(name.as_bytes(), b"conflict")
            || name
                .as_bytes()
                .windows("競合".len())
                .any(|w| w == "競合".as_bytes())
            || name
                .as_bytes()
                .windows("のコピー".len())
                .any(|w| w == "のコピー".as_bytes());
        if marker && same_stem(candidate_stem, stem) {
            if out.len() < max {
                let mut candidate = PathBuf::with_capacity(MAX_SYNC_PATH_BYTES + 2);
                candidate.push(entry.path());
                out.push(candidate);
            } else {
                truncated = true;
            }
        }
    }
    out.sort();
    Ok(ConflictScanOutcome {
        candidates: out,
        truncated,
    })
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

fn same_stem(candidate: &str, stem: &str) -> bool {
    let candidate = candidate.as_bytes();
    let stem = stem.as_bytes();
    candidate.eq_ignore_ascii_case(stem)
        || (candidate.len() > stem.len()
            && candidate[..stem.len()].eq_ignore_ascii_case(stem)
            && candidate[stem.len()] == b' ')
}

/// Returns conflict-copy candidates in one directory. This is an explicit,
/// bounded helper: it does not recurse, read file content, or materialize
/// online-only files. Callers must present candidates as auxiliary hints only.
pub fn conflict_candidates(
    directory: &Path,
    base_name: &str,
    max: usize,
) -> std::io::Result<Vec<PathBuf>> {
    Ok(scan_conflict_candidates(directory, base_name, max)?.candidates)
}

/// UI-facing, provider-neutral state for a document in a sync root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyncDisplayState {
    NotManaged,
    ManagedLocalSaved,
    ManagedDirty,
    ManagedSaveUncertain,
    ExternalModified,
    ConflictCandidate,
    RootUnavailable,
    FileUnavailable,
    Loading,
    RootChecking,
}

impl SyncDisplayState {
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotManaged => "not-managed",
            Self::ManagedLocalSaved => "local-saved-sync-unknown",
            Self::ManagedDirty => "dirty-sync-unknown",
            Self::ManagedSaveUncertain => "save-uncertain",
            Self::ExternalModified => "external-modified",
            Self::ConflictCandidate => "conflict-candidate",
            Self::RootUnavailable => "root-unavailable",
            Self::FileUnavailable => "file-unavailable",
            Self::Loading => "loading",
            Self::RootChecking => "root-checking",
        }
    }

    pub const fn label(self, japanese: bool) -> &'static str {
        match (self, japanese) {
            (Self::NotManaged, _) => "",
            (Self::ManagedLocalSaved, true) => "同期: ローカル保存済み／クラウド不明",
            (Self::ManagedLocalSaved, false) => "Sync: local saved / cloud unknown",
            (Self::ManagedDirty, true) => "同期: 未保存／クラウド不明",
            (Self::ManagedDirty, false) => "Sync: unsaved / cloud unknown",
            (Self::ManagedSaveUncertain, true) => "同期: 保存結果不確定",
            (Self::ManagedSaveUncertain, false) => "Sync: save outcome uncertain",
            (Self::ExternalModified, true) => "同期: 外部変更あり",
            (Self::ExternalModified, false) => "Sync: external change",
            (Self::ConflictCandidate, true) => "同期: 競合候補あり",
            (Self::ConflictCandidate, false) => "Sync: conflict candidate",
            (Self::RootUnavailable, true) => "同期: ルート利用不能",
            (Self::RootUnavailable, false) => "Sync: root unavailable",
            (Self::FileUnavailable, true) => "同期: ファイル利用不能",
            (Self::FileUnavailable, false) => "Sync: file unavailable",
            (Self::Loading, true) => "同期: 読み込み中",
            (Self::Loading, false) => "Sync: loading",
            (Self::RootChecking, true) => "同期: ルート確認中",
            (Self::RootChecking, false) => "Sync: checking root",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "momiji-sync-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn component_prefix_is_not_containment() {
        let base = temp_dir("prefix");
        let root = base.join("sync");
        let sibling = base.join("sync2");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let validated = validate_sync_root(&root, &[], &[]).unwrap();
        let configured = SyncRoot {
            path: root,
            canonical: validated.canonical,
            display_name: "s".into(),
            service: SyncService::Other,
            enabled: true,
            identity: validated.identity,
        };
        assert!(configured.contains(&base.join("sync/a.txt")));
        assert!(!configured.contains(&sibling.join("a.txt")));
    }

    #[test]
    fn private_overlap_is_rejected_by_components() {
        let base = temp_dir("private");
        let private = base.join("private");
        let sync = base.join("sync");
        std::fs::create_dir(&private).unwrap();
        std::fs::create_dir(&sync).unwrap();
        assert!(matches!(
            validate_sync_root(&base, std::slice::from_ref(&private), &[]),
            Err(SyncRootError::UnsafePrivateOverlap { .. })
        ));
        assert!(validate_sync_root(&sync, std::slice::from_ref(&private), &[]).is_ok());
        assert!(matches!(
            validate_sync_root(&private, std::slice::from_ref(&private), &[]),
            Err(SyncRootError::UnsafePrivateOverlap { .. })
        ));
    }

    #[test]
    fn duplicate_and_nested_roots_are_rejected() {
        let base = temp_dir("nested");
        let parent = base.join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let first = validate_sync_root(&parent, &[], &[]).unwrap();
        let existing = vec![SyncRoot {
            path: parent.clone(),
            canonical: first.canonical.clone(),
            display_name: "p".into(),
            service: SyncService::Other,
            enabled: true,
            identity: first.identity,
        }];
        assert!(matches!(
            validate_sync_root(&parent, &[], &existing),
            Err(SyncRootError::DuplicateRoot)
        ));
        assert!(matches!(
            validate_sync_root(&child, &[], &existing),
            Err(SyncRootError::OverlapsExistingRoot { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_root_is_rejected_but_parent_symlink_resolves() {
        use std::os::unix::fs::symlink;
        let base = temp_dir("symlink");
        let real = base.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = base.join("link");
        symlink(&real, &link).unwrap();
        assert!(matches!(
            validate_sync_root(&link, &[], &[]),
            Err(SyncRootError::SymlinkRoot)
        ));
        let parent_link = base.join("parent-link");
        symlink(&base, &parent_link).unwrap();
        assert!(validate_sync_root(&parent_link.join("real"), &[], &[]).is_ok());
    }

    #[test]
    fn replacement_is_detected() {
        let base = temp_dir("replace");
        let root = base.join("root");
        std::fs::create_dir(&root).unwrap();
        let first = validate_sync_root(&root, &[], &[]).unwrap();
        let configured = SyncRoot {
            path: root.clone(),
            canonical: first.canonical,
            display_name: "r".into(),
            service: SyncService::Other,
            enabled: true,
            identity: first.identity,
        };
        let mut configured = configured;
        configured.identity = SyncDirIdentity {
            device: first.identity.device.wrapping_add(1),
            inode: first.identity.inode.wrapping_add(1),
        };
        assert!(matches!(
            revalidate_sync_root(&configured, &[], &[]),
            Err(SyncRootError::Replaced)
        ));
    }

    #[test]
    fn conflict_candidates_are_bounded_and_not_name_only_exact() {
        let base = temp_dir("conflicts");
        let base_file = base.join("note.txt");
        std::fs::write(&base_file, b"base").unwrap();
        std::fs::write(base.join("note (conflicted copy 2026-01-01).txt"), b"a").unwrap();
        std::fs::write(base.join("other.txt"), b"b").unwrap();
        std::fs::write(base.join("note-copy.txt"), b"c").unwrap();
        let found = conflict_candidates(&base, "note.txt", 8).unwrap();
        assert_eq!(found.len(), 1);
        assert!(
            found[0]
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("conflicted")
        );
        let capped = conflict_candidates(&base, "note.txt", 0).unwrap();
        assert!(capped.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn document_symlink_escape_resolves_outside_root() {
        use std::os::unix::fs::symlink;
        let base = temp_dir("doc-symlink");
        let root = base.join("sync");
        let outside = base.join("outside.txt");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&outside, "outside\n").unwrap();
        let link = root.join("link.txt");
        symlink(&outside, &link).unwrap();
        let validated = validate_sync_root(&root, &[], &[]).unwrap();
        let resolved = resolve_document_path(&link).unwrap();
        assert_eq!(resolved, outside.canonicalize().unwrap());
        let configured = SyncRoot {
            path: root,
            canonical: validated.canonical,
            display_name: "s".into(),
            service: SyncService::Other,
            enabled: true,
            identity: validated.identity,
        };
        // Canonical membership must reject the symlink target even though the
        // literal link path starts with the configured root.
        assert!(!configured.contains(&resolved));
    }

    #[test]
    fn missing_save_as_target_resolves_through_existing_parent() {
        let base = temp_dir("save-as");
        let root = base.join("sync");
        std::fs::create_dir(&root).unwrap();
        let target = root.join("new document.txt");
        let resolved = resolve_document_path(&target).unwrap();
        assert_eq!(
            resolved,
            root.canonicalize().unwrap().join("new document.txt")
        );
        assert!(resolve_document_path(Path::new("relative/x.txt")).is_err());
    }

    #[test]
    fn document_path_with_parent_component_fails_closed() {
        let base = temp_dir("dotdot");
        let root = base.join("sync");
        std::fs::create_dir(&root).unwrap();
        let target = root.join("missing").join("..").join("x.txt");
        #[cfg(unix)]
        assert!(resolve_document_path(&target).is_err());
        // Windows itself resolves `missing\..` by name, so this names a file in `sync`.
        #[cfg(windows)]
        assert_eq!(
            resolve_document_path(&target).unwrap(),
            root.canonicalize().unwrap().join("x.txt")
        );
    }

    #[test]
    fn allocation_upper_bound_covers_actual_macos_allocations() {
        for length in [
            1usize, 15, 16, 31, 255, 256, 257, 1000, 4096, 16384, 16385, 65536,
        ] {
            let mut bytes = Vec::with_capacity(length);
            bytes.resize(length, 1);
            let actual = allocated_size_vec(&bytes);
            assert!(
                actual <= allocation_upper_bound_vec(length),
                "length={length} actual={actual} bound={}",
                allocation_upper_bound_vec(length)
            );
            let text = "a".repeat(length);
            let actual = allocated_size_str(&text);
            assert!(actual <= allocation_upper_bound(length));
        }
    }

    fn membership_root(base: &Path, name: &str) -> (PathBuf, SyncRoot) {
        let path = base.join(name);
        std::fs::create_dir_all(&path).unwrap();
        let validated = validate_sync_root(&path, &[], &[]).unwrap();
        let root = SyncRoot {
            path: path.clone(),
            canonical: validated.canonical,
            display_name: name.into(),
            service: SyncService::Other,
            enabled: true,
            identity: validated.identity,
        };
        (path, root)
    }

    #[test]
    fn membership_resolves_real_root_and_rejects_siblings() {
        let base = temp_dir("membership");
        let (root_path, root) = membership_root(&base, "sync");
        let doc = root_path.join("inside.txt");
        std::fs::write(&doc, "x").unwrap();
        let roots = vec![(7u64, root.clone())];
        let resolved = resolve_document_membership(&doc, &roots, &[]).unwrap();
        assert_eq!(resolved.root.map(|(id, _)| id), Some(7));
        let sibling = base.join("sync2");
        std::fs::create_dir(&sibling).unwrap();
        std::fs::write(sibling.join("outside.txt"), "x").unwrap();
        let resolved =
            resolve_document_membership(&sibling.join("outside.txt"), &roots, &[]).unwrap();
        assert!(resolved.root.is_none());
    }

    #[test]
    #[cfg(unix)]
    fn membership_uses_resolved_target_not_link_location() {
        use std::os::unix::fs::symlink;
        let base = temp_dir("membership-link");
        let (root_path, root) = membership_root(&base, "sync");
        let outside = base.join("outside.txt");
        std::fs::write(&outside, "x").unwrap();
        let escape = root_path.join("escape.txt");
        symlink(&outside, &escape).unwrap();
        let roots = vec![(1u64, root.clone())];
        assert!(
            resolve_document_membership(&escape, &roots, &[])
                .unwrap()
                .root
                .is_none()
        );
        let inside = root_path.join("inside.txt");
        std::fs::write(&inside, "x").unwrap();
        let entry = base.join("entry.txt");
        symlink(&inside, &entry).unwrap();
        assert_eq!(
            resolve_document_membership(&entry, &roots, &[])
                .unwrap()
                .root
                .map(|(id, _)| id),
            Some(1)
        );
    }

    #[test]
    fn membership_detects_root_replacement_and_private_overlap() {
        let base = temp_dir("membership-replace");
        let (root_path, root) = membership_root(&base, "sync");
        let doc = root_path.join("inside.txt");
        std::fs::write(&doc, "x").unwrap();
        let before = resolve_document_membership(&doc, &[(1, root.clone())], &[]).unwrap();
        assert!(before.root.is_some());
        std::fs::remove_dir_all(&root_path).unwrap();
        std::fs::create_dir(&root_path).unwrap();
        assert!(matches!(
            resolve_document_membership(&doc, &[(1, root.clone())], &[]),
            Err(SyncRootError::Replaced)
        ));
        let private = base.join("private");
        std::fs::create_dir(&private).unwrap();
        let private_doc = private.join("secret.txt");
        std::fs::write(&private_doc, "x").unwrap();
        let roots = vec![(1, root.clone())];
        assert!(matches!(
            resolve_document_membership(&private_doc, &roots, std::slice::from_ref(&private)),
            Err(SyncRootError::UnsafePrivateOverlap { .. })
        ));
    }

    #[test]
    fn membership_accepts_missing_save_as_target_inside_root() {
        let base = temp_dir("membership-save-as");
        let (root_path, root) = membership_root(&base, "sync");
        let target = root_path.join("new.txt");
        let roots = vec![(3u64, root)];
        let resolved = resolve_document_membership(&target, &roots, &[]).unwrap();
        assert_eq!(resolved.root.map(|(id, _)| id), Some(3));
        assert!(resolved.canonical.ends_with("new.txt"));
    }

    #[test]
    fn membership_rejects_broken_link_and_disabled_root() {
        let base = temp_dir("membership-broken");
        let (root_path, mut root) = membership_root(&base, "sync");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let broken = root_path.join("broken.txt");
            symlink(root_path.join("missing"), &broken).unwrap();
            assert!(resolve_document_membership(&broken, &[(1, root.clone())], &[]).is_err());
        }
        root.enabled = false;
        let doc = root_path.join("inside.txt");
        std::fs::write(&doc, "x").unwrap();
        assert!(
            resolve_document_membership(&doc, &[(1, root)], &[])
                .unwrap()
                .root
                .is_none()
        );
    }

    #[test]
    fn japanese_spaces_and_unicode_paths_are_accepted() {
        let base = temp_dir("日本語");
        let root = base.join("同期 フォルダ");
        std::fs::create_dir(&root).unwrap();
        let validated = validate_sync_root(&root, &[], &[]).unwrap();
        assert!(validated.canonical.ends_with("同期 フォルダ"));
    }
}
