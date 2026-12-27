// SPDX-License-Identifier: Apache-2.0

//! Phase 9: the Windows save adapter.
//!
//! It keeps the contract of the macOS adapter: a file is only replaced when it is still exactly
//! the version Momiji read or the user approved, the new content is complete and flushed before
//! it gets the name, the name never disappears or shows a partial file, and whatever cannot be
//! done safely fails instead of falling back to writing over the file.
//!
//! How that is done with Windows means:
//!
//! * The containing folder is held open without delete sharing for the whole operation. NTFS and
//!   ReFS then refuse to rename or delete it, or any folder above it, so paths below it are stable.
//! * No folder on the way and no target may be a name surrogate (symbolic link, junction,
//!   volume mount folder), and a target must have exactly one name (no hard links).
//! * During the replacement the original is held open with write sharing denied: a program that
//!   has it open for writing makes the save fail, and none can start writing.
//! * The replacement is one rename with POSIX semantics. The previous content first gets a second
//!   name (a hard link), so it still exists until the new content has been read back and compared.
//! * The access control list, named streams (such as the download mark), creation time and
//!   attributes are carried over. An encrypted file is never replaced by an unencrypted one.

use super::{Conflict, DirEntryKind, FileError, SafeReadError, SaveError, SaveStage, SaveSteps};
use crate::os_meta::win::{OsMetadata, file_metadata, query, symlink_metadata};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
};
use windows_sys::Win32::{Foundation as f, Security as sec, Storage::FileSystem as fs};

const MAX_EDITABLE_BYTES: u64 = 128 * 1024 * 1024;
const SHARE_ALL: u32 = fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE;
const OPEN_ITSELF: u32 = fs::FILE_FLAG_OPEN_REPARSE_POINT | fs::FILE_FLAG_BACKUP_SEMANTICS;

// `FILE_RENAME_INFO.Flags` / `FILE_DISPOSITION_INFO_EX.Flags` (ntifs.h).
const RENAME_REPLACE_IF_EXISTS: u32 = 0x1;
const RENAME_POSIX_SEMANTICS: u32 = 0x2;
const DISPOSITION_DELETE: u32 = 0x1;
const DISPOSITION_POSIX_SEMANTICS: u32 = 0x2;
const DISPOSITION_IGNORE_READONLY: u32 = 0x10;

/// Another program (a virus scanner, an indexer) often holds a file only for a moment.
const SHARING_RETRIES: u32 = 12;
const SHARING_RETRY_WAIT: std::time::Duration = std::time::Duration::from_millis(25);

/// Named streams above these limits are not copied silently and not dropped: the save fails.
const MAX_STREAMS: usize = 16;
const MAX_STREAM_BYTES: u64 = 1024 * 1024;

/// Windows refuses to follow a junction made without administrator rights in some processes
/// (`ERROR_UNTRUSTED_MOUNT_POINT`). For us both mean "there is a link on the way".
pub(crate) const UNTRUSTED_MOUNT_POINT: u32 = 448;

fn code(error: &io::Error) -> Option<u32> {
    error.raw_os_error().map(|value| value as u32)
}

fn os_error(value: u32) -> io::Error {
    io::Error::from_raw_os_error(value as i32)
}

fn last_error_unless(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn retry_sharing<T>(mut run: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut tries = 0;
    loop {
        match run() {
            Err(error) if code(&error) == Some(f::ERROR_SHARING_VIOLATION) => {
                if tries == SHARING_RETRIES {
                    return Err(error);
                }
                tries += 1;
                std::thread::sleep(SHARING_RETRY_WAIT);
            }
            other => return other,
        }
    }
}

/// `path` for a direct call: NUL terminated, and in the `\\?\` form so that the 260-character
/// limit does not apply. Only for absolute paths whose names passed [`check_name`].
pub(crate) fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut out: Vec<u16> = Vec::new();
    if let Some(Component::Prefix(prefix)) = path.components().next()
        && matches!(prefix.kind(), Prefix::Disk(_))
    {
        out.extend(r"\\?\".encode_utf16());
    }
    // The `\\?\` form is taken literally, so only `\` may separate names.
    out.extend(path.as_os_str().encode_wide().map(|unit| {
        if unit == u16::from(b'/') {
            u16::from(b'\\')
        } else {
            unit
        }
    }));
    if out.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"));
    }
    out.push(0);
    Ok(out)
}

/// Refuses names that Windows would not use as given: device names (`CON`, `NUL.txt`),
/// `name:stream`, a trailing dot or space, wildcards and control characters.
pub(crate) fn check_name(name: &OsStr) -> io::Result<()> {
    let bad = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, why.to_owned()));
    let text = name.to_string_lossy();
    if text.is_empty() || text == "." || text == ".." {
        return bad("path has no file name");
    }
    if text
        .chars()
        .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return bad("the name contains a character Windows does not allow");
    }
    if text.ends_with(['.', ' ']) {
        return bad("the name ends with a dot or a space");
    }
    let stem = text
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_uppercase();
    let numbered = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if numbered
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
    {
        return bad("the name is reserved by Windows");
    }
    Ok(())
}

fn open_directory(path: &Path, access: u32, share: u32) -> io::Result<File> {
    let file = retry_sharing(|| {
        OpenOptions::new()
            .access_mode(access)
            .share_mode(share)
            .custom_flags(OPEN_ITSELF)
            .open(path)
    })?;
    let meta = file_metadata(&file)?;
    if meta.is_symlink() {
        return Err(os_error(f::ERROR_STOPPED_ON_SYMLINK));
    }
    if !meta.is_dir() {
        return Err(os_error(f::ERROR_DIRECTORY));
    }
    Ok(file)
}

/// Opens `directory` and holds it: while the returned handle lives, neither the folder nor one
/// above it can be renamed or deleted. Every folder on the way must be a real folder.
pub(crate) fn pin_directory(directory: &Path) -> io::Result<File> {
    let mut components = directory.components();
    match components.next() {
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a path on a local drive",
            ));
        }
    }
    if components.next() != Some(Component::RootDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not an absolute path",
        ));
    }
    for component in components {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "non-normal path component",
            ));
        };
        check_name(name)?;
    }
    let pinned = open_directory(
        directory,
        fs::FILE_LIST_DIRECTORY | fs::FILE_READ_ATTRIBUTES,
        fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE,
    )?;
    // The folders above are looked at after the last one is held: from then on they cannot be
    // exchanged for a junction (a junction needs an empty folder, and renaming is refused).
    for above in directory.ancestors().skip(1) {
        let meta = symlink_metadata(above)?;
        if meta.is_symlink() {
            return Err(os_error(f::ERROR_STOPPED_ON_SYMLINK));
        }
    }
    let again = symlink_metadata(directory)?;
    let held = file_metadata(&pinned)?;
    if (again.dev(), again.ino()) != (held.dev(), held.ino()) {
        return Err(os_error(f::ERROR_STOPPED_ON_SYMLINK));
    }
    Ok(pinned)
}

/// Makes completed renames in `directory` durable where the account may flush it. NTFS and ReFS
/// journal the rename itself, so after a power failure the name holds the old or the new file.
pub(crate) fn flush_directory(directory: &Path) -> io::Result<()> {
    let opened = OpenOptions::new()
        .access_mode(fs::FILE_GENERIC_WRITE)
        .share_mode(SHARE_ALL)
        .custom_flags(OPEN_ITSELF)
        .open(directory);
    match opened {
        Ok(handle) => handle.sync_all(),
        Err(error)
            if matches!(
                code(&error),
                Some(f::ERROR_ACCESS_DENIED | f::ERROR_SHARING_VIOLATION)
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Identity {
    device: u64,
    inode: u64,
}

impl From<&OsMetadata> for Identity {
    fn from(meta: &OsMetadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Stamp {
    identity: Identity,
    uid: u32,
    gid: u32,
    mode: u32,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&OsMetadata> for Stamp {
    fn from(meta: &OsMetadata) -> Self {
        Self {
            identity: Identity::from(meta),
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode(),
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

fn system_time((seconds, nanos): (i64, i64)) -> Option<std::time::SystemTime> {
    use std::time::{Duration, UNIX_EPOCH};
    let base = if seconds >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))
    };
    base?.checked_add(Duration::from_nanos(nanos.clamp(0, 999_999_999) as u64))
}

#[derive(Clone)]
pub(super) struct Observed {
    parent: Identity,
    stamp: Stamp,
    content: crate::OriginalBytes,
}

impl Observed {
    pub(super) fn cached_identity(&self) -> Option<(u64, u64)> {
        Some((self.stamp.identity.device, self.stamp.identity.inode))
    }

    pub(super) fn original_bytes(&self) -> Option<crate::OriginalBytes> {
        Some(self.content.clone())
    }

    pub(super) fn same_generation(&self, other: &Self) -> bool {
        self.parent == other.parent
            && self.stamp == other.stamp
            && (std::ptr::eq(self.content.as_slice(), other.content.as_slice())
                || self.content.as_slice() == other.content.as_slice())
    }

    pub(super) fn content_digest(&self) -> (u64, [u8; 32]) {
        (
            self.content_len(),
            crate::sha256::sha256_bytes(self.content.as_slice()),
        )
    }

    pub(super) fn content_len(&self) -> u64 {
        self.content.len() as u64
    }

    pub(super) fn disk_stamp(&self) -> Option<super::DiskStamp> {
        Some(super::DiskStamp {
            dev: self.stamp.identity.device,
            ino: self.stamp.identity.inode,
            uid: self.stamp.uid,
            gid: self.stamp.gid,
            mode: self.stamp.mode,
            size: self.stamp.size,
            modified: self.stamp.modified,
            changed: self.stamp.changed,
        })
    }

    pub(super) fn published_identity(
        &self,
    ) -> Option<(u64, u64, Option<std::time::SystemTime>, bool)> {
        Some((
            self.stamp.identity.device,
            self.stamp.identity.inode,
            system_time(self.stamp.modified),
            false,
        ))
    }

    pub(super) fn with_bytes(mut self, bytes: crate::OriginalBytes) -> Option<Self> {
        if self.content.as_slice() != bytes.as_slice() {
            return None;
        }
        self.content = bytes;
        Some(self)
    }

    pub(super) fn matches_approved_fingerprint_with_sha256(
        &self,
        approved: &crate::FileFingerprint,
        observed_sha256: &[u8; 32],
    ) -> bool {
        stamp_matches_approved(&self.stamp, approved)
            && self.content_len() == approved.size
            && approved.sha256.as_ref() == Some(observed_sha256)
    }

    pub(super) fn matches_approved_fingerprint(&self, approved: &crate::FileFingerprint) -> bool {
        self.matches_approved_fingerprint_with_sha256(approved, &self.content_digest().1)
    }
}

fn stamp_matches_approved(stamp: &Stamp, approved: &crate::FileFingerprint) -> bool {
    !approved.is_symlink
        && approved.nlink == 1
        && approved.sha256.is_some()
        && stamp.identity.device == approved.dev
        && stamp.identity.inode == approved.ino
        && stamp.size == approved.size
        && stamp.mode == approved.mode
        && approved.modified.is_some()
        && system_time(stamp.modified) == approved.modified
}

struct Parent {
    /// Held for its effect on the folder (see [`pin_directory`]).
    _directory: File,
    directory_path: PathBuf,
    identity: Identity,
    mount: crate::MountIdentity,
}

impl Parent {
    fn open(path: &Path) -> io::Result<Self> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path has no containing directory or no file name",
            ));
        };
        if path
            .as_os_str()
            .encode_wide()
            .last()
            .is_some_and(|unit| unit == u16::from(b'\\') || unit == u16::from(b'/'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file path ends with a directory separator",
            ));
        }
        check_name(name)?;
        let directory = pin_directory(parent)?;
        let identity = Identity::from(&file_metadata(&directory)?);
        let mut mount =
            crate::mount::probe_mount(parent).unwrap_or_else(|_| crate::MountIdentity::unknown());
        if is_remote(&directory) {
            mount.kind = crate::MountKind::Network(crate::NetworkProtocol::Other);
        }
        Ok(Self {
            _directory: directory,
            directory_path: parent.to_path_buf(),
            identity,
            mount,
        })
    }

    /// The same decisions as the macOS adapter. The folder itself cannot have been exchanged
    /// (it is held), so what remains to be checked again is the volume below the drive letter.
    fn verify_mount(
        &self,
        expected: Option<&crate::MountIdentity>,
        probe: &dyn crate::MountProbe,
    ) -> Result<(), SaveError> {
        let changed = || SaveError::Conflict(Conflict::MountChanged);
        let current = crate::mount::probe_mount(&self.directory_path).map_err(|_| changed())?;
        if self.mount.compare_with(&current).is_changed() {
            return Err(changed());
        }
        if let Some(expected) = expected {
            if probe.is_os_probe() {
                if expected.compare_with(&current).is_changed() {
                    return Err(changed());
                }
            } else {
                crate::verify_mount_unchanged_with(probe, expected, &self.directory_path)
                    .map_err(|_| changed())?;
            }
        }
        let now = symlink_metadata(&self.directory_path)
            .map_err(|_| SaveError::Conflict(Conflict::ParentChanged))?;
        if Identity::from(&now) != self.identity {
            return Err(SaveError::Conflict(Conflict::ParentChanged));
        }
        Ok(())
    }
}

/// No folder that can safely hold the file: missing, not a folder, or reached through a link.
fn no_safe_parent(error: &io::Error) -> bool {
    matches!(
        code(error),
        Some(
            f::ERROR_FILE_NOT_FOUND
                | f::ERROR_PATH_NOT_FOUND
                | f::ERROR_DIRECTORY
                | f::ERROR_STOPPED_ON_SYMLINK
                | UNTRUSTED_MOUNT_POINT
        )
    )
}

fn map_open(error: io::Error) -> FileError {
    match code(&error) {
        Some(f::ERROR_STOPPED_ON_SYMLINK | UNTRUSTED_MOUNT_POINT) => {
            FileError::Conflict(Conflict::UnsafePath)
        }
        Some(f::ERROR_FILE_NOT_FOUND | f::ERROR_PATH_NOT_FOUND) => {
            FileError::Conflict(Conflict::MissingTarget)
        }
        _ => FileError::Io(error),
    }
}

fn parent_for_open(path: &Path, conflict: Conflict) -> Result<Parent, FileError> {
    Parent::open(path).map_err(|error| {
        if no_safe_parent(&error) {
            FileError::Conflict(conflict)
        } else {
            FileError::Io(error)
        }
    })
}

/// Opens the regular file at `path` for reading. A link is opened itself and then refused.
fn open_file(path: &Path, access: u32, share: u32) -> io::Result<File> {
    retry_sharing(|| {
        OpenOptions::new()
            .access_mode(access)
            .share_mode(share)
            .custom_flags(OPEN_ITSELF)
            .open(path)
    })
}

fn supported(file: &File, max_bytes: u64, names: u64) -> Result<OsMetadata, FileError> {
    let meta = file_metadata(file).map_err(FileError::Io)?;
    if !meta.is_file() || meta.nlink() != names {
        return Err(FileError::Conflict(Conflict::UnsafePath));
    }
    if meta.len() > max_bytes {
        return Err(FileError::TooLarge { maximum: max_bytes });
    }
    Ok(meta)
}

/// Reads the file at `path` once through `each` (in pieces of at most 64 KiB) and proves that
/// the name and the open file described one unchanged object from before to after the reading.
fn read_stable(
    path: &Path,
    max_bytes: u64,
    expected_size: Option<u64>,
    each: impl FnMut(&[u8]) -> Result<(), FileError>,
) -> Result<(File, Stamp), FileError> {
    read_stable_with_names(path, max_bytes, expected_size, 1, each)
}

/// The same for a file with exactly `names` names.
fn read_stable_with_names(
    path: &Path,
    max_bytes: u64,
    expected_size: Option<u64>,
    names: u64,
    mut each: impl FnMut(&[u8]) -> Result<(), FileError>,
) -> Result<(File, Stamp), FileError> {
    let changed = || FileError::Conflict(Conflict::FileChanged);
    let mut file = open_file(path, fs::FILE_GENERIC_READ, SHARE_ALL).map_err(map_open)?;
    let stamp = Stamp::from(&supported(&file, max_bytes, names)?);
    if expected_size.is_some_and(|size| size != stamp.size) {
        return Err(changed());
    }
    let mut chunk = vec![0u8; 64 * 1024];
    let mut read = 0u64;
    loop {
        let n = file.read(&mut chunk).map_err(FileError::Io)?;
        if n == 0 {
            break;
        }
        read += n as u64;
        if read > stamp.size {
            return Err(if read > max_bytes {
                FileError::TooLarge { maximum: max_bytes }
            } else {
                changed()
            });
        }
        each(&chunk[..n])?;
    }
    let named = symlink_metadata(path).map_err(|_| changed())?;
    if read != stamp.size
        || stamp != Stamp::from(&supported(&file, max_bytes, names)?)
        || !named.is_file()
        || named.nlink() != names
        || stamp != Stamp::from(&named)
    {
        return Err(changed());
    }
    Ok((file, stamp))
}

fn observe(
    parent: &Parent,
    path: &Path,
    max_bytes: u64,
    names: u64,
) -> Result<Observed, FileError> {
    let mut bytes = Vec::new();
    // Exact capacity, so reading never doubles the buffer. A size that changes in between is
    // refused by `read_stable`.
    let size = symlink_metadata(path).map_err(map_open)?.len();
    if size > max_bytes {
        return Err(FileError::TooLarge { maximum: max_bytes });
    }
    let capacity = usize::try_from(size).map_err(|_| FileError::TooLarge { maximum: max_bytes })?;
    bytes
        .try_reserve_exact(capacity)
        .map_err(|_| FileError::TooLarge { maximum: max_bytes })?;
    let (_, stamp) = read_stable_with_names(path, max_bytes, Some(size), names, |chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(Observed {
        parent: parent.identity,
        stamp,
        content: crate::OriginalBytes::from_vec(bytes),
    })
}

/// Proves that the file at `path` holds exactly `expected`, with a fixed buffer.
fn verify_bytes(path: &Path, expected: &[u8]) -> Result<Stamp, FileError> {
    let mut offset = 0usize;
    let (_, stamp) = read_stable(
        path,
        MAX_EDITABLE_BYTES,
        Some(expected.len() as u64),
        |chunk| {
            let end = offset + chunk.len();
            if expected.get(offset..end) != Some(chunk) {
                return Err(FileError::Conflict(Conflict::FileChanged));
            }
            offset = end;
            Ok(())
        },
    )?;
    Ok(stamp)
}

fn verify_sha256(path: &Path, size: u64, expected: &[u8; 32]) -> Result<Stamp, FileError> {
    let mut hasher = crate::Sha256::new();
    let (_, stamp) = read_stable(path, MAX_EDITABLE_BYTES, Some(size), |chunk| {
        hasher.update(chunk);
        Ok(())
    })?;
    if hasher.finalize() != *expected {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok(stamp)
}

fn verify_approved(path: &Path, approved: &crate::FileFingerprint) -> Result<Stamp, FileError> {
    let changed = || FileError::Conflict(Conflict::FileChanged);
    if approved.is_symlink || approved.nlink != 1 {
        return Err(FileError::Conflict(Conflict::UnsafePath));
    }
    let expected = approved.sha256.ok_or_else(changed)?;
    let stamp = verify_sha256(path, approved.size, &expected)?;
    if !stamp_matches_approved(&stamp, approved) {
        return Err(changed());
    }
    Ok(stamp)
}

pub(super) fn open(path: &Path) -> Result<(PathBuf, Observed, crate::OriginalBytes), FileError> {
    open_limited(path, MAX_EDITABLE_BYTES)
}

pub(super) fn open_limited(
    path: &Path,
    max_bytes: u64,
) -> Result<(PathBuf, Observed, crate::OriginalBytes), FileError> {
    let path = std::path::absolute(path).map_err(FileError::Io)?;
    let parent = parent_for_open(&path, Conflict::UnsafePath)?;
    let path = name_on_disk(&path).map_err(map_open)?;
    let observed = observe(&parent, &path, max_bytes.min(MAX_EDITABLE_BYTES), 1)?;
    let bytes = observed.content.clone();
    Ok((path, observed, bytes))
}

fn verify_current(path: &Path, before: &Observed) -> Result<(), FileError> {
    let parent = parent_for_open(path, Conflict::ParentChanged)?;
    if parent.identity != before.parent {
        return Err(FileError::Conflict(Conflict::ParentChanged));
    }
    if verify_bytes(path, before.content.as_slice())? != before.stamp {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok(())
}

pub(super) fn verify_current_streaming(path: &Path, before: &Observed) -> Result<(), FileError> {
    verify_current(path, before)
}

pub(super) fn verify_current_streaming_for_activation(
    path: &Path,
    before: &Observed,
) -> Result<(), FileError> {
    verify_current(path, before)
}

pub(super) fn verify_same_content(path: &Path, before: &Observed) -> Result<Observed, FileError> {
    let parent = parent_for_open(path, Conflict::ParentChanged)?;
    let stamp = verify_bytes(path, before.content.as_slice())?;
    if (stamp.mode, stamp.uid, stamp.gid) != (before.stamp.mode, before.stamp.uid, before.stamp.gid)
    {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok(Observed {
        parent: parent.identity,
        stamp,
        content: before.content.clone(),
    })
}

pub(super) fn read_verified(path: &Path, before: &Observed) -> Result<Observed, FileError> {
    verify_current(path, before)?;
    Ok(before.clone())
}

// ---------------------------------------------------------------------------
// Primitives on open handles
// ---------------------------------------------------------------------------

/// `path` with its last name spelled as the folder holds it. A rename gives the file the name it
/// is asked for, so replacing `README.md` by way of `readme.md` or of its short (8.3) name would
/// rename the user's file.
fn name_on_disk(path: &Path) -> io::Result<PathBuf> {
    let name = wide(path)?;
    let mut data = std::mem::MaybeUninit::<fs::WIN32_FIND_DATAW>::zeroed();
    // SAFETY: NUL-terminated name (without wildcards, see `check_name`) and storage of the
    // documented type.
    let find = unsafe { fs::FindFirstFileW(name.as_ptr(), data.as_mut_ptr()) };
    if find == f::INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `find` was opened above and is closed once; the call filled `data`.
    let data = unsafe {
        fs::FindClose(find);
        data.assume_init()
    };
    let end = data
        .cFileName
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(data.cFileName.len());
    let found = path.with_file_name(OsString::from_wide(&data.cFileName[..end]));
    // In a folder that tells upper from lower case, the search may find another file.
    let same =
        Identity::from(&symlink_metadata(&found)?) == Identity::from(&symlink_metadata(path)?);
    Ok(if same { found } else { path.to_path_buf() })
}

/// Renames the open `file` to `target` (same volume). With `replace` the target is exchanged in
/// one step and may be open elsewhere; without it an existing target is an error.
pub(crate) fn rename_open_file(file: &File, target: &Path, replace: bool) -> io::Result<()> {
    let name = wide(target)?;
    let name_bytes = (name.len() - 1) * 2;
    let header = std::mem::offset_of!(fs::FILE_RENAME_INFO, FileName);
    let size = (header + name.len() * 2).max(std::mem::size_of::<fs::FILE_RENAME_INFO>());
    // u64 units give the alignment the structure needs.
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let info = buffer.as_mut_ptr().cast::<fs::FILE_RENAME_INFO>();
    // SAFETY: `buffer` is zeroed, aligned, and long enough for the header and the whole name
    // with its terminator; the fields are written through the raw pointer only.
    unsafe {
        (*info).Anonymous.Flags = if replace {
            RENAME_REPLACE_IF_EXISTS | RENAME_POSIX_SEMANTICS
        } else {
            0
        };
        (*info).FileNameLength = name_bytes as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            info.cast::<u8>().add(header).cast::<u16>(),
            name.len(),
        );
    }
    retry_sharing(|| {
        // SAFETY: open handle; `buffer` holds a complete structure of `size` bytes.
        last_error_unless(unsafe {
            fs::SetFileInformationByHandle(
                file.as_raw_handle(),
                fs::FileRenameInfoEx,
                buffer.as_ptr().cast(),
                size as u32,
            )
        })
    })
}

/// Removes the name `file` was opened by. The object is identified by the handle, never by name.
pub(crate) fn delete_open_file(file: &File) -> io::Result<()> {
    let info = fs::FILE_DISPOSITION_INFO_EX {
        Flags: DISPOSITION_DELETE | DISPOSITION_POSIX_SEMANTICS | DISPOSITION_IGNORE_READONLY,
    };
    // SAFETY: open handle and a complete structure of the documented type.
    last_error_unless(unsafe {
        fs::SetFileInformationByHandle(
            file.as_raw_handle(),
            fs::FileDispositionInfoEx,
            (&raw const info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    })
}

fn delete_if_identity(path: &Path, expected: Identity) -> io::Result<bool> {
    let file = match open_file(path, fs::DELETE | fs::FILE_READ_ATTRIBUTES, SHARE_ALL) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let meta = file_metadata(&file)?;
    if !meta.is_file() || meta.nlink() != 1 || Identity::from(&meta) != expected {
        return Ok(false);
    }
    delete_open_file(&file)?;
    Ok(true)
}

pub(crate) fn random_name(prefix: &str) -> io::Result<OsString> {
    use std::hash::{BuildHasher, Hasher};
    // Names only have to be unused: creation is exclusive. `RandomState` is seeded by the system.
    let mut id = 0u128;
    for _ in 0..2 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        id = id << 64 | u128::from(hasher.finish());
    }
    Ok(format!("{prefix}{id:032x}").into())
}

/// A new file in a held folder, deleted again unless it was published.
struct Temporary {
    file: Option<File>,
    path: PathBuf,
    identity: Identity,
    cleanup: bool,
}

impl Temporary {
    fn exclusive(directory: &Path, prefix: &str) -> io::Result<Self> {
        for _ in 0..32 {
            let path = directory.join(random_name(prefix)?);
            let opened = OpenOptions::new()
                .write(true)
                .create_new(true)
                .access_mode(
                    fs::FILE_GENERIC_READ
                        | fs::FILE_GENERIC_WRITE
                        | fs::DELETE
                        | fs::READ_CONTROL
                        | fs::WRITE_DAC,
                )
                .share_mode(fs::FILE_SHARE_READ | fs::FILE_SHARE_DELETE)
                .custom_flags(fs::FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path);
            match opened {
                Ok(file) => {
                    let identity = match file_metadata(&file) {
                        Ok(meta) => Identity::from(&meta),
                        Err(error) => {
                            let _ = delete_open_file(&file);
                            return Err(error);
                        }
                    };
                    return Ok(Self {
                        file: Some(file),
                        path,
                        identity,
                        cleanup: true,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary file",
        ))
    }

    fn file(&self) -> io::Result<&File> {
        self.file
            .as_ref()
            .ok_or_else(|| io::Error::other("temporary file already closed"))
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if self.cleanup
            && let Some(file) = self.file.as_ref()
            && delete_open_file(file).is_err()
        {
            crate::file::note_kept_temporary(self.path.clone(), crate::file::KeptKind::Temporary);
        }
    }
}

/// Puts the open `new` file at `target`, replacing the file there in one step, and returns the
/// name under which the replaced file still exists. An error without a path means that the target
/// is unchanged. An error with a path means that this could not be proved: the replaced file, or
/// a second name of it, is there, and `new` may already be the target.
fn exchange(
    directory: &Path,
    new: &File,
    target: &Path,
) -> Result<PathBuf, (io::Error, Option<PathBuf>)> {
    exchange_with(directory, target, || rename_open_file(new, target, true))
}

fn exchange_with(
    directory: &Path,
    target: &Path,
    rename: impl FnOnce() -> io::Result<()>,
) -> Result<PathBuf, (io::Error, Option<PathBuf>)> {
    let kept = second_name(directory, target).map_err(|error| (error, None))?;
    let Err(error) = rename() else {
        return Ok(kept);
    };
    // The second name may only go while the file provably still has its own.
    let undo = || -> io::Result<bool> {
        let link = open_file(&kept, fs::DELETE | fs::FILE_READ_ATTRIBUTES, SHARE_ALL)?;
        let (linked, named) = (file_metadata(&link)?, symlink_metadata(target)?);
        if linked.nlink() < 2 || Identity::from(&linked) != Identity::from(&named) {
            return Ok(false);
        }
        delete_open_file(&link)?;
        Ok(true)
    };
    if matches!(undo(), Ok(true)) {
        return Err((error, None));
    }
    // Not `PreviousContent`: that would tell the user that the save completed.
    crate::file::note_kept_temporary(kept.clone(), crate::file::KeptKind::Unidentified);
    Err((error, Some(kept)))
}

/// Gives the file at `target` a second, unused name in `directory`.
fn second_name(directory: &Path, target: &Path) -> io::Result<PathBuf> {
    for _ in 0..32 {
        let path = directory.join(random_name(".momiji-save-")?);
        let (link, existing) = (wide(&path)?, wide(target)?);
        // SAFETY: both names are NUL terminated; the last argument must be null.
        let made = last_error_unless(unsafe {
            fs::CreateHardLinkW(link.as_ptr(), existing.as_ptr(), std::ptr::null())
        });
        match made {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(os_error(f::ERROR_ALREADY_EXISTS))
}

/// Whether `name` is one that saving gives to a file: `.momiji-save-` and 32 hex digits.
fn is_save_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(".momiji-save-"))
        .is_some_and(|id| {
            id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// The regular file at `path` with exactly two names, one of them given by a save (P91-IA-01).
fn interrupted(path: &Path) -> io::Result<Option<(PathBuf, Identity)>> {
    let meta = symlink_metadata(path)?;
    if !meta.is_file() || meta.nlink() != 2 {
        return Ok(None);
    }
    let identity = Identity::from(&meta);
    let Some(folder) = path.parent() else {
        return Ok(None);
    };
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let extra = entry.path();
        if is_save_name(&entry.file_name())
            && path.file_name() != Some(&entry.file_name())
            && symlink_metadata(&extra).is_ok_and(|m| m.is_file() && Identity::from(&m) == identity)
        {
            return Ok(Some((extra, identity)));
        }
    }
    Ok(None)
}

pub(super) fn interrupted_save_name(path: &Path) -> io::Result<Option<PathBuf>> {
    crate::refuse_known_network(path)?;
    Ok(interrupted(path)?.map(|(extra, _)| extra))
}

pub(super) fn remove_interrupted_save_name(path: &Path) -> io::Result<bool> {
    crate::refuse_known_network(path)?;
    let Some((extra, identity)) = interrupted(path)? else {
        return Ok(false);
    };
    let folder = path.parent().ok_or_else(changed)?;
    let _folder = pin_directory(folder)?;
    // The file keeps the name the user knows, so nothing is lost. To be sure of that name it is
    // held first: Windows checks delete sharing for each name of a file by itself, so this has to
    // be a handle opened by the user's name, with a right that takes part in the check (one for
    // attributes alone does not), and without delete sharing. While it is open no other program
    // can delete, rename or replace that name, and it cannot be had while another program
    // already holds the right to do so.
    let own = open_file(
        path,
        fs::FILE_READ_DATA | fs::FILE_READ_ATTRIBUTES,
        fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE,
    )?;
    let link = open_file(&extra, fs::DELETE | fs::FILE_READ_ATTRIBUTES, SHARE_ALL)?;
    let (file, named, other) = (
        file_metadata(&own)?,
        symlink_metadata(path)?,
        file_metadata(&link)?,
    );
    if file.nlink() != 2
        || [&file, &named, &other]
            .iter()
            .any(|meta| Identity::from(*meta) != identity)
    {
        return Ok(false);
    }
    #[cfg(test)]
    tests::while_the_file_is_held(path, &extra);
    delete_open_file(&link)?;
    Ok(true)
}

/// Reads the file whose last save was cut off, without changing anything: the same checks and
/// limits as every other open, except that the file must have the extra name of that save.
pub(super) fn read_interrupted_save(
    path: &Path,
    max_bytes: u64,
) -> Result<crate::OriginalBytes, FileError> {
    let path = std::path::absolute(path).map_err(FileError::Io)?;
    let parent = parent_for_open(&path, Conflict::UnsafePath)?;
    if parent.mount.is_network() {
        return Err(FileError::Conflict(Conflict::NetworkLocation));
    }
    let path = name_on_disk(&path).map_err(map_open)?;
    let Some((_, identity)) = interrupted(&path).map_err(map_open)? else {
        return Err(FileError::Conflict(Conflict::FileChanged));
    };
    let observed = observe(&parent, &path, max_bytes.min(MAX_EDITABLE_BYTES), 2)?;
    if observed.stamp.identity != identity {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok(observed.content)
}

/// At most this many entries of a folder are looked at.
const MAX_LEFTOVER_ENTRIES: usize = 50_000;

pub(super) fn leftover_saves(folder: &Path, most: usize) -> io::Result<Vec<PathBuf>> {
    crate::refuse_known_network(folder)?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder)?.take(MAX_LEFTOVER_ENTRIES) {
        let entry = entry?;
        if found.len() == most {
            break;
        }
        if !is_save_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        // A save that is running holds its files open; those are not left over.
        let free = OpenOptions::new()
            .access_mode(fs::FILE_READ_ATTRIBUTES | fs::DELETE)
            .share_mode(0)
            .custom_flags(OPEN_ITSELF)
            .open(&path);
        if let Ok(file) = free
            && file_metadata(&file).is_ok_and(|m| m.is_file() && m.nlink() == 1)
        {
            found.push(path);
        }
    }
    Ok(found)
}

// ---------------------------------------------------------------------------
// Attributes, access control list and named streams
// ---------------------------------------------------------------------------

/// A file's discretionary access control list with its control bits, as Windows returns it.
pub(crate) struct AccessList(Vec<u64>);

impl AccessList {
    pub(crate) fn read(file: &File) -> io::Result<Self> {
        Self::read_part(file, sec::DACL_SECURITY_INFORMATION)
    }

    /// The owner, as a descriptor that holds nothing else: equal bytes, equal owner.
    pub(crate) fn same_owner(a: &File, b: &File) -> io::Result<bool> {
        let owner = |file| Self::read_part(file, sec::OWNER_SECURITY_INFORMATION);
        Ok(owner(a)?.0 == owner(b)?.0)
    }

    fn read_part(file: &File, part: u32) -> io::Result<Self> {
        let mut needed = 0u32;
        // SAFETY: a null buffer of length 0 only asks for the size.
        unsafe {
            sec::GetKernelObjectSecurity(
                file.as_raw_handle(),
                part,
                std::ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: `buffer` is writable for at least `needed` bytes and suitably aligned.
        last_error_unless(unsafe {
            sec::GetKernelObjectSecurity(
                file.as_raw_handle(),
                part,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        })?;
        Ok(Self(buffer))
    }

    /// A copy of a valid descriptor in one piece.
    pub(crate) fn copy_of(descriptor: sec::PSECURITY_DESCRIPTOR) -> io::Result<Self> {
        // SAFETY: the caller passes a valid self-relative descriptor.
        let length = unsafe { sec::GetSecurityDescriptorLength(descriptor) } as usize;
        let mut buffer = vec![0u64; length.div_ceil(8)];
        // SAFETY: both are valid for `length` bytes and do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(
                descriptor.cast::<u8>(),
                buffer.as_mut_ptr().cast::<u8>(),
                length,
            )
        };
        Ok(Self(buffer))
    }

    fn descriptor(&self) -> sec::PSECURITY_DESCRIPTOR {
        self.0.as_ptr().cast_mut().cast()
    }

    /// Whether the list is protected against inheritance, and its entries byte for byte.
    pub(crate) fn parts(&self) -> io::Result<(bool, Option<Vec<u8>>)> {
        let (mut control, mut revision) = (0u16, 0u32);
        let (mut present, mut defaulted) = (0i32, 0i32);
        let mut list: *mut sec::ACL = std::ptr::null_mut();
        // SAFETY: the buffer holds a valid self-relative descriptor written by Windows.
        unsafe {
            last_error_unless(sec::GetSecurityDescriptorControl(
                self.descriptor(),
                &mut control,
                &mut revision,
            ))?;
            last_error_unless(sec::GetSecurityDescriptorDacl(
                self.descriptor(),
                &mut present,
                &mut list,
                &mut defaulted,
            ))?;
        }
        let entries = if present == 0 || list.is_null() {
            None
        } else {
            let mut size = std::mem::MaybeUninit::<sec::ACL_SIZE_INFORMATION>::zeroed();
            // SAFETY: `list` points into the descriptor; `size` is storage of the asked class.
            unsafe {
                last_error_unless(sec::GetAclInformation(
                    list,
                    size.as_mut_ptr().cast(),
                    std::mem::size_of::<sec::ACL_SIZE_INFORMATION>() as u32,
                    sec::AclSizeInformation,
                ))?;
                let used = size.assume_init().AclBytesInUse as usize;
                let header = std::mem::size_of::<sec::ACL>();
                // The header repeats the allocated size, which may differ for equal lists.
                Some(
                    std::slice::from_raw_parts(list.cast::<u8>(), used)
                        .get(header..)
                        .unwrap_or_default()
                        .to_vec(),
                )
            }
        };
        Ok((control & sec::SE_DACL_PROTECTED != 0, entries))
    }

    /// Gives `file` this list. Fails unless it then reads back as the same list.
    fn apply(&self, file: &File) -> io::Result<()> {
        let wanted = self.parts()?;
        if Self::read(file)?.parts()? == wanted {
            return Ok(());
        }
        let mut copy = Self(self.0.clone());
        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: as in `parts`; the control bits are changed in our own copy.
        unsafe {
            last_error_unless(sec::GetSecurityDescriptorControl(
                copy.descriptor(),
                &mut control,
                &mut revision,
            ))?;
            if control & sec::SE_DACL_AUTO_INHERITED != 0 {
                // Without this request the "inherited" control bit would be dropped.
                last_error_unless(sec::SetSecurityDescriptorControl(
                    copy.0.as_mut_ptr().cast(),
                    sec::SE_DACL_AUTO_INHERIT_REQ,
                    sec::SE_DACL_AUTO_INHERIT_REQ,
                ))?;
            }
            let inheritance = if wanted.0 {
                sec::PROTECTED_DACL_SECURITY_INFORMATION
            } else {
                sec::UNPROTECTED_DACL_SECURITY_INFORMATION
            };
            last_error_unless(sec::SetKernelObjectSecurity(
                file.as_raw_handle(),
                sec::DACL_SECURITY_INFORMATION | inheritance,
                copy.descriptor(),
            ))?;
        }
        if Self::read(file)?.parts()? != wanted {
            return Err(io::Error::other("the access control list was not kept"));
        }
        Ok(())
    }
}

/// Names (`:name:$DATA`) and sizes of the named streams of the file at `path`.
fn named_streams(path: &Path) -> io::Result<Vec<(OsString, u64)>> {
    let name = wide(path)?;
    let mut data = std::mem::MaybeUninit::<fs::WIN32_FIND_STREAM_DATA>::zeroed();
    // SAFETY: NUL-terminated name and storage of the documented type.
    let find = unsafe {
        fs::FindFirstStreamW(
            name.as_ptr(),
            fs::FindStreamInfoStandard,
            data.as_mut_ptr().cast(),
            0,
        )
    };
    if find == f::INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        return if code(&error) == Some(f::ERROR_HANDLE_EOF) {
            Ok(Vec::new())
        } else {
            Err(error)
        };
    }
    let mut out = Vec::new();
    let result = loop {
        // SAFETY: the preceding call succeeded and filled `data`.
        let entry = unsafe { data.assume_init_ref() };
        let end = entry
            .cStreamName
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(entry.cStreamName.len());
        let stream = OsString::from_wide(&entry.cStreamName[..end]);
        if stream != "::$DATA" {
            out.push((stream, entry.StreamSize.max(0) as u64));
        }
        // SAFETY: `find` is open and `data` is storage of the documented type.
        if unsafe { fs::FindNextStreamW(find, data.as_mut_ptr().cast()) } == 0 {
            let error = io::Error::last_os_error();
            break if code(&error) == Some(f::ERROR_HANDLE_EOF) {
                Ok(())
            } else {
                Err(error)
            };
        }
    };
    // SAFETY: `find` was opened above and is closed once.
    unsafe { fs::FindClose(find) };
    result?;
    out.sort();
    Ok(out)
}

fn stream_path(path: &Path, stream: &OsStr) -> io::Result<PathBuf> {
    let mut name = wide(path)?;
    name.pop();
    name.extend(stream.encode_wide());
    Ok(OsString::from_wide(&name).into())
}

/// Everything of the original besides its content that the replacement must keep.
struct Attributes {
    access: AccessList,
    streams: Vec<(OsString, Vec<u8>)>,
    attributes: u32,
    created: i64,
}

fn same_encryption(a: u32, b: u32) -> bool {
    (a ^ b) & fs::FILE_ATTRIBUTE_ENCRYPTED == 0
}

fn unsupported_attributes() -> SaveError {
    SaveError::Conflict(Conflict::UnsupportedAttributes)
}

fn read_attributes(path: &Path, stage: SaveStage) -> Result<Attributes, SaveError> {
    let fail = |error| failed(stage, error);
    let file =
        open_file(path, fs::READ_CONTROL | fs::FILE_READ_ATTRIBUTES, SHARE_ALL).map_err(fail)?;
    let meta = file_metadata(&file).map_err(fail)?;
    let listed = named_streams(path).map_err(fail)?;
    if listed.len() > MAX_STREAMS
        || listed.iter().map(|(_, size)| size).sum::<u64>() > MAX_STREAM_BYTES
    {
        return Err(unsupported_attributes());
    }
    let mut streams = Vec::new();
    for (name, size) in listed {
        let mut bytes = Vec::new();
        open_file(
            &stream_path(path, &name).map_err(fail)?,
            fs::FILE_GENERIC_READ,
            SHARE_ALL,
        )
        .and_then(|stream| stream.take(MAX_STREAM_BYTES + 1).read_to_end(&mut bytes))
        .map_err(fail)?;
        if bytes.len() as u64 != size {
            return Err(SaveError::Conflict(Conflict::FileChanged));
        }
        streams.push((name, bytes));
    }
    Ok(Attributes {
        access: AccessList::read(&file).map_err(fail)?,
        streams,
        attributes: meta.attributes(),
        created: meta.created,
    })
}

impl Attributes {
    fn same(&self, other: &Self) -> io::Result<bool> {
        Ok(self.streams == other.streams
            && self.attributes == other.attributes
            && self.created == other.created
            && self.access.parts()? == other.access.parts()?)
    }

    /// Streams, creation time and attributes. The access list was applied before any content
    /// was written (see `store`).
    fn apply(&self, temporary: &Temporary) -> Result<(), SaveError> {
        let fail = |error| failed(SaveStage::ApplyAttributes, error);
        let file = temporary.file().map_err(fail)?;
        for (name, bytes) in &self.streams {
            let mut stream = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(stream_path(&temporary.path, name).map_err(fail)?)
                .map_err(fail)?;
            stream.write_all(bytes).map_err(fail)?;
            stream.sync_all().map_err(fail)?;
        }
        let kept = fs::FILE_ATTRIBUTE_HIDDEN
            | fs::FILE_ATTRIBUTE_SYSTEM
            | fs::FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;
        // Zero leaves a time as it is; the archive bit says "changed since the last backup".
        let info = fs::FILE_BASIC_INFO {
            CreationTime: self.created,
            LastAccessTime: 0,
            LastWriteTime: 0,
            ChangeTime: 0,
            FileAttributes: self.attributes & kept | fs::FILE_ATTRIBUTE_ARCHIVE,
        };
        // SAFETY: open handle and a complete structure of the documented type.
        last_error_unless(unsafe {
            fs::SetFileInformationByHandle(
                file.as_raw_handle(),
                fs::FileBasicInfo,
                (&raw const info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        })
        .map_err(fail)?;
        let now = file_metadata(file).map_err(fail)?;
        let secret = fs::FILE_ATTRIBUTE_ENCRYPTED;
        if now.attributes() & (kept | secret) != self.attributes & (kept | secret)
            || named_streams(&temporary.path).map_err(fail)?.len() != self.streams.len()
        {
            return Err(unsupported_attributes());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------

fn failed(stage: SaveStage, error: io::Error) -> SaveError {
    SaveError::Failed { stage, error }
}

fn uncertain(stage: SaveStage, recovery: Option<PathBuf>, error: io::Error) -> SaveError {
    SaveError::Uncertain {
        stage,
        recovery,
        error,
    }
}

fn changed() -> io::Error {
    io::Error::other("file version changed during save")
}

fn map_read(error: FileError, stage: SaveStage) -> SaveError {
    match error {
        FileError::Conflict(conflict) => SaveError::Conflict(conflict),
        FileError::Io(error) => failed(stage, error),
        FileError::TooLarge { .. } => SaveError::Conflict(Conflict::FileChanged),
        FileError::UnsupportedPlatform => SaveError::UnsupportedPlatform,
    }
}

/// What the file at the target must still be.
#[derive(Clone, Copy)]
enum Expected<'a> {
    Observed(&'a Observed),
    Approved(&'a crate::FileFingerprint),
}

impl Expected<'_> {
    fn verify(&self, path: &Path) -> Result<Stamp, FileError> {
        match self {
            Self::Observed(before) => {
                let stamp = verify_bytes(path, before.content.as_slice())?;
                if stamp != before.stamp {
                    return Err(FileError::Conflict(Conflict::FileChanged));
                }
                Ok(stamp)
            }
            Self::Approved(approved) => verify_approved(path, approved),
        }
    }
}

/// The new content: written once, and hashed from the same immutable source for the read-back.
#[derive(Clone, Copy)]
enum Content<'a> {
    Bytes(&'a [u8]),
    Stream(&'a dyn crate::SaveByteSource),
}

impl Content<'_> {
    fn len(&self) -> io::Result<u64> {
        match self {
            Self::Bytes(bytes) => Ok(bytes.len() as u64),
            Self::Stream(source) => source
                .len()
                .map(|len| len as u64)
                .map_err(|error| io::Error::other(format!("{error}"))),
        }
    }

    fn write(&self, steps: &mut dyn SaveSteps, file: &mut File) -> io::Result<()> {
        match self {
            Self::Bytes(bytes) => steps.write(file, bytes),
            Self::Stream(source) => steps.write_stream(file, *source),
        }
    }

    fn sha256(&self) -> io::Result<[u8; 32]> {
        match self {
            Self::Bytes(bytes) => Ok(crate::sha256::sha256_bytes(bytes)),
            Self::Stream(source) => {
                let mut hasher = crate::Sha256::new();
                source.write_to(&mut crate::recovery::HashingSink {
                    hasher: &mut hasher,
                })?;
                Ok(hasher.finalize())
            }
        }
    }
}

/// Holds the original so that nobody can write to it: opening fails while another program has it
/// open for writing or forbids replacing it, and proves that we may write to and replace it.
fn hold_original(path: &Path, stage: SaveStage) -> Result<File, SaveError> {
    let meta = symlink_metadata(path).map_err(|error| map_read(map_open(error), stage))?;
    if meta.readonly() {
        return Err(unsupported_attributes());
    }
    open_file(
        path,
        fs::FILE_GENERIC_READ | fs::FILE_WRITE_DATA | fs::DELETE,
        fs::FILE_SHARE_READ | fs::FILE_SHARE_DELETE,
    )
    .map_err(|error| failed(stage, error))
}

fn check_absent(path: &Path) -> Result<(), SaveError> {
    match symlink_metadata(path) {
        Err(error) if code(&error) == Some(f::ERROR_FILE_NOT_FOUND) => Ok(()),
        Ok(_) => Err(SaveError::Conflict(Conflict::ExistingTarget)),
        Err(error) => Err(failed(SaveStage::Inspect, error)),
    }
}

/// The replacement needs file IDs that survive a rename, hard links and POSIX renames. FAT and
/// exFAT have none of them.
fn supports_replacement(mount: &crate::MountIdentity) -> bool {
    mount.fs_type.eq_ignore_ascii_case("NTFS") || mount.fs_type.eq_ignore_ascii_case("ReFS")
}

#[allow(clippy::too_many_arguments)]
fn store(
    path: &Path,
    before_parent: Option<&Observed>,
    expected: Option<Expected<'_>>,
    content: Content<'_>,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<Observed, SaveError> {
    if expected_mount.is_some_and(crate::MountIdentity::is_network) {
        return Err(SaveError::Conflict(Conflict::NetworkLocation));
    }
    let length = content
        .len()
        .map_err(|error| failed(SaveStage::Write, error))?;
    if length > MAX_EDITABLE_BYTES {
        return Err(failed(
            SaveStage::Write,
            io::Error::new(io::ErrorKind::InvalidInput, "editable file size exceeded"),
        ));
    }
    let stage = |steps: &mut dyn SaveSteps, stage: SaveStage| {
        steps.stage(stage).map_err(|error| failed(stage, error))
    };

    stage(steps, SaveStage::OpenParent)?;
    let parent = Parent::open(path).map_err(|error| {
        if no_safe_parent(&error) {
            SaveError::Conflict(if expected.is_some() {
                Conflict::ParentChanged
            } else {
                Conflict::UnsafePath
            })
        } else {
            failed(SaveStage::OpenParent, error)
        }
    })?;
    if before_parent.is_some_and(|before| before.parent != parent.identity) {
        return Err(SaveError::Conflict(Conflict::ParentChanged));
    }
    parent.verify_mount(expected_mount, probe)?;
    if parent.mount.is_network() {
        return Err(SaveError::Conflict(Conflict::NetworkLocation));
    }
    if !supports_replacement(&parent.mount) {
        return Err(SaveError::UnsupportedReplacement);
    }

    stage(steps, SaveStage::Inspect)?;
    let original = match expected {
        Some(expected) => {
            let stamp = expected
                .verify(path)
                .map_err(|error| map_read(error, SaveStage::Inspect))?;
            drop(hold_original(path, SaveStage::Inspect)?);
            Some((stamp, read_attributes(path, SaveStage::Inspect)?))
        }
        None => {
            check_absent(path)?;
            None
        }
    };

    let on_disk = match original {
        Some(_) => name_on_disk(path).map_err(|error| failed(SaveStage::Inspect, error))?,
        None => path.to_path_buf(),
    };
    let path = on_disk.as_path();

    stage(steps, SaveStage::CreateTemporary)?;
    let mut temporary = Temporary::exclusive(&parent.directory_path, ".momiji-save-")
        .map_err(|error| failed(SaveStage::CreateTemporary, error))?;
    if let Some((_, attributes)) = original.as_ref() {
        // Before the content: the text must never be readable by more people than the original.
        let made = temporary
            .file()
            .and_then(file_metadata)
            .map_err(|error| failed(SaveStage::ApplyAttributes, error))?;
        if !same_encryption(made.attributes(), attributes.attributes) {
            return Err(unsupported_attributes());
        }
        temporary
            .file()
            .and_then(|file| attributes.access.apply(file))
            .map_err(|error| failed(SaveStage::ApplyAttributes, error))?;
    }
    stage(steps, SaveStage::Write)?;
    let Some(file) = temporary.file.as_mut() else {
        return Err(failed(SaveStage::Write, changed()));
    };
    content
        .write(steps, file)
        .map_err(|error| failed(SaveStage::Write, error))?;
    stage(steps, SaveStage::ApplyAttributes)?;
    if let Some((_, attributes)) = original.as_ref() {
        attributes.apply(&temporary)?;
    }
    stage(steps, SaveStage::SyncFile)?;
    temporary
        .file()
        .and_then(File::sync_all)
        .map_err(|error| failed(SaveStage::SyncFile, error))?;

    stage(steps, SaveStage::Recheck)?;
    parent.verify_mount(expected_mount, probe)?;
    let sha256 = content
        .sha256()
        .map_err(|error| failed(SaveStage::Recheck, error))?;
    let staged = verify_sha256(&temporary.path, length, &sha256)
        .map_err(|error| map_read(error, SaveStage::Recheck))?;
    if staged.identity != temporary.identity {
        return Err(SaveError::Conflict(Conflict::FileChanged));
    }
    // From here to the end of the replacement nobody can write to the original.
    let held = match (expected, original.as_ref()) {
        (Some(expected), Some((stamp, attributes))) => {
            let held = hold_original(path, SaveStage::Recheck)?;
            let now = expected
                .verify(path)
                .map_err(|error| map_read(error, SaveStage::Recheck))?;
            let holds = file_metadata(&held).map_err(|error| failed(SaveStage::Recheck, error))?;
            if now != *stamp
                || Identity::from(&holds) != stamp.identity
                || !read_attributes(path, SaveStage::Recheck)?
                    .same(attributes)
                    .map_err(|error| failed(SaveStage::Recheck, error))?
            {
                return Err(SaveError::Conflict(Conflict::FileChanged));
            }
            Some((held, stamp.identity))
        }
        _ => {
            check_absent(path)?;
            None
        }
    };

    stage(steps, SaveStage::Replace)?;
    let replaced = steps
        .before_replace()
        .and_then(|()| temporary.file())
        .map_err(|error| (error, None))
        .and_then(|file| {
            if held.is_some() {
                exchange_with(&parent.directory_path, path, || {
                    steps.linked()?;
                    rename_open_file(file, path, true)
                })
                .map(Some)
            } else {
                rename_open_file(file, path, false)
                    .map(|()| None)
                    .map_err(|error| (error, None))
            }
        });
    let recovery = match replaced {
        Ok(recovery) => recovery,
        // The new content may already have the name: neither file is removed.
        Err((error, Some(previous))) => {
            temporary.cleanup = false;
            if symlink_metadata(&temporary.path).is_ok() {
                crate::file::note_kept_temporary(
                    temporary.path.clone(),
                    crate::file::KeptKind::Temporary,
                );
            }
            return Err(uncertain(SaveStage::Replace, Some(previous), error));
        }
        Err((error, None)) => {
            return Err(match code(&error) {
                Some(
                    f::ERROR_NOT_SUPPORTED
                    | f::ERROR_INVALID_FUNCTION
                    | f::ERROR_INVALID_PARAMETER
                    | f::ERROR_NOT_SAME_DEVICE,
                ) => SaveError::UnsupportedReplacement,
                Some(f::ERROR_ALREADY_EXISTS | f::ERROR_FILE_EXISTS) if held.is_none() => {
                    SaveError::Conflict(Conflict::ExistingTarget)
                }
                Some(f::ERROR_FILE_NOT_FOUND | f::ERROR_PATH_NOT_FOUND) => {
                    SaveError::Conflict(Conflict::MissingTarget)
                }
                // Whether the replacement happened is not known: keep the new content.
                _ if crate::mount::is_network_uncertainty_error(&error) => {
                    temporary.cleanup = false;
                    uncertain(SaveStage::Replace, Some(temporary.path.clone()), error)
                }
                _ => failed(SaveStage::Replace, error),
            });
        }
    };
    temporary.cleanup = false;

    let unsure = |stage: SaveStage, error: io::Error| uncertain(stage, recovery.clone(), error);
    // The file system log up to and including the rename.
    let flushed = temporary.file().and_then(File::sync_all);
    // Closed before the final look: closing may still settle the file's times.
    temporary.file = None;
    steps
        .stage(SaveStage::VerifyReplacement)
        .map_err(|error| unsure(SaveStage::VerifyReplacement, error))?;
    parent
        .verify_mount(expected_mount, probe)
        .map_err(|error| unsure(SaveStage::VerifyReplacement, io::Error::other(error)))?;
    let published = observe(&parent, path, MAX_EDITABLE_BYTES, 1)
        .map_err(|error| unsure(SaveStage::VerifyReplacement, io::Error::other(error)))?;
    if published.stamp.identity != temporary.identity
        || published.stamp.mode != staged.mode
        || published.stamp.uid != staged.uid
        || published.content_digest() != (length, sha256)
    {
        return Err(unsure(SaveStage::VerifyReplacement, changed()));
    }
    steps
        .stage(SaveStage::SyncDirectory)
        .and(flushed)
        .and_then(|()| flush_directory(&parent.directory_path))
        .map_err(|error| unsure(SaveStage::SyncDirectory, error))?;

    if let (Some((held, identity)), Some(previous)) = (held, recovery.as_ref()) {
        // What was replaced must be the version that was checked. It could not be written to,
        // so its identity decides.
        let meta = symlink_metadata(previous)
            .map_err(|error| unsure(SaveStage::VerifyReplacement, error))?;
        if Identity::from(&meta) != identity || meta.nlink() != 1 {
            return Err(unsure(SaveStage::VerifyReplacement, changed()));
        }
        drop(held);
        match delete_if_identity(previous, identity) {
            Ok(true) => {}
            Ok(false) => return Err(unsure(SaveStage::SyncDirectory, changed())),
            // The new content is published and verified, so the save succeeded.
            Err(_) => crate::file::note_kept_temporary(
                previous.clone(),
                crate::file::KeptKind::PreviousContent,
            ),
        }
    }
    Ok(published)
}

pub(super) fn store_with_mount_and_steps(
    path: &Path,
    before: Option<&Observed>,
    bytes: &[u8],
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<Observed, SaveError> {
    let expected = before.map(Expected::Observed);
    store(
        path,
        before,
        expected,
        Content::Bytes(bytes),
        expected_mount,
        probe,
        steps,
    )
}

pub(super) fn store_stream_with_mount_and_steps(
    path: &Path,
    before: Option<&Observed>,
    source: &dyn crate::SaveByteSource,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<Observed, SaveError> {
    let expected = before.map(Expected::Observed);
    store(
        path,
        before,
        expected,
        Content::Stream(source),
        expected_mount,
        probe,
        steps,
    )
}

pub(super) fn store_stream_with_mount_and_approved_steps(
    path: &Path,
    before: Option<&Observed>,
    approved: &crate::FileFingerprint,
    source: &dyn crate::SaveByteSource,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<Observed, SaveError> {
    store(
        path,
        before,
        Some(Expected::Approved(approved)),
        Content::Stream(source),
        expected_mount,
        probe,
        steps,
    )
}

// ---------------------------------------------------------------------------
// Folder access for comparison, copying and local assets
// ---------------------------------------------------------------------------

/// A folder held open (see [`pin_directory`]); names below it are resolved one at a time.
pub(super) struct PlatformDir {
    directory: File,
    path: PathBuf,
}

fn map_read_error(error: io::Error) -> SafeReadError {
    match code(&error) {
        Some(f::ERROR_STOPPED_ON_SYMLINK | UNTRUSTED_MOUNT_POINT) => SafeReadError::Symlink,
        Some(f::ERROR_DIRECTORY) => SafeReadError::SpecialFile,
        _ if error.kind() == io::ErrorKind::PermissionDenied => SafeReadError::PermissionDenied,
        _ => SafeReadError::Io(error),
    }
}

fn map_write_error(error: io::Error) -> super::SafeWriteError {
    use super::SafeWriteError as W;
    match code(&error) {
        Some(f::ERROR_STOPPED_ON_SYMLINK | UNTRUSTED_MOUNT_POINT) => W::Symlink,
        Some(f::ERROR_DIRECTORY) => W::SpecialFile,
        Some(f::ERROR_ALREADY_EXISTS | f::ERROR_FILE_EXISTS) => W::AlreadyExists,
        Some(f::ERROR_FILE_NOT_FOUND | f::ERROR_PATH_NOT_FOUND) => W::MissingTarget,
        Some(f::ERROR_NOT_SUPPORTED | f::ERROR_INVALID_FUNCTION | f::ERROR_INVALID_PARAMETER) => {
            W::UnsupportedPlatform
        }
        _ if error.kind() == io::ErrorKind::PermissionDenied => W::PermissionDenied,
        _ => W::Io(error),
    }
}

fn map_attributes(error: SaveError) -> super::SafeWriteError {
    match error {
        SaveError::Failed { error, .. } => map_write_error(error),
        SaveError::Conflict(Conflict::FileChanged) => {
            super::SafeWriteError::Conflict("the file changed".to_owned())
        }
        other => super::SafeWriteError::AttributesNotKept(other.to_string()),
    }
}

fn entry_meta(meta: &OsMetadata) -> super::DirEntryMeta {
    let kind = if meta.is_symlink() {
        DirEntryKind::Symlink
    } else if meta.is_dir() {
        DirEntryKind::Dir
    } else {
        DirEntryKind::File
    };
    super::DirEntryMeta {
        dev: meta.dev(),
        ino: meta.ino(),
        mode: meta.mode(),
        uid: meta.uid(),
        gid: meta.gid(),
        nlink: meta.nlink(),
        size: meta.len(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ctime_sec: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
        kind,
    }
}

impl PlatformDir {
    pub(super) fn open_root(path: &Path) -> Result<Self, SafeReadError> {
        let path = std::path::absolute(path).map_err(map_read_error)?;
        let directory = pin_directory(&path).map_err(map_read_error)?;
        Ok(Self { directory, path })
    }

    fn child(&self, name: &OsStr) -> io::Result<PathBuf> {
        check_name(name)?;
        Ok(self.path.join(name))
    }

    fn open_child_dir(&self, name: &OsStr) -> io::Result<Self> {
        let path = self.child(name)?;
        let directory = open_directory(
            &path,
            fs::FILE_LIST_DIRECTORY | fs::FILE_READ_ATTRIBUTES,
            fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE,
        )?;
        Ok(Self { directory, path })
    }

    pub(super) fn open_subdir(&self, name: &OsStr) -> Result<Self, SafeReadError> {
        // Callers name the folder itself this way when there is nothing to go down into.
        if name == "." {
            return Self::open_root(&self.path);
        }
        self.open_child_dir(name).map_err(map_read_error)
    }

    pub(super) fn read_entries(&self) -> Result<Vec<(OsString, DirEntryKind)>, SafeReadError> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.path).map_err(map_read_error)? {
            let entry = entry.map_err(map_read_error)?;
            let kind = entry.file_type().map_err(map_read_error)?;
            let kind = if kind.is_symlink() {
                DirEntryKind::Symlink
            } else if kind.is_dir() {
                DirEntryKind::Dir
            } else if kind.is_file() {
                DirEntryKind::File
            } else {
                DirEntryKind::Special
            };
            out.push((entry.file_name(), kind));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    pub(super) fn read_file_limited(
        &self,
        name: &OsStr,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, Option<std::time::SystemTime>), SafeReadError> {
        super::read_regular_file_limited(&self.child(name).map_err(map_read_error)?, max_bytes)
    }

    pub(super) fn identity(&self) -> io::Result<(u64, u64)> {
        let meta = file_metadata(&self.directory)?;
        Ok((meta.dev(), meta.ino()))
    }

    pub(super) fn open_parent_dir(&self) -> Result<Self, SafeReadError> {
        // As `/..` does on Unix, the root leads to itself.
        Self::open_root(self.path.parent().unwrap_or(&self.path))
    }

    pub(super) fn stat_entry(&self, name: &OsStr) -> Result<super::DirEntryMeta, SafeReadError> {
        self.child(name)
            .and_then(|path| symlink_metadata(&path))
            .map(|meta| entry_meta(&meta))
            .map_err(map_read_error)
    }

    pub(super) fn open_file_nofollow(
        &self,
        name: &OsStr,
    ) -> Result<(File, super::DirEntryMeta), SafeReadError> {
        let file = self
            .child(name)
            .and_then(|path| open_file(&path, fs::FILE_GENERIC_READ, SHARE_ALL))
            .map_err(map_read_error)?;
        let meta = entry_meta(&file_metadata(&file).map_err(map_read_error)?);
        match meta.kind {
            DirEntryKind::File => Ok((file, meta)),
            DirEntryKind::Symlink => Err(SafeReadError::Symlink),
            _ => Err(SafeReadError::SpecialFile),
        }
    }

    pub(super) fn ensure_subdir_nofollow(
        &self,
        name: &OsStr,
    ) -> Result<(Self, bool), super::SafeWriteError> {
        let path = self.child(name).map_err(map_write_error)?;
        let created = match std::fs::create_dir(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(map_write_error(error)),
        };
        Ok((self.open_child_dir(name).map_err(map_write_error)?, created))
    }

    pub(super) fn create_temp_exclusive(
        &self,
        prefix: &str,
    ) -> Result<PlatformTempFile, super::SafeWriteError> {
        PlatformTempFile::new(Temporary::exclusive(&self.path, prefix).map_err(map_write_error)?)
            .map_err(map_write_error)
    }

    pub(super) fn publish_new_exclusive(
        &self,
        temp: &mut PlatformTempFile,
        target_name: &OsStr,
    ) -> Result<(), super::SafeWriteError> {
        let target = self.child(target_name).map_err(map_write_error)?;
        rename_open_file(&temp.file, &target, false).map_err(map_write_error)?;
        temp.inner.cleanup = false;
        Ok(())
    }

    pub(super) fn keep_attributes_of(
        &self,
        temp: &mut PlatformTempFile,
        target_name: &OsStr,
    ) -> Result<(), super::SafeWriteError> {
        let target = self.child(target_name).map_err(map_write_error)?;
        if symlink_metadata(&target)
            .map_err(map_write_error)?
            .readonly()
        {
            return Err(super::SafeWriteError::ReadOnly);
        }
        let kept = read_attributes(&target, SaveStage::Inspect).map_err(map_attributes)?;
        let made = file_metadata(&temp.file).map_err(map_write_error)?;
        let refused = |what: &str| super::SafeWriteError::AttributesNotKept(what.to_owned());
        if !same_encryption(made.attributes(), kept.attributes) {
            return Err(refused("encryption"));
        }
        let storage = fs::FILE_ATTRIBUTE_COMPRESSED
            | fs::FILE_ATTRIBUTE_SPARSE_FILE
            | fs::FILE_ATTRIBUTE_OFFLINE
            | fs::FILE_ATTRIBUTE_RECALL_ON_OPEN
            | fs::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        if (made.attributes() ^ kept.attributes) & storage != 0 {
            return Err(refused("compressed, sparse or online-only file"));
        }
        if !temp.same_owner_as(&target).map_err(map_write_error)? {
            return Err(refused("owner"));
        }
        kept.access
            .apply(&temp.file)
            .map_err(|error| super::SafeWriteError::AttributesNotKept(error.to_string()))?;
        temp.kept = Some(kept);
        Ok(())
    }

    /// Afterwards `temp.name()` is the name of the previous content, as after the exchange on
    /// macOS. The target's access control list stays as it was.
    pub(super) fn swap_existing_atomic(
        &self,
        temp: &mut PlatformTempFile,
        target_name: &OsStr,
    ) -> Result<(), super::SafeWriteError> {
        let target = self.child(target_name).map_err(map_write_error)?;
        let target = name_on_disk(&target).map_err(map_write_error)?;
        if temp.kept.is_none() {
            self.keep_attributes_of(temp, target_name)?;
            temp.apply_kept_attributes()?;
        }
        // As in a save: nobody can write to the file while it is replaced, and what was kept
        // must still be what the file has.
        let _held = hold_original(&target, SaveStage::Recheck).map_err(map_attributes)?;
        let now = read_attributes(&target, SaveStage::Recheck).map_err(map_attributes)?;
        if !temp
            .kept
            .as_ref()
            .map_or(Ok(false), |kept| kept.same(&now))
            .map_err(map_write_error)?
            || !temp.same_owner_as(&target).map_err(map_write_error)?
        {
            return Err(super::SafeWriteError::Conflict(
                "attributes changed before the replacement".to_owned(),
            ));
        }
        let previous = match exchange(&self.path, &temp.file, &target) {
            Ok(previous) => previous,
            Err((error, kept)) => {
                let Some(kept) = kept else {
                    return Err(map_write_error(error));
                };
                temp.inner.cleanup = false;
                return Err(map_write_error(io::Error::other(format!(
                    "{error} (the result is not known; the previous file may be {})",
                    kept.display()
                ))));
            }
        };
        temp.inner.cleanup = false;
        temp.name = previous
            .file_name()
            .map(OsStr::to_os_string)
            .unwrap_or_default();
        temp.inner.path = previous;
        Ok(())
    }

    pub(super) fn unlink_verified_entry(
        &self,
        name: &OsStr,
        expected_dev: u64,
        expected_ino: u64,
    ) -> Result<(), super::SafeWriteError> {
        let expected = Identity {
            device: expected_dev,
            inode: expected_ino,
        };
        let path = self.child(name).map_err(map_write_error)?;
        match delete_if_identity(&path, expected) {
            Ok(true) => Ok(()),
            Ok(false) => Err(super::SafeWriteError::Conflict(
                "entry identity mismatch before unlink".to_owned(),
            )),
            Err(error) => Err(map_write_error(error)),
        }
    }

    pub(super) fn sync_dir(&self) -> io::Result<()> {
        flush_directory(&self.path)
    }
}

pub(super) struct PlatformTempFile {
    inner: Temporary,
    /// The same open file as `inner.file` (which its cleanup uses).
    file: File,
    name: OsString,
    /// Of the file it is to replace (`keep_attributes_of`).
    kept: Option<Attributes>,
}

impl PlatformTempFile {
    fn new(inner: Temporary) -> io::Result<Self> {
        let file = inner.file()?.try_clone()?;
        let name = inner
            .path
            .file_name()
            .map(OsStr::to_os_string)
            .unwrap_or_default();
        Ok(Self {
            inner,
            file,
            name,
            kept: None,
        })
    }

    pub(super) fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    pub(super) fn file(&self) -> &File {
        &self.file
    }

    pub(super) fn name(&self) -> &OsStr {
        &self.name
    }

    pub(super) fn identity(&self) -> (u64, u64) {
        (self.inner.identity.device, self.inner.identity.inode)
    }

    /// Only the write permission exists here (the read-only attribute); who may read the file is
    /// decided by the folder's access control list.
    pub(super) fn set_mode(&self, mode: u32) -> io::Result<()> {
        let mut permissions = self.file.metadata()?.permissions();
        permissions.set_readonly(mode & 0o222 == 0);
        self.file.set_permissions(permissions)
    }

    /// Without privileges a file cannot be given to somebody else.
    fn same_owner_as(&self, path: &Path) -> io::Result<bool> {
        let other = open_file(path, fs::READ_CONTROL, SHARE_ALL)?;
        AccessList::same_owner(&self.file, &other)
    }

    pub(super) fn apply_kept_attributes(&self) -> Result<(), super::SafeWriteError> {
        self.kept.as_ref().map_or(Ok(()), |kept| {
            kept.apply(&self.inner).map_err(map_attributes)
        })
    }

    pub(super) fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    pub(super) fn disarm_cleanup(&mut self) {
        self.inner.cleanup = false;
    }
}

// ---------------------------------------------------------------------------
// Momiji's own files
// ---------------------------------------------------------------------------

/// Opens a regular file for reading without following a link at its last name.
pub(super) fn open_regular_nofollow(path: &Path) -> Result<File, SafeReadError> {
    let file = open_file(path, fs::FILE_GENERIC_READ, SHARE_ALL).map_err(map_read_error)?;
    let meta = file_metadata(&file).map_err(map_read_error)?;
    if meta.is_symlink() {
        return Err(SafeReadError::Symlink);
    }
    if !meta.is_file() {
        return Err(SafeReadError::SpecialFile);
    }
    Ok(file)
}

/// The system releases the lock when the process ends in any way: it is the open handle itself.
pub(crate) fn try_lock_exclusive_file(lock_path: &Path) -> io::Result<Option<File>> {
    let lock_path = std::path::absolute(lock_path)?;
    let _parent = Parent::open(&lock_path)?;
    let opened = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(fs::FILE_SHARE_READ)
        .custom_flags(fs::FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&lock_path);
    let file = match opened {
        Ok(file) => file,
        Err(error) if code(&error) == Some(f::ERROR_SHARING_VIOLATION) => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file_metadata(&file)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "lock target is not a single-link regular file",
        ));
    }
    Ok(Some(file))
}

pub(crate) fn write_private_durable(
    target: &Path,
    bytes: &[u8],
    exclusive: bool,
) -> io::Result<()> {
    write_private_durable_streaming(target, exclusive, &mut |out| out.write_all(bytes))
}

/// Writes one of Momiji's own files. Who can read it follows from the folder, which lies in the
/// user's profile and is closed to other users there.
pub(crate) fn write_private_durable_streaming(
    target: &Path,
    exclusive: bool,
    write: &mut dyn FnMut(&mut dyn io::Write) -> io::Result<()>,
) -> io::Result<()> {
    let target = std::path::absolute(target)?;
    let parent = Parent::open(&target)?;
    if !exclusive {
        match symlink_metadata(&target) {
            Ok(meta) if !meta.is_file() || meta.nlink() != 1 => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "existing private target is not a single-link regular file",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let mut temporary = Temporary::exclusive(&parent.directory_path, ".momiji-save-")?;
    let mut file = temporary.file()?;
    write(&mut file)?;
    file.sync_all()?;
    rename_open_file(file, &target, !exclusive)?;
    let flushed = file.sync_all();
    // It has its name now: a failed flush must not remove it.
    temporary.cleanup = false;
    flushed?;
    flush_directory(&parent.directory_path)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PrintIdentity {
    pub(super) parent_dev: u64,
    pub(super) parent_ino: u64,
    pub(super) file_dev: u64,
    pub(super) file_ino: u64,
}

const PRINT_MANIFEST_NAME: &str = ".momiji-print-owners.v1";
const MAX_PRINT_MANIFEST_BYTES: u64 = 512 * 1024;

pub(super) fn create_exclusive_print_file_with_hook(
    target: &Path,
    bytes: &[u8],
    before_publish: impl FnOnce(),
) -> Result<PrintIdentity, super::PrintTempError> {
    use super::PrintTempError as P;
    let target = std::path::absolute(target).map_err(P::Io)?;
    let parent = Parent::open(&target)
        .map_err(|error| P::UnsafeDirectory(format!("target parent directory: {error}")))?;
    let mut temporary =
        Temporary::exclusive(&parent.directory_path, ".momiji-save-").map_err(P::Io)?;
    let mut file = temporary.file().map_err(P::Io)?;
    file.write_all(bytes).map_err(P::Io)?;
    file.sync_all().map_err(P::Io)?;
    before_publish();
    rename_open_file(file, &target, false).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            P::AlreadyExists
        } else {
            P::Io(error)
        }
    })?;
    temporary.cleanup = false;
    Ok(PrintIdentity {
        parent_dev: parent.identity.device,
        parent_ino: parent.identity.inode,
        file_dev: temporary.identity.device,
        file_ino: temporary.identity.inode,
    })
}

pub(super) fn unlink_print_file_if_owned(path: &Path, id: PrintIdentity) -> io::Result<bool> {
    let path = std::path::absolute(path)?;
    let parent = match Parent::open(&path) {
        Ok(parent) => parent,
        Err(error) if no_safe_parent(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    if (parent.identity.device, parent.identity.inode) != (id.parent_dev, id.parent_ino) {
        return Ok(false);
    }
    delete_if_identity(
        &path,
        Identity {
            device: id.file_dev,
            inode: id.file_ino,
        },
    )
}

pub(super) type PrintManifestRead = ((u64, u64), Option<Vec<u8>>);

pub(super) fn read_print_manifest_safely(spool_dir: &Path) -> io::Result<PrintManifestRead> {
    let as_io = |error| match error {
        SafeReadError::Io(error) => error,
        _ => io::Error::new(io::ErrorKind::PermissionDenied, "unsafe spool directory"),
    };
    let dir = PlatformDir::open_root(spool_dir).map_err(as_io)?;
    let id = dir.identity()?;
    let name = OsStr::new(PRINT_MANIFEST_NAME);
    match dir.stat_entry(name) {
        Ok(meta) if meta.nlink != 1 => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "print ownership manifest has more than one name",
            ));
        }
        Ok(_) => {}
        Err(SafeReadError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((id, None));
        }
        Err(error) => return Err(as_io(error)),
    }
    let (bytes, _) = dir
        .read_file_limited(name, MAX_PRINT_MANIFEST_BYTES)
        .map_err(as_io)?;
    Ok((id, Some(bytes)))
}

pub(super) fn write_print_manifest_atomically(
    spool_dir: &Path,
    expected_dir_id: (u64, u64),
    bytes: &[u8],
) -> io::Result<()> {
    let dir = PlatformDir::open_root(spool_dir)
        .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "unsafe spool directory"))?;
    if dir.identity()? != expected_dir_id {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "spool directory identity changed before manifest update",
        ));
    }
    write_private_durable(&dir.path.join(PRINT_MANIFEST_NAME), bytes, false)
}

/// Whether the open `file` lies on a network volume, whatever its path looks like.
pub(crate) fn is_remote(file: &File) -> bool {
    query::<fs::FILE_REMOTE_PROTOCOL_INFO>(file, fs::FileRemoteProtocolInfo).is_ok()
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod tests;
