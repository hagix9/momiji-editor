use super::{Conflict, FileError, SaveError, SaveStage, SaveSteps};
use std::{
    ffi::{CStr, CString, OsStr},
    fs::{File, Metadata},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
};

const MAX_EDITABLE_BYTES: u64 = 128 * 1024 * 1024;
const OPEN_DIR: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
const OPEN_FILE: libc::c_int =
    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Identity {
    device: u64,
    inode: u64,
}

impl From<&Metadata> for Identity {
    fn from(meta: &Metadata) -> Self {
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

impl From<&Metadata> for Stamp {
    fn from(meta: &Metadata) -> Self {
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

impl Stamp {
    /// The exchange syscall can update inode change time.
    fn same_after_exchange(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.uid == other.uid
            && self.gid == other.gid
            && self.mode == other.mode
            && self.size == other.size
            && self.modified == other.modified
    }
}

/// R8-A: the content half of an [`Observed`] snapshot: the exact bytes read
/// or written. (The digest-only form that only direct-SMB saves produced was
/// removed with the NAS freeze; consumers still compare through
/// [`ObservedContent::matches`] / [`ObservedContent::digest`].)
#[derive(Clone)]
pub(super) enum ObservedContent {
    Bytes(crate::OriginalBytes),
}

impl ObservedContent {
    pub(super) fn len(&self) -> u64 {
        match self {
            Self::Bytes(b) => b.len() as u64,
        }
    }

    /// Phase 8-10-1: both are the same immutable bytes in memory (clones of one read), which
    /// needs no hash: hashing a large file twice would stall the GUI thread.
    fn shares_bytes(&self, other: &Self) -> bool {
        let (Self::Bytes(a), Self::Bytes(b)) = (self, other);
        std::ptr::eq(a.as_slice(), b.as_slice())
    }

    /// Exact length and SHA-256 of the content (hashed on demand for bytes).
    pub(super) fn digest(&self) -> (u64, [u8; 32]) {
        match self {
            Self::Bytes(b) => (b.len() as u64, crate::sha256::sha256_bytes(b.as_slice())),
        }
    }

    pub(super) fn bytes(&self) -> Option<&crate::OriginalBytes> {
        match self {
            Self::Bytes(b) => Some(b),
        }
    }

    /// Borrowed expectation for the streaming verifiers.
    pub(super) fn expect(&self) -> Expected<'_> {
        match self {
            Self::Bytes(b) => Expected::Bytes(b.as_slice()),
        }
    }

    /// Exact equality with `current` (bytewise, or exact length + SHA-256).
    pub(super) fn matches(&self, current: &[u8]) -> bool {
        match self {
            Self::Bytes(b) => b.as_slice() == current,
        }
    }
}

/// R8-A: what a streaming verification compares the live file against.
#[derive(Clone, Copy)]
pub(super) enum Expected<'a> {
    Bytes(&'a [u8]),
}

impl Expected<'_> {
    fn len(&self) -> u64 {
        match self {
            Self::Bytes(b) => b.len() as u64,
        }
    }
}

#[derive(Clone)]
pub(super) struct Observed {
    parent: Identity,
    stamp: Stamp,
    content: ObservedContent,
}

impl Observed {
    /// Returns the `(dev, ino)` identity captured when this snapshot was opened or last saved
    /// without issuing any filesystem syscall (Phase 8-6-2B A-01 / B-02).
    pub(super) fn cached_identity(&self) -> Option<(u64, u64)> {
        Some((self.stamp.identity.device, self.stamp.identity.inode))
    }

    /// Cheap clone of the shared original-byte generation (Arc count increment only).
    /// `None` for a digest-only snapshot (R8-A, after a direct-SMB overwrite):
    /// the caller must re-read and verify instead.
    pub(super) fn original_bytes(&self) -> Option<crate::OriginalBytes> {
        self.content.bytes().cloned()
    }

    /// R8-FC-R1 (R1-02): the same verified generation (parent, stamp and
    /// exact content digest).
    pub(super) fn same_generation(&self, other: &Self) -> bool {
        self.parent == other.parent
            && self.stamp == other.stamp
            && (self.content.shares_bytes(&other.content)
                || self.content_digest() == other.content_digest())
    }

    /// Exact length and SHA-256 of this snapshot's content.
    pub(super) fn content_digest(&self) -> (u64, [u8; 32]) {
        self.content.digest()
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

    /// Exact length of this snapshot's content (no hashing).
    pub(super) fn content_len(&self) -> u64 {
        self.content.len()
    }

    /// R8-D: identity and mtime of the object this snapshot describes. For a
    /// direct-SMB publish that is the published object (`DirectFresh`, whose
    /// mtime has microsecond resolution); otherwise the verified stamp.
    pub(super) fn published_identity(
        &self,
    ) -> Option<(u64, u64, Option<std::time::SystemTime>, bool)> {
        let at = |sec: i64, nsec: i64| {
            if sec < 0 {
                return None;
            }
            std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(
                sec as u64,
                nsec.clamp(0, 999_999_999) as u32,
            ))
        };
        Some((
            self.stamp.identity.device,
            self.stamp.identity.inode,
            at(self.stamp.modified.0, self.stamp.modified.1),
            false,
        ))
    }

    /// R8-A: turns a digest-only snapshot into one holding `bytes`, after
    /// proving `bytes` are exactly the verified content (length + SHA-256).
    /// Used where a caller must own the bytes (Save As builds a new loaded
    /// generation from what it wrote).
    pub(super) fn with_bytes(mut self, bytes: crate::OriginalBytes) -> Option<Self> {
        if !self.content.matches(bytes.as_slice()) {
            return None;
        }
        self.content = ObservedContent::Bytes(bytes);
        Some(self)
    }

    /// Verifies that THIS exact observed file snapshot (opened with `O_NOFOLLOW`, verified as
    /// a regular non-symlink file with `nlink == 1` and stable pre/post-read `Stamp`) strictly
    /// matches `approved` (`dev`, `ino`, `size`, `modified`, `mode`, and `observed_sha256`
    /// computed directly from `self.bytes`) without performing any second filesystem open or read
    /// (B-A4-R1-01 / A-4-R3 §5).
    pub(super) fn matches_approved_fingerprint_with_sha256(
        &self,
        approved: &crate::FileFingerprint,
        observed_sha256: &[u8; 32],
    ) -> bool {
        if approved.is_symlink || approved.nlink != 1 {
            return false;
        }
        let Some(expected_sha256) = approved.sha256 else {
            return false;
        };
        if self.stamp.identity.device != approved.dev
            || self.stamp.identity.inode != approved.ino
            || self.stamp.size != approved.size
            || self.content.len() != approved.size
            || self.stamp.mode != approved.mode
        {
            return false;
        }
        let Some(approved_mtime) = approved.modified else {
            return false;
        };
        let observed_mtime = if self.stamp.modified.0 >= 0 {
            std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(
                self.stamp.modified.0 as u64,
                self.stamp.modified.1.clamp(0, 999_999_999) as u32,
            ))
        } else {
            let secs = self.stamp.modified.0.unsigned_abs();
            let nsecs = self.stamp.modified.1.clamp(0, 999_999_999) as u32;
            if nsecs == 0 {
                std::time::UNIX_EPOCH.checked_sub(std::time::Duration::new(secs, 0))
            } else {
                std::time::UNIX_EPOCH.checked_sub(std::time::Duration::new(
                    secs.saturating_sub(1),
                    1_000_000_000 - nsecs,
                ))
            }
        };
        if observed_mtime != Some(approved_mtime) {
            return false;
        }
        *observed_sha256 == expected_sha256
    }

    pub(super) fn matches_approved_fingerprint(&self, approved: &crate::FileFingerprint) -> bool {
        let (_, observed_sha256) = self.content.digest();
        self.matches_approved_fingerprint_with_sha256(approved, &observed_sha256)
    }
}

struct Parent {
    directory: File,
    path: PathBuf,
    name: CString,
    identity: Identity,
    mount: crate::MountIdentity,
}

impl Parent {
    fn open(path: &Path) -> io::Result<Self> {
        if path.as_os_str().as_bytes().last() == Some(&b'/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file path ends with a directory separator",
            ));
        }
        let Some(parent) = path.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path has no containing directory",
            ));
        };
        let Some(name) = path.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path has no file name",
            ));
        };
        let name = to_cstring(name)?;
        let mut directory = fd_to_file(
            // SAFETY: The fixed path is NUL terminated. OPEN_DIR does not create files.
            unsafe { libc::open(c"/".as_ptr(), OPEN_DIR) },
        )?;
        for (depth, component) in parent.components().enumerate() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => {
                    let name = to_cstring(name)?;
                    directory = if depth == 1 {
                        open_root_directory(&directory, &name)?
                    } else {
                        open_at(&directory, &name, OPEN_DIR, 0)?
                    };
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "non-normal path component",
                    ));
                }
            }
        }
        let identity = Identity::from(&directory.metadata()?);
        let mount = crate::mount::probe_mount_fd(directory.as_raw_fd())
            .unwrap_or_else(|_| crate::MountIdentity::unknown());
        Ok(Self {
            directory,
            path: path.to_path_buf(),
            name,
            identity,
            mount,
        })
    }

    fn verify_expected_mount(
        &self,
        expected_mount: Option<&crate::MountIdentity>,
        probe: &dyn crate::MountProbe,
    ) -> Result<(), SaveError> {
        let Some(expected) = expected_mount else {
            return Ok(());
        };
        if probe.is_os_probe() {
            // Production OS path: compare `expected_mount` directly against THIS open
            // directory descriptor's `fstatfs(2)` result (B-P8-3-R1-01 / B-P8-3-R2-01).
            if !self.mount.is_verified() || expected.compare_with(&self.mount).is_changed() {
                return Err(SaveError::Conflict(Conflict::MountChanged));
            }
        } else {
            let parent_dir = self.path.parent().unwrap_or(&self.path);
            crate::verify_mount_unchanged_with(probe, expected, parent_dir)
                .map_err(|_| SaveError::Conflict(Conflict::MountChanged))?;
        }
        Ok(())
    }

    fn reopen(&self) -> Result<(), SaveError> {
        self.reopen_checked(None, &crate::OsMountProbe)
    }

    fn reopen_checked(
        &self,
        expected_mount: Option<&crate::MountIdentity>,
        probe: &dyn crate::MountProbe,
    ) -> Result<(), SaveError> {
        match Self::open(&self.path) {
            Ok(current) => {
                if self.mount.compare_with(&current.mount).is_changed() {
                    return Err(SaveError::Conflict(Conflict::MountChanged));
                }
                current.verify_expected_mount(expected_mount, probe)?;
                if current.identity != self.identity {
                    return Err(SaveError::Conflict(Conflict::ParentChanged));
                }
                Ok(())
            }
            Err(error) if no_safe_parent(&error) => {
                Err(SaveError::Conflict(Conflict::ParentChanged))
            }
            Err(error) => Err(failed(SaveStage::Recheck, error)),
        }
    }

    fn atomic_rename(&self, from: &CStr, exclusive: bool) -> io::Result<()> {
        let flag = if exclusive {
            libc::RENAME_EXCL
        } else {
            libc::RENAME_SWAP
        };
        // SAFETY: Both names and the directory descriptor remain valid throughout the syscall.
        let status = unsafe {
            libc::renameatx_np(
                self.directory.as_raw_fd(),
                from.as_ptr(),
                self.directory.as_raw_fd(),
                self.name.as_ptr(),
                flag,
            )
        };
        succeeded(status)
    }
}

fn to_cstring(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
}

fn fd_to_file(fd: libc::c_int) -> io::Result<File> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: The successful open syscall provided a new, owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn succeeded(status: libc::c_int) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_at(
    directory: &File,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<File> {
    fd_to_file(
        // SAFETY: The directory descriptor and terminated name are valid. The mode is supplied
        // for creates and ignored by the kernel otherwise.
        unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                flags,
                mode as libc::c_int,
            )
        },
    )
}

/// Permit macOS's system-created root aliases without following a link during
/// traversal. Ordinary and nested components keep the no-follow policy.
fn open_root_directory(root: &File, name: &CStr) -> io::Result<File> {
    let (relative, absolute) = match name.to_bytes() {
        b"var" => (&b"private/var"[..], &b"/private/var"[..]),
        b"tmp" => (&b"private/tmp"[..], &b"/private/tmp"[..]),
        _ => return open_at(root, name, OPEN_DIR, 0),
    };
    let original_error = match open_at(root, name, OPEN_DIR, 0) {
        Ok(directory) => return Ok(directory),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => error,
        Err(error) => return Err(error),
    };
    let entry = stat_at(root, name)?;
    if entry.st_uid != 0 || entry.st_mode & libc::S_IFMT != libc::S_IFLNK {
        return Err(original_error);
    }
    let mut link = [0u8; 32];
    // SAFETY: The live descriptor, NUL-terminated name, and writable byte
    // buffer are supplied with their original bounds.
    let length = unsafe {
        libc::readlinkat(
            root.as_raw_fd(),
            name.as_ptr(),
            link.as_mut_ptr().cast(),
            link.len(),
        )
    };
    let Ok(length) = usize::try_from(length) else {
        return Err(io::Error::last_os_error());
    };
    if link[..length] != *relative && link[..length] != *absolute {
        return Err(original_error);
    }
    let private = open_at(root, c"private", OPEN_DIR, 0)?;
    open_at(&private, name, OPEN_DIR, 0)
}

fn no_safe_parent(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
    )
}

fn stat_at(directory: &File, name: &CStr) -> io::Result<libc::stat> {
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: The directory and name are live. Metadata is initialized on success.
    succeeded(unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    // SAFETY: fstatat returned successfully.
    Ok(unsafe { metadata.assume_init() })
}

fn map_open(error: io::Error) -> FileError {
    match error.raw_os_error() {
        Some(libc::ELOOP) => FileError::Conflict(Conflict::UnsafePath),
        Some(libc::ENOENT) => FileError::Conflict(Conflict::MissingTarget),
        _ => FileError::Io(error),
    }
}

fn supported_target_with_limit(file: &File, max_bytes: u64) -> Result<Metadata, FileError> {
    let meta = file.metadata().map_err(FileError::Io)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(FileError::Conflict(Conflict::UnsafePath));
    }
    if meta.len() > max_bytes {
        return Err(FileError::TooLarge { maximum: max_bytes });
    }
    Ok(meta)
}

fn supported_target(file: &File) -> Result<Metadata, FileError> {
    supported_target_with_limit(file, MAX_EDITABLE_BYTES)
}

fn observe(parent: &Parent, name: &CStr) -> Result<(File, Observed), FileError> {
    observe_with_limit(parent, name, MAX_EDITABLE_BYTES)
}

fn observe_with_limit(
    parent: &Parent,
    name: &CStr,
    max_bytes: u64,
) -> Result<(File, Observed), FileError> {
    observe_with_limit_and_hook(parent, name, max_bytes, || {})
}

fn observe_with_limit_and_hook(
    parent: &Parent,
    name: &CStr,
    max_bytes: u64,
    mut after_read_hook: impl FnMut(),
) -> Result<(File, Observed), FileError> {
    let named = stat_at(&parent.directory, name).map_err(map_open)?;
    if named.st_mode & libc::S_IFMT != libc::S_IFREG || named.st_nlink != 1 {
        return Err(FileError::Conflict(Conflict::UnsafePath));
    }
    let mut file = open_at(&parent.directory, name, OPEN_FILE, 0).map_err(map_open)?;
    let stamp = Stamp::from(&supported_target_with_limit(&file, max_bytes)?);
    if stamp.identity.inode != named.st_ino || stamp.identity.device != named.st_dev as u64 {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    // Pre-allocate exact capacity for `stamp.size` and read at most `max_bytes` into `bytes`,
    // then probe 1 extra byte into a stack buffer so `read_to_end` never triggers a doubling
    // reallocation at EOF when `bytes.len() == bytes.capacity()` (B-A3-R2-01).
    let initial_cap =
        usize::try_from(stamp.size).map_err(|_| FileError::TooLarge { maximum: max_bytes })?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(initial_cap)
        .map_err(|_| FileError::TooLarge { maximum: max_bytes })?;
    let mut remaining = max_bytes;
    let mut chunk = [0u8; 8192];
    while remaining > 0 {
        let to_read = (remaining as usize).min(chunk.len());
        let n = file.read(&mut chunk[..to_read]).map_err(FileError::Io)?;
        if n == 0 {
            break;
        }
        if bytes.len().saturating_add(n) > initial_cap {
            return Err(FileError::Conflict(Conflict::FileChanged));
        }
        bytes.extend_from_slice(&chunk[..n]);
        remaining -= n as u64;
    }
    if remaining == 0 {
        let mut probe = [0u8; 1];
        if file.read(&mut probe).map_err(FileError::Io)? > 0 {
            return Err(FileError::TooLarge { maximum: max_bytes });
        }
    }
    if bytes.len() as u64 > max_bytes {
        return Err(FileError::TooLarge { maximum: max_bytes });
    }
    after_read_hook();
    let again = Stamp::from(&supported_target_with_limit(&file, max_bytes)?);
    let current = open_at(&parent.directory, name, OPEN_FILE, 0)
        .map_err(|_| FileError::Conflict(Conflict::FileChanged))?;
    if stamp != again
        || stamp != Stamp::from(&supported_target_with_limit(&current, max_bytes)?)
        || stamp.size != bytes.len() as u64
    {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok((
        file,
        Observed {
            parent: parent.identity,
            stamp,
            content: ObservedContent::Bytes(crate::OriginalBytes::from_vec(bytes)),
        },
    ))
}

/// Bounded-memory equivalent of `observe()` for the strict-save rechecks: verifies that `name`
/// is still the same regular, non-symlink, single-link file and that its exact bytes equal
/// `expected_bytes`, reading at most 64 KiB at a time (never materializing the file).
///
/// Equivalence to `observe() + compare()`: the same `stat_at`/`O_NOFOLLOW` open, `Stamp`
/// pre/post stability checks and inode/dev identity checks are performed, and byte equality is
/// checked chunk-by-chunk with an exact length check, so no weaker condition than full byte
/// equality is accepted.
fn verify_observed_streaming(
    parent: &Parent,
    name: &CStr,
    expected: Expected<'_>,
    expected_identity: Option<Identity>,
    max_bytes: u64,
) -> Result<(File, Stamp), FileError> {
    let named = stat_at(&parent.directory, name).map_err(map_open)?;
    if named.st_mode & libc::S_IFMT != libc::S_IFREG || named.st_nlink != 1 {
        return Err(FileError::Conflict(Conflict::UnsafePath));
    }
    let mut file = open_at(&parent.directory, name, OPEN_FILE, 0).map_err(map_open)?;
    let stamp = Stamp::from(&supported_target_with_limit(&file, max_bytes)?);
    if stamp.identity.inode != named.st_ino || stamp.identity.device != named.st_dev as u64 {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    if let Some(identity) = expected_identity
        && stamp.identity != identity
    {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    let expected_len = expected.len();
    if expected_len > max_bytes || stamp.size != expected_len {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    let mut chunk = [0u8; 64 * 1024];
    let mut offset = 0usize;
    loop {
        let n = file.read(&mut chunk).map_err(FileError::Io)?;
        if n == 0 {
            break;
        }
        let end = offset.saturating_add(n);
        if end as u64 > expected_len {
            return Err(FileError::Conflict(Conflict::FileChanged));
        }
        let Expected::Bytes(bytes) = expected;
        if chunk[..n] != bytes[offset..end] {
            return Err(FileError::Conflict(Conflict::FileChanged));
        }
        offset = end;
    }
    if offset as u64 != expected_len {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    let again = Stamp::from(&supported_target_with_limit(&file, max_bytes)?);
    let current = open_at(&parent.directory, name, OPEN_FILE, 0)
        .map_err(|_| FileError::Conflict(Conflict::FileChanged))?;
    if stamp != again || stamp != Stamp::from(&supported_target_with_limit(&current, max_bytes)?) {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok((file, stamp))
}

/// Strictly verifies that the live file matches an approved conflict fingerprint using a fixed
/// 64 KiB hash stream (no second full-file buffer) and a stable stamp before/after (R4 E-01).
fn verify_approved_streaming(
    parent: &Parent,
    name: &CStr,
    approved: &crate::FileFingerprint,
    max_bytes: u64,
) -> Result<(File, Stamp), FileError> {
    if approved.is_symlink || approved.nlink != 1 {
        return Err(FileError::Conflict(Conflict::UnsafePath));
    }
    let Some(expected_sha256) = approved.sha256 else {
        return Err(FileError::Conflict(Conflict::FileChanged));
    };
    let named = stat_at(&parent.directory, name).map_err(map_open)?;
    if named.st_mode & libc::S_IFMT != libc::S_IFREG || named.st_nlink != 1 {
        return Err(FileError::Conflict(Conflict::UnsafePath));
    }
    let mut file = open_at(&parent.directory, name, OPEN_FILE, 0).map_err(map_open)?;
    let stamp = Stamp::from(&supported_target_with_limit(&file, max_bytes)?);
    if stamp.identity.inode != named.st_ino || stamp.identity.device != named.st_dev as u64 {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    if !stamp_matches_approved(&stamp, approved) {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    let mut hasher = crate::Sha256::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut offset = 0u64;
    loop {
        let n = file.read(&mut chunk).map_err(FileError::Io)?;
        if n == 0 {
            break;
        }
        offset = offset.saturating_add(n as u64);
        if offset > approved.size {
            return Err(FileError::Conflict(Conflict::FileChanged));
        }
        hasher.update(&chunk[..n]);
    }
    if offset != approved.size || hasher.finalize() != expected_sha256 {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    let again = Stamp::from(&supported_target_with_limit(&file, max_bytes)?);
    let current = open_at(&parent.directory, name, OPEN_FILE, 0)
        .map_err(|_| FileError::Conflict(Conflict::FileChanged))?;
    if stamp != again || stamp != Stamp::from(&supported_target_with_limit(&current, max_bytes)?) {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok((file, stamp))
}

fn stamp_matches_approved(stamp: &Stamp, approved: &crate::FileFingerprint) -> bool {
    if approved.is_symlink || approved.nlink != 1 {
        return false;
    }
    if stamp.identity.device != approved.dev
        || stamp.identity.inode != approved.ino
        || stamp.size != approved.size
        || stamp.mode != approved.mode
    {
        return false;
    }
    let Some(approved_mtime) = approved.modified else {
        return false;
    };
    let observed_mtime = if stamp.modified.0 >= 0 {
        std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(
            stamp.modified.0 as u64,
            stamp.modified.1.clamp(0, 999_999_999) as u32,
        ))
    } else {
        let secs = stamp.modified.0.unsigned_abs();
        let nsecs = stamp.modified.1.clamp(0, 999_999_999) as u32;
        if nsecs == 0 {
            std::time::UNIX_EPOCH.checked_sub(std::time::Duration::new(secs, 0))
        } else {
            std::time::UNIX_EPOCH.checked_sub(std::time::Duration::new(
                secs.saturating_sub(1),
                1_000_000_000 - nsecs,
            ))
        }
    };
    observed_mtime == Some(approved_mtime)
}

pub(super) fn open(path: &Path) -> Result<(PathBuf, Observed, crate::OriginalBytes), FileError> {
    open_limited(path, MAX_EDITABLE_BYTES)
}

pub(super) fn open_limited(
    path: &Path,
    max_bytes: u64,
) -> Result<(PathBuf, Observed, crate::OriginalBytes), FileError> {
    let limit = max_bytes.min(MAX_EDITABLE_BYTES);
    let path = std::path::absolute(path).map_err(FileError::Io)?;
    let parent = Parent::open(&path).map_err(|error| {
        if no_safe_parent(&error) {
            FileError::Conflict(Conflict::UnsafePath)
        } else {
            FileError::Io(error)
        }
    })?;
    let (_, observed) = observe_with_limit(&parent, &parent.name, limit)?;
    let Some(bytes) = observed.original_bytes() else {
        return Err(FileError::Conflict(Conflict::FileChanged));
    };
    Ok((path, observed, bytes))
}

/// External-change decision for [`verify_current_streaming`].
/// Exact content plus the strict stamp; the caller has already proven the
/// parent identity and a regular, single-link target.
fn current_matches_before(current_stamp: &Stamp, current_bytes: &[u8], before: &Observed) -> bool {
    if !before.content.matches(current_bytes) {
        return false;
    }
    stamp_matches_before(current_stamp, before)
}

/// The stamp half of [`current_matches_before`], for callers that already
/// proved the content by a streaming comparison.
fn stamp_matches_before(current_stamp: &Stamp, before: &Observed) -> bool {
    *current_stamp == before.stamp
}

/// Bounded-memory variant of [`verify_current`]: compares the live file against the immutable
/// observed generation with a fixed 64 KiB scratch buffer instead of materializing a second full
/// copy (Phase 8-6-2B-R3E Work D).
pub(super) fn verify_current_streaming(path: &Path, before: &Observed) -> Result<(), FileError> {
    verify_current_streaming_once(path, before)
}

/// [`verify_current_streaming`] for the window-activation check, which runs
/// on a background executor (never the GUI thread; it may sleep).
pub(super) fn verify_current_streaming_for_activation(
    path: &Path,
    before: &Observed,
) -> Result<(), FileError> {
    verify_current_streaming_once(path, before)
}

fn verify_current_streaming_once(path: &Path, before: &Observed) -> Result<(), FileError> {
    let parent = Parent::open(path).map_err(|error| {
        if no_safe_parent(&error) {
            FileError::Conflict(Conflict::ParentChanged)
        } else {
            FileError::Io(error)
        }
    })?;
    if parent.identity != before.parent {
        return Err(FileError::Conflict(Conflict::ParentChanged));
    }
    let (_, stamp) = verify_observed_streaming(
        &parent,
        &parent.name,
        before.content.expect(),
        None,
        MAX_EDITABLE_BYTES,
    )?;
    // Content was already proven equal by the streaming comparison above.
    if !stamp_matches_before(&stamp, before) {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok(())
}

/// Phase 8-10-1: proves that the live file holds exactly `before`'s bytes with the same mode,
/// owner and group, and returns the snapshot bound to the file's current stamp and folder.
pub(super) fn verify_same_content(path: &Path, before: &Observed) -> Result<Observed, FileError> {
    let parent = Parent::open(path).map_err(|error| {
        if no_safe_parent(&error) {
            FileError::Conflict(Conflict::ParentChanged)
        } else {
            FileError::Io(error)
        }
    })?;
    let (_, stamp) = verify_observed_streaming(
        &parent,
        &parent.name,
        before.content.expect(),
        None,
        MAX_EDITABLE_BYTES,
    )?;
    if stamp.mode != before.stamp.mode
        || stamp.uid != before.stamp.uid
        || stamp.gid != before.stamp.gid
    {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok(Observed {
        parent: parent.identity,
        stamp,
        content: before.content.clone(),
    })
}

/// R8-A: reads the live file once and proves it is exactly `before`
/// (parent identity, content digest, stamp). Returns a snapshot that holds
/// the bytes, for callers that need them after a digest-only generation.
pub(super) fn read_verified(path: &Path, before: &Observed) -> Result<Observed, FileError> {
    let parent = Parent::open(path).map_err(|error| {
        if no_safe_parent(&error) {
            FileError::Conflict(Conflict::ParentChanged)
        } else {
            FileError::Io(error)
        }
    })?;
    if parent.identity != before.parent {
        return Err(FileError::Conflict(Conflict::ParentChanged));
    }
    let (_, observed) = observe(&parent, &parent.name)?;
    let Some(bytes) = observed.original_bytes() else {
        return Err(FileError::Conflict(Conflict::FileChanged));
    };
    if !current_matches_before(&observed.stamp, bytes.as_slice(), before) {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    before
        .clone()
        .with_bytes(bytes)
        .ok_or(FileError::Conflict(Conflict::FileChanged))
}

struct Temporary<'a> {
    parent: &'a Parent,
    file: File,
    name: CString,
    identity: Identity,
    cleanup: bool,
    /// What a leftover is reported as (review M-2).
    kind: crate::file::KeptKind,
}

impl<'a> Temporary<'a> {
    fn exclusive(parent: &'a Parent) -> io::Result<Self> {
        for _ in 0..32 {
            let mut random = [0u8; 16];
            // SAFETY: The buffer is writable for the given size.
            unsafe { libc::arc4random_buf(random.as_mut_ptr().cast(), random.len()) };
            let id = u128::from_ne_bytes(random);
            let name = CString::new(format!(".momiji-save-{id:032x}"))
                .expect("generated name is NUL free");
            let flags =
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            // A temporary that is created but cannot be identified is
            // reported where it cannot be removed safely (network volumes).
            let network = is_network_volume(&parent.directory);
            match open_at(&parent.directory, &name, flags, 0o600) {
                Ok(file) => {
                    let meta = match file.metadata() {
                        Ok(meta) => meta,
                        Err(error) => {
                            // Review M-4: created but unidentified: left
                            // in place and reported (durably and now).
                            if network {
                                crate::file::note_kept_temporary(
                                    parent
                                        .path
                                        .with_file_name(OsStr::from_bytes(name.to_bytes())),
                                    crate::file::KeptKind::Temporary,
                                );
                            }
                            return Err(error);
                        }
                    };
                    let identity = Identity::from(&meta);
                    return Ok(Self {
                        parent,
                        file,
                        name,
                        identity,
                        cleanup: true,
                        kind: crate::file::KeptKind::Temporary,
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

    fn recovery_path(&self) -> PathBuf {
        self.parent
            .path
            .with_file_name(OsStr::from_bytes(self.name.to_bytes()))
    }

    /// R8-C (F-2): removes the entry only if it is still `identity`
    /// (see [`unlink_owned_entry`]). `Kept` is returned as an error.
    fn remove_owned(&self, identity: Identity) -> io::Result<UnlinkOutcome> {
        match unlink_owned_entry(&self.parent.directory, &self.name, identity) {
            UnlinkOutcome::Kept(error) => Err(error),
            other => Ok(other),
        }
    }
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        // R8-C (F-2): never a name-based check-then-unlink. FC-01: whatever
        // could not be removed safely is left and reported, never hidden.
        if self.cleanup {
            let outcome = unlink_owned_entry(&self.parent.directory, &self.name, self.identity);
            report_unremoved(&outcome, self.kind, || self.recovery_path());
        }
    }
}

/// R8-FC FC-01: records an entry that [`unlink_owned_entry`] left in place
/// (`Kept`) or could not put back (`Stranded`, `NotOurs` with a stranded
/// path) so the user is told; removed and vanished entries need nothing.
fn report_unremoved(
    outcome: &UnlinkOutcome,
    own: crate::file::KeptKind,
    at_name: impl FnOnce() -> PathBuf,
) {
    use crate::file::{KeptKind, note_kept_temporary};
    match outcome {
        UnlinkOutcome::Removed
        | UnlinkOutcome::Gone
        | UnlinkOutcome::NotOurs { stranded: None } => {}
        UnlinkOutcome::Kept(_) => note_kept_temporary(at_name(), own),
        UnlinkOutcome::Stranded(path) => note_kept_temporary(path.clone(), own),
        // Someone else's object, stranded in our quarantine: never "ours".
        UnlinkOutcome::NotOurs {
            stranded: Some(path),
        } => note_kept_temporary(path.clone(), KeptKind::Unidentified),
    }
}

/// R8-C (F-2): outcome of [`unlink_owned_entry`].
#[derive(Debug)]
pub(super) enum UnlinkOutcome {
    /// Our object was moved into a private quarantine directory, verified
    /// there and unlinked.
    Removed,
    /// Nothing is at the name any more.
    Gone,
    /// Something else was at the name. It was put back (or, if that failed,
    /// left at `stranded`); nothing was unlinked.
    NotOurs { stranded: Option<PathBuf> },
    /// A safe removal is not possible here (no private quarantine directory
    /// could be made, or the unlink failed and the object was put back). The
    /// entry is left untouched.
    Kept(io::Error),
    /// Our object was moved into the quarantine directory but could neither
    /// be unlinked nor put back; it is still complete at this path.
    Stranded(PathBuf),
}

#[cfg(test)]
thread_local! {
    /// Test hook (per thread, review L-4): makes the exclusive rename fail
    /// with ENOTSUP only for the test that sets it.
    pub(super) static FORCE_EXCL_RENAME_ENOTSUP: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// True when the volume of `dir` is not a local one (smbfs and other network
/// mounts: there `RENAME_EXCL` is ENOTSUP and client-side mode/ACL checks do
/// not describe the server's access control).
fn is_network_volume(dir: &File) -> bool {
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid descriptor and writable statfs buffer.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), &mut sfs) } != 0 {
        return false;
    }
    sfs.f_flags & libc::MNT_LOCAL as u32 == 0
}

/// R8-C (F-2): removes the directory entry `name` ONLY if it is the object
/// `expected`, without a name-based check-then-unlink race against other
/// users. macOS has no unlink-by-descriptor, so the entry is first moved
/// (exclusive rename) into a fresh quarantine directory that only this user
/// can modify (mode 0700, owner verified, inherited ACL entries cleared), and
/// it is identified and unlinked THERE. A foreign object that won the race
/// for the name is moved back and never unlinked. Processes running as the
/// same user (or root) are not excluded by any of this and are out of scope.
/// The only name-based step left is removing the then-empty quarantine
/// directory (a non-empty directory cannot be removed by `rmdir`), after a
/// check (not atomic with the removal) that the name still names a directory
/// this user owns; see [`remove_quarantine`] for the remaining race (FC-A04).
///
/// R8-FC FC-01: where this cannot be done (network volumes, where client-side
/// mode/ACL checks do not describe the server's access control and there is
/// no exclusive rename; local file systems without an exclusive rename or
/// without a private quarantine directory) NOTHING is unlinked: the entry is
/// left in place and `Kept` is returned, so callers can report it. There is
/// no name-based check-then-unlink fallback.
pub(super) fn unlink_owned_entry(parent: &File, name: &CStr, expected: Identity) -> UnlinkOutcome {
    if is_network_volume(parent) {
        return UnlinkOutcome::Kept(io::Error::new(
            io::ErrorKind::Unsupported,
            "no safe removal on a network volume; the temporary file was left in place",
        ));
    }
    let (qname, qdir) = match make_quarantine(parent) {
        Ok(q) => q,
        Err(error) => return UnlinkOutcome::Kept(error),
    };
    let item = c"x";
    #[cfg(test)]
    let forced = FORCE_EXCL_RENAME_ENOTSUP.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let forced = false;
    // SAFETY: both directory descriptors and terminated names are valid.
    let moved = if forced {
        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
    } else {
        succeeded(unsafe {
            libc::renameatx_np(
                parent.as_raw_fd(),
                name.as_ptr(),
                qdir.as_raw_fd(),
                item.as_ptr(),
                libc::RENAME_EXCL,
            )
        })
    };
    let outcome = match moved {
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => UnlinkOutcome::Gone,
        // A local volume without an exclusive rename (ENOTSUP/EINVAL) or any
        // other failure: nothing was moved, so nothing is unlinked (FC-01).
        Err(error) => UnlinkOutcome::Kept(error),
        Ok(()) => match stat_at(&qdir, item) {
            Ok(st)
                if st.st_mode & libc::S_IFMT == libc::S_IFREG
                    && st.st_dev as u64 == expected.device
                    && st.st_ino == expected.inode =>
            {
                // SAFETY: valid descriptor and name; only this user can
                // change entries of the quarantine directory.
                match succeeded(unsafe { libc::unlinkat(qdir.as_raw_fd(), item.as_ptr(), 0) }) {
                    Ok(()) => UnlinkOutcome::Removed,
                    Err(error) => {
                        // Put it back; if that fails, report where it is.
                        // SAFETY: as above.
                        let back = succeeded(unsafe {
                            libc::renameatx_np(
                                qdir.as_raw_fd(),
                                item.as_ptr(),
                                parent.as_raw_fd(),
                                name.as_ptr(),
                                libc::RENAME_EXCL,
                            )
                        });
                        match back {
                            Ok(()) => UnlinkOutcome::Kept(error),
                            Err(_) => {
                                UnlinkOutcome::Stranded(quarantine_path(parent, &qname).join("x"))
                            }
                        }
                    }
                }
            }
            _ => {
                // Not ours: put it back where it was (no replace).
                // SAFETY: as above.
                let back = succeeded(unsafe {
                    libc::renameatx_np(
                        qdir.as_raw_fd(),
                        item.as_ptr(),
                        parent.as_raw_fd(),
                        name.as_ptr(),
                        libc::RENAME_EXCL,
                    )
                });
                UnlinkOutcome::NotOurs {
                    stranded: back.is_err().then(|| quarantine_path(parent, &qname)),
                }
            }
        },
    };
    remove_quarantine(parent, &qname, &qdir);
    outcome
}

fn quarantine_path(parent: &File, qname: &CStr) -> PathBuf {
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most PATH_MAX bytes into `buf`.
    let ok = unsafe { libc::fcntl(parent.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == 0;
    let dir = if ok {
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        PathBuf::from(OsStr::from_bytes(&buf[..end]))
    } else {
        PathBuf::new()
    };
    dir.join(OsStr::from_bytes(qname.to_bytes()))
}

/// Creates `.momiji-rm-<hex>` (exclusive) in `parent` and returns it opened.
/// Fails closed unless it is a directory owned by this user, on the same
/// device, mode 0700, with no extended ACL entries. (Anything another user
/// managed to place in it before the ACL was cleared cannot be at the one
/// name we use: the move into it is an exclusive rename.)
///
/// R8-FC FC-01: the opened directory is identified (directory, owned by this
/// user, same device, still the object at the name) BEFORE its ACL or mode is
/// changed, and it is removed on failure only once it is known to be ours. A
/// directory another user put at the name in the instant after `mkdirat` is
/// never modified or removed; our own empty directory is then left behind and
/// the error is returned (nothing else is touched).
fn make_quarantine(parent: &File) -> io::Result<(CString, File)> {
    let parent_dev = parent.metadata()?.dev();
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    for _ in 0..8 {
        let mut random = [0u8; 16];
        // SAFETY: the buffer is writable for the given size.
        unsafe { libc::arc4random_buf(random.as_mut_ptr().cast(), random.len()) };
        let qname = CString::new(format!(".momiji-rm-{:032x}", u128::from_ne_bytes(random)))
            .expect("generated name is NUL free");
        // SAFETY: valid directory descriptor and terminated name.
        match succeeded(unsafe { libc::mkdirat(parent.as_raw_fd(), qname.as_ptr(), 0o700) }) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::EEXIST) => continue,
            Err(error) => return Err(error),
        }
        // Not yet identified: on failure nothing is removed by name; the
        // (empty) directory we created is left and reported.
        let left = |error: io::Error| {
            crate::file::note_kept_temporary(
                quarantine_path(parent, &qname),
                crate::file::KeptKind::Unidentified,
            );
            error
        };
        let qdir = open_at(
            parent,
            &qname,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
        .map_err(left)?;
        let meta = qdir.metadata().map_err(left)?;
        let named = stat_at(parent, &qname).map_err(left)?;
        if !meta.is_dir()
            || meta.uid() != euid
            || meta.dev() != parent_dev
            || named.st_ino != meta.ino()
            || named.st_dev as u64 != meta.dev()
        {
            // Not provably the directory we created: leave it untouched.
            return Err(left(io::Error::other(
                "quarantine directory could not be identified; left untouched",
            )));
        }
        // Identified as ours: now make it private.
        let checked = (|| -> io::Result<()> {
            // Inherited ACL entries could let other users change entries.
            // SAFETY: an empty ACL is allocated, applied to our descriptor
            // and freed.
            unsafe {
                let acl = acl_init(0);
                if acl.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let r = acl_set_fd_np(qdir.as_raw_fd(), acl, 0x0000_0100);
                acl_free(acl);
                succeeded(r)?;
                succeeded(libc::fchmod(qdir.as_raw_fd(), 0o700))?;
            }
            let meta = qdir.metadata()?;
            if meta.uid() != euid || meta.mode() & 0o7777 != 0o700 {
                return Err(io::Error::other("quarantine directory is not private"));
            }
            Ok(())
        })();
        if let Err(error) = checked {
            remove_quarantine(parent, &qname, &qdir);
            return Err(error);
        }
        return Ok((qname, qdir));
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a quarantine directory",
    ))
}

/// Removes the quarantine directory if the name still names it and it is
/// owned by this user. The identity/owner check and the `rmdir` are separate
/// name-based steps (FC-A04, a known residual race): if, in the instant
/// between them, someone who can write the parent directory replaces the
/// name with another EMPTY directory (theirs or anyone's), that empty
/// directory is removed. `rmdir` refuses a non-empty directory, so no file
/// or file content can be lost this way; an emptied directory entry can.
fn remove_quarantine(parent: &File, qname: &CStr, qdir: &File) {
    let Ok(meta) = qdir.metadata() else { return };
    let Ok(named) = stat_at(parent, qname) else {
        return;
    };
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if named.st_ino != meta.ino()
        || named.st_dev as u64 != meta.dev()
        || named.st_mode & libc::S_IFMT != libc::S_IFDIR
        || named.st_uid != euid
    {
        return;
    }
    // SAFETY: valid descriptor and terminated name.
    unsafe {
        libc::unlinkat(parent.as_raw_fd(), qname.as_ptr(), libc::AT_REMOVEDIR);
    }
}

fn failed(stage: SaveStage, error: io::Error) -> SaveError {
    SaveError::Failed { stage, error }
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

#[derive(PartialEq, Eq)]
struct Attributes {
    provenance: Option<Vec<u8>>,
    /// Phase 8-8-3: `com.apple.lastuseddate#PS`, which LaunchServices adds when a file is opened
    /// from Finder. Only the date the file was last opened; it is copied exactly to the
    /// replacement and verified, never discarded (any other extended attribute is still refused).
    last_used: Option<Vec<u8>>,
}

const PROVENANCE_XATTR: &std::ffi::CStr = c"com.apple.provenance";
const LAST_USED_XATTR: &std::ffi::CStr = c"com.apple.lastuseddate#PS";
/// Upper bound of a known attribute's value (both are small fixed-size OS records).
const KNOWN_XATTR_MAX: usize = 128;

fn read_known_xattr(fd: libc::c_int, name: &std::ffi::CStr) -> io::Result<Vec<u8>> {
    let mut value = vec![0_u8; KNOWN_XATTR_MAX];
    // SAFETY: The name and output buffer are valid for the supplied byte count.
    let length = unsafe {
        libc::fgetxattr(
            fd,
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    value.truncate(usize::try_from(length).map_err(|_| io::Error::last_os_error())?);
    Ok(value)
}

unsafe extern "C" {
    fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_uint) -> *mut libc::c_void;
    fn acl_get_entry(
        acl: *mut libc::c_void,
        index: libc::c_int,
        entry: *mut *mut libc::c_void,
    ) -> libc::c_int;
    fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    fn acl_init(count: libc::c_int) -> *mut libc::c_void;
    fn acl_to_text(acl: *mut libc::c_void, length: *mut libc::ssize_t) -> *mut libc::c_char;
    fn acl_set_fd_np(fd: libc::c_int, acl: *mut libc::c_void, kind: libc::c_uint) -> libc::c_int;
}

fn attributes(file: &File) -> io::Result<Attributes> {
    let fd = file.as_raw_fd();
    // SAFETY: The descriptor is open and kind is macOS ACL_TYPE_EXTENDED.
    let acl = unsafe { acl_get_fd_np(fd, 0x0000_0100) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOENT) {
            return Err(error);
        }
    } else {
        let mut entry = std::ptr::null_mut();
        // SAFETY: acl is an owned ACL handle; first entry selector is zero.
        let acl_status = unsafe { acl_get_entry(acl, 0, &mut entry) };
        let acl_error = io::Error::last_os_error();
        // SAFETY: This is the pointer returned by acl_get_fd_np and is freed once.
        unsafe { acl_free(acl) };
        match (acl_status, acl_error.raw_os_error()) {
            (-1, Some(libc::EINVAL | libc::ENOENT)) => {}
            (0, _) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "ACL requires preservation",
                ));
            }
            _ => return Err(acl_error),
        }
    }

    // Query and bound xattrs, then verify that only the known OS-managed fields are present.
    // SAFETY: A null buffer and size zero request the required byte count.
    let size = unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0, 0) };
    let size = usize::try_from(size).map_err(|_| io::Error::last_os_error())?;
    if size == 0 {
        return Ok(Attributes {
            provenance: None,
            last_used: None,
        });
    }
    let bound =
        PROVENANCE_XATTR.to_bytes_with_nul().len() + LAST_USED_XATTR.to_bytes_with_nul().len();
    if size > bound {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "extended attributes require preservation",
        ));
    }
    let mut listed = vec![0_u8; size];
    // SAFETY: The output buffer is writable for the supplied byte count.
    let listed_size = unsafe { libc::flistxattr(fd, listed.as_mut_ptr().cast(), listed.len(), 0) };
    if listed_size != size as isize || listed.last() != Some(&0) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "extended attributes changed or are unsupported",
        ));
    }
    let (mut has_provenance, mut has_last_used) = (false, false);
    for name in listed[..size - 1].split(|byte| *byte == 0) {
        if name == PROVENANCE_XATTR.to_bytes() && !has_provenance {
            has_provenance = true;
        } else if name == LAST_USED_XATTR.to_bytes() && !has_last_used {
            has_last_used = true;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "extended attributes require preservation",
            ));
        }
    }
    Ok(Attributes {
        provenance: if has_provenance {
            Some(read_known_xattr(fd, PROVENANCE_XATTR)?)
        } else {
            None
        },
        last_used: if has_last_used {
            Some(read_known_xattr(fd, LAST_USED_XATTR)?)
        } else {
            None
        },
    })
}

fn read_attributes(file: &File) -> Result<Attributes, SaveError> {
    attributes(file).map_err(|error| {
        if error.kind() == io::ErrorKind::Unsupported {
            SaveError::Conflict(Conflict::UnsupportedAttributes)
        } else {
            failed(SaveStage::ApplyAttributes, error)
        }
    })
}

fn apply_attributes(
    temporary: &File,
    desired: &Stamp,
    source_attrs: &Attributes,
) -> Result<(), SaveError> {
    if desired.mode & (libc::S_ISUID as u32 | libc::S_ISGID as u32) != 0
        || desired.mode & 0o222 == 0
    {
        return Err(SaveError::Conflict(Conflict::UnsupportedAttributes));
    }
    let current = temporary
        .metadata()
        .map_err(|error| failed(SaveStage::ApplyAttributes, error))?;
    if current.uid() != desired.uid || current.gid() != desired.gid {
        // SAFETY: The descriptor refers to our newly allocated regular file.
        succeeded(unsafe { libc::fchown(temporary.as_raw_fd(), desired.uid, desired.gid) })
            .map_err(|error| failed(SaveStage::ApplyAttributes, error))?;
    }
    // SAFETY: The descriptor refers to our regular file and mode is limited to permission bits.
    succeeded(unsafe {
        libc::fchmod(
            temporary.as_raw_fd(),
            (desired.mode & 0o777) as libc::mode_t,
        )
    })
    .map_err(|error| failed(SaveStage::ApplyAttributes, error))?;
    if let Some(value) = source_attrs.last_used.as_ref() {
        // SAFETY: The descriptor refers to our regular file; name and value are valid.
        succeeded(unsafe {
            libc::fsetxattr(
                temporary.as_raw_fd(),
                LAST_USED_XATTR.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        })
        .map_err(|error| failed(SaveStage::ApplyAttributes, error))?;
    }
    let verify = temporary
        .metadata()
        .map_err(|error| failed(SaveStage::ApplyAttributes, error))?;
    if verify.uid() != desired.uid
        || verify.gid() != desired.gid
        || verify.mode() != desired.mode
        || read_attributes(temporary)? != *source_attrs
    {
        return Err(SaveError::Conflict(Conflict::UnsupportedAttributes));
    }
    Ok(())
}

fn ensure_writable(parent: &Parent, stamp: &Stamp, stage: SaveStage) -> Result<(), SaveError> {
    let mode = stamp.mode;
    if mode & (libc::S_ISUID as u32 | libc::S_ISGID as u32) != 0 || mode & 0o222 == 0 {
        return Err(SaveError::Conflict(Conflict::UnsupportedAttributes));
    }
    // Open a write-capable handle without truncating or writing the original.
    let flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let original =
        open_at(&parent.directory, &parent.name, flags, 0).map_err(|error| failed(stage, error))?;
    if Stamp::from(&supported_target(&original).map_err(|error| map_read(error, stage))?) != *stamp
    {
        return Err(SaveError::Conflict(Conflict::FileChanged));
    }
    Ok(())
}

fn source_flags(file: &File) -> io::Result<u32> {
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat initializes the stack output on success. The descriptor is live.
    succeeded(unsafe { libc::fstat(file.as_raw_fd(), metadata.as_mut_ptr()) })?;
    // SAFETY: fstat returned successfully.
    Ok(unsafe { metadata.assume_init() }.st_flags)
}

#[cfg(test)]
pub(super) fn store(
    path: &Path,
    before: Option<&Observed>,
    bytes: &[u8],
) -> Result<Observed, SaveError> {
    store_with_mount_and_steps(path, before, bytes, None, &crate::OsMountProbe, &mut ())
}

#[cfg(test)]
fn store_with(
    path: &Path,
    before: Option<&Observed>,
    bytes: &[u8],
    steps: &mut dyn SaveSteps,
) -> Result<Observed, SaveError> {
    store_with_mount_and_steps(path, before, bytes, None, &crate::OsMountProbe, steps)
}

/// Verifies that a file's exact bytes equal the bounded regeneration of `source`.
/// Both sides are read in bounded chunks; no full-file buffer is created.
fn verify_file_against_source(
    parent: &Parent,
    name: &CStr,
    source: &dyn crate::SaveByteSource,
    expected_identity: Option<Identity>,
    max_bytes: u64,
) -> Result<(File, Stamp), FileError> {
    let named = stat_at(&parent.directory, name).map_err(map_open)?;
    if named.st_mode & libc::S_IFMT != libc::S_IFREG || named.st_nlink != 1 {
        return Err(FileError::Conflict(Conflict::UnsafePath));
    }
    let file = open_at(&parent.directory, name, OPEN_FILE, 0).map_err(map_open)?;
    let stamp = Stamp::from(&supported_target_with_limit(&file, max_bytes)?);
    if stamp.identity.inode != named.st_ino || stamp.identity.device != named.st_dev as u64 {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    if let Some(identity) = expected_identity
        && stamp.identity != identity
    {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    let expected_len = source
        .len()
        .map_err(|_| FileError::Conflict(Conflict::FileChanged))?;
    if expected_len as u64 > max_bytes || stamp.size != expected_len as u64 {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    let mut sink = CompareSink {
        actual: file.try_clone().map_err(FileError::Io)?,
        read: 0,
        scratch: vec![0u8; CompareSink::CAP],
    };
    source
        .write_to(&mut sink)
        .map_err(|_| FileError::Conflict(Conflict::FileChanged))?;
    if sink.read != expected_len {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    let again = Stamp::from(&supported_target_with_limit(&file, max_bytes)?);
    let current = open_at(&parent.directory, name, OPEN_FILE, 0)
        .map_err(|_| FileError::Conflict(Conflict::FileChanged))?;
    if stamp != again || stamp != Stamp::from(&supported_target_with_limit(&current, max_bytes)?) {
        return Err(FileError::Conflict(Conflict::FileChanged));
    }
    Ok((file, stamp))
}

/// Writer that compares each produced chunk with the bytes actually present in `actual`.
///
/// The comparison scratch buffer is a fixed 64 KiB and every incoming slice is split, so peak
/// extra memory is independent of the document size (Phase 8-6-2B-R3D B-01).
struct CompareSink {
    actual: File,
    read: usize,
    scratch: Vec<u8>,
}

impl CompareSink {
    const CAP: usize = 64 * 1024;
}

impl io::Write for CompareSink {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let total = buf.len();
        while !buf.is_empty() {
            let take = buf.len().min(Self::CAP);
            let chunk = &buf[..take];
            let mut done = 0usize;
            while done < chunk.len() {
                let n = self.actual.read(&mut self.scratch[done..chunk.len()])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "short verification file",
                    ));
                }
                done += n;
            }
            if self.scratch[..chunk.len()] != *chunk {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "verification byte mismatch",
                ));
            }
            self.read += chunk.len();
            buf = &buf[take..];
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Verifies the published file equals the bounded regeneration of `source`, in chunks.
fn file_matches_source(observed: &Observed, source: &dyn crate::SaveByteSource) -> bool {
    struct SliceSink<'a> {
        expected: &'a [u8],
        offset: usize,
    }
    impl io::Write for SliceSink<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let end = self.offset.saturating_add(buf.len());
            if end > self.expected.len() || buf != &self.expected[self.offset..end] {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "verification byte mismatch",
                ));
            }
            self.offset = end;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let Ok(expected_len) = source.len() else {
        return false;
    };
    if observed.content.len() != expected_len as u64 {
        return false;
    }
    let Some(observed_bytes) = observed.content.bytes() else {
        // R8-A: a digest-only snapshot compares the source's SHA-256.
        let (_, sha256) = observed.content.digest();
        let mut hasher = crate::Sha256::new();
        let mut sink = crate::recovery::HashingSink {
            hasher: &mut hasher,
        };
        return source.write_to(&mut sink).is_ok() && hasher.finalize() == sha256;
    };
    let mut sink = SliceSink {
        expected: observed_bytes.as_slice(),
        offset: 0,
    };
    source.write_to(&mut sink).is_ok() && sink.offset == expected_len
}

#[allow(clippy::too_many_arguments)]
pub(super) fn store_with_mount_and_steps(
    path: &Path,
    before: Option<&Observed>,
    bytes: &[u8],
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<Observed, SaveError> {
    refuse_network_mount(expected_mount)?;
    if bytes.len() as u64 > MAX_EDITABLE_BYTES {
        return Err(failed(
            SaveStage::Write,
            io::Error::new(io::ErrorKind::InvalidInput, "editable file size exceeded"),
        ));
    }
    steps
        .stage(SaveStage::OpenParent)
        .map_err(|error| failed(SaveStage::OpenParent, error))?;
    let parent = Parent::open(path).map_err(|error| {
        if no_safe_parent(&error) {
            SaveError::Conflict(if before.is_some() {
                Conflict::ParentChanged
            } else {
                Conflict::UnsafePath
            })
        } else {
            failed(SaveStage::OpenParent, error)
        }
    })?;
    if before.is_some_and(|expected| expected.parent != parent.identity) {
        return Err(SaveError::Conflict(Conflict::ParentChanged));
    }
    parent.verify_expected_mount(expected_mount, probe)?;
    if parent.mount.is_network() {
        // Phase 8-6-NAS-FREEZE: network locations are outside the supported
        // scope; refuse before creating any temporary.
        return Err(SaveError::Conflict(Conflict::NetworkLocation));
    }

    steps
        .stage(SaveStage::Inspect)
        .map_err(|error| failed(SaveStage::Inspect, error))?;
    let attrs = if let Some(expected) = before {
        // Bounded-memory re-verification (Phase 8-6-2B-R2 Work B): stream the on-disk original
        // in 64 KiB chunks instead of materializing a second full copy.
        let (file, stamp) = verify_observed_streaming(
            &parent,
            &parent.name,
            expected.content.expect(),
            None,
            MAX_EDITABLE_BYTES,
        )
        .map_err(|error| map_read(error, SaveStage::Inspect))?;
        if stamp != expected.stamp {
            return Err(SaveError::Conflict(Conflict::FileChanged));
        }
        ensure_writable(&parent, &stamp, SaveStage::Inspect)?;
        if source_flags(&file).map_err(|error| failed(SaveStage::Inspect, error))? != 0 {
            return Err(SaveError::Conflict(Conflict::UnsupportedAttributes));
        }
        Some(read_attributes(&file)?)
    } else {
        check_absent(&parent)?;
        None
    };

    steps
        .stage(SaveStage::CreateTemporary)
        .map_err(|error| failed(SaveStage::CreateTemporary, error))?;
    let mut temporary =
        Temporary::exclusive(&parent).map_err(|error| failed(SaveStage::CreateTemporary, error))?;
    steps
        .stage(SaveStage::Write)
        .map_err(|error| failed(SaveStage::Write, error))?;
    steps
        .write(&mut temporary.file, bytes)
        .map_err(|error| failed(SaveStage::Write, error))?;
    steps
        .stage(SaveStage::ApplyAttributes)
        .map_err(|error| failed(SaveStage::ApplyAttributes, error))?;
    if let (Some(expected), Some(attrs)) = (before, attrs.as_ref()) {
        apply_attributes(&temporary.file, &expected.stamp, attrs)?;
    }
    steps
        .stage(SaveStage::SyncFile)
        .map_err(|error| failed(SaveStage::SyncFile, error))?;
    temporary
        .file
        .sync_all()
        .map_err(|error| failed(SaveStage::SyncFile, error))?;

    steps
        .stage(SaveStage::Recheck)
        .map_err(|error| failed(SaveStage::Recheck, error))?;
    parent.reopen_checked(expected_mount, probe)?;
    let (_, staged_stamp) = verify_observed_streaming(
        &parent,
        &temporary.name,
        Expected::Bytes(bytes),
        Some(temporary.identity),
        MAX_EDITABLE_BYTES,
    )
    .map_err(|error| map_read(error, SaveStage::Recheck))?;
    if staged_stamp.identity != temporary.identity {
        return Err(SaveError::Conflict(Conflict::FileChanged));
    }
    if let (Some(expected), Some(attrs)) = (before, attrs.as_ref()) {
        let (file, observed_stamp) = verify_observed_streaming(
            &parent,
            &parent.name,
            expected.content.expect(),
            None,
            MAX_EDITABLE_BYTES,
        )
        .map_err(|error| map_read(error, SaveStage::Recheck))?;
        if observed_stamp != expected.stamp {
            return Err(SaveError::Conflict(Conflict::FileChanged));
        }
        if source_flags(&file).map_err(|error| failed(SaveStage::Recheck, error))? != 0
            || read_attributes(&file)? != *attrs
        {
            return Err(SaveError::Conflict(Conflict::FileChanged));
        }
        ensure_writable(&parent, &observed_stamp, SaveStage::Recheck)?;
    } else {
        check_absent(&parent)?;
    }

    steps
        .stage(SaveStage::Replace)
        .map_err(|error| failed(SaveStage::Replace, error))?;
    let replace_res = steps
        .before_replace()
        .and_then(|()| parent.atomic_rename(&temporary.name, before.is_none()));
    if let Err(error) = replace_res {
        return match error.raw_os_error() {
            Some(libc::ENOTSUP | libc::ENOSYS | libc::EXDEV | libc::EINVAL) => {
                Err(SaveError::UnsupportedReplacement)
            }
            Some(libc::EEXIST) if before.is_none() => {
                Err(SaveError::Conflict(Conflict::ExistingTarget))
            }
            Some(libc::ENOENT) => Err(SaveError::Conflict(Conflict::MissingTarget)),
            _ if crate::mount::is_network_uncertainty_error(&error) => {
                temporary.cleanup = false;
                Err(uncertain(
                    SaveStage::Replace,
                    Some(temporary.recovery_path()),
                    error,
                ))
            }
            _ => Err(failed(SaveStage::Replace, error)),
        };
    }

    // After exchange this name contains the previously visible target. It is
    // retained until post-exchange inspection and directory sync confirm safety.
    temporary.cleanup = false;
    let recovery = before.map(|_| temporary.recovery_path());
    steps
        .stage(SaveStage::VerifyReplacement)
        .map_err(|error| uncertain(SaveStage::VerifyReplacement, recovery.clone(), error))?;
    parent
        .reopen_checked(expected_mount, probe)
        .map_err(|error| {
            uncertain(
                SaveStage::VerifyReplacement,
                recovery.clone(),
                io::Error::other(error),
            )
        })?;
    let (_, published) = observe(&parent, &parent.name).map_err(|error| {
        uncertain(
            SaveStage::VerifyReplacement,
            recovery.clone(),
            io::Error::other(error),
        )
    })?;
    if !staged_stamp.same_after_exchange(&published.stamp) || !published.content.matches(bytes) {
        return Err(uncertain(SaveStage::VerifyReplacement, recovery, changed()));
    }

    steps
        .stage(SaveStage::SyncDirectory)
        .map_err(|error| uncertain(SaveStage::SyncDirectory, recovery.clone(), error))?;
    parent
        .directory
        .sync_all()
        .map_err(|error| uncertain(SaveStage::SyncDirectory, recovery.clone(), error))?;
    if let (Some(expected), Some(attrs)) = (before, attrs.as_ref()) {
        parent.reopen().map_err(|error| {
            uncertain(
                SaveStage::VerifyReplacement,
                recovery.clone(),
                io::Error::other(error),
            )
        })?;
        let (original, observed_stamp) = verify_observed_streaming(
            &parent,
            &temporary.name,
            expected.content.expect(),
            None,
            MAX_EDITABLE_BYTES,
        )
        .map_err(|error| {
            uncertain(
                SaveStage::VerifyReplacement,
                recovery.clone(),
                io::Error::other(error),
            )
        })?;
        let original_attrs = attributes(&original)
            .map_err(|error| uncertain(SaveStage::VerifyReplacement, recovery.clone(), error))?;
        if !expected.stamp.same_after_exchange(&observed_stamp)
            || original_attrs != *attrs
            || source_flags(&original)
                .map_err(|error| uncertain(SaveStage::VerifyReplacement, recovery.clone(), error))?
                != 0
        {
            return Err(uncertain(SaveStage::VerifyReplacement, recovery, changed()));
        }

        let current = open_at(&parent.directory, &temporary.name, OPEN_FILE, 0)
            .and_then(|file| file.metadata())
            .map_err(|error| uncertain(SaveStage::VerifyReplacement, recovery.clone(), error))?;
        if Stamp::from(&current) != observed_stamp || current.nlink() != 1 {
            return Err(uncertain(SaveStage::VerifyReplacement, recovery, changed()));
        }
        // R8-C (F-2): removed only if the entry is still exactly the object
        // just verified, via the private quarantine (never by name).
        match temporary.remove_owned(Identity::from(&current)) {
            Ok(UnlinkOutcome::Removed) => {}
            Ok(UnlinkOutcome::NotOurs {
                stranded: Some(stranded),
            })
            | Ok(UnlinkOutcome::Stranded(stranded)) => {
                return Err(uncertain(
                    SaveStage::SyncDirectory,
                    Some(stranded),
                    changed(),
                ));
            }
            Ok(_) => return Err(uncertain(SaveStage::SyncDirectory, recovery, changed())),
            // FC-01: no safe removal here (the previous content stays under
            // the temporary's name). The new content is published and
            // verified, so the save succeeded; the leftover is reported.
            Err(_) => crate::file::note_kept_temporary(
                temporary.recovery_path(),
                crate::file::KeptKind::PreviousContent,
            ),
        }
        parent
            .directory
            .sync_all()
            .map_err(|error| uncertain(SaveStage::SyncDirectory, None, error))?;
    }
    Ok(published)
}

enum ExpectedContent<'a> {
    Observed(&'a Observed),
    Approved(&'a crate::FileFingerprint),
}

#[allow(clippy::too_many_arguments)]
pub(super) fn store_stream_with_mount_and_steps(
    path: &Path,
    before: Option<&Observed>,
    source: &dyn crate::SaveByteSource,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<Observed, SaveError> {
    let expected = before.map(ExpectedContent::Observed);
    store_stream_with_expected(path, before, expected, source, expected_mount, probe, steps)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn store_stream_with_mount_and_approved_steps(
    path: &Path,
    before: Option<&Observed>,
    approved: &crate::FileFingerprint,
    source: &dyn crate::SaveByteSource,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<Observed, SaveError> {
    store_stream_with_expected(
        path,
        before,
        Some(ExpectedContent::Approved(approved)),
        source,
        expected_mount,
        probe,
        steps,
    )
}

#[allow(clippy::too_many_arguments)]
fn store_stream_with_expected(
    path: &Path,
    before_parent: Option<&Observed>,
    expected: Option<ExpectedContent<'_>>,
    source: &dyn crate::SaveByteSource,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<Observed, SaveError> {
    refuse_network_mount(expected_mount)?;
    let source_len = source
        .len()
        .map_err(|error| failed(SaveStage::Write, io::Error::other(format!("{error}"))))?;
    if source_len as u64 > MAX_EDITABLE_BYTES {
        return Err(failed(
            SaveStage::Write,
            io::Error::new(io::ErrorKind::InvalidInput, "editable file size exceeded"),
        ));
    }
    let has_existing = expected.is_some();
    steps
        .stage(SaveStage::OpenParent)
        .map_err(|error| failed(SaveStage::OpenParent, error))?;
    let parent = Parent::open(path).map_err(|error| {
        if no_safe_parent(&error) {
            SaveError::Conflict(if has_existing {
                Conflict::ParentChanged
            } else {
                Conflict::UnsafePath
            })
        } else {
            failed(SaveStage::OpenParent, error)
        }
    })?;
    if before_parent.is_some_and(|expected| expected.parent != parent.identity) {
        return Err(SaveError::Conflict(Conflict::ParentChanged));
    }
    parent.verify_expected_mount(expected_mount, probe)?;
    if parent.mount.is_network() {
        // Phase 8-6-NAS-FREEZE: network locations are outside the supported
        // scope; refuse before creating any temporary.
        return Err(SaveError::Conflict(Conflict::NetworkLocation));
    }

    steps
        .stage(SaveStage::Inspect)
        .map_err(|error| failed(SaveStage::Inspect, error))?;
    let (expected_stamp, attrs) = match expected.as_ref() {
        Some(ExpectedContent::Observed(expected)) => {
            // Bounded-memory re-verification (Phase 8-6-2B-R2 Work B): stream the on-disk original
            // in 64 KiB chunks instead of materializing a second full copy.
            let (file, stamp) = verify_observed_streaming(
                &parent,
                &parent.name,
                expected.content.expect(),
                None,
                MAX_EDITABLE_BYTES,
            )
            .map_err(|error| map_read(error, SaveStage::Inspect))?;
            if stamp != expected.stamp {
                return Err(SaveError::Conflict(Conflict::FileChanged));
            }
            ensure_writable(&parent, &stamp, SaveStage::Inspect)?;
            if source_flags(&file).map_err(|error| failed(SaveStage::Inspect, error))? != 0 {
                return Err(SaveError::Conflict(Conflict::UnsupportedAttributes));
            }
            (Some(stamp), Some(read_attributes(&file)?))
        }
        Some(ExpectedContent::Approved(approved)) => {
            // R4 E-01: the approved conflict fingerprint is verified explicitly with a bounded
            // 64 KiB hash stream. The older document baseline is never used as a substitute.
            let (file, stamp) =
                verify_approved_streaming(&parent, &parent.name, approved, MAX_EDITABLE_BYTES)
                    .map_err(|error| map_read(error, SaveStage::Inspect))?;
            ensure_writable(&parent, &stamp, SaveStage::Inspect)?;
            if source_flags(&file).map_err(|error| failed(SaveStage::Inspect, error))? != 0 {
                return Err(SaveError::Conflict(Conflict::UnsupportedAttributes));
            }
            (Some(stamp), Some(read_attributes(&file)?))
        }
        None => {
            check_absent(&parent)?;
            (None, None)
        }
    };

    steps
        .stage(SaveStage::CreateTemporary)
        .map_err(|error| failed(SaveStage::CreateTemporary, error))?;
    let mut temporary =
        Temporary::exclusive(&parent).map_err(|error| failed(SaveStage::CreateTemporary, error))?;
    steps
        .stage(SaveStage::Write)
        .map_err(|error| failed(SaveStage::Write, error))?;
    steps
        .write_stream(&mut temporary.file, source)
        .map_err(|error| failed(SaveStage::Write, error))?;
    steps
        .stage(SaveStage::ApplyAttributes)
        .map_err(|error| failed(SaveStage::ApplyAttributes, error))?;
    if let (Some(stamp), Some(attrs)) = (expected_stamp.as_ref(), attrs.as_ref()) {
        apply_attributes(&temporary.file, stamp, attrs)?;
    }
    steps
        .stage(SaveStage::SyncFile)
        .map_err(|error| failed(SaveStage::SyncFile, error))?;
    temporary
        .file
        .sync_all()
        .map_err(|error| failed(SaveStage::SyncFile, error))?;

    steps
        .stage(SaveStage::Recheck)
        .map_err(|error| failed(SaveStage::Recheck, error))?;
    parent.reopen_checked(expected_mount, probe)?;
    let (_, staged_stamp) = verify_file_against_source(
        &parent,
        &temporary.name,
        source,
        Some(temporary.identity),
        MAX_EDITABLE_BYTES,
    )
    .map_err(|error| map_read(error, SaveStage::Recheck))?;
    if staged_stamp.identity != temporary.identity {
        return Err(SaveError::Conflict(Conflict::FileChanged));
    }
    if let Some(attrs) = attrs.as_ref() {
        let Some(expected_content) = expected.as_ref() else {
            return Err(SaveError::Conflict(Conflict::FileChanged));
        };
        let (file, observed_stamp) = match expected_content {
            ExpectedContent::Observed(expected) => {
                let (file, stamp) = verify_observed_streaming(
                    &parent,
                    &parent.name,
                    expected.content.expect(),
                    None,
                    MAX_EDITABLE_BYTES,
                )
                .map_err(|error| map_read(error, SaveStage::Recheck))?;
                if stamp != expected.stamp {
                    return Err(SaveError::Conflict(Conflict::FileChanged));
                }
                (file, stamp)
            }
            ExpectedContent::Approved(approved) => {
                verify_approved_streaming(&parent, &parent.name, approved, MAX_EDITABLE_BYTES)
                    .map_err(|error| map_read(error, SaveStage::Recheck))?
            }
        };
        if expected_stamp.as_ref() != Some(&observed_stamp) {
            return Err(SaveError::Conflict(Conflict::FileChanged));
        }
        if source_flags(&file).map_err(|error| failed(SaveStage::Recheck, error))? != 0
            || read_attributes(&file)? != *attrs
        {
            return Err(SaveError::Conflict(Conflict::FileChanged));
        }
        ensure_writable(&parent, &observed_stamp, SaveStage::Recheck)?;
    } else {
        check_absent(&parent)?;
    }

    steps
        .stage(SaveStage::Replace)
        .map_err(|error| failed(SaveStage::Replace, error))?;
    let replace_res = steps
        .before_replace()
        .and_then(|()| parent.atomic_rename(&temporary.name, !has_existing));
    if let Err(error) = replace_res {
        return match error.raw_os_error() {
            Some(libc::ENOTSUP | libc::ENOSYS | libc::EXDEV | libc::EINVAL) => {
                Err(SaveError::UnsupportedReplacement)
            }
            Some(libc::EEXIST) if !has_existing => {
                Err(SaveError::Conflict(Conflict::ExistingTarget))
            }
            Some(libc::ENOENT) => Err(SaveError::Conflict(Conflict::MissingTarget)),
            _ if crate::mount::is_network_uncertainty_error(&error) => {
                temporary.cleanup = false;
                Err(uncertain(
                    SaveStage::Replace,
                    Some(temporary.recovery_path()),
                    error,
                ))
            }
            _ => Err(failed(SaveStage::Replace, error)),
        };
    }

    // After exchange this name contains the previously visible target. It is
    // retained until post-exchange inspection and directory sync confirm safety.
    temporary.cleanup = false;
    let recovery = has_existing.then(|| temporary.recovery_path());
    steps
        .stage(SaveStage::VerifyReplacement)
        .map_err(|error| uncertain(SaveStage::VerifyReplacement, recovery.clone(), error))?;
    parent
        .reopen_checked(expected_mount, probe)
        .map_err(|error| {
            uncertain(
                SaveStage::VerifyReplacement,
                recovery.clone(),
                io::Error::other(error),
            )
        })?;
    let (_, published) = observe(&parent, &parent.name).map_err(|error| {
        uncertain(
            SaveStage::VerifyReplacement,
            recovery.clone(),
            io::Error::other(error),
        )
    })?;
    if !staged_stamp.same_after_exchange(&published.stamp)
        || !file_matches_source(&published, source)
    {
        return Err(uncertain(SaveStage::VerifyReplacement, recovery, changed()));
    }

    steps
        .stage(SaveStage::SyncDirectory)
        .map_err(|error| uncertain(SaveStage::SyncDirectory, recovery.clone(), error))?;
    parent
        .directory
        .sync_all()
        .map_err(|error| uncertain(SaveStage::SyncDirectory, recovery.clone(), error))?;
    if let Some(attrs) = attrs.as_ref() {
        parent.reopen().map_err(|error| {
            uncertain(
                SaveStage::VerifyReplacement,
                recovery.clone(),
                io::Error::other(error),
            )
        })?;
        let Some(expected_content) = expected.as_ref() else {
            return Err(uncertain(SaveStage::VerifyReplacement, recovery, changed()));
        };
        let (original, observed_stamp) = match expected_content {
            ExpectedContent::Observed(expected) => verify_observed_streaming(
                &parent,
                &temporary.name,
                expected.content.expect(),
                None,
                MAX_EDITABLE_BYTES,
            ),
            ExpectedContent::Approved(approved) => {
                verify_approved_streaming(&parent, &temporary.name, approved, MAX_EDITABLE_BYTES)
            }
        }
        .map_err(|error| {
            uncertain(
                SaveStage::VerifyReplacement,
                recovery.clone(),
                io::Error::other(error),
            )
        })?;
        let original_attrs = attributes(&original)
            .map_err(|error| uncertain(SaveStage::VerifyReplacement, recovery.clone(), error))?;
        if !expected_stamp
            .as_ref()
            .is_some_and(|stamp| stamp.same_after_exchange(&observed_stamp))
            || original_attrs != *attrs
            || source_flags(&original)
                .map_err(|error| uncertain(SaveStage::VerifyReplacement, recovery.clone(), error))?
                != 0
        {
            return Err(uncertain(SaveStage::VerifyReplacement, recovery, changed()));
        }

        let current = open_at(&parent.directory, &temporary.name, OPEN_FILE, 0)
            .and_then(|file| file.metadata())
            .map_err(|error| uncertain(SaveStage::VerifyReplacement, recovery.clone(), error))?;
        if Stamp::from(&current) != observed_stamp || current.nlink() != 1 {
            return Err(uncertain(SaveStage::VerifyReplacement, recovery, changed()));
        }
        // R8-C (F-2): removed only if the entry is still exactly the object
        // just verified, via the private quarantine (never by name).
        match temporary.remove_owned(Identity::from(&current)) {
            Ok(UnlinkOutcome::Removed) => {}
            Ok(UnlinkOutcome::NotOurs {
                stranded: Some(stranded),
            })
            | Ok(UnlinkOutcome::Stranded(stranded)) => {
                return Err(uncertain(
                    SaveStage::SyncDirectory,
                    Some(stranded),
                    changed(),
                ));
            }
            Ok(_) => return Err(uncertain(SaveStage::SyncDirectory, recovery, changed())),
            // FC-01: no safe removal here (the previous content stays under
            // the temporary's name). The new content is published and
            // verified, so the save succeeded; the leftover is reported.
            Err(_) => crate::file::note_kept_temporary(
                temporary.recovery_path(),
                crate::file::KeptKind::PreviousContent,
            ),
        }
        parent
            .directory
            .sync_all()
            .map_err(|error| uncertain(SaveStage::SyncDirectory, None, error))?;
    }
    Ok(published)
}

/// Phase 8-6-NAS-FREEZE: a save whose expected destination is a known
/// network mount is refused before the destination is touched.
fn refuse_network_mount(expected_mount: Option<&crate::MountIdentity>) -> Result<(), SaveError> {
    if expected_mount.is_some_and(crate::MountIdentity::is_network) {
        return Err(SaveError::Conflict(Conflict::NetworkLocation));
    }
    Ok(())
}

fn check_absent(parent: &Parent) -> Result<(), SaveError> {
    match stat_at(&parent.directory, &parent.name) {
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(()),
        Ok(_) => Err(SaveError::Conflict(Conflict::ExistingTarget)),
        Err(error) => Err(failed(SaveStage::Inspect, error)),
    }
}

fn uncertain(stage: SaveStage, recovery: Option<PathBuf>, error: io::Error) -> SaveError {
    SaveError::Uncertain {
        stage,
        recovery,
        error,
    }
}

// ---------------------------------------------------------------------------
// B-R1-06: Directory-FD relative read-only traversal (reuses open_root_directory & open_at)
// ---------------------------------------------------------------------------

use super::{DirEntryKind, SafeReadError};

pub(super) struct PlatformDir {
    directory: File,
}

fn map_open_err(err: io::Error) -> SafeReadError {
    if err.raw_os_error() == Some(libc::ELOOP) {
        SafeReadError::Symlink
    } else if err.raw_os_error() == Some(libc::ENOTDIR) {
        SafeReadError::SpecialFile
    } else if err.kind() == io::ErrorKind::PermissionDenied {
        SafeReadError::PermissionDenied
    } else {
        SafeReadError::Io(err)
    }
}

impl PlatformDir {
    pub(super) fn open_root(path: &Path) -> Result<Self, SafeReadError> {
        let abs = std::path::absolute(path).map_err(map_open_err)?;
        let mut directory = fd_to_file(
            // SAFETY: Fixed NUL-terminated path with O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC.
            unsafe { libc::open(c"/".as_ptr(), OPEN_DIR) },
        )
        .map_err(map_open_err)?;
        for (depth, component) in abs.components().enumerate() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => {
                    let cname = to_cstring(name).map_err(map_open_err)?;
                    directory = if depth == 1 {
                        open_root_directory(&directory, &cname).map_err(map_open_err)?
                    } else {
                        open_at(&directory, &cname, OPEN_DIR, 0).map_err(map_open_err)?
                    };
                }
                _ => {
                    return Err(SafeReadError::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "non-normal path component",
                    )));
                }
            }
        }
        Ok(Self { directory })
    }

    pub(super) fn open_subdir(&self, name: &OsStr) -> Result<Self, SafeReadError> {
        let cname = to_cstring(name).map_err(map_open_err)?;
        let directory = open_at(&self.directory, &cname, OPEN_DIR, 0).map_err(map_open_err)?;
        Ok(Self { directory })
    }

    pub(super) fn read_entries(
        &self,
    ) -> Result<Vec<(std::ffi::OsString, DirEntryKind)>, SafeReadError> {
        // Duplicate the directory FD so fdopendir/closedir owns its own descriptor
        // while `self.directory` stays open for subsequent relative `openat` calls.
        // SAFETY: `self.directory` is a valid open directory FD.
        let dup_fd = unsafe { libc::fcntl(self.directory.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return Err(map_open_err(io::Error::last_os_error()));
        }
        // Reset directory offset on the duplicated FD before scanning.
        // SAFETY: `dup_fd` is a valid directory FD.
        let dirp = unsafe { libc::fdopendir(dup_fd) };
        if dirp.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: fdopendir failed so dup_fd is still owned by us.
            unsafe { libc::close(dup_fd) };
            return Err(map_open_err(err));
        }
        // SAFETY: `dirp` is a valid DIR* opened by fdopendir.
        unsafe { libc::rewinddir(dirp) };

        let mut out = Vec::new();
        loop {
            // SAFETY: Clear errno before readdir to distinguish EOF from error.
            unsafe { *libc::__error() = 0 };
            // SAFETY: `dirp` is a valid DIR*.
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                // SAFETY: Reading thread-local errno.
                let err_no = unsafe { *libc::__error() };
                if err_no != 0 {
                    // SAFETY: Closing `dirp` before returning error.
                    unsafe { libc::closedir(dirp) };
                    return Err(map_open_err(io::Error::from_raw_os_error(err_no)));
                }
                break;
            }
            // SAFETY: `ent` is non-null and `d_name` is NUL-terminated.
            let name_bytes = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes() };
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }
            let d_type = unsafe { (*ent).d_type };
            let kind = match d_type {
                libc::DT_REG => DirEntryKind::File,
                libc::DT_DIR => DirEntryKind::Dir,
                libc::DT_LNK => DirEntryKind::Symlink,
                libc::DT_UNKNOWN => {
                    let cname = CString::new(name_bytes).map_err(|_| {
                        SafeReadError::Io(io::Error::new(io::ErrorKind::InvalidInput, "NUL"))
                    })?;
                    match stat_at(&self.directory, &cname) {
                        Ok(st) => {
                            let ft = st.st_mode & libc::S_IFMT;
                            if ft == libc::S_IFREG {
                                DirEntryKind::File
                            } else if ft == libc::S_IFDIR {
                                DirEntryKind::Dir
                            } else if ft == libc::S_IFLNK {
                                DirEntryKind::Symlink
                            } else {
                                DirEntryKind::Special
                            }
                        }
                        Err(_) => DirEntryKind::Special,
                    }
                }
                _ => DirEntryKind::Special,
            };
            out.push((OsStr::from_bytes(name_bytes).to_os_string(), kind));
        }
        // SAFETY: `dirp` is valid and owned by this scope.
        unsafe { libc::closedir(dirp) };
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    pub(super) fn read_file_limited(
        &self,
        name: &OsStr,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, Option<std::time::SystemTime>), SafeReadError> {
        let cname = to_cstring(name).map_err(map_open_err)?;
        let file = open_at(&self.directory, &cname, OPEN_FILE, 0).map_err(map_open_err)?;
        let meta = file.metadata().map_err(map_open_err)?;
        if !meta.file_type().is_file() {
            return Err(SafeReadError::SpecialFile);
        }
        if meta.len() > max_bytes {
            return Err(SafeReadError::TooLarge);
        }
        let modified = meta.modified().ok();
        let cap = meta.len().min(max_bytes).min(1024 * 1024) as usize;
        let mut buf = Vec::with_capacity(cap);
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(map_open_err)?;
        if buf.len() as u64 > max_bytes {
            return Err(SafeReadError::TooLarge);
        }
        Ok((buf, modified))
    }

    pub(super) fn identity(&self) -> io::Result<(u64, u64)> {
        let meta = self.directory.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }

    pub(super) fn open_parent_dir(&self) -> Result<Self, SafeReadError> {
        let directory = open_at(&self.directory, c"..", OPEN_DIR, 0).map_err(map_open_err)?;
        Ok(Self { directory })
    }

    pub(super) fn stat_entry(&self, name: &OsStr) -> Result<super::DirEntryMeta, SafeReadError> {
        let cname = to_cstring(name).map_err(map_open_err)?;
        let st = stat_at(&self.directory, &cname).map_err(map_open_err)?;
        Ok(stat_to_dir_entry_meta(&st))
    }

    pub(super) fn open_file_nofollow(
        &self,
        name: &OsStr,
    ) -> Result<(File, super::DirEntryMeta), SafeReadError> {
        let cname = to_cstring(name).map_err(map_open_err)?;
        let file = open_at(&self.directory, &cname, OPEN_FILE, 0).map_err(map_open_err)?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `file` is a valid open descriptor and `st` is writable.
        succeeded(unsafe { libc::fstat(file.as_raw_fd(), st.as_mut_ptr()) })
            .map_err(map_open_err)?;
        // SAFETY: `fstat` succeeded.
        let st = unsafe { st.assume_init() };
        let meta = stat_to_dir_entry_meta(&st);
        if meta.kind != DirEntryKind::File {
            return Err(SafeReadError::SpecialFile);
        }
        Ok((file, meta))
    }

    pub(super) fn ensure_subdir_nofollow(
        &self,
        name: &OsStr,
    ) -> Result<(Self, bool), super::SafeWriteError> {
        let cname = to_cstring(name).map_err(map_write_err)?;
        // SAFETY: `self.directory` is a valid directory FD and `cname` is NUL-terminated.
        let rc = unsafe { libc::mkdirat(self.directory.as_raw_fd(), cname.as_ptr(), 0o755) };
        let created = if rc == 0 {
            true
        } else {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                false
            } else {
                return Err(map_write_err(err));
            }
        };
        let directory = open_at(&self.directory, &cname, OPEN_DIR, 0).map_err(map_write_err)?;
        Ok((Self { directory }, created))
    }

    pub(super) fn create_temp_exclusive(
        &self,
        prefix: &str,
    ) -> Result<PlatformTempFile, super::SafeWriteError> {
        let dup_fd = unsafe { libc::fcntl(self.directory.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return Err(map_write_err(io::Error::last_os_error()));
        }
        // SAFETY: `dup_fd` is a newly duplicated owned directory FD.
        let dir_clone = unsafe { File::from_raw_fd(dup_fd) };
        for _ in 0..32 {
            let mut random = [0u8; 16];
            // SAFETY: `random` is writable for its length.
            unsafe { libc::arc4random_buf(random.as_mut_ptr().cast(), random.len()) };
            let id = u128::from_ne_bytes(random);
            let name_str = format!("{prefix}{id:032x}");
            let cname = CString::new(name_str.as_bytes()).map_err(|_| {
                super::SafeWriteError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL in temp prefix",
                ))
            })?;
            let flags =
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            // See `Temporary::exclusive`.
            let network = is_network_volume(&dir_clone);
            match open_at(&dir_clone, &cname, flags, 0o600) {
                Ok(file) => {
                    let meta = match file.metadata() {
                        Ok(meta) => meta,
                        Err(error) => {
                            // Review M-4: created but unidentified: left
                            // in place and reported (durably and now).
                            if network {
                                crate::file::note_kept_temporary(
                                    quarantine_path(&dir_clone, &cname),
                                    crate::file::KeptKind::Temporary,
                                );
                            }
                            return Err(map_write_err(error));
                        }
                    };
                    return Ok(PlatformTempFile {
                        parent_dir: dir_clone,
                        file,
                        name: cname,
                        identity: Identity::from(&meta),
                        cleanup: true,
                        kept: None,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(map_write_err(error)),
            }
        }
        Err(super::SafeWriteError::AlreadyExists)
    }

    pub(super) fn publish_new_exclusive(
        &self,
        temp: &mut PlatformTempFile,
        target_name: &OsStr,
    ) -> Result<(), super::SafeWriteError> {
        let target_cname = to_cstring(target_name).map_err(map_write_err)?;
        // SAFETY: Directory FD and both NUL-terminated names are valid.
        let rc = unsafe {
            libc::renameatx_np(
                self.directory.as_raw_fd(),
                temp.name.as_ptr(),
                self.directory.as_raw_fd(),
                target_cname.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return Err(match err.raw_os_error() {
                Some(libc::EEXIST) => super::SafeWriteError::AlreadyExists,
                Some(libc::ELOOP) => super::SafeWriteError::Symlink,
                Some(libc::EACCES | libc::EPERM) => super::SafeWriteError::PermissionDenied,
                _ => super::SafeWriteError::Io(err),
            });
        }
        temp.cleanup = false;
        Ok(())
    }

    pub(super) fn keep_attributes_of(
        &self,
        temp: &mut PlatformTempFile,
        target_name: &OsStr,
    ) -> Result<(), super::SafeWriteError> {
        let kept = self.read_kept(target_name)?;
        if kept.mode & 0o200 == 0 || kept.locked {
            return Err(super::SafeWriteError::ReadOnly);
        }
        let refused = |what: &str| super::SafeWriteError::AttributesNotKept(what.to_owned());
        if kept.mode & 0o7000 != 0 {
            return Err(refused("special mode"));
        }
        // With such an entry the new file could not get its attributes, replace the old one or
        // be removed again.
        if kept.access.denies_replacing().map_err(map_write_err)? {
            return Err(refused("access control list"));
        }
        let made = temp.file.metadata().map_err(map_write_err)?;
        if (made.uid(), made.gid()) != (kept.uid, kept.gid) {
            // SAFETY: our own open regular file.
            succeeded(unsafe { libc::fchown(temp.file.as_raw_fd(), kept.uid, kept.gid) })
                .map_err(|_| refused("owner or group"))?;
        }
        kept.access
            .apply(&temp.file)
            .map_err(|_| refused("access control list"))?;
        temp.kept = Some(kept);
        Ok(())
    }

    fn read_kept(&self, target_name: &OsStr) -> Result<Kept, super::SafeWriteError> {
        let (file, _) = self.open_file_nofollow(target_name).map_err(|e| match e {
            SafeReadError::Symlink => super::SafeWriteError::Symlink,
            SafeReadError::SpecialFile => super::SafeWriteError::SpecialFile,
            SafeReadError::PermissionDenied => super::SafeWriteError::PermissionDenied,
            other => super::SafeWriteError::Conflict(other.to_string()),
        })?;
        Kept::read(&file)
    }

    pub(super) fn swap_existing_atomic(
        &self,
        temp: &mut PlatformTempFile,
        target_name: &OsStr,
    ) -> Result<(), super::SafeWriteError> {
        if let Some(kept) = temp.kept.as_ref()
            && *kept != self.read_kept(target_name)?
        {
            return Err(super::SafeWriteError::Conflict(
                "attributes changed before the replacement".to_owned(),
            ));
        }
        let target_cname = to_cstring(target_name).map_err(map_write_err)?;
        // SAFETY: Directory FD and both NUL-terminated names are valid.
        let rc = unsafe {
            libc::renameatx_np(
                self.directory.as_raw_fd(),
                temp.name.as_ptr(),
                self.directory.as_raw_fd(),
                target_cname.as_ptr(),
                libc::RENAME_SWAP,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return Err(match err.raw_os_error() {
                Some(libc::ENOENT) => super::SafeWriteError::MissingTarget,
                Some(libc::ELOOP) => super::SafeWriteError::Symlink,
                Some(libc::EACCES | libc::EPERM) => super::SafeWriteError::PermissionDenied,
                _ => super::SafeWriteError::Io(err),
            });
        }
        temp.cleanup = false;
        Ok(())
    }

    pub(super) fn unlink_verified_entry(
        &self,
        name: &OsStr,
        expected_dev: u64,
        expected_ino: u64,
    ) -> Result<(), super::SafeWriteError> {
        let cname = to_cstring(name).map_err(map_write_err)?;
        let st = stat_at(&self.directory, &cname).map_err(map_write_err)?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_nlink != 1
            || st.st_dev as u64 != expected_dev
            || st.st_ino != expected_ino
        {
            return Err(super::SafeWriteError::Conflict(
                "entry identity mismatch before unlink".to_owned(),
            ));
        }
        // R8-C (F-2): the identity check above is advisory; the removal
        // itself re-identifies the object inside a private quarantine.
        match unlink_owned_entry(
            &self.directory,
            &cname,
            Identity {
                device: expected_dev,
                inode: expected_ino,
            },
        ) {
            UnlinkOutcome::Removed => Ok(()),
            UnlinkOutcome::Kept(error) => Err(map_write_err(error)),
            // R8-FC (review F-2): the entry now sits inside a private
            // quarantine directory, not at its old name: report where.
            outcome @ UnlinkOutcome::Stranded(_) => {
                report_unremoved(
                    &outcome,
                    crate::file::KeptKind::PreviousContent,
                    PathBuf::new,
                );
                Err(map_write_err(changed()))
            }
            outcome @ (UnlinkOutcome::Gone | UnlinkOutcome::NotOurs { .. }) => {
                report_unremoved(
                    &outcome,
                    crate::file::KeptKind::PreviousContent,
                    PathBuf::new,
                );
                Err(super::SafeWriteError::Conflict(
                    "entry identity mismatch at unlink".to_owned(),
                ))
            }
        }
    }

    pub(super) fn sync_dir(&self) -> io::Result<()> {
        self.directory.sync_all()
    }
}

fn stat_to_dir_entry_meta(st: &libc::stat) -> super::DirEntryMeta {
    let ft = st.st_mode & libc::S_IFMT;
    let kind = if ft == libc::S_IFREG {
        DirEntryKind::File
    } else if ft == libc::S_IFDIR {
        DirEntryKind::Dir
    } else if ft == libc::S_IFLNK {
        DirEntryKind::Symlink
    } else {
        DirEntryKind::Special
    };
    super::DirEntryMeta {
        dev: st.st_dev as u64,
        ino: st.st_ino,
        mode: st.st_mode as u32,
        uid: st.st_uid,
        gid: st.st_gid,
        nlink: st.st_nlink as u64,
        size: st.st_size.max(0) as u64,
        mtime_sec: st.st_mtime,
        mtime_nsec: st.st_mtime_nsec,
        ctime_sec: st.st_ctime,
        ctime_nsec: st.st_ctime_nsec,
        kind,
    }
}

fn map_write_err(err: io::Error) -> super::SafeWriteError {
    match err.raw_os_error() {
        Some(libc::ELOOP) => super::SafeWriteError::Symlink,
        Some(libc::ENOTDIR) => super::SafeWriteError::SpecialFile,
        Some(libc::EEXIST) => super::SafeWriteError::AlreadyExists,
        Some(libc::ENOENT) => super::SafeWriteError::MissingTarget,
        Some(libc::EACCES | libc::EPERM) => super::SafeWriteError::PermissionDenied,
        _ => super::SafeWriteError::Io(err),
    }
}

pub(super) struct PlatformTempFile {
    parent_dir: File,
    file: File,
    name: CString,
    identity: Identity,
    cleanup: bool,
    /// Of the file it is to replace (`keep_attributes_of`).
    kept: Option<Kept>,
}

/// An extended access control list. An empty one is the same as none.
struct AccessList(*mut libc::c_void);

impl AccessList {
    fn read(file: &File) -> io::Result<Self> {
        // SAFETY: open descriptor; the kind is ACL_TYPE_EXTENDED.
        let list = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_EXTENDED) };
        if list.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENOENT) {
                return Err(error);
            }
        }
        Ok(Self(list))
    }

    /// The entries as text, for comparing.
    fn text(&self) -> io::Result<Vec<u8>> {
        if self.0.is_null() {
            return Ok(Vec::new());
        }
        let mut entry = std::ptr::null_mut();
        // SAFETY: a list from `read`; its text is copied and freed once.
        unsafe {
            if acl_get_entry(self.0, 0, &mut entry) != 0 {
                return Ok(Vec::new());
            }
            let text = acl_to_text(self.0, std::ptr::null_mut());
            if text.is_null() {
                return Err(io::Error::last_os_error());
            }
            let copy = std::ffi::CStr::from_ptr(text).to_bytes().to_vec();
            acl_free(text.cast());
            Ok(copy)
        }
    }

    fn denies_replacing(&self) -> io::Result<bool> {
        const NEEDED: [&str; 7] = [
            "delete",
            "write",
            "writeattr",
            "writeextattr",
            "writesecurity",
            "readattr",
            "readextattr",
        ];
        // One entry a line: tag:uuid:name:id:allow|deny[,flags]:permissions
        let text = self.text()?;
        Ok(String::from_utf8_lossy(&text).lines().any(|line| {
            let mut fields = line.rsplit(':');
            let rights = fields.next().unwrap_or_default();
            let kind = fields.next().unwrap_or_default();
            kind.starts_with("deny") && rights.split(',').any(|right| NEEDED.contains(&right))
        }))
    }

    /// Gives `file` this list. Fails unless it then reads back as the same list.
    fn apply(&self, file: &File) -> io::Result<()> {
        let wanted = self.text()?;
        if Self::read(file)?.text()? == wanted {
            return Ok(());
        }
        // SAFETY: open descriptor; a new empty list is freed by its owner.
        unsafe {
            let empty = Self(acl_init(0));
            let list = if self.0.is_null() { empty.0 } else { self.0 };
            if list.is_null() {
                return Err(io::Error::last_os_error());
            }
            succeeded(acl_set_fd_np(file.as_raw_fd(), list, ACL_EXTENDED))?;
        }
        if Self::read(file)?.text()? != wanted {
            return Err(io::Error::other("the access control list was not kept"));
        }
        Ok(())
    }
}

impl Drop for AccessList {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a list this value owns.
            unsafe { acl_free(self.0) };
        }
    }
}

const ACL_EXTENDED: libc::c_uint = 0x0000_0100;
const MAX_KEPT_XATTRS: usize = 64;
const MAX_KEPT_XATTR_BYTES: usize = 16 * 1024 * 1024;

/// What a replaced file has besides its content (folder copy; a save has its own, stricter rule).
struct Kept {
    mode: u32,
    uid: u32,
    gid: u32,
    flags: u32,
    /// Locked in Finder, or append-only.
    locked: bool,
    created: Option<std::time::SystemTime>,
    access: AccessList,
    xattrs: Vec<(CString, Vec<u8>)>,
}

impl PartialEq for Kept {
    fn eq(&self, other: &Self) -> bool {
        (self.mode, self.uid, self.gid, self.flags, self.created)
            == (other.mode, other.uid, other.gid, other.flags, other.created)
            && self.locked == other.locked
            && self.xattrs == other.xattrs
            && matches!((self.access.text(), other.access.text()), (Ok(a), Ok(b)) if a == b)
    }
}

/// Extended attributes besides the two that only the system itself can write.
fn kept_xattrs(file: &File) -> Result<Vec<(CString, Vec<u8>)>, super::SafeWriteError> {
    let fd = file.as_raw_fd();
    let call = |n: isize| usize::try_from(n).map_err(|_| map_write_err(io::Error::last_os_error()));
    // SAFETY: a null buffer asks for the size; later buffers are writable for their length.
    let size = call(unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0, 0) })?;
    let mut names = vec![0u8; size];
    if size != 0 {
        let n = call(unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), size, 0) })?;
        names.truncate(n);
    }
    let mut out = Vec::new();
    let mut total = 0usize;
    for name in names.split(|byte| *byte == 0).filter(|n| !n.is_empty()) {
        if name == PROVENANCE_XATTR.to_bytes() || name == c"com.apple.macl".to_bytes() {
            continue;
        }
        let name = CString::new(name).map_err(|e| map_write_err(e.into()))?;
        let size =
            call(unsafe { libc::fgetxattr(fd, name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) })?;
        total = total.saturating_add(size);
        if out.len() >= MAX_KEPT_XATTRS || total > MAX_KEPT_XATTR_BYTES {
            return Err(super::SafeWriteError::AttributesNotKept(
                "too many or too large extended attributes".to_owned(),
            ));
        }
        let mut value = vec![0u8; size];
        if size != 0 {
            let n = call(unsafe {
                libc::fgetxattr(fd, name.as_ptr(), value.as_mut_ptr().cast(), size, 0, 0)
            })?;
            value.truncate(n);
        }
        out.push((name, value));
    }
    out.sort();
    Ok(out)
}

impl Kept {
    fn read(file: &File) -> Result<Self, super::SafeWriteError> {
        let meta = file.metadata().map_err(map_write_err)?;
        let flags = std::os::macos::fs::MetadataExt::st_flags(&meta);
        let fixed = libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND;
        Ok(Self {
            mode: meta.mode() & 0o7777,
            uid: meta.uid(),
            gid: meta.gid(),
            flags: flags & (libc::UF_HIDDEN | libc::UF_NODUMP | libc::UF_OPAQUE),
            locked: flags & fixed != 0,
            created: meta.created().ok(),
            access: AccessList::read(file).map_err(map_write_err)?,
            xattrs: kept_xattrs(file)?,
        })
    }

    fn apply(&self, file: &File) -> Result<(), super::SafeWriteError> {
        use std::os::macos::fs::FileTimesExt;
        for (name, value) in &self.xattrs {
            // SAFETY: open descriptor, terminated name, readable value.
            succeeded(unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            })
            .map_err(|error| {
                super::SafeWriteError::AttributesNotKept(format!(
                    "{}: {error}",
                    name.to_string_lossy()
                ))
            })?;
        }
        if self.flags != 0 {
            // SAFETY: our own open file.
            succeeded(unsafe { libc::fchflags(file.as_raw_fd(), self.flags) })
                .map_err(map_write_err)?;
        }
        if let Some(created) = self.created {
            file.set_times(std::fs::FileTimes::new().set_created(created))
                .map_err(map_write_err)?;
        }
        if Self::read(file)? != *self {
            return Err(super::SafeWriteError::AttributesNotKept(
                "they read back differently".to_owned(),
            ));
        }
        Ok(())
    }
}

impl PlatformTempFile {
    pub(super) fn apply_kept_attributes(&self) -> Result<(), super::SafeWriteError> {
        self.kept
            .as_ref()
            .map_or(Ok(()), |kept| kept.apply(&self.file))
    }

    pub(super) fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    pub(super) fn file(&self) -> &File {
        &self.file
    }

    pub(super) fn name(&self) -> &OsStr {
        OsStr::from_bytes(self.name.to_bytes())
    }

    pub(super) fn identity(&self) -> (u64, u64) {
        (self.identity.device, self.identity.inode)
    }

    pub(super) fn set_mode(&self, mode: u32) -> io::Result<()> {
        let safe_mode = (mode & 0o777) as libc::mode_t;
        // SAFETY: `self.file` is our exclusively owned regular file descriptor.
        succeeded(unsafe { libc::fchmod(self.file.as_raw_fd(), safe_mode) })
    }

    pub(super) fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    pub(super) fn disarm_cleanup(&mut self) {
        self.cleanup = false;
    }
}

impl Drop for PlatformTempFile {
    fn drop(&mut self) {
        // R8-C (F-2): never a name-based check-then-unlink. FC-01: whatever
        // could not be removed safely is left and reported.
        if self.cleanup {
            let outcome = unlink_owned_entry(&self.parent_dir, &self.name, self.identity);
            report_unremoved(&outcome, crate::file::KeptKind::Temporary, || {
                quarantine_path(&self.parent_dir, &self.name)
            });
        }
    }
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

/// Exclusively creates a `0o600` print PDF inside `target`'s parent directory using FD-based
/// operations (`O_CREAT | O_EXCL | O_NOFOLLOW`, `fchmod(fd, 0o600)`, `fstat(fd)`,
/// `renameatx_np(..., RENAME_EXCL)`).
///
/// The returned `PrintIdentity` comes directly from `fstat` on the created file descriptor
/// and the verified parent directory descriptor—NEVER from a post-publish path re-stat.
pub(super) fn create_exclusive_print_file_with_hook(
    target: &Path,
    bytes: &[u8],
    before_publish: impl FnOnce(),
) -> Result<PrintIdentity, super::PrintTempError> {
    let parent = Parent::open(target).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ELOOP) {
            super::PrintTempError::UnsafeDirectory(format!(
                "target parent directory is missing, not a directory, or a symlink: {err}"
            ))
        } else {
            super::PrintTempError::UnsafeDirectory(format!(
                "target parent directory verification failed: {err}"
            ))
        }
    })?;
    let parent_meta = parent
        .directory
        .metadata()
        .map_err(super::PrintTempError::Io)?;
    if !parent_meta.file_type().is_dir() {
        return Err(super::PrintTempError::UnsafeDirectory(
            "target parent is not a directory".to_owned(),
        ));
    }
    let parent_id = Identity::from(&parent_meta);

    let mut temp = Temporary::exclusive(&parent).map_err(super::PrintTempError::Io)?;
    // Set 0o600 strictly via FD (`fchmod`) BEFORE publishing; never path-based chmod.
    // SAFETY: `temp.file` is a valid open descriptor owned exclusively by this call.
    succeeded(unsafe { libc::fchmod(temp.file.as_raw_fd(), 0o600) })
        .map_err(super::PrintTempError::Io)?;
    temp.file
        .write_all(bytes)
        .map_err(super::PrintTempError::Io)?;
    temp.file.sync_all().map_err(super::PrintTempError::Io)?;

    // Capture file identity strictly from the open FD before publication.
    let file_meta = temp.file.metadata().map_err(super::PrintTempError::Io)?;
    let file_id = Identity::from(&file_meta);

    before_publish();

    // Atomic exclusive publish: fails with EEXIST if any file or symlink exists at target,
    // leaving the competing file completely untouched while `temp`'s Drop removes only our staging file.
    // SAFETY: Both directory descriptors and NUL-terminated names are valid.
    let rc = unsafe {
        libc::renameatx_np(
            parent.directory.as_raw_fd(),
            temp.name.as_ptr(),
            parent.directory.as_raw_fd(),
            parent.name.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        return Err(if err.kind() == io::ErrorKind::AlreadyExists {
            super::PrintTempError::AlreadyExists
        } else {
            super::PrintTempError::Io(err)
        });
    }
    temp.cleanup = false;
    let _ = parent.directory.sync_all();

    Ok(PrintIdentity {
        parent_dev: parent_id.device,
        parent_ino: parent_id.inode,
        file_dev: file_id.device,
        file_ino: file_id.inode,
    })
}

/// Unlinks `path` ONLY if its parent directory FD matches `(parent_dev, parent_ino)` and
/// the `O_NOFOLLOW`-opened target FD is a regular file with `nlink == 1` matching `(file_dev, file_ino)`.
///
/// Note on OS limitation: POSIX/macOS has no single atomic `unlinkat_if_inode` syscall,
/// so a minimal TOCTOU window remains between `fstat` and `unlinkat` within the `0o700` spool dir.
pub(super) fn unlink_print_file_if_owned(path: &Path, id: PrintIdentity) -> io::Result<bool> {
    let parent = match Parent::open(path) {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(false),
        Err(e) => return Err(e),
    };
    let parent_meta = parent.directory.metadata()?;
    if parent_meta.dev() != id.parent_dev || parent_meta.ino() != id.parent_ino {
        return Ok(false);
    }
    let file = match open_at(&parent.directory, &parent.name, OPEN_FILE, 0) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file()
        || meta.nlink() != 1
        || meta.dev() != id.file_dev
        || meta.ino() != id.file_ino
    {
        return Ok(false);
    }
    drop(file);
    // SAFETY: `parent.directory` and `parent.name` are valid.
    succeeded(unsafe { libc::unlinkat(parent.directory.as_raw_fd(), parent.name.as_ptr(), 0) })?;
    Ok(true)
}

pub(super) type PrintManifestRead = ((u64, u64), Option<Vec<u8>>);

/// Safely reads the spool directory identity and optional ownership manifest using `O_NOFOLLOW`.
/// Returns `Err` if the directory is invalid/symlink or the manifest is a symlink/special/oversized file.
pub(super) fn read_print_manifest_safely(spool_dir: &Path) -> io::Result<PrintManifestRead> {
    let dir = PlatformDir::open_root(spool_dir).map_err(|err| match err {
        SafeReadError::Io(e) => e,
        _ => io::Error::new(io::ErrorKind::PermissionDenied, "unsafe spool directory"),
    })?;
    let dir_meta = dir.directory.metadata()?;
    if !dir_meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "spool path is not a directory",
        ));
    }
    let dir_id = (dir_meta.dev(), dir_meta.ino());
    let cname = CString::new(PRINT_MANIFEST_NAME).expect("manifest name is NUL free");
    let file = match open_at(&dir.directory, &cname, OPEN_FILE, 0) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((dir_id, None)),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.nlink() != 1 || meta.len() > MAX_PRINT_MANIFEST_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "print ownership manifest failed regular-file/size check",
        ));
    }
    let mut buf = Vec::with_capacity(meta.len().min(MAX_PRINT_MANIFEST_BYTES) as usize);
    file.take(MAX_PRINT_MANIFEST_BYTES.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_PRINT_MANIFEST_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "print ownership manifest exceeded size limit",
        ));
    }
    Ok((dir_id, Some(buf)))
}

/// Atomically writes the ownership manifest inside `spool_dir` using FD-based `O_EXCL` temp + `fchmod(0o600)` + `renameat`.
pub(super) fn write_print_manifest_atomically(
    spool_dir: &Path,
    expected_dir_id: (u64, u64),
    bytes: &[u8],
) -> io::Result<()> {
    let target = spool_dir.join(PRINT_MANIFEST_NAME);
    let parent = Parent::open(&target)?;
    let pmeta = parent.directory.metadata()?;
    if (pmeta.dev(), pmeta.ino()) != expected_dir_id {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "spool directory identity changed before manifest update",
        ));
    }
    // If manifest already exists, refuse replacing a symlink or hardlinked file
    match stat_at(&parent.directory, &parent.name) {
        Ok(st) => {
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_nlink != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "existing manifest is not a single-link regular file",
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let mut temp = Temporary::exclusive(&parent)?;
    // SAFETY: `temp.file` is our exclusively created file descriptor.
    succeeded(unsafe { libc::fchmod(temp.file.as_raw_fd(), 0o600) })?;
    temp.file.write_all(bytes)?;
    temp.file.sync_all()?;
    // SAFETY: Both directory descriptors and NUL-terminated names are valid.
    succeeded(unsafe {
        libc::renameat(
            parent.directory.as_raw_fd(),
            temp.name.as_ptr(),
            parent.directory.as_raw_fd(),
            parent.name.as_ptr(),
        )
    })?;
    temp.cleanup = false;
    let _ = parent.directory.sync_all();
    Ok(())
}

/// Acquires an OS kernel-managed advisory exclusive lock (`flock(LOCK_EX | LOCK_NB)`)
/// on `lock_path` via `O_NOFOLLOW`. Returns `Ok(Some(file))` if acquired, `Ok(None)` if
/// another live process holds the lock. Automatically released by the OS kernel on SIGKILL/crash.
pub(crate) fn try_lock_exclusive_file(lock_path: &Path) -> io::Result<Option<File>> {
    let parent = Parent::open(lock_path)?;
    let flags = libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let file = open_at(&parent.directory, &parent.name, flags, 0o600)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "lock target is not a single-link regular file",
        ));
    }
    // SAFETY: `file` is a valid open regular file descriptor.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        let _ = parent.directory.sync_all();
        return Ok(Some(file));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.kind() == io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(err)
    }
}

/// Durably writes a `0o600` private file inside `target`'s parent directory using `O_EXCL` temp,
/// `fchmod(0o600)`, `fsync(file)`, atomic `renameatx_np(RENAME_EXCL)` (when `exclusive == true`)
/// or `renameat` (when `exclusive == false`), and `fsync(parent_dir)`.
pub(crate) fn write_private_durable(
    target: &Path,
    bytes: &[u8],
    exclusive: bool,
) -> io::Result<()> {
    let parent = Parent::open(target)?;
    if !exclusive {
        match stat_at(&parent.directory, &parent.name) {
            Ok(st) => {
                if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_nlink != 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "existing private target is not a single-link regular file",
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut temp = Temporary::exclusive(&parent)?;
    // SAFETY: `temp.file` is our exclusively created file descriptor.
    succeeded(unsafe { libc::fchmod(temp.file.as_raw_fd(), 0o600) })?;
    temp.file.write_all(bytes)?;
    temp.file.sync_all()?;
    if exclusive {
        // SAFETY: Both directory descriptors and NUL-terminated names are valid.
        succeeded(unsafe {
            libc::renameatx_np(
                parent.directory.as_raw_fd(),
                temp.name.as_ptr(),
                parent.directory.as_raw_fd(),
                parent.name.as_ptr(),
                libc::RENAME_EXCL,
            )
        })?;
    } else {
        // SAFETY: Both directory descriptors and NUL-terminated names are valid.
        succeeded(unsafe {
            libc::renameat(
                parent.directory.as_raw_fd(),
                temp.name.as_ptr(),
                parent.directory.as_raw_fd(),
                parent.name.as_ptr(),
            )
        })?;
    }
    temp.cleanup = false;
    parent.directory.sync_all()?;
    Ok(())
}

/// Bounded-memory variant of [`write_private_durable`]: the caller streams the payload through
/// `write` in chunks, so arbitrarily large content never has to exist as one in-memory buffer
/// (Phase 8-6-2B-R2 Work B). Same `O_EXCL` temp, `fchmod(0o600)`, `fsync(file)`, exclusive
/// rename, and parent-directory `fsync` as the in-memory variant.
pub(crate) fn write_private_durable_streaming(
    target: &Path,
    exclusive: bool,
    write: &mut dyn FnMut(&mut dyn io::Write) -> io::Result<()>,
) -> io::Result<()> {
    let parent = Parent::open(target)?;
    if !exclusive {
        match stat_at(&parent.directory, &parent.name) {
            Ok(st) => {
                if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_nlink != 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "existing private target is not a single-link regular file",
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut temp = Temporary::exclusive(&parent)?;
    // SAFETY: `temp.file` is our exclusively created file descriptor.
    succeeded(unsafe { libc::fchmod(temp.file.as_raw_fd(), 0o600) })?;
    write(&mut temp.file)?;
    temp.file.sync_all()?;
    if exclusive {
        // SAFETY: Both directory descriptors and NUL-terminated names are valid.
        succeeded(unsafe {
            libc::renameatx_np(
                parent.directory.as_raw_fd(),
                temp.name.as_ptr(),
                parent.directory.as_raw_fd(),
                parent.name.as_ptr(),
                libc::RENAME_EXCL,
            )
        })?;
    } else {
        // SAFETY: Both directory descriptors and NUL-terminated names are valid.
        succeeded(unsafe {
            libc::renameat(
                parent.directory.as_raw_fd(),
                temp.name.as_ptr(),
                parent.directory.as_raw_fd(),
                parent.name.as_ptr(),
            )
        })?;
    }
    temp.cleanup = false;
    parent.directory.sync_all()?;
    Ok(())
}

#[cfg(test)]
#[path = "macos_tests.rs"]
mod tests;

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    fn stamp(inode: u64, size: u64, mtime: i64) -> Stamp {
        Stamp {
            identity: Identity { device: 7, inode },
            uid: 501,
            gid: 20,
            mode: 0o100700,
            size,
            modified: (mtime, 0),
            changed: (mtime, 0),
        }
    }

    fn observed(stamp: Stamp, bytes: &[u8]) -> Observed {
        Observed {
            parent: Identity {
                device: 7,
                inode: 1,
            },
            stamp,
            content: ObservedContent::Bytes(crate::OriginalBytes::from_vec(bytes.to_vec())),
        }
    }

    #[test]
    fn ordinary_snapshot_keeps_the_strict_stamp_comparison() {
        let before = observed(stamp(100, 4, 10), b"same");
        assert!(current_matches_before(&stamp(100, 4, 10), b"same", &before));
        // Same content but a replaced inode or touched times is still a change.
        assert!(!current_matches_before(
            &stamp(101, 4, 10),
            b"same",
            &before
        ));
        assert!(!current_matches_before(
            &stamp(100, 4, 11),
            b"same",
            &before
        ));
    }
}
