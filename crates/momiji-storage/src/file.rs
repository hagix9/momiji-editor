use crate::{DecodedText, Encoding, LineEndings};
use std::{
    fmt, io,
    path::{Path, PathBuf},
};

#[cfg(target_os = "macos")]
#[path = "file/macos.rs"]
mod platform;

#[cfg(windows)]
#[path = "file/windows.rs"]
pub(crate) mod platform;

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use super::*;
    use std::sync::Arc;

    #[derive(Clone)]
    pub(super) struct Observed;

    impl Observed {
        pub(super) fn cached_identity(&self) -> Option<(u64, u64)> {
            None
        }

        pub(super) fn original_bytes(&self) -> Option<crate::OriginalBytes> {
            Some(crate::OriginalBytes::Binary(
                std::sync::Arc::new(Vec::new()),
            ))
        }

        pub(super) fn content_digest(&self) -> (u64, [u8; 32]) {
            (0, [0; 32])
        }

        pub(super) fn content_len(&self) -> u64 {
            0
        }

        pub(super) fn published_identity(
            &self,
        ) -> Option<(u64, u64, Option<std::time::SystemTime>, bool)> {
            None
        }

        pub(super) fn with_bytes(self, _bytes: crate::OriginalBytes) -> Option<Self> {
            None
        }
    }

    pub(super) fn open(
        _path: &Path,
    ) -> Result<(PathBuf, Observed, crate::OriginalBytes), FileError> {
        Err(FileError::UnsupportedPlatform)
    }

    pub(super) fn open_limited(
        _path: &Path,
        _max_bytes: u64,
    ) -> Result<(PathBuf, Observed, crate::OriginalBytes), FileError> {
        Err(FileError::UnsupportedPlatform)
    }

    pub(super) fn store_with_mount_and_steps(
        _path: &Path,
        _before: Option<&Observed>,
        _bytes: &[u8],
        _expected_mount: Option<&crate::MountIdentity>,
        _probe: &dyn crate::MountProbe,
        _steps: &mut dyn SaveSteps,
    ) -> Result<Observed, SaveError> {
        Err(SaveError::UnsupportedPlatform)
    }
    pub(super) fn store_stream_with_mount_and_steps(
        _path: &Path,
        _before: Option<&Observed>,
        _source: &dyn crate::SaveByteSource,
        _expected_mount: Option<&crate::MountIdentity>,
        _probe: &dyn crate::MountProbe,
        _steps: &mut dyn SaveSteps,
    ) -> Result<Observed, SaveError> {
        Err(SaveError::UnsupportedPlatform)
    }

    pub(super) fn store_stream_with_mount_and_approved_steps(
        _path: &Path,
        _before: Option<&Observed>,
        _approved: &crate::FileFingerprint,
        _source: &dyn crate::SaveByteSource,
        _expected_mount: Option<&crate::MountIdentity>,
        _probe: &dyn crate::MountProbe,
        _steps: &mut dyn SaveSteps,
    ) -> Result<Observed, SaveError> {
        Err(SaveError::UnsupportedPlatform)
    }

    pub(super) fn verify_current_streaming(
        _path: &Path,
        _before: &Observed,
    ) -> Result<(), FileError> {
        Err(FileError::UnsupportedPlatform)
    }

    pub(super) fn read_verified(_path: &Path, _before: &Observed) -> Result<Observed, FileError> {
        Err(FileError::UnsupportedPlatform)
    }

    pub(super) fn verify_current_streaming_for_activation(
        _path: &Path,
        _before: &Observed,
    ) -> Result<(), FileError> {
        Err(FileError::UnsupportedPlatform)
    }

    pub(super) fn verify_same_content(
        _path: &Path,
        _before: &Observed,
    ) -> Result<Observed, FileError> {
        Err(FileError::UnsupportedPlatform)
    }

    impl Observed {
        pub(super) fn disk_stamp(&self) -> Option<super::DiskStamp> {
            None
        }
    }

    pub(super) struct PlatformDir {
        path: PathBuf,
    }

    impl PlatformDir {
        pub(super) fn open_root(path: &Path) -> Result<Self, SafeReadError> {
            let meta = std::fs::symlink_metadata(path).map_err(|err| {
                if err.kind() == io::ErrorKind::PermissionDenied {
                    SafeReadError::PermissionDenied
                } else {
                    SafeReadError::Io(err)
                }
            })?;
            if meta.file_type().is_symlink() {
                return Err(SafeReadError::Symlink);
            }
            if !meta.is_dir() {
                return Err(SafeReadError::SpecialFile);
            }
            Ok(Self {
                path: path.to_path_buf(),
            })
        }

        pub(super) fn open_subdir(&self, name: &std::ffi::OsStr) -> Result<Self, SafeReadError> {
            Self::open_root(&self.path.join(name))
        }

        pub(super) fn read_entries(
            &self,
        ) -> Result<Vec<(std::ffi::OsString, DirEntryKind)>, SafeReadError> {
            let mut out = Vec::new();
            let rd = std::fs::read_dir(&self.path).map_err(|err| {
                if err.kind() == io::ErrorKind::PermissionDenied {
                    SafeReadError::PermissionDenied
                } else {
                    SafeReadError::Io(err)
                }
            })?;
            for entry in rd.flatten() {
                let name = entry.file_name();
                let ft = match entry.file_type() {
                    Ok(ft) => ft,
                    Err(_) => continue,
                };
                let kind = if ft.is_symlink() {
                    DirEntryKind::Symlink
                } else if ft.is_dir() {
                    DirEntryKind::Dir
                } else if ft.is_file() {
                    DirEntryKind::File
                } else {
                    DirEntryKind::Special
                };
                out.push((name, kind));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(out)
        }

        pub(super) fn read_file_limited(
            &self,
            name: &std::ffi::OsStr,
            max_bytes: u64,
        ) -> Result<(Vec<u8>, Option<std::time::SystemTime>), SafeReadError> {
            read_regular_file_limited(&self.path.join(name), max_bytes)
        }

        pub(super) fn identity(&self) -> io::Result<(u64, u64)> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "directory identity requires platform adapter",
            ))
        }

        pub(super) fn open_parent_dir(&self) -> Result<Self, SafeReadError> {
            Err(SafeReadError::Io(io::Error::new(
                io::ErrorKind::Unsupported,
                "parent directory handle requires platform adapter",
            )))
        }

        pub(super) fn stat_entry(
            &self,
            _name: &std::ffi::OsStr,
        ) -> Result<super::DirEntryMeta, SafeReadError> {
            Err(SafeReadError::Io(io::Error::new(
                io::ErrorKind::Unsupported,
                "entry stat requires platform adapter",
            )))
        }

        pub(super) fn open_file_nofollow(
            &self,
            _name: &std::ffi::OsStr,
        ) -> Result<(std::fs::File, super::DirEntryMeta), SafeReadError> {
            Err(SafeReadError::Io(io::Error::new(
                io::ErrorKind::Unsupported,
                "nofollow file open requires platform adapter",
            )))
        }

        pub(super) fn ensure_subdir_nofollow(
            &self,
            _name: &std::ffi::OsStr,
        ) -> Result<(Self, bool), super::SafeWriteError> {
            Err(super::SafeWriteError::UnsupportedPlatform)
        }

        pub(super) fn create_temp_exclusive(
            &self,
            _prefix: &str,
        ) -> Result<PlatformTempFile, super::SafeWriteError> {
            Err(super::SafeWriteError::UnsupportedPlatform)
        }

        pub(super) fn publish_new_exclusive(
            &self,
            _temp: &mut PlatformTempFile,
            _target_name: &std::ffi::OsStr,
        ) -> Result<(), super::SafeWriteError> {
            Err(super::SafeWriteError::UnsupportedPlatform)
        }

        pub(super) fn keep_attributes_of(
            &self,
            _temp: &mut PlatformTempFile,
            _target_name: &std::ffi::OsStr,
        ) -> Result<(), super::SafeWriteError> {
            Err(super::SafeWriteError::UnsupportedPlatform)
        }

        pub(super) fn swap_existing_atomic(
            &self,
            _temp: &mut PlatformTempFile,
            _target_name: &std::ffi::OsStr,
        ) -> Result<(), super::SafeWriteError> {
            Err(super::SafeWriteError::UnsupportedPlatform)
        }

        pub(super) fn unlink_verified_entry(
            &self,
            _name: &std::ffi::OsStr,
            _expected_dev: u64,
            _expected_ino: u64,
        ) -> Result<(), super::SafeWriteError> {
            Err(super::SafeWriteError::UnsupportedPlatform)
        }

        pub(super) fn sync_dir(&self) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "directory fsync requires platform adapter",
            ))
        }
    }

    pub(super) struct PlatformTempFile {
        file: std::fs::File,
        name: std::ffi::OsString,
    }

    impl PlatformTempFile {
        pub(super) fn apply_kept_attributes(&self) -> Result<(), super::SafeWriteError> {
            Err(super::SafeWriteError::UnsupportedPlatform)
        }

        pub(super) fn file_mut(&mut self) -> &mut std::fs::File {
            &mut self.file
        }

        pub(super) fn file(&self) -> &std::fs::File {
            &self.file
        }

        pub(super) fn name(&self) -> &std::ffi::OsStr {
            &self.name
        }

        pub(super) fn identity(&self) -> (u64, u64) {
            (0, 0)
        }

        pub(super) fn set_mode(&self, _mode: u32) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported platform",
            ))
        }

        pub(super) fn sync_all(&self) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported platform",
            ))
        }

        pub(super) fn disarm_cleanup(&mut self) {}
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(super) struct PrintIdentity {
        pub(super) parent_dev: u64,
        pub(super) parent_ino: u64,
        pub(super) file_dev: u64,
        pub(super) file_ino: u64,
    }

    pub(super) fn create_exclusive_print_file_with_hook(
        _target: &Path,
        _bytes: &[u8],
        _before_publish: impl FnOnce(),
    ) -> Result<PrintIdentity, super::PrintTempError> {
        Err(super::PrintTempError::Save(SaveError::UnsupportedPlatform))
    }

    pub(super) fn unlink_print_file_if_owned(_path: &Path, _id: PrintIdentity) -> io::Result<bool> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported platform",
        ))
    }

    pub(super) type PrintManifestRead = ((u64, u64), Option<Vec<u8>>);

    pub(super) fn read_print_manifest_safely(_spool_dir: &Path) -> io::Result<PrintManifestRead> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported platform",
        ))
    }

    pub(super) fn write_print_manifest_atomically(
        _spool_dir: &Path,
        _expected_dir_id: (u64, u64),
        _bytes: &[u8],
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported platform",
        ))
    }
}

/// Deterministic stage hooks for testing real storage save stages (`store_with`).
/// Production code always passes `&mut ()` (zero-cost no-op) (B-P8-3-R1-04).
pub trait SaveSteps {
    fn stage(&mut self, _stage: SaveStage) -> io::Result<()> {
        Ok(())
    }

    fn write(&mut self, file: &mut std::fs::File, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write;
        file.write_all(bytes)
    }

    /// Hook invoked immediately before the atomic rename syscall so tests can inject
    /// a real replace-stage error boundary after partial/complete write and recheck.
    fn before_replace(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Windows: between the second name of the old content and the rename, so that tests can
    /// stop a save there (Phase 9-2).
    fn linked(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Streams exact save bytes from an immutable generation. The default keeps the legacy
    /// materialized-hook contract; product streaming steps override this to avoid the full Vec.
    fn write_stream(
        &mut self,
        file: &mut std::fs::File,
        source: &dyn crate::SaveByteSource,
    ) -> io::Result<()> {
        // Legacy compatibility hook: materializes bytes only for steps that do not override
        // `write_stream`. Product streaming steps never reach this path (R3D B-01/B-05).
        let len = source.len().map_err(|error| match error {
            crate::SaveStreamError::Io(error) => error,
            crate::SaveStreamError::Codec(error) => std::io::Error::other(format!("{error}")),
        })?;
        let mut bytes = Vec::with_capacity(len);
        source.write_to(&mut bytes)?;
        self.write(file, &bytes)
    }
}

impl SaveSteps for () {}

/// R8-FC FC-01: temporaries (or objects found at a temporary's name) that
/// could not be removed or put back safely and were therefore LEFT in place.
/// Momiji never falls back to a name-based check-then-unlink; where no safe
/// removal exists (network volumes, file systems without an exclusive rename
/// or without a private quarantine directory) the entry stays and is reported
/// here, including from `Drop` paths that cannot return an error. The app
/// drains this after each save and tells the user. Bounded: at most
/// [`KEPT_TEMPORARIES_MAX`] paths are held; further ones are counted.
static KEPT_TEMPORARIES: std::sync::Mutex<(Vec<(PathBuf, KeptKind)>, usize)> =
    std::sync::Mutex::new((Vec::new(), 0));

/// R8-FC: what a kept entry is, so the user is told the right thing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeptKind {
    /// A temporary file of an unfinished or refused save (no user content
    /// beyond what the save was writing).
    Temporary,
    /// The previous content of the file, left under a temporary name after
    /// a verified save replaced it.
    PreviousContent,
    /// An entry Momiji created a moment ago but could not identify as its
    /// own any more: it may belong to someone else and must not be deleted
    /// without checking.
    Unidentified,
    /// R8-FC-R1 (review M-2): the empty temporary a new-file save creates
    /// only to prove the share's permission support, before anything is
    /// written. Unrelated to whether the save itself succeeded.
    Probe,
}

/// Upper bound of paths held by the kept-temporaries report.
pub const KEPT_TEMPORARIES_MAX: usize = 64;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn note_kept_temporary(path: PathBuf, kind: KeptKind) {
    let mut kept = KEPT_TEMPORARIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if kept.0.len() < KEPT_TEMPORARIES_MAX {
        kept.0.push((path, kind));
    } else {
        kept.1 += 1;
    }
}

/// Takes the paths of temporaries Momiji left in place because it could not
/// remove them safely (see [`note_kept_temporary`]), and the number of
/// further ones beyond [`KEPT_TEMPORARIES_MAX`].
pub fn take_kept_temporaries() -> (Vec<(PathBuf, KeptKind)>, usize) {
    let mut kept = KEPT_TEMPORARIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (std::mem::take(&mut kept.0), std::mem::take(&mut kept.1))
}

/// Phase 9-2 (P91-IA-01): what a save that was cut off (a crash, a power failure) can leave on
/// Windows. Nothing here goes by a name alone, and only [`remove_interrupted_save_name`] changes
/// anything.
///
/// The second name that a save gave to the file at `path`, when the save ended before it took
/// that name away again. Such a file has two names and is refused as a hard link.
pub fn interrupted_save_name(path: &Path) -> io::Result<Option<PathBuf>> {
    #[cfg(windows)]
    return platform::interrupted_save_name(path);
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(None)
    }
}

/// Takes that second name away. The file and its content stay under `path`. `false`: it is not
/// in that state any more, and nothing was changed.
pub fn remove_interrupted_save_name(path: &Path) -> io::Result<bool> {
    #[cfg(windows)]
    return platform::remove_interrupted_save_name(path);
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(false)
    }
}

/// The text of a file in that state, for a new document; the file is not changed. It is opened
/// and decoded as every other file, so the caller has to look at `is_read_only`: bytes that are
/// not valid, or an encoding that only the user can choose.
pub fn read_interrupted_save(path: &Path, max_bytes: u64) -> Result<DecodedText, FileError> {
    refuse_known_network_path(path)?;
    #[cfg(windows)]
    return Ok(DecodedText::decode(
        platform::read_interrupted_save(path, max_bytes)?,
        None,
    ));
    #[cfg(not(windows))]
    {
        let _ = max_bytes;
        Err(FileError::Io(io::ErrorKind::Unsupported.into()))
    }
}

/// Files in `folder` that a save left behind and that no program is using now: the content before
/// or after that save. At most `most`.
pub fn leftover_saves(folder: &Path, most: usize) -> io::Result<Vec<PathBuf>> {
    #[cfg(windows)]
    return platform::leftover_saves(folder, most);
    #[cfg(not(windows))]
    {
        let _ = (folder, most);
        Ok(Vec::new())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SaveStage {
    OpenParent,
    Inspect,
    CreateTemporary,
    Write,
    ApplyAttributes,
    SyncFile,
    Recheck,
    Replace,
    VerifyReplacement,
    SyncDirectory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Conflict {
    /// Phase 8-6-NAS-FREEZE: the path is on a known network mount, which is
    /// outside the supported scope; nothing on it was opened or written.
    NetworkLocation,
    MissingTarget,
    ExistingTarget,
    FileChanged,
    ParentChanged,
    MountChanged,
    UnsafePath,
    UnsupportedAttributes,
}

#[derive(Debug)]
pub enum FileError {
    Io(io::Error),
    Conflict(Conflict),
    TooLarge { maximum: u64 },
    UnsupportedPlatform,
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "file read failed: {error}"),
            Self::Conflict(conflict) => write!(f, "file read refused: {conflict:?}"),
            Self::TooLarge { maximum } => {
                write!(f, "file exceeds the editable limit of {maximum} bytes")
            }
            Self::UnsupportedPlatform => {
                f.write_str("verified file adapter unavailable on this platform")
            }
        }
    }
}

impl std::error::Error for FileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum SaveError {
    Conflict(Conflict),
    Failed {
        stage: SaveStage,
        error: io::Error,
    },
    /// The destination may already have changed. The old version may be retained
    /// under a recovery name in the parent directory. Reinspect before retrying.
    Uncertain {
        stage: SaveStage,
        recovery: Option<PathBuf>,
        error: io::Error,
    },
    /// Use an explicitly chosen new destination when safe replacement is unavailable.
    UnsupportedReplacement,
    UnsupportedPlatform,
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict(conflict) => write!(f, "save conflict: {conflict:?}"),
            Self::Failed { stage, error } => write!(f, "save failed at {stage:?}: {error}"),
            Self::Uncertain { stage, error, .. } => {
                write!(f, "save outcome uncertain at {stage:?}: {error}")
            }
            Self::UnsupportedReplacement => {
                f.write_str("atomic replacement unsupported on this volume")
            }
            Self::UnsupportedPlatform => {
                f.write_str("verified save adapter unavailable on this platform")
            }
        }
    }
}

impl std::error::Error for SaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Failed { error, .. } | Self::Uncertain { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// Phase 8-10-1: the cheap on-disk version of a file (one `lstat`, no content read). The
/// status-change time is part of it, so a change that restores the size and the modification
/// time is still seen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiskStamp {
    pub dev: u64,
    pub ino: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub size: u64,
    pub modified: (i64, i64),
    pub changed: (i64, i64),
}

/// Phase 8-10-1: what one look at a path found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiskLook {
    Present(DiskStamp),
    /// Nothing at the path (or a parent folder is gone).
    Missing,
    /// A link, a hard-linked file or something that is not a regular file.
    Unsafe,
    /// The path could not be examined (for example no permission); nothing is concluded.
    Unknown,
}

impl DiskLook {
    /// Looks at `path` without opening it or following a link. May block on a slow volume:
    /// call it off the GUI thread. A path under a known network mount is never touched.
    pub fn at(path: &Path) -> Self {
        if crate::mount::known_network_mount(path).is_some() {
            return Self::Unknown;
        }
        match crate::os_meta::symlink_metadata(path) {
            Ok(meta) => Self::from_metadata(&meta),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Self::Missing
            }
            Err(_) => Self::Unknown,
        }
    }

    fn from_metadata(meta: &crate::os_meta::OsMetadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        if !meta.file_type().is_file() || meta.nlink() != 1 {
            return Self::Unsafe;
        }
        Self::Present(DiskStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode(),
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

/// A loaded revision and an expected disk version. Its decoded source remains
/// stable after save so edit provenance and older undo states still refer to it.
/// `baseline_sha256` is always derived directly from the exact bytes read at open
/// or durably written at save (never re-hashed asynchronously from the path).
#[derive(Clone)]
pub struct LoadedFile {
    path: PathBuf,
    before: platform::Observed,
    source: DecodedText,
    line_endings: LineEndings,
    baseline_sha256: String,
    baseline_sha256_raw: [u8; 32],
    mount: std::sync::Arc<crate::MountIdentity>,
}

/// Phase 8-6-NAS-FREEZE: refuses a path under a known network mount before
/// any I/O on it (see [`crate::mount::known_network_mount`]).
pub(crate) fn refuse_known_network_path(path: &Path) -> Result<(), FileError> {
    if crate::mount::known_network_mount(path).is_some() {
        return Err(FileError::Conflict(Conflict::NetworkLocation));
    }
    Ok(())
}

/// Phase 8-6-NAS-FREEZE: a Save As destination on a network location (the
/// approved identity, or a path under a known network mount) is refused
/// before the destination is probed or touched.
fn refuse_network_destination(
    path: &Path,
    expected_mount: Option<&crate::MountIdentity>,
) -> Result<(), SaveError> {
    if expected_mount.is_some_and(crate::MountIdentity::is_network)
        || crate::mount::known_network_mount(path).is_some()
    {
        return Err(SaveError::Conflict(Conflict::NetworkLocation));
    }
    Ok(())
}

fn refuse_network_document(mount: &crate::MountIdentity) -> Result<(), SaveError> {
    if mount.is_network() {
        return Err(SaveError::Conflict(Conflict::NetworkLocation));
    }
    Ok(())
}

impl LoadedFile {
    pub fn open(path: impl AsRef<Path>, encoding: Option<Encoding>) -> Result<Self, FileError> {
        Self::open_with_mount_probe(path, encoding, &crate::OsMountProbe)
    }

    pub fn open_with_mount_probe(
        path: impl AsRef<Path>,
        encoding: Option<Encoding>,
        probe: &dyn crate::MountProbe,
    ) -> Result<Self, FileError> {
        refuse_known_network_path(path.as_ref())?;
        let (path, before, bytes) = platform::open(path.as_ref())?;
        let mount = std::sync::Arc::new(probe_parent_mount(&path, probe));
        let baseline_sha256_raw = crate::sha256::sha256_bytes(bytes.as_slice());
        let baseline_sha256 = crate::sha256::encode_hex(&baseline_sha256_raw);
        let source = DecodedText::decode(bytes, encoding);
        let line_endings = source.line_endings();
        Ok(Self {
            path,
            before,
            source,
            line_endings,
            baseline_sha256,
            baseline_sha256_raw,
            mount,
        })
    }

    /// Opens a file with an explicit upper byte limit (`max_bytes`) in a single atomic
    /// `observe` snapshot so decoded bytes and save-baseline metadata always originate
    /// from the exact same file descriptor and disk version (B-R1-01).
    pub fn open_limited(
        path: impl AsRef<Path>,
        encoding: Option<Encoding>,
        max_bytes: u64,
    ) -> Result<Self, FileError> {
        Self::open_limited_with_mount_probe(path, encoding, max_bytes, &crate::OsMountProbe)
    }

    pub fn open_limited_with_mount_probe(
        path: impl AsRef<Path>,
        encoding: Option<Encoding>,
        max_bytes: u64,
        probe: &dyn crate::MountProbe,
    ) -> Result<Self, FileError> {
        refuse_known_network_path(path.as_ref())?;
        let (path, before, bytes) = platform::open_limited(path.as_ref(), max_bytes)?;
        let mount = std::sync::Arc::new(probe_parent_mount(&path, probe));
        let baseline_sha256_raw = crate::sha256::sha256_bytes(bytes.as_slice());
        let baseline_sha256 = crate::sha256::encode_hex(&baseline_sha256_raw);
        let source = DecodedText::decode(bytes, encoding);
        let line_endings = source.line_endings();
        Ok(Self {
            path,
            before,
            source,
            line_endings,
            baseline_sha256,
            baseline_sha256_raw,
            mount,
        })
    }

    /// Opens a file ONCE under `max_bytes`, verifies that the ACTUALLY READ snapshot (`before`
    /// and its exact `bytes`) strictly matches `approved` (`dev`/`ino`/`size`/`modified`/`mode`/
    /// `SHA-256`, regular non-symlink file, `nlink == 1`, mid-read stability), and decodes from
    /// that exact verified `Arc<[u8]>` (never performing a separate read) (B-A4-R1-01 / B-A4-R2-01).
    ///
    /// If auto-detection (`None`) yields an ambiguous or invalid decode and `fallback_encoding`
    /// is provided, EXPLICITLY drops the first `DecodedText` (freeing its decoded text & boundary
    /// table) BEFORE decoding the SAME verified `Arc<[u8]>` with `fallback_encoding`, ensuring
    /// two decoded buffers NEVER coexist in memory (B-A4-R2-01). Fails closed if still invalid.
    pub fn open_limited_matching_fingerprint(
        path: impl AsRef<Path>,
        fallback_encoding: Option<Encoding>,
        max_bytes: u64,
        approved: &crate::FileFingerprint,
    ) -> Result<Self, FileError> {
        refuse_known_network_path(path.as_ref())?;
        let (resolved_path, before, bytes) = platform::open_limited(path.as_ref(), max_bytes)?;
        let baseline_sha256_raw = crate::sha256::sha256_bytes(bytes.as_slice());
        if !before.matches_approved_fingerprint_with_sha256(approved, &baseline_sha256_raw) {
            return Err(FileError::Conflict(Conflict::FileChanged));
        }
        let baseline_sha256 = crate::sha256::encode_hex(&baseline_sha256_raw);
        let decoded = DecodedText::decode(std::clone::Clone::clone(&bytes), None);
        // Phase 8-8-2: the Shift_JIS / CP932 rule may make the automatic reading editable
        // with the other of the two. The document's current encoding (`fallback_encoding`)
        // then still wins, as it did before that rule: a reload never switches between
        // Shift_JIS and CP932 on its own, and a change the current encoding cannot read
        // stays a conflict.
        let legacy = |e: Encoding| matches!(e, Encoding::ShiftJis | Encoding::Cp932);
        let keeps_current = fallback_encoding.is_none_or(|current| {
            !(legacy(current) && legacy(decoded.encoding()) && decoded.encoding() != current)
        });
        let source = if !decoded.is_read_only() && keeps_current {
            decoded
        } else if let Some(enc) = fallback_encoding {
            // Explicitly release initial decoded text & boundary table BEFORE fallback decode
            // so peak heap usage stays strictly within the single-decode load budget (B-A4-R2-01).
            drop(decoded);
            let fallback_decoded = DecodedText::decode(bytes, Some(enc));
            if fallback_decoded.is_read_only() {
                return Err(FileError::Conflict(Conflict::FileChanged));
            }
            fallback_decoded
        } else {
            return Err(FileError::Conflict(Conflict::FileChanged));
        };
        let mount = std::sync::Arc::new(probe_parent_mount(&resolved_path, &crate::OsMountProbe));
        let line_endings = source.line_endings();
        Ok(Self {
            path: resolved_path,
            before,
            source,
            line_endings,
            baseline_sha256,
            baseline_sha256_raw,
            mount,
        })
    }

    /// Re-verifies in O(1) on the GUI thread whether the immutable observed snapshot backing
    /// this `LoadedFile` matches `approved` using the pre-computed digest of its exact bytes
    /// (B-A4-R1-01 / A-4-R3 §5: zero disk I/O, zero GUI-thread O(N) SHA-256 recomputation).
    pub fn matches_approved_fingerprint(&self, approved: &crate::FileFingerprint) -> bool {
        self.before
            .matches_approved_fingerprint_with_sha256(approved, &self.baseline_sha256_raw)
    }

    /// Returns the cached `(dev, ino)` identity captured at open or last verified save without
    /// performing any filesystem syscall. Intended for non-blocking GUI-thread arbitration only;
    /// actual file mutations/saves MUST still re-verify the live disk file in background (B-02).
    pub fn cached_file_identity(&self) -> Option<(u64, u64)> {
        self.before.cached_identity()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn decoded(&self) -> &DecodedText {
        &self.source
    }

    /// Cached original line endings of the generation loaded at open/save. This avoids an O(N)
    /// scan on every GUI status render (R4 Work G).
    pub fn line_endings(&self) -> LineEndings {
        self.line_endings
    }

    /// SHA-256 hex digest of the exact bytes loaded at open or durably written by the last
    /// successful save. Never re-read from the filesystem after open/save.
    /// Raw SHA-256 of the bytes last opened or saved (R7 IA-05: the watcher
    /// baseline is pinned to this instead of a post-save disk read).
    pub fn baseline_sha256_raw(&self) -> [u8; 32] {
        self.baseline_sha256_raw
    }

    /// R8-D: exactly what the last save of this generation published, for
    /// the external-change watcher's network refresh exemption: the saved
    /// bytes' SHA-256 and size, and the published object's identity and
    /// mtime (for a direct-SMB save, the server's view of the new object).
    pub fn saved_generation(&self) -> Option<crate::SelfSaveExpectation> {
        let (dev, ino, modified, micros) = self.before.published_identity()?;
        Some(crate::SelfSaveExpectation {
            sha256: self.baseline_sha256_raw,
            size: self.before.content_len(),
            dev,
            ino,
            modified,
            modified_micros_only: micros,
        })
    }

    pub fn baseline_sha256(&self) -> &str {
        &self.baseline_sha256
    }

    /// OS mount identity captured at open or last verified save/recheck (Phase 8-3).
    pub fn mount_identity(&self) -> &crate::MountIdentity {
        &self.mount
    }

    /// Updates the verified mount identity after an explicit user recheck.
    pub fn set_mount_identity(&mut self, mount: crate::MountIdentity) {
        self.mount = std::sync::Arc::new(mount);
    }

    /// Checks the pathname, mount identity, and version of the last loaded or committed file.
    /// This does not change the saved baseline.
    pub fn verify_current(&self) -> Result<(), FileError> {
        self.verify_current_with_mount_probe(&crate::OsMountProbe)
    }

    pub fn verify_current_with_mount_probe(
        &self,
        probe: &dyn crate::MountProbe,
    ) -> Result<(), FileError> {
        // Phase 8-6-NAS-FREEZE: no external-change check touches a network
        // document (an unresponsive share blocks the call in the kernel).
        if self.mount.is_network() {
            return Err(FileError::Conflict(Conflict::NetworkLocation));
        }
        let parent = self.path.parent().unwrap_or(&self.path);
        crate::verify_mount_unchanged_with(probe, &self.mount, parent)
            .map_err(|_| FileError::Conflict(Conflict::MountChanged))?;
        // R8-A: the same decision (parent identity, exact content, strict
        // stamp) through a fixed 64 KiB buffer. Reading the whole file here
        // cost a second document-sized buffer on every window activation.
        platform::verify_current_streaming_for_activation(&self.path, &self.before)
    }

    /// Phase 8-10-1: the on-disk version this generation was read from or saved as (cached, no
    /// filesystem access).
    pub fn disk_stamp(&self) -> Option<DiskStamp> {
        self.before.disk_stamp()
    }

    /// Phase 8-10-1: this generation bound to the file's current on-disk version, when the file
    /// still holds exactly the same bytes with the same mode, owner and group on the same mount
    /// (only its times, its inode or its folder were replaced). Reads the file with a fixed
    /// buffer; any other difference is an error and nothing changes.
    pub fn rebound_to_same_content(
        &self,
        probe: &dyn crate::MountProbe,
    ) -> Result<Self, FileError> {
        if self.mount.is_network() {
            return Err(FileError::Conflict(Conflict::NetworkLocation));
        }
        let parent = self.path.parent().unwrap_or(&self.path);
        crate::verify_mount_unchanged_with(probe, &self.mount, parent)
            .map_err(|_| FileError::Conflict(Conflict::MountChanged))?;
        let mut rebound = self.clone();
        rebound.before = platform::verify_same_content(&self.path, &self.before)?;
        Ok(rebound)
    }

    /// R8-FC-R1 (R1-02): true when `other` describes exactly the same
    /// verified on-disk generation as `self` (path, parent, stamp, content
    /// digest), whatever encoding either was decoded with.
    pub fn is_same_generation(&self, other: &LoadedFile) -> bool {
        self.path == other.path
            && self.baseline_sha256_raw == other.baseline_sha256_raw
            && self.before.same_generation(&other.before)
    }

    /// Re-interprets the already-observed original bytes with a new encoding without re-reading
    /// the file into a second full buffer (Phase 8-6-2B-R3E Work D).
    ///
    /// The live disk file is re-verified against the immutable `Observed` generation with a
    /// bounded 64 KiB streaming comparison, so an external change or replacement still fails
    /// closed. The returned `LoadedFile` shares the same `OriginalBytes` allocation, and UTF-8
    /// interpretations share the same text storage as well.
    pub fn reinterpret_encoding(
        &self,
        selected: Option<Encoding>,
        probe: &dyn crate::MountProbe,
    ) -> Result<LoadedFile, FileError> {
        if self.mount.is_network() {
            return Err(FileError::Conflict(Conflict::NetworkLocation));
        }
        let parent = self.path.parent().unwrap_or(&self.path);
        let verified_mount = crate::verify_mount_unchanged_with(probe, &self.mount, parent)
            .map_err(|_| FileError::Conflict(Conflict::MountChanged))?;
        // R8-A: a digest-only generation (after a direct-SMB overwrite) has no
        // bytes to reinterpret: re-read the live file and prove it is exactly
        // the verified generation (content digest + stamp) before using it.
        let before = match self.before.original_bytes() {
            Some(_) => {
                platform::verify_current_streaming(&self.path, &self.before)?;
                self.before.clone()
            }
            None => platform::read_verified(&self.path, &self.before)?,
        };
        // R6 B03: reinterpreting with the already-decoded encoding reuses the exact same
        // decoded text allocation (identical logical text by construction); only the
        // selection requirement is cleared. Disk re-verification above still fails closed
        // on any external change, replacement, or mount change.
        let source = match selected {
            Some(enc) if enc == self.source.encoding() => self.source.with_selection_confirmed(),
            _ => match before.original_bytes() {
                Some(bytes) => DecodedText::decode(bytes, selected),
                None => return Err(FileError::Conflict(Conflict::FileChanged)),
            },
        };
        let line_endings = source.line_endings();
        Ok(Self {
            path: self.path.clone(),
            before,
            source,
            line_endings,
            baseline_sha256: self.baseline_sha256.clone(),
            baseline_sha256_raw: self.baseline_sha256_raw,
            mount: std::sync::Arc::new(verified_mount),
        })
    }

    /// Whether two loaded generations share the same original-byte allocation (R3E Work D).
    pub fn shares_original_with(&self, other: &Self) -> bool {
        match (self.before.original_bytes(), other.before.original_bytes()) {
            (Some(a), Some(b)) => a.ptr_eq(&b),
            _ => false,
        }
    }

    /// Accepts pre-encoded output from the caller's immutable document generation.
    /// On failure the expected version and baseline SHA-256 stay unchanged.
    pub fn save(&mut self, bytes: &[u8]) -> Result<(), SaveError> {
        self.save_with_mount_probe(bytes, &crate::OsMountProbe)
    }

    pub fn save_with_mount_probe(
        &mut self,
        bytes: &[u8],
        probe: &dyn crate::MountProbe,
    ) -> Result<(), SaveError> {
        self.save_with_mount_probe_and_steps(bytes, probe, &mut ())
    }

    /// Streaming save through `steps`. A document on a network location is
    /// refused before any I/O (Phase 8-6-NAS-FREEZE).
    pub fn save_stream_with_mount_probe_and_steps(
        &mut self,
        source: &dyn crate::SaveByteSource,
        probe: &dyn crate::MountProbe,
        steps: &mut dyn SaveSteps,
    ) -> Result<(), SaveError> {
        refuse_network_document(&self.mount)?;
        let parent = self.path.parent().unwrap_or(&self.path);
        let verified_mount = crate::verify_mount_unchanged_with(probe, &self.mount, parent)
            .map_err(|_| SaveError::Conflict(Conflict::MountChanged))?;
        self.before = platform::store_stream_with_mount_and_steps(
            &self.path,
            Some(&self.before),
            source,
            Some(&self.mount),
            probe,
            steps,
        )?;
        self.mount = std::sync::Arc::new(verified_mount);
        // SHA-256 is computed from the source stream (recomputed deterministically), not from
        // an asynchronously re-read file.
        let mut hasher = crate::Sha256::new();
        let mut hash_sink = crate::recovery::HashingSink {
            hasher: &mut hasher,
        };
        source
            .write_to(&mut hash_sink)
            .map_err(|error| SaveError::Failed {
                stage: SaveStage::Write,
                error,
            })?;
        self.baseline_sha256_raw = hasher.finalize();
        self.baseline_sha256 = crate::sha256::encode_hex(&self.baseline_sha256_raw);
        Ok(())
    }

    /// Phase 8-8-1: in-place save that writes the document in another encoding.
    /// The replacement goes through exactly the same strict pipeline as
    /// [`Self::save_stream_with_mount_probe_and_steps`] (identity, external
    /// change and mount checks, temporary file, atomic publication); afterwards
    /// this `LoadedFile` describes the published bytes in `encoding`, so later
    /// saves and change checks use the new encoding.
    pub fn save_stream_reencoded_with_mount_probe_and_steps(
        &mut self,
        source: &dyn crate::SaveByteSource,
        encoding: Encoding,
        probe: &dyn crate::MountProbe,
        steps: &mut dyn SaveSteps,
    ) -> Result<(), SaveError> {
        self.save_stream_with_mount_probe_and_steps(source, probe, steps)?;
        let (before, original) = loaded_generation(self.before.clone(), source)?;
        self.before = before;
        self.source = DecodedText::decode(original, Some(encoding));
        self.line_endings = self.source.line_endings();
        Ok(())
    }

    /// Save through `steps` (a network location is refused before any I/O).
    pub fn save_with_mount_probe_and_steps(
        &mut self,
        bytes: &[u8],
        probe: &dyn crate::MountProbe,
        steps: &mut dyn SaveSteps,
    ) -> Result<(), SaveError> {
        refuse_network_document(&self.mount)?;
        let parent = self.path.parent().unwrap_or(&self.path);
        let verified_mount = crate::verify_mount_unchanged_with(probe, &self.mount, parent)
            .map_err(|_| SaveError::Conflict(Conflict::MountChanged))?;
        self.before = platform::store_with_mount_and_steps(
            &self.path,
            Some(&self.before),
            bytes,
            Some(&self.mount),
            probe,
            steps,
        )?;
        self.mount = std::sync::Arc::new(verified_mount);
        self.baseline_sha256_raw = crate::sha256::sha256_bytes(bytes);
        self.baseline_sha256 = crate::sha256::encode_hex(&self.baseline_sha256_raw);
        Ok(())
    }

    /// Explicitly resolves an external-change conflict by atomically replacing `self.path`
    /// ONLY if the current on-disk file strictly matches `approved` (dev/ino/size/mtime/SHA-256,
    /// regular non-symlink file with nlink == 1) and passes all `platform::open` + `platform::store`
    /// safety checks (O_NOFOLLOW, parent verification, atomic replace, fsync) (B-A4-01).
    ///
    /// Never falls back to `save_as_new` / `SaveTarget::Create`. Fails closed with
    /// `SaveError::Conflict(Conflict::FileChanged)` if the disk changed again after approval
    /// (including same-size edits, deletion, recreation, or symlink/hardlink substitution).
    pub fn save_with_approved_disk_fingerprint(
        &mut self,
        bytes: &[u8],
        approved: &crate::FileFingerprint,
    ) -> Result<(), SaveError> {
        self.save_with_approved_disk_fingerprint_and_mount_probe(
            bytes,
            approved,
            &crate::OsMountProbe,
        )
    }

    pub fn save_with_approved_disk_fingerprint_and_mount_probe(
        &mut self,
        bytes: &[u8],
        approved: &crate::FileFingerprint,
        probe: &dyn crate::MountProbe,
    ) -> Result<(), SaveError> {
        self.save_with_approved_disk_fingerprint_and_steps(bytes, approved, probe, &mut ())
    }

    /// Save through `steps` (a network location is refused before any I/O).
    pub fn save_with_approved_disk_fingerprint_and_steps(
        &mut self,
        bytes: &[u8],
        approved: &crate::FileFingerprint,
        probe: &dyn crate::MountProbe,
        steps: &mut dyn SaveSteps,
    ) -> Result<(), SaveError> {
        refuse_network_document(&self.mount)?;
        let parent = self.path.parent().unwrap_or(&self.path);
        let verified_mount = crate::verify_mount_unchanged_with(probe, &self.mount, parent)
            .map_err(|_| SaveError::Conflict(Conflict::MountChanged))?;
        let (_resolved_path, current_observed, _current_bytes) =
            platform::open(&self.path).map_err(|_| SaveError::Conflict(Conflict::FileChanged))?;
        if !current_observed.matches_approved_fingerprint(approved) {
            return Err(SaveError::Conflict(Conflict::FileChanged));
        }
        self.before = platform::store_with_mount_and_steps(
            &self.path,
            Some(&current_observed),
            bytes,
            Some(&self.mount),
            probe,
            steps,
        )?;
        self.mount = std::sync::Arc::new(verified_mount);
        self.baseline_sha256_raw = crate::sha256::sha256_bytes(bytes);
        self.baseline_sha256 = crate::sha256::encode_hex(&self.baseline_sha256_raw);
        Ok(())
    }

    /// Streaming save of an approved conflict overwrite through `steps`.
    pub fn save_stream_with_approved_disk_fingerprint_and_steps(
        &mut self,
        source: &dyn crate::SaveByteSource,
        approved: &crate::FileFingerprint,
        probe: &dyn crate::MountProbe,
        steps: &mut dyn SaveSteps,
    ) -> Result<(), SaveError> {
        refuse_network_document(&self.mount)?;
        let parent = self.path.parent().unwrap_or(&self.path);
        let verified_mount = crate::verify_mount_unchanged_with(probe, &self.mount, parent)
            .map_err(|_| SaveError::Conflict(Conflict::MountChanged))?;
        self.before = platform::store_stream_with_mount_and_approved_steps(
            &self.path,
            Some(&self.before),
            approved,
            source,
            Some(&self.mount),
            probe,
            steps,
        )?;
        self.mount = std::sync::Arc::new(verified_mount);
        let mut hasher = crate::Sha256::new();
        let mut hash_sink = crate::recovery::HashingSink {
            hasher: &mut hasher,
        };
        source
            .write_to(&mut hash_sink)
            .map_err(|error| SaveError::Failed {
                stage: SaveStage::Write,
                error,
            })?;
        self.baseline_sha256_raw = hasher.finalize();
        self.baseline_sha256 = crate::sha256::encode_hex(&self.baseline_sha256_raw);
        Ok(())
    }
}

fn probe_parent_mount(path: &Path, probe: &dyn crate::MountProbe) -> crate::MountIdentity {
    let target = path.parent().unwrap_or(path);
    probe
        .probe_path(target)
        .unwrap_or_else(|_| crate::MountIdentity::unknown())
}

/// Saves to a new path. An existing path is never overwritten by this operation.
pub fn save_as_new(path: impl AsRef<Path>, bytes: &[u8]) -> Result<LoadedFile, SaveError> {
    save_as_new_with_encoding(path, bytes, None)
}

pub fn save_as_new_with_encoding(
    path: impl AsRef<Path>,
    bytes: &[u8],
    encoding: Option<Encoding>,
) -> Result<LoadedFile, SaveError> {
    save_as_new_with_encoding_and_mount_probe(path, bytes, encoding, &crate::OsMountProbe)
}

pub fn save_as_new_with_encoding_and_mount_probe(
    path: impl AsRef<Path>,
    bytes: &[u8],
    encoding: Option<Encoding>,
    probe: &dyn crate::MountProbe,
) -> Result<LoadedFile, SaveError> {
    save_as_new_with_expected_mount_and_probe(path, bytes, encoding, None, probe)
}

/// Saves to a new path AFTER verifying the destination parent mount BEFORE creating any
/// temporary file or writing bytes (B-P8-3-01 / B-P8-3-05).
///
/// - If `expected_mount` is `Some`, verifies that the destination parent still resides on
///   that exact verified mount (refusing disappearance, replacement, or `Unknown`).
/// - If `expected_mount` is `None`, verifies that the destination parent resides on a
///   verified (non-`Unknown`) mount before writing.
pub fn save_as_new_with_expected_mount_and_probe(
    path: impl AsRef<Path>,
    bytes: &[u8],
    encoding: Option<Encoding>,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
) -> Result<LoadedFile, SaveError> {
    save_as_new_with_expected_mount_and_steps(path, bytes, encoding, expected_mount, probe, &mut ())
}

/// Save through `steps` (a network location is refused before any I/O).
pub fn save_as_new_with_expected_mount_and_steps(
    path: impl AsRef<Path>,
    bytes: &[u8],
    encoding: Option<Encoding>,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<LoadedFile, SaveError> {
    let path = std::path::absolute(path).map_err(|error| SaveError::Failed {
        stage: SaveStage::OpenParent,
        error,
    })?;
    let parent = path.parent().unwrap_or(&path);
    refuse_network_destination(&path, expected_mount)?;
    let verified_mount = match expected_mount {
        Some(expected) => crate::verify_mount_unchanged_with(probe, expected, parent),
        None => crate::verify_verified_mount_with(probe, parent),
    }
    .map_err(|_| SaveError::Conflict(Conflict::MountChanged))?;

    let before = platform::store_with_mount_and_steps(
        &path,
        None,
        bytes,
        Some(&verified_mount),
        probe,
        steps,
    )?;
    let baseline_sha256_raw = crate::sha256::sha256_bytes(bytes);
    let baseline_sha256 = crate::sha256::encode_hex(&baseline_sha256_raw);
    let source = DecodedText::decode(bytes, encoding);
    let line_endings = source.line_endings();
    Ok(LoadedFile {
        path,
        before,
        source,
        line_endings,
        baseline_sha256,
        baseline_sha256_raw,
        mount: std::sync::Arc::new(verified_mount),
    })
}

/// R8-A: the bytes of a freshly saved generation. Paths that keep the bytes
/// (APFS, smbfs) return them as they are. A direct-SMB publish keeps only the
/// verified length and SHA-256, so Save As (which builds a new loaded
/// generation) materializes them from the very source it wrote, exactly
/// reserved, and proves them equal to the verified digest before use.
fn loaded_generation(
    before: platform::Observed,
    source: &dyn crate::SaveByteSource,
) -> Result<(platform::Observed, crate::OriginalBytes), SaveError> {
    if let Some(bytes) = before.original_bytes() {
        return Ok((before, bytes));
    }
    let uncertain = |error: io::Error| SaveError::Uncertain {
        stage: SaveStage::VerifyReplacement,
        recovery: None,
        error,
    };
    let (len, _) = before.content_digest();
    let len = usize::try_from(len).map_err(|_| uncertain(io::Error::other("size")))?;
    let mut buffer: Vec<u8> = Vec::new();
    buffer
        .try_reserve_exact(len)
        .map_err(|_| uncertain(io::Error::other("allocation failed")))?;
    source.write_to(&mut buffer).map_err(uncertain)?;
    let bytes = crate::OriginalBytes::from_vec(buffer);
    let before = before
        .with_bytes(bytes.clone())
        .ok_or_else(|| uncertain(io::Error::other("saved generation does not match")))?;
    Ok((before, bytes))
}

/// Save As onto an EXISTING destination under an explicit user approval
/// (Phase 8-6-2C-2-R1 Work R1-G). The destination is opened and strictly verified
/// against the approved fingerprint (identity/size/mtime/SHA-256, regular
/// non-symlink, nlink == 1) before the approved-content save runs; any change
/// after approval (including deletion/recreation) fails closed. The approved
/// snapshot is never a fallback base for a different on-disk state.
#[allow(clippy::too_many_arguments)]
pub fn save_as_overwrite_with_approved_and_stream_steps(
    path: impl AsRef<Path>,
    source: &dyn crate::SaveByteSource,
    approved: &crate::FileFingerprint,
    encoding: Option<Encoding>,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<LoadedFile, SaveError> {
    let path = std::path::absolute(path).map_err(|error| SaveError::Failed {
        stage: SaveStage::OpenParent,
        error,
    })?;
    let parent = path.parent().unwrap_or(&path);
    refuse_network_destination(&path, expected_mount)?;
    let verified_mount = match expected_mount {
        Some(expected) => crate::verify_mount_unchanged_with(probe, expected, parent),
        None => crate::verify_verified_mount_with(probe, parent),
    }
    .map_err(|_| SaveError::Conflict(Conflict::MountChanged))?;
    let (resolved, current_observed, _bytes) =
        platform::open(&path).map_err(|_| SaveError::Conflict(Conflict::FileChanged))?;
    // Windows: the name as the folder spells it, as every later open returns it.
    let path = if cfg!(windows) { resolved } else { path };
    if !current_observed.matches_approved_fingerprint(approved) {
        return Err(SaveError::Conflict(Conflict::FileChanged));
    }
    let before = platform::store_stream_with_mount_and_approved_steps(
        &path,
        Some(&current_observed),
        approved,
        source,
        Some(&verified_mount),
        probe,
        steps,
    )?;
    let mut hasher = crate::Sha256::new();
    source
        .write_to(&mut crate::recovery::HashingSink {
            hasher: &mut hasher,
        })
        .map_err(|error| SaveError::Failed {
            stage: SaveStage::Write,
            error,
        })?;
    let baseline_sha256_raw = hasher.finalize();
    let baseline_sha256 = crate::sha256::encode_hex(&baseline_sha256_raw);
    let (before, original) = loaded_generation(before, source)?;
    let source_decoded = DecodedText::decode(original, encoding);
    let line_endings = source_decoded.line_endings();
    Ok(LoadedFile {
        path,
        source: source_decoded,
        line_endings,
        before,
        baseline_sha256,
        baseline_sha256_raw,
        mount: std::sync::Arc::new(verified_mount),
    })
}

/// Bytes variant of [`save_as_overwrite_with_approved_and_stream_steps`].
#[allow(clippy::too_many_arguments)]
pub fn save_as_overwrite_with_approved_and_steps(
    path: impl AsRef<Path>,
    bytes: &[u8],
    approved: &crate::FileFingerprint,
    encoding: Option<Encoding>,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<LoadedFile, SaveError> {
    let path = std::path::absolute(path).map_err(|error| SaveError::Failed {
        stage: SaveStage::OpenParent,
        error,
    })?;
    let parent = path.parent().unwrap_or(&path);
    refuse_network_destination(&path, expected_mount)?;
    let verified_mount = match expected_mount {
        Some(expected) => crate::verify_mount_unchanged_with(probe, expected, parent),
        None => crate::verify_verified_mount_with(probe, parent),
    }
    .map_err(|_| SaveError::Conflict(Conflict::MountChanged))?;
    let (resolved, current_observed, _bytes) =
        platform::open(&path).map_err(|_| SaveError::Conflict(Conflict::FileChanged))?;
    // Windows: the name as the folder spells it, as every later open returns it.
    let path = if cfg!(windows) { resolved } else { path };
    if !current_observed.matches_approved_fingerprint(approved) {
        return Err(SaveError::Conflict(Conflict::FileChanged));
    }
    let before = platform::store_with_mount_and_steps(
        &path,
        Some(&current_observed),
        bytes,
        Some(&verified_mount),
        probe,
        steps,
    )?;
    let baseline_sha256_raw = crate::sha256::sha256_bytes(bytes);
    let baseline_sha256 = crate::sha256::encode_hex(&baseline_sha256_raw);
    let source_decoded = DecodedText::decode(bytes, encoding);
    let line_endings = source_decoded.line_endings();
    Ok(LoadedFile {
        path,
        before,
        source: source_decoded,
        line_endings,
        baseline_sha256,
        baseline_sha256_raw,
        mount: std::sync::Arc::new(verified_mount),
    })
}

/// Save through `steps` (a network location is refused before any I/O).
pub fn save_as_new_with_expected_mount_and_stream_steps(
    path: impl AsRef<Path>,
    source: &dyn crate::SaveByteSource,
    encoding: Option<Encoding>,
    expected_mount: Option<&crate::MountIdentity>,
    probe: &dyn crate::MountProbe,
    steps: &mut dyn SaveSteps,
) -> Result<LoadedFile, SaveError> {
    let path = std::path::absolute(path).map_err(|error| SaveError::Failed {
        stage: SaveStage::OpenParent,
        error,
    })?;
    let parent = path.parent().unwrap_or(&path);
    refuse_network_destination(&path, expected_mount)?;
    let verified_mount = match expected_mount {
        Some(expected) => crate::verify_mount_unchanged_with(probe, expected, parent),
        None => crate::verify_verified_mount_with(probe, parent),
    }
    .map_err(|_| SaveError::Conflict(Conflict::MountChanged))?;

    let before = platform::store_stream_with_mount_and_steps(
        &path,
        None,
        source,
        Some(&verified_mount),
        probe,
        steps,
    )?;
    // Hash and decode the published generation without a second full encoded copy: `before.bytes`
    // is the single `OriginalBytes` generation returned by the strict save.
    let mut hasher = crate::Sha256::new();
    source
        .write_to(&mut crate::recovery::HashingSink {
            hasher: &mut hasher,
        })
        .map_err(|error| SaveError::Failed {
            stage: SaveStage::Write,
            error,
        })?;
    let baseline_sha256_raw = hasher.finalize();
    let baseline_sha256 = crate::sha256::encode_hex(&baseline_sha256_raw);
    let (before, original) = loaded_generation(before, source)?;
    let source = DecodedText::decode(original, encoding);
    let line_endings = source.line_endings();
    Ok(LoadedFile {
        path,
        source,
        line_endings,
        before,
        baseline_sha256,
        baseline_sha256_raw,
        mount: std::sync::Arc::new(verified_mount),
    })
}

/// Entry kind reported by [`SafeDir::read_entries`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirEntryKind {
    File,
    Dir,
    Symlink,
    Special,
}

/// Directory handle that traverses child directories and reads regular files
/// relative to an already-opened directory descriptor (B-R1-06).
///
/// On macOS, uses `openat` with `O_NOFOLLOW | O_DIRECTORY` / `O_NOFOLLOW | O_NONBLOCK`,
/// `fdopendir`, `fstat`, and `Read::take(max_bytes + 1)` while preserving macOS
/// `/var` and `/tmp` root alias resolution.
pub struct SafeDir(platform::PlatformDir);

impl SafeDir {
    pub fn open_root(path: &Path) -> Result<Self, SafeReadError> {
        Ok(Self(platform::PlatformDir::open_root(path)?))
    }

    pub fn open_subdir(&self, name: &std::ffi::OsStr) -> Result<Self, SafeReadError> {
        Ok(Self(self.0.open_subdir(name)?))
    }

    pub fn read_entries(&self) -> Result<Vec<(std::ffi::OsString, DirEntryKind)>, SafeReadError> {
        self.0.read_entries()
    }

    pub fn read_file_limited(
        &self,
        name: &std::ffi::OsStr,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, Option<std::time::SystemTime>), SafeReadError> {
        self.0.read_file_limited(name, max_bytes)
    }

    pub fn identity(&self) -> io::Result<(u64, u64)> {
        self.0.identity()
    }

    pub fn open_parent_dir(&self) -> Result<Self, SafeReadError> {
        Ok(Self(self.0.open_parent_dir()?))
    }

    pub fn stat_entry(&self, name: &std::ffi::OsStr) -> Result<DirEntryMeta, SafeReadError> {
        self.0.stat_entry(name)
    }

    pub fn open_file_nofollow(
        &self,
        name: &std::ffi::OsStr,
    ) -> Result<(std::fs::File, DirEntryMeta), SafeReadError> {
        self.0.open_file_nofollow(name)
    }

    pub fn ensure_subdir_nofollow(
        &self,
        name: &std::ffi::OsStr,
    ) -> Result<(Self, bool), SafeWriteError> {
        let (dir, created) = self.0.ensure_subdir_nofollow(name)?;
        Ok((Self(dir), created))
    }

    pub fn create_temp_exclusive(&self, prefix: &str) -> Result<SafeDirTempFile, SafeWriteError> {
        Ok(SafeDirTempFile(self.0.create_temp_exclusive(prefix)?))
    }

    pub fn publish_new_exclusive(
        &self,
        temp: &mut SafeDirTempFile,
        target_name: &std::ffi::OsStr,
    ) -> Result<(), SafeWriteError> {
        self.0.publish_new_exclusive(&mut temp.0, target_name)
    }

    /// Before any content is written to `temp`, which is to replace `target_name`: refuses a
    /// read-only file and one with attributes that cannot be kept, remembers the others, and
    /// gives `temp` the access rights, so the content is never readable by more people than
    /// before. The target is only read. `swap_existing_atomic` then fails if they changed.
    pub fn keep_attributes_of(
        &self,
        temp: &mut SafeDirTempFile,
        target_name: &std::ffi::OsStr,
    ) -> Result<(), SafeWriteError> {
        self.0.keep_attributes_of(&mut temp.0, target_name)
    }

    pub fn swap_existing_atomic(
        &self,
        temp: &mut SafeDirTempFile,
        target_name: &std::ffi::OsStr,
    ) -> Result<(), SafeWriteError> {
        self.0.swap_existing_atomic(&mut temp.0, target_name)
    }

    pub fn unlink_verified_entry(
        &self,
        name: &std::ffi::OsStr,
        expected_dev: u64,
        expected_ino: u64,
    ) -> Result<(), SafeWriteError> {
        self.0
            .unlink_verified_entry(name, expected_dev, expected_ino)
    }

    pub fn sync_dir(&self) -> io::Result<()> {
        self.0.sync_dir()
    }
}

/// Platform metadata obtained strictly from `fstatat(AT_SYMLINK_NOFOLLOW)` or `fstat(fd)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirEntryMeta {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
    pub kind: DirEntryKind,
}

/// Exclusively created temporary file anchored to a `SafeDir` descriptor.
pub struct SafeDirTempFile(platform::PlatformTempFile);

impl SafeDirTempFile {
    /// Gives the file what `keep_attributes_of` remembered (named data, times, marks). After
    /// the content and the mode, before the flush.
    pub fn apply_kept_attributes(&self) -> Result<(), SafeWriteError> {
        self.0.apply_kept_attributes()
    }

    pub fn file_mut(&mut self) -> &mut std::fs::File {
        self.0.file_mut()
    }

    pub fn file(&self) -> &std::fs::File {
        self.0.file()
    }

    pub fn name(&self) -> &std::ffi::OsStr {
        self.0.name()
    }

    pub fn identity(&self) -> (u64, u64) {
        self.0.identity()
    }

    pub fn set_mode(&self, mode: u32) -> io::Result<()> {
        self.0.set_mode(mode)
    }

    pub fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    pub fn disarm_cleanup(&mut self) {
        self.0.disarm_cleanup();
    }
}

/// Errors returned by `SafeDir` write / atomic-commit operations.
#[derive(Debug)]
pub enum SafeWriteError {
    UnsupportedPlatform,
    Symlink,
    SpecialFile,
    AlreadyExists,
    MissingTarget,
    PermissionDenied,
    /// The file to replace is marked read-only.
    ReadOnly,
    /// Something of the file to replace (access rights, named data, …) cannot be kept.
    AttributesNotKept(String),
    Conflict(String),
    Io(io::Error),
}

impl fmt::Display for SafeWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                f.write_str("safe directory write adapter unavailable on this platform")
            }
            Self::Symlink => f.write_str("refused to follow symbolic link"),
            Self::SpecialFile => f.write_str("refused to operate on non-regular special file"),
            Self::AlreadyExists => f.write_str("target file already exists"),
            Self::MissingTarget => f.write_str("target file missing"),
            Self::PermissionDenied => f.write_str("permission denied"),
            Self::ReadOnly => f.write_str("target file is read-only"),
            Self::AttributesNotKept(msg) => write!(f, "attributes cannot be kept: {msg}"),
            Self::Conflict(msg) => write!(f, "safe write conflict: {msg}"),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for SafeWriteError {}

/// Errors returned by [`read_regular_file_limited`].
#[derive(Debug)]
pub enum SafeReadError {
    Symlink,
    SpecialFile,
    TooLarge,
    PermissionDenied,
    Io(io::Error),
}

impl fmt::Display for SafeReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Symlink => f.write_str("refused to follow symbolic link"),
            Self::SpecialFile => f.write_str("refused to read non-regular special file"),
            Self::TooLarge => f.write_str("file exceeds read size limit"),
            Self::PermissionDenied => f.write_str("permission denied"),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for SafeReadError {}

/// Safely reads a regular file up to `max_bytes` without following symlinks or
/// blocking on special files (FIFOs, sockets, devices).
///
/// Platform guarantees:
/// - **macOS**: opens with `O_NOFOLLOW | O_NONBLOCK`, verifies `fstat` is a regular file
///   (`is_file()`), checks size before and during `Read::take(max_bytes + 1)` so TOCTOU
///   symlink swaps, special-file swaps, and concurrent growth past `max_bytes` are rejected.
/// - **Other platforms**: uses `symlink_metadata` pre-check and `Read::take(max_bytes + 1)`.
///   Parent directory swaps are not atomic on non-macOS targets until Phase 9 OS adapters.
pub fn read_regular_file_limited(
    path: &Path,
    max_bytes: u64,
) -> Result<(Vec<u8>, Option<std::time::SystemTime>), SafeReadError> {
    use std::io::Read;

    #[cfg(target_os = "macos")]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|err| {
                if err.raw_os_error() == Some(libc::ELOOP) {
                    SafeReadError::Symlink
                } else if err.kind() == io::ErrorKind::PermissionDenied {
                    SafeReadError::PermissionDenied
                } else {
                    SafeReadError::Io(err)
                }
            })?
    };

    #[cfg(windows)]
    let file = platform::open_regular_nofollow(path)?;

    #[cfg(not(any(target_os = "macos", windows)))]
    let file = {
        let pre = std::fs::symlink_metadata(path).map_err(|err| {
            if err.kind() == io::ErrorKind::PermissionDenied {
                SafeReadError::PermissionDenied
            } else {
                SafeReadError::Io(err)
            }
        })?;
        if pre.file_type().is_symlink() {
            return Err(SafeReadError::Symlink);
        }
        if !pre.file_type().is_file() {
            return Err(SafeReadError::SpecialFile);
        }
        std::fs::File::open(path).map_err(|err| {
            if err.kind() == io::ErrorKind::PermissionDenied {
                SafeReadError::PermissionDenied
            } else {
                SafeReadError::Io(err)
            }
        })?
    };

    let meta = file.metadata().map_err(|err| {
        if err.kind() == io::ErrorKind::PermissionDenied {
            SafeReadError::PermissionDenied
        } else {
            SafeReadError::Io(err)
        }
    })?;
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
        .map_err(|err| {
            if err.kind() == io::ErrorKind::PermissionDenied {
                SafeReadError::PermissionDenied
            } else {
                SafeReadError::Io(err)
            }
        })?;
    if buf.len() as u64 > max_bytes {
        return Err(SafeReadError::TooLarge);
    }
    Ok((buf, modified))
}

/// Safely reads a relative local asset under `base_dir` using directory-descriptor
/// traversal (`SafeDir::open_root` -> `open_subdir` -> `read_file_limited`) to prevent
/// TOCTOU symlink swaps, `..` traversal, absolute path escapes, and oversized reads (B-P6-03).
pub fn read_safe_relative_asset(
    base_dir: &Path,
    relative_path: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, SafeReadError> {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    crate::mount::refuse_known_network(base_dir).map_err(SafeReadError::Io)?;
    use std::path::Component;

    let clean = relative_path
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    if clean.is_empty() || clean.contains('\0') {
        return Err(SafeReadError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty or invalid relative asset path",
        )));
    }
    let rel = Path::new(clean);
    // Phase 8-6-NAS-FREEZE: also a share mounted below `base_dir`.
    crate::mount::refuse_known_network(&base_dir.join(rel)).map_err(SafeReadError::Io)?;
    if rel.is_absolute() {
        return Err(SafeReadError::PermissionDenied);
    }
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SafeReadError::PermissionDenied);
            }
        }
    }
    let Some((file_name, dirs)) = parts.split_last() else {
        return Err(SafeReadError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "relative asset path has no file name",
        )));
    };
    let mut dir = SafeDir::open_root(base_dir)?;
    for sub in dirs {
        dir = dir.open_subdir(sub)?;
    }
    let (bytes, _) = dir.read_file_limited(file_name, max_bytes)?;
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Secure Print Spool Temporary PDF Handling (B-P6-01)
// ---------------------------------------------------------------------------

pub const PRINT_TEMP_PREFIX: &str = "momiji-print-";

#[derive(Debug)]
pub enum PrintTempError {
    UnsafeDirectory(String),
    AlreadyExists,
    Save(SaveError),
    Io(io::Error),
}

impl fmt::Display for PrintTempError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafeDirectory(msg) => write!(f, "unsafe print spool directory: {msg}"),
            Self::AlreadyExists => f.write_str("print temporary PDF already exists"),
            Self::Save(e) => write!(f, "failed to safely save print PDF: {e}"),
            Self::Io(e) => write!(f, "print temporary file I/O error: {e}"),
        }
    }
}

impl std::error::Error for PrintTempError {}

/// Creates or validates a private (`0o700`) Momiji-owned spool directory under `base_dir`.
/// Refuses symlinked parents or spool directories, non-directories, and wrong owners.
pub fn prepare_secure_print_dir(base_dir: &Path) -> Result<PathBuf, PrintTempError> {
    let base_meta = std::fs::symlink_metadata(base_dir).map_err(PrintTempError::Io)?;
    if base_meta.file_type().is_symlink() || !base_meta.file_type().is_dir() {
        return Err(PrintTempError::UnsafeDirectory(
            "base directory is missing, not a directory, or a symlink".to_owned(),
        ));
    }

    #[cfg(unix)]
    let dir_name = {
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata(base_dir).map(|m| m.uid()).unwrap_or(0);
        // Use current process effective uid on macOS/Unix where possible
        #[cfg(target_os = "macos")]
        let euid = unsafe { libc::geteuid() };
        #[cfg(not(target_os = "macos"))]
        let euid = uid;
        let _ = uid;
        format!("momiji-print-spool-{euid}")
    };
    #[cfg(not(unix))]
    let dir_name = "momiji-print-spool".to_owned();

    let spool = base_dir.join(dir_name);
    match std::fs::symlink_metadata(&spool) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(PrintTempError::UnsafeDirectory(
                    "spool path exists as symlink or non-directory".to_owned(),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                #[cfg(target_os = "macos")]
                {
                    let euid = unsafe { libc::geteuid() };
                    if meta.uid() != euid {
                        return Err(PrintTempError::UnsafeDirectory(
                            "spool directory owner mismatch".to_owned(),
                        ));
                    }
                }
                if (meta.mode() & 0o077) != 0 {
                    std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(0o700))
                        .map_err(PrintTempError::Io)?;
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&spool)
                    .map_err(PrintTempError::Io)?;
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir(&spool).map_err(PrintTempError::Io)?;
            }
        }
        Err(e) => return Err(PrintTempError::Io(e)),
    }

    // Re-verify post-create that spool is a real directory (not swapped for a symlink)
    let verify = std::fs::symlink_metadata(&spool).map_err(PrintTempError::Io)?;
    if verify.file_type().is_symlink() || !verify.file_type().is_dir() {
        return Err(PrintTempError::UnsafeDirectory(
            "spool directory failed post-creation verification".to_owned(),
        ));
    }
    Ok(spool)
}

const PRINT_MANIFEST_HEADER: &str = "MOMIJI_PRINT_OWNERS_V1";
pub const PRINT_MANIFEST_FILENAME: &str = ".momiji-print-owners.v1";

#[derive(Clone, Debug, Eq, PartialEq)]
struct PrintOwnerRecord {
    name: String,
    identity: platform::PrintIdentity,
    created_unix_secs: u64,
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn is_valid_print_filename(name: &str) -> bool {
    name.starts_with(PRINT_TEMP_PREFIX)
        && name.ends_with(".pdf")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && !name.contains('\t')
        && !name.contains('\n')
        && !name.contains('\r')
        && name != "."
        && name != ".."
}

fn parse_print_manifest(bytes: &[u8]) -> Result<Vec<PrintOwnerRecord>, io::Error> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 print manifest"))?;
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty print manifest",
        ));
    };
    if header != PRINT_MANIFEST_HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid print manifest header",
        ));
    }
    let mut records = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let (Some(name), Some(pd), Some(pi), Some(fd), Some(fi), Some(ts), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed print manifest record",
            ));
        };
        if !is_valid_print_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid filename in print manifest",
            ));
        }
        let parse_u64 = |s: &str| {
            s.parse::<u64>()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid integer"))
        };
        records.push(PrintOwnerRecord {
            name: name.to_owned(),
            identity: platform::PrintIdentity {
                parent_dev: parse_u64(pd)?,
                parent_ino: parse_u64(pi)?,
                file_dev: parse_u64(fd)?,
                file_ino: parse_u64(fi)?,
            },
            created_unix_secs: parse_u64(ts)?,
        });
    }
    Ok(records)
}

fn serialize_print_manifest(records: &[PrintOwnerRecord]) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64 + records.len() * 80);
    out.push_str(PRINT_MANIFEST_HEADER);
    out.push('\n');
    for r in records {
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}",
            r.name,
            r.identity.parent_dev,
            r.identity.parent_ino,
            r.identity.file_dev,
            r.identity.file_ino,
            r.created_unix_secs
        );
    }
    out.into_bytes()
}

fn record_print_owner(spool_dir: &Path, rec: PrintOwnerRecord) -> Result<(), PrintTempError> {
    let (dir_id, existing) = platform::read_print_manifest_safely(spool_dir).map_err(|err| {
        PrintTempError::UnsafeDirectory(format!("failed to read print ownership manifest: {err}"))
    })?;
    if dir_id != (rec.identity.parent_dev, rec.identity.parent_ino) {
        return Err(PrintTempError::UnsafeDirectory(
            "spool directory identity mismatch during ownership recording".to_owned(),
        ));
    }
    let mut records = match existing {
        Some(bytes) => parse_print_manifest(&bytes).map_err(|err| {
            PrintTempError::UnsafeDirectory(format!(
                "corrupted print ownership manifest refused (fail-closed): {err}"
            ))
        })?,
        None => Vec::new(),
    };
    records.retain(|r| r.name != rec.name);
    records.push(rec);
    let serialized = serialize_print_manifest(&records);
    platform::write_print_manifest_atomically(spool_dir, dir_id, &serialized)
        .map_err(PrintTempError::Io)
}

fn remove_print_owner_entry(spool_dir: &Path, name: &str, id: platform::PrintIdentity) {
    let Ok((dir_id, Some(bytes))) = platform::read_print_manifest_safely(spool_dir) else {
        return;
    };
    if dir_id != (id.parent_dev, id.parent_ino) {
        return;
    }
    let Ok(mut records) = parse_print_manifest(&bytes) else {
        return;
    };
    let before = records.len();
    records.retain(|r| !(r.name == name && r.identity == id));
    if records.len() != before {
        let serialized = serialize_print_manifest(&records);
        let _ = platform::write_print_manifest_atomically(spool_dir, dir_id, &serialized);
    }
}

/// Identity-verified handle to a Momiji-created print spool PDF (B-P6-R2-01).
/// Stores `(parent_dev, parent_ino, file_dev, file_ino)` obtained strictly from `fstat`
/// on the exclusively created file descriptor and verified parent directory descriptor
/// prior to atomic publication—never from a post-save path re-stat.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnedPrintPdf {
    path: PathBuf,
    identity: platform::PrintIdentity,
}

impl OwnedPrintPdf {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn file_identity(&self) -> (u64, u64) {
        (self.identity.file_dev, self.identity.file_ino)
    }

    pub fn parent_identity(&self) -> (u64, u64) {
        (self.identity.parent_dev, self.identity.parent_ino)
    }

    /// Removes this print PDF ONLY if the verified parent directory FD matches
    /// `(parent_dev, parent_ino)` and the `O_NOFOLLOW`-opened target FD is a single-link
    /// regular file matching `(file_dev, file_ino)`.
    pub fn remove_if_owned(&self) -> Result<bool, io::Error> {
        let Some(name) = self.path.file_name().and_then(|n| n.to_str()) else {
            return Ok(false);
        };
        if !is_valid_print_filename(name) {
            return Ok(false);
        }
        let removed = platform::unlink_print_file_if_owned(&self.path, self.identity)?;
        if removed && let Some(parent) = self.path.parent() {
            remove_print_owner_entry(parent, name, self.identity);
        }
        Ok(removed)
    }
}

/// Writes `pdf_bytes` to an unpredictable, exclusively created (`0o600` via `fchmod`) PDF file
/// inside `spool_dir`, recording FD-derived ownership metadata in `.momiji-print-owners.v1`.
pub fn write_secure_print_pdf(
    spool_dir: &Path,
    pdf_bytes: &[u8],
) -> Result<OwnedPrintPdf, PrintTempError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static PRINT_SEQ: AtomicU64 = AtomicU64::new(1);

    let spool_meta = std::fs::symlink_metadata(spool_dir).map_err(PrintTempError::Io)?;
    if spool_meta.file_type().is_symlink() || !spool_meta.file_type().is_dir() {
        return Err(PrintTempError::UnsafeDirectory(
            "spool directory is invalid or a symlink".to_owned(),
        ));
    }

    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = PRINT_SEQ.fetch_add(1, Ordering::Relaxed);
    let stack_addr = (&seq as *const u64) as usize as u64;
    let mixed = (nanos as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ stack_addr.rotate_left(17)
        ^ (u64::from(pid) << 32)
        ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9);

    let file_name = format!("{PRINT_TEMP_PREFIX}{pid}-{seq}-{mixed:016x}.pdf");
    let target = spool_dir.join(file_name);
    write_secure_print_pdf_at(&target, pdf_bytes)
}

/// Exclusively creates a print PDF at `target` (refusing existing files, symlinks, hardlinks,
/// and unsafe parents) with `0o600` permissions via FD-based `fchmod` and `renameatx_np(RENAME_EXCL)`.
///
/// Race safety (B-P6-R2-01):
/// - Identity `(parent_dev, parent_ino, file_dev, file_ino)` is captured strictly from `fstat`
///   on the exclusively created file descriptor before atomic publish (never from post-save path re-stat).
/// - Never performs path-based `chmod`, and never unlinks `target` on exclusive publish failure.
/// - Records ownership in `.momiji-print-owners.v1` so stale cleanup only ever touches verified
///   Momiji-owned files.
pub fn write_secure_print_pdf_at(
    target: &Path,
    pdf_bytes: &[u8],
) -> Result<OwnedPrintPdf, PrintTempError> {
    write_secure_print_pdf_at_with_before_save(target, pdf_bytes, || {})
}

/// Same as [`write_secure_print_pdf_at`], with a deterministic hook invoked after the staging FD
/// is created and `fstat`/`fchmod`'d, immediately before atomic exclusive publish (for race testing).
pub fn write_secure_print_pdf_at_with_before_save(
    target: &Path,
    pdf_bytes: &[u8],
    before_save: impl FnOnce(),
) -> Result<OwnedPrintPdf, PrintTempError> {
    let Some(parent) = target.parent() else {
        return Err(PrintTempError::UnsafeDirectory(
            "target path has no parent directory".to_owned(),
        ));
    };
    let Some(name) = target.file_name().and_then(|n| n.to_str()) else {
        return Err(PrintTempError::UnsafeDirectory(
            "target filename is invalid".to_owned(),
        ));
    };
    if !is_valid_print_filename(name) {
        return Err(PrintTempError::UnsafeDirectory(
            "target filename does not match print spool naming rules".to_owned(),
        ));
    }

    let identity = platform::create_exclusive_print_file_with_hook(target, pdf_bytes, before_save)?;
    let owned = OwnedPrintPdf {
        path: target.to_path_buf(),
        identity,
    };

    let rec = PrintOwnerRecord {
        name: name.to_owned(),
        identity,
        created_unix_secs: current_unix_secs(),
    };
    if let Err(err) = record_print_owner(parent, rec) {
        let _ = owned.remove_if_owned();
        return Err(err);
    }

    Ok(owned)
}

/// Safely removes a Momiji-created print PDF ONLY when ownership is verified against
/// the spool directory's `.momiji-print-owners.v1` manifest and FD-level `(parent_dev,
/// parent_ino, file_dev, file_ino)` identity with `nlink == 1` and `O_NOFOLLOW` (A-4).
///
/// Never deletes unowned files, legacy files without manifest entries, non-Momiji files,
/// symlinks, hardlinks, or files under a missing/corrupted manifest (fail-closed).
pub fn remove_print_pdf_safely(path: &Path) -> Result<(), io::Error> {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    if !is_valid_print_filename(name) {
        return Ok(());
    }
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let Ok((dir_id, Some(manifest_bytes))) = platform::read_print_manifest_safely(parent) else {
        return Ok(());
    };
    let Ok(records) = parse_print_manifest(&manifest_bytes) else {
        return Ok(());
    };
    let Some(rec) = records
        .iter()
        .find(|r| r.name == name && (r.identity.parent_dev, r.identity.parent_ino) == dir_id)
    else {
        return Ok(());
    };
    if platform::unlink_print_file_if_owned(path, rec.identity)? {
        remove_print_owner_entry(parent, name, rec.identity);
    }
    Ok(())
}

/// Cleans up stale Momiji-created print PDFs older than `max_age` in `spool_dir` (B-P6-R2-01).
///
/// Fail-closed ownership contract:
/// - Consults ONLY the verified ownership manifest (`.momiji-print-owners.v1`) opened via `O_NOFOLLOW`.
/// - If the manifest is missing, a symlink, oversized, or corrupted, removes ZERO files (`return 0`).
/// - Never deletes unowned files even if their filename matches `momiji-print-*.pdf` (including
///   legacy files from older versions without ownership records).
/// - Verifies parent directory `(dev, ino)` and target FD `(dev, ino)`, regular file type,
///   non-symlink, and `nlink == 1` before unlinking.
pub fn cleanup_stale_print_pdfs(spool_dir: &Path, max_age: std::time::Duration) -> usize {
    let Ok((dir_id, Some(manifest_bytes))) = platform::read_print_manifest_safely(spool_dir) else {
        return 0;
    };
    let Ok(records) = parse_print_manifest(&manifest_bytes) else {
        return 0;
    };

    let now_secs = current_unix_secs();
    let max_age_secs = max_age.as_secs();
    let mut removed = 0usize;
    let mut kept = Vec::with_capacity(records.len());

    for rec in records {
        if (rec.identity.parent_dev, rec.identity.parent_ino) != dir_id {
            // Ownership record belongs to a different directory identity: fail-closed, never delete.
            kept.push(rec);
            continue;
        }
        let is_stale =
            max_age.is_zero() || now_secs.saturating_sub(rec.created_unix_secs) >= max_age_secs;
        if !is_stale {
            kept.push(rec);
            continue;
        }

        let target = spool_dir.join(&rec.name);
        match platform::unlink_print_file_if_owned(&target, rec.identity) {
            Ok(true) => {
                removed += 1;
            }
            Ok(false) => {
                // File is already absent, or was replaced by a different inode/symlink/hardlink.
                // Do NOT delete the replacement; drop stale ownership record only if missing.
                if std::fs::symlink_metadata(&target).is_ok() {
                    // Replaced by another entity: keep untouched and drop our revoked ownership entry.
                }
            }
            Err(_) => {
                kept.push(rec);
            }
        }
    }

    let updated = serialize_print_manifest(&kept);
    let _ = platform::write_print_manifest_atomically(spool_dir, dir_id, &updated);
    removed
}

pub(crate) fn try_lock_exclusive_file(lock_path: &Path) -> io::Result<Option<std::fs::File>> {
    #[cfg(any(target_os = "macos", windows))]
    {
        platform::try_lock_exclusive_file(lock_path)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        match opts.open(lock_path) {
            Ok(f) => Ok(Some(f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(e),
        }
    }
}

pub(crate) fn write_private_durable_streaming(
    target: &Path,
    exclusive: bool,
    write: &mut dyn FnMut(&mut dyn io::Write) -> io::Result<()>,
) -> io::Result<()> {
    #[cfg(any(target_os = "macos", windows))]
    {
        platform::write_private_durable_streaming(target, exclusive, write)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        // Portability fallback: the native macOS path is the bounded-memory one.
        let mut bytes = Vec::new();
        write(&mut bytes)?;
        write_private_durable(target, &bytes, exclusive)
    }
}

pub(crate) fn write_private_durable(
    target: &Path,
    bytes: &[u8],
    exclusive: bool,
) -> io::Result<()> {
    #[cfg(any(target_os = "macos", windows))]
    {
        platform::write_private_durable(target, bytes, exclusive)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        if exclusive && target.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "generation file already exists",
            ));
        }
        let parent = target
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent dir"))?;
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
        let tmp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        use std::io::Write;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if let Err(e) = std::fs::rename(&tmp, target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }
}
