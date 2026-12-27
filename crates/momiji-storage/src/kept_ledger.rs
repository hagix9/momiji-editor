//! Phase 8-6-NAS-FREEZE: READ-ONLY access to the record of files that saves
//! of the frozen NAS feature may have left on a network share (R8-FC-R1).
//!
//! The NAS feature is frozen by the Owner: nothing creates, updates,
//! renames or deletes records any more, and no file named in a record is
//! touched (not even checked for existence). This module only lets the
//! user see what an earlier version recorded, so leftovers on a share can
//! still be found in Finder.
//!
//! * The record directory is read only when it is a real directory (not a
//!   symlink) owned by this user with no group/other permission bits; its
//!   identity (device, inode) is taken before reading and checked again
//!   after, so a directory replaced while being read is reported as
//!   unavailable instead of showing someone else's data. Nothing is
//!   created, `chmod`ed or cleaned up (the old write path's stale-temporary
//!   removal and failure handling are gone with the freeze).
//! * A missing directory means "nothing was ever recorded".
//! * Records are opened with `O_NOFOLLOW` (regular files of at most 16 KiB);
//!   anything else is counted as unreadable and left alone.
//! * The full write-side implementation is preserved on the Git branch
//!   `archive/nas-phase-8-6-r2`.

#[cfg(unix)]
use std::io::Read;
use std::path::{Path, PathBuf};

const HEADER: &str = "MOMIJI_KEPT_RECORD_V1";
const SUFFIX: &str = ".rec";
const OVERFLOW: &str = "overflow.count";
/// The cap the old write path enforced (shown in texts only).
pub const MAX_KEPT_RECORDS: usize = 256;
/// Records larger than this are not parsed (counted as unreadable).
const MAX_RECORD_BYTES: u64 = 16 * 1024;
/// Upper bound on directory entries examined (the old cap plus slack).
const MAX_ENTRIES_SCANNED: usize = 4 * MAX_KEPT_RECORDS;

/// What a record says about the file at its path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeptRecordState {
    /// A save had not finished with this temporary when the record was
    /// last written (the save was interrupted).
    InFlight,
    /// The save's result was unknown; the file may hold the new content.
    Uncertain,
    /// Deliberately left in place (see [`crate::KeptKind`]).
    Kept(crate::KeptKind),
}

impl KeptRecordState {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "in-flight" => Self::InFlight,
            "uncertain" => Self::Uncertain,
            "kept-temporary" => Self::Kept(crate::KeptKind::Temporary),
            "kept-previous-content" => Self::Kept(crate::KeptKind::PreviousContent),
            "kept-unidentified" => Self::Kept(crate::KeptKind::Unidentified),
            "kept-probe" => Self::Kept(crate::KeptKind::Probe),
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeptRecord {
    pub path: PathBuf,
    pub state: KeptRecordState,
    /// Seconds since the Unix epoch when the record was written.
    pub recorded_unix: i64,
    /// Process that wrote the record.
    pub pid: u32,
}

/// A record built in memory (front-end tests only; never written).
#[doc(hidden)]
pub fn test_record(path: PathBuf, state: KeptRecordState, pid: u32) -> KeptRecord {
    KeptRecord {
        path,
        state,
        recorded_unix: 0,
        pid,
    }
}

/// Everything readable in the record directory.
#[derive(Debug, Default)]
pub struct KeptLedgerView {
    /// Newest first.
    pub records: Vec<KeptRecord>,
    /// Records the old write path's cap refused.
    pub overflow: u64,
    /// Record files that could not be parsed (left in place, never acted on).
    pub unreadable: usize,
    /// The directory exists but could not be read safely (not a private
    /// directory of this user, or replaced while being read); an empty
    /// `records` then means "unknown", never "nothing was left".
    pub unavailable: bool,
}

#[cfg(unix)]
fn private_dir_identity(dir: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(dir)?;
    let denied = |why: &str| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("kept-file record directory refused: {why}"),
        ))
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return denied("not a real directory");
    }
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return denied("not owned by this user");
    }
    if meta.mode() & 0o077 != 0 {
        return denied("accessible to other users");
    }
    Ok((meta.dev() as u64, meta.ino()))
}

/// Only the frozen network support of the macOS version wrote such records: there are none here.
#[cfg(not(unix))]
fn private_dir_identity(_dir: &Path) -> std::io::Result<(u64, u64)> {
    Err(std::io::ErrorKind::NotFound.into())
}

fn key_of(path: &Path) -> String {
    let digest = crate::sha256::sha256_bytes(path.as_os_str().as_encoded_bytes());
    crate::sha256::encode_hex(&digest)[..32].to_owned()
}

#[cfg(not(unix))]
fn decode_path(_hex: &str) -> Option<PathBuf> {
    None
}

#[cfg(unix)]
fn decode_path(hex: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    if !hex.len().is_multiple_of(2) || hex.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        out.push(u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()?);
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
}

#[cfg(not(unix))]
fn read_small_nofollow(path: &Path) -> Option<String> {
    let (bytes, _) = crate::read_regular_file_limited(path, MAX_RECORD_BYTES).ok()?;
    String::from_utf8(bytes).ok()
}

#[cfg(unix)]
fn read_small_nofollow(path: &Path) -> Option<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_RECORD_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn read_record(path: &Path) -> Option<KeptRecord> {
    let text = read_small_nofollow(path)?;
    let mut lines = text.lines();
    if lines.next()? != HEADER {
        return None;
    }
    let (mut state, mut pid, mut run, mut unix, mut file) = (None, None, None, None, None);
    for line in lines {
        let (k, v) = line.split_once('=')?;
        match k {
            "state" => state = KeptRecordState::parse(v),
            "pid" => pid = v.parse().ok(),
            "run" => run = u64::from_str_radix(v, 16).ok(),
            "unix" => unix = v.parse().ok(),
            "path" => file = decode_path(v),
            _ => return None,
        }
    }
    run?;
    let path_value = file?;
    let key = path.file_name()?.to_str()?.strip_suffix(SUFFIX)?;
    if key != key_of(&path_value) {
        return None;
    }
    Some(KeptRecord {
        path: path_value,
        state: state?,
        recorded_unix: unix?,
        pid: pid?,
    })
}

/// Reads the records in `dir` without changing anything (local disk only;
/// never the share, never the recorded files).
pub fn load_kept_ledger_readonly(dir: &Path) -> KeptLedgerView {
    let mut view = KeptLedgerView::default();
    let before = match private_dir_identity(dir) {
        Ok(id) => id,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return view,
        Err(_) => {
            view.unavailable = true;
            return view;
        }
    };
    view.overflow = read_small_nofollow(&dir.join(OVERFLOW))
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    match std::fs::read_dir(dir) {
        Ok(entries) => {
            for e in entries.filter_map(Result::ok).take(MAX_ENTRIES_SCANNED) {
                if !e.file_name().to_string_lossy().ends_with(SUFFIX) {
                    continue;
                }
                match read_record(&e.path()) {
                    Some(r) => view.records.push(r),
                    None => view.unreadable += 1,
                }
            }
        }
        Err(_) => view.unavailable = true,
    }
    // Replaced (or made unsafe) while being read: show nothing from it.
    if private_dir_identity(dir).ok() != Some(before) {
        return KeptLedgerView {
            unavailable: true,
            ..KeptLedgerView::default()
        };
    }
    view.records.sort_by(|a, b| {
        b.recorded_unix
            .cmp(&a.recorded_unix)
            .then(a.path.cmp(&b.path))
    });
    view
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn root(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "momiji-kept-ro-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[cfg(unix)]
    fn private_dir(base: &Path) -> PathBuf {
        let d = base.join("ledger");
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    /// A record in the format the frozen write path produced.
    #[cfg(unix)]
    fn write_old_record(dir: &Path, path: &Path, state: &str, unix: i64) {
        use std::os::unix::ffi::OsStrExt;
        let hex: String = path
            .as_os_str()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let body = format!("{HEADER}\nstate={state}\npid=42\nrun=abc1\nunix={unix}\npath={hex}\n");
        std::fs::write(dir.join(format!("{}{SUFFIX}", key_of(path))), body).unwrap();
    }

    #[cfg(unix)]
    fn snapshot(dir: &Path) -> Vec<(std::ffi::OsString, Vec<u8>, u32)> {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let meta = std::fs::symlink_metadata(e.path()).unwrap();
                let body = if meta.is_file() {
                    std::fs::read(e.path()).unwrap()
                } else {
                    Vec::new()
                };
                (e.file_name(), body, meta.permissions().mode())
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn missing_directory_is_empty_and_is_not_created() {
        let base = root("missing");
        let d = base.join("ledger");
        let v = load_kept_ledger_readonly(&d);
        assert!(v.records.is_empty() && !v.unavailable && v.overflow == 0);
        assert!(!d.exists(), "a read must never create the directory");
    }

    #[cfg(unix)]
    #[test]
    fn old_records_are_listed_and_nothing_is_changed() {
        let base = root("list");
        let d = private_dir(&base);
        write_old_record(&d, Path::new("/Volumes/s/.momiji-save-1"), "in-flight", 10);
        write_old_record(
            &d,
            Path::new("/Volumes/s/.momiji-prev-2"),
            "kept-previous-content",
            20,
        );
        std::fs::write(d.join(OVERFLOW), "3\n").unwrap();
        // A stale temporary of the old writer and a foreign file stay.
        std::fs::write(d.join(".tmp-123"), "x").unwrap();
        std::fs::write(d.join("bogus.rec"), "not a record").unwrap();
        let before = snapshot(&d);
        let v = load_kept_ledger_readonly(&d);
        assert_eq!(v.records.len(), 2);
        assert_eq!(
            v.records[0].path,
            PathBuf::from("/Volumes/s/.momiji-prev-2")
        );
        assert_eq!(
            v.records[0].state,
            KeptRecordState::Kept(crate::KeptKind::PreviousContent)
        );
        assert_eq!(v.records[1].state, KeptRecordState::InFlight);
        assert_eq!((v.overflow, v.unreadable, v.unavailable), (3, 1, false));
        assert_eq!(
            snapshot(&d),
            before,
            "reading must not modify the directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_directories_are_unavailable_and_untouched() {
        let base = root("unsafe");
        let real = private_dir(&base);
        write_old_record(&real, Path::new("/Volumes/s/a"), "uncertain", 1);
        // A symlink to a private directory is refused (not followed).
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let v = load_kept_ledger_readonly(&link);
        assert!(v.unavailable && v.records.is_empty());
        // Group/other permission bits: refused and NOT tightened.
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o750)).unwrap();
        let v = load_kept_ledger_readonly(&real);
        assert!(v.unavailable && v.records.is_empty());
        let mode = std::fs::symlink_metadata(&real)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o750, "a read must never chmod");
        // A regular file in place of the directory.
        let file = base.join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(load_kept_ledger_readonly(&file).unavailable);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_records_are_not_followed() {
        let base = root("reclink");
        let d = private_dir(&base);
        let target = base.join("elsewhere.rec");
        write_old_record(&base, Path::new("/Volumes/s/b"), "uncertain", 1);
        std::fs::rename(
            base.join(format!("{}{SUFFIX}", key_of(Path::new("/Volumes/s/b")))),
            &target,
        )
        .unwrap();
        std::os::unix::fs::symlink(
            &target,
            d.join(format!("{}{SUFFIX}", key_of(Path::new("/Volumes/s/b")))),
        )
        .unwrap();
        let v = load_kept_ledger_readonly(&d);
        assert!(v.records.is_empty());
        assert_eq!(v.unreadable, 1);
    }
}
