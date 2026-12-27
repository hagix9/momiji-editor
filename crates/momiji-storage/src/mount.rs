// SPDX-License-Identifier: Apache-2.0

//! Phase 8-3 / 8-3-R1 OS-mounted filesystem identification and mount-change detection.
//!
//! Uses only public OS APIs (`statfs(2)` / `fstatfs(2)` on macOS via existing `libc`
//! dependency). Never infers SMB/NFS/WebDAV from mount path prefixes or folder names,
//! never executes external commands, never requests elevated privileges, never treats
//! `Unknown` as proof of mount identity (B-P8-3-01), and never retains credentials from
//! mount source strings (B-P8-3-06).

use std::io;
use std::path::{Path, PathBuf};

/// Maximum UTF-8 bytes stored for `fs_type`.
pub const MAX_MOUNT_FS_TYPE_BYTES: usize = 64;
/// Maximum UTF-8 bytes stored for `mount_point`.
pub const MAX_MOUNT_POINT_BYTES: usize = 4096;
/// Maximum UTF-8 bytes stored for `mount_source` (credentials stripped).
pub const MAX_MOUNT_SOURCE_BYTES: usize = 1024;

/// Coarse network filesystem protocol reported by the OS kernel.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum NetworkProtocol {
    Smb,
    Nfs,
    WebDav,
    Other,
}

impl NetworkProtocol {
    pub const fn label(self, japanese: bool) -> &'static str {
        match (self, japanese) {
            (Self::Smb, _) => "SMB",
            (Self::Nfs, _) => "NFS",
            (Self::WebDav, _) => "WebDAV",
            (Self::Other, true) => "ネットワーク共有",
            (Self::Other, false) => "Network share",
        }
    }
}

/// Classification of the filesystem backing a path.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum MountKind {
    Local,
    Network(NetworkProtocol),
    Unknown,
}

impl MountKind {
    pub const fn is_local(self) -> bool {
        matches!(self, Self::Local)
    }

    pub const fn is_network(self) -> bool {
        matches!(self, Self::Network(_))
    }

    pub const fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown)
    }
}

/// Snapshot of OS-reported mount identity for a directory or file path.
///
/// All fields are bounded and sanitized at construction time so credentials are
/// never retained in memory, `Debug` output, logs, UI, or caches (B-P8-3-06).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountIdentity {
    pub kind: MountKind,
    pub fs_type: String,
    pub mount_point: PathBuf,
    pub mount_source: String,
    pub fsid: [i32; 2],
    pub flags: u32,
}

impl MountIdentity {
    /// Fail-closed identity used when the OS cannot provide mount information.
    pub fn unknown() -> Self {
        Self {
            kind: MountKind::Unknown,
            fs_type: String::new(),
            mount_point: PathBuf::new(),
            mount_source: String::new(),
            fsid: [0, 0],
            flags: 0,
        }
    }

    /// Constructs a bounded, credential-stripped `MountIdentity`.
    pub fn new(
        kind: MountKind,
        fs_type: impl AsRef<str>,
        mount_point: PathBuf,
        mount_source: impl AsRef<str>,
        fsid: [i32; 2],
        flags: u32,
    ) -> Self {
        let mut fs_type = truncate_utf8(fs_type.as_ref(), MAX_MOUNT_FS_TYPE_BYTES);
        fs_type.shrink_to_fit();
        let mut mount_source = sanitize_mount_source(mount_source.as_ref());
        mount_source.shrink_to_fit();
        let mut mount_point = bound_path(mount_point, MAX_MOUNT_POINT_BYTES);
        mount_point.shrink_to_fit();
        Self {
            kind,
            fs_type,
            mount_point,
            mount_source,
            fsid,
            flags,
        }
    }

    pub const fn is_network(&self) -> bool {
        self.kind.is_network()
    }

    pub const fn is_local(&self) -> bool {
        self.kind.is_local()
    }

    pub const fn is_unknown(&self) -> bool {
        self.kind.is_unknown()
    }

    /// Returns true only when this identity represents a verified Local or Network mount
    /// with non-empty filesystem type and mount point.
    pub fn is_verified(&self) -> bool {
        !self.kind.is_unknown()
            && !self.fs_type.is_empty()
            && !self.mount_point.as_os_str().is_empty()
    }

    /// Compares this baseline mount identity with a freshly probed `current` identity.
    ///
    /// **Fail-closed contract (B-P8-3-01)**: `MountKind::Unknown` is NEVER treated as
    /// proof of mount identity; `Unknown -> Unknown`, `Unknown -> Local`, `Unknown -> Network`,
    /// `Local -> Unknown`, and `Network -> Unknown` all return a changed/unverified reason.
    pub fn compare_with(&self, current: &Self) -> MountChangeReason {
        if self.kind.is_unknown() || current.kind.is_unknown() {
            return MountChangeReason::UnknownUnverified;
        }
        if !self.is_verified() || !current.is_verified() {
            return MountChangeReason::UnknownUnverified;
        }
        if self.kind.is_network() && current.kind.is_local() {
            // The network share disappeared and a local directory remains at the same path.
            return MountChangeReason::MountDisappeared;
        }
        if self.kind != current.kind {
            return MountChangeReason::KindChanged;
        }
        if self.mount_point != current.mount_point {
            return MountChangeReason::MountPointChanged;
        }
        if self.fs_type != current.fs_type
            || self.mount_source != current.mount_source
            || self.fsid != current.fsid
        {
            return MountChangeReason::ShareReplaced;
        }
        MountChangeReason::Unchanged
    }

    /// Stable digest identifying this exact mount/share for per-share settings keys
    /// (Phase 8-6-2C-2 B-04). The digest covers the classification, filesystem type,
    /// credential-stripped mount source, mount point, filesystem id, and flags, so a
    /// different share mounted at the same path (or the same share remounted with a new
    /// filesystem id) yields a different digest and never inherits a prior approval.
    /// The digest is a settings lookup key only; mount equality decisions continue to
    /// use [`Self::compare_with`].
    pub fn share_identity_digest(&self) -> String {
        let canonical = format!(
            "{:?}|{}|{}|{}|{:?}|{}",
            self.kind,
            self.fs_type,
            self.mount_source,
            self.mount_point.display(),
            self.fsid,
            self.flags
        );
        crate::sha256::encode_hex(&crate::sha256::sha256_bytes(canonical.as_bytes()))
    }

    /// Conservative heap footprint estimate for bounded runtime accounting.
    pub fn allocated_bytes(&self) -> usize {
        crate::sync::allocated_size_str(&self.fs_type)
            .saturating_add(crate::sync::allocated_size_path(&self.mount_point))
            .saturating_add(crate::sync::allocated_size_str(&self.mount_source))
    }
}

/// Classification of mount identity changes between open/check and save/recheck.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum MountChangeReason {
    Unchanged,
    /// Mount identity could not be verified (`Unknown` on baseline or current).
    UnknownUnverified,
    /// A network mount disappeared and only a local directory remains at the path.
    MountDisappeared,
    /// A different share or filesystem instance is now mounted at the same mount point.
    ShareReplaced,
    /// The path now resolves under a different mount point.
    MountPointChanged,
    /// Filesystem classification changed (e.g., Local <-> Network).
    KindChanged,
    /// OS API failed to query mount information (e.g., disconnected or missing).
    Unavailable,
}

impl MountChangeReason {
    pub const fn is_changed(self) -> bool {
        !matches!(self, Self::Unchanged)
    }

    pub const fn message(self, japanese: bool) -> &'static str {
        match (self, japanese) {
            (Self::Unchanged, true) => "マウント状態に変化はありません",
            (Self::Unchanged, false) => "Mount state unchanged",
            (Self::UnknownUnverified, true) => {
                "保存先のファイルシステム種別を識別できないため安全のため中止しました"
            }
            (Self::UnknownUnverified, false) => {
                "Destination filesystem could not be verified; aborted for safety"
            }
            (Self::MountDisappeared, true) => {
                "ネットワーク共有のマウントが消失しました（残存ローカルディレクトリへの誤保存を防止しました）"
            }
            (Self::MountDisappeared, false) => {
                "Network share unmounted (prevented accidental save into residual local directory)"
            }
            (Self::ShareReplaced, true) => {
                "同じマウント先に別の共有が接続されています（古い保存許可を無効化しました）"
            }
            (Self::ShareReplaced, false) => {
                "A different share is mounted at the same path (invalidated previous save permission)"
            }
            (Self::MountPointChanged, true) => "保存先のマウントポイントが変化しました",
            (Self::MountPointChanged, false) => "Destination mount point changed",
            (Self::KindChanged, true) => "保存先のファイルシステム種別が変化しました",
            (Self::KindChanged, false) => "Destination filesystem type changed",
            (Self::Unavailable, true) => "ネットワーク共有を利用できません",
            (Self::Unavailable, false) => "Network share unavailable",
        }
    }
}

/// Classifies filesystem type name and OS mount flags without inspecting path names.
pub fn classify_fs_type(fs_type: &str, is_local_flag: Option<bool>) -> MountKind {
    let lower = fs_type.trim().to_ascii_lowercase();
    match lower.as_str() {
        "smbfs" | "cifs" | "smb" => return MountKind::Network(NetworkProtocol::Smb),
        "nfs" | "nfs4" => return MountKind::Network(NetworkProtocol::Nfs),
        "webdav" | "webdavfs" => return MountKind::Network(NetworkProtocol::WebDav),
        "afpfs" | "ftp" | "ncpfs" => return MountKind::Network(NetworkProtocol::Other),
        _ => {}
    }
    match is_local_flag {
        Some(false) => MountKind::Network(NetworkProtocol::Other),
        Some(true) if !lower.is_empty() => MountKind::Local,
        _ => MountKind::Unknown,
    }
}

/// Strips credentials, query strings, and fragments from OS-reported mount source strings
/// while preserving distinct host/share identity so different shares are never conflated
/// (B-P8-3-06).
///
/// Handled forms:
/// - `scheme://user:password@host/share?token=x#frag` -> `scheme://host/share`
/// - `//user:password@server/share?k=v#f` -> `//server/share`
/// - `//user@server/share` -> `//server/share`
/// - `\\user:password@server\share` -> `\\server\share`
/// - `user:password@nfs-server:/export/path` -> `nfs-server:/export/path`
pub fn sanitize_mount_source(raw: &str) -> String {
    let trimmed = raw.trim();
    // 1. Strip any URL query (`?`) or fragment (`#`) that could carry tokens/secrets.
    let without_qf = trimmed.split(['?', '#']).next().unwrap_or(trimmed);

    // 2. Strip userinfo (`user[:pass]@`) across scheme URL, UNC (`//` or `\\`), and
    //    bare `user@host:/export` forms.
    let sanitized = if let Some(scheme_pos) = without_qf.find("://") {
        let rest = &without_qf[scheme_pos + 3..];
        let authority_end = rest.find(['/', '\\']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let mut out = String::with_capacity(without_qf.len());
            out.push_str(&without_qf[..scheme_pos + 3]);
            out.push_str(&rest[at_pos + 1..]);
            out
        } else {
            without_qf.to_owned()
        }
    } else if let Some(rest) = without_qf.strip_prefix("//") {
        let authority_end = rest.find(['/', '\\']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let mut out = String::with_capacity(without_qf.len());
            out.push_str("//");
            out.push_str(&rest[at_pos + 1..]);
            out
        } else {
            without_qf.to_owned()
        }
    } else if let Some(rest) = without_qf.strip_prefix("\\\\") {
        let authority_end = rest.find(['\\', '/']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let mut out = String::with_capacity(without_qf.len());
            out.push_str("\\\\");
            out.push_str(&rest[at_pos + 1..]);
            out
        } else {
            without_qf.to_owned()
        }
    } else {
        // Bare `user[:pass]@host:/export` or ambiguous leading userinfo before first path sep.
        let head_end = without_qf.find(['/', '\\']).unwrap_or(without_qf.len());
        let head = &without_qf[..head_end];
        if let Some(at_pos) = head.rfind('@') {
            without_qf[at_pos + 1..].to_owned()
        } else {
            without_qf.to_owned()
        }
    };

    truncate_utf8(&sanitized, MAX_MOUNT_SOURCE_BYTES)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn bound_path(path: PathBuf, max_bytes: usize) -> PathBuf {
    let s = path.to_string_lossy();
    if s.len() <= max_bytes {
        path
    } else {
        PathBuf::from(truncate_utf8(&s, max_bytes))
    }
}

/// Abstraction for querying OS mount identity.
pub trait MountProbe: Send + Sync {
    fn probe_path(&self, path: &Path) -> io::Result<MountIdentity>;

    /// Returns true only for the real OS probe (`OsMountProbe`), allowing macOS
    /// `Parent::open`/`reopen` to compare `expected_mount` directly against the
    /// open directory descriptor's `fstatfs(2)` result (B-P8-3-R1-01).
    fn is_os_probe(&self) -> bool {
        false
    }
}

/// Default OS mount probe using public OS APIs (`statfs(2)` on macOS).
#[derive(Clone, Copy, Debug, Default)]
pub struct OsMountProbe;

impl MountProbe for OsMountProbe {
    fn probe_path(&self, path: &Path) -> io::Result<MountIdentity> {
        probe_mount_os(path)
    }

    fn is_os_probe(&self) -> bool {
        true
    }
}

/// Queries the OS mount identity for `path`.
/// Never falls back to a parent directory on `ENOENT` so unmounted paths are not
/// silently reclassified as the root filesystem.
pub fn probe_mount(path: &Path) -> io::Result<MountIdentity> {
    probe_mount_os(path)
}

/// Queries the OS mount identity bound directly to an open directory/file descriptor
/// via `fstatfs(2)` on macOS (minimizes TOCTOU window between open handle and mount check).
#[cfg(target_os = "macos")]
pub fn probe_mount_fd(fd: std::os::fd::RawFd) -> io::Result<MountIdentity> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `fd` is a valid open file descriptor and `stat` is valid writable storage.
    let rc = unsafe { libc::fstatfs(fd, stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatfs` returned 0, so `stat` is fully initialized by the kernel.
    let stat = unsafe { stat.assume_init() };
    Ok(mount_identity_from_statfs(&stat))
}

/// Verifies that `path` resides on a verified (non-`Unknown`) mount for a new write target
/// (e.g., Save As before writing anything to disk — B-P8-3-01 / B-P8-3-05).
pub fn verify_verified_mount_with(
    probe: &dyn MountProbe,
    path: &Path,
) -> Result<MountIdentity, MountChangeReason> {
    let current = probe
        .probe_path(path)
        .map_err(|_| MountChangeReason::Unavailable)?;
    if !current.is_verified() {
        return Err(MountChangeReason::UnknownUnverified);
    }
    Ok(current)
}

/// Verifies that `path` still resides on the same verified mount as `expected` using `probe`.
/// Returns `Ok(current)` when unchanged, or `Err(reason)` on any change, `Unknown`, or failure.
pub fn verify_mount_unchanged_with(
    probe: &dyn MountProbe,
    expected: &MountIdentity,
    path: &Path,
) -> Result<MountIdentity, MountChangeReason> {
    if !expected.is_verified() {
        return Err(MountChangeReason::UnknownUnverified);
    }
    let current = probe
        .probe_path(path)
        .map_err(|_| MountChangeReason::Unavailable)?;
    let reason = expected.compare_with(&current);
    if reason.is_changed() {
        Err(reason)
    } else {
        Ok(current)
    }
}

/// Verifies that `path` still resides on the same verified mount as `expected` using the OS probe.
pub fn verify_mount_unchanged(
    expected: &MountIdentity,
    path: &Path,
) -> Result<MountIdentity, MountChangeReason> {
    verify_mount_unchanged_with(&OsMountProbe, expected, path)
}

/// Returns true if an `io::Error` represents a network disconnect / stale handle / timeout
/// that makes post-replace outcome uncertain.
pub fn is_network_uncertainty_error(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        if matches!(
            error.raw_os_error(),
            Some(
                libc::EIO
                    | libc::EINTR
                    | libc::ETIMEDOUT
                    | libc::ESTALE
                    | libc::ENOTCONN
                    | libc::EHOSTDOWN
                    | libc::EHOSTUNREACH
                    | libc::ENXIO
            )
        ) {
            return true;
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation as f;
        if matches!(
            error.raw_os_error().map(|value| value as u32),
            Some(
                f::ERROR_IO_DEVICE
                    | f::ERROR_DEVICE_NOT_CONNECTED
                    | f::ERROR_NO_SUCH_DEVICE
                    | f::ERROR_GEN_FAILURE
                    | f::ERROR_SEM_TIMEOUT
                    | f::ERROR_NETNAME_DELETED
                    | f::ERROR_UNEXP_NET_ERR
            )
        ) {
            return true;
        }
    }
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::BrokenPipe
    )
}

/// Phase 8-6-NAS-FREEZE: the I/O error for a path under a known network
/// mount ([`known_network_mount`]); `ErrorKind::Unsupported`.
pub fn network_location_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "documents on network locations are not supported",
    )
}

/// Phase 8-6-NAS-FREEZE: `Err(network_location_error())` when `path` is
/// under a known network mount (lexical match against the cached mount
/// table; `path` itself is never touched).
pub fn refuse_known_network(path: &Path) -> io::Result<()> {
    if known_network_mount(path).is_some() {
        return Err(network_location_error());
    }
    Ok(())
}

/// Phase 8-6-NAS-FREEZE: the known network mount that contains `path`, from
/// the kernel's cached mount table (`getfsstat(2)` with `MNT_NOWAIT`, which
/// never contacts a file server). `path` itself is never touched: it is made
/// absolute against the current directory and normalized lexically, and the
/// mount with the longest matching mount point (ASCII case-insensitive, by
/// whole components) is chosen. `None` means "not under a known network
/// mount": a symbolic link that leads into a network mount, or a mount made
/// after the table was read, is not detected (documented limitation).
pub fn known_network_mount(path: &Path) -> Option<MountIdentity> {
    let path = lexical_absolute(path)?;
    #[cfg(windows)]
    if let Some(found) = windows::unc_location(&path) {
        return Some(found);
    }
    let mut best: Option<MountIdentity> = None;
    #[cfg(test)]
    let table = {
        let mut t = mount_table();
        t.extend(test_network_mounts::current());
        t
    };
    #[cfg(not(test))]
    let table = mount_table();
    for mount in table {
        if mount.mount_point.as_os_str().is_empty() || !path_has_prefix(&path, &mount.mount_point) {
            continue;
        }
        // `>=`: of two mounts on the same point, the later one (on top) wins.
        let longer = best
            .as_ref()
            .is_none_or(|b| mount.mount_point.as_os_str().len() >= b.mount_point.as_os_str().len());
        if longer {
            best = Some(mount);
        }
    }
    best.filter(MountIdentity::is_network)
}

/// Phase 8-6-NAS-FREEZE: mount points of known network mounts that lie
/// strictly below `root` (lexical; `root` itself is not touched). A recursive
/// walk of a local `root` checks each child with [`is_under_any`] before it
/// opens it, so a share mounted inside a local folder is never entered.
pub fn network_mount_points_under(root: &Path) -> Vec<PathBuf> {
    let Some(root) = lexical_absolute(root) else {
        return Vec::new();
    };
    #[cfg(test)]
    let table = {
        let mut t = mount_table();
        t.extend(test_network_mounts::current());
        t
    };
    #[cfg(not(test))]
    let table = mount_table();
    table
        .into_iter()
        .filter(MountIdentity::is_network)
        .map(|m| m.mount_point)
        .filter(|mp| !mp.as_os_str().is_empty() && path_has_prefix(mp, &root) && *mp != root)
        .collect()
}

/// Phase 8-6-NAS-FREEZE: whether `path` (lexically) is at or below one of
/// `mount_points` (from [`network_mount_points_under`]).
pub fn is_under_any(path: &Path, mount_points: &[PathBuf]) -> bool {
    if mount_points.is_empty() {
        return false;
    }
    lexical_absolute(path).is_some_and(|p| mount_points.iter().any(|mp| path_has_prefix(&p, mp)))
}

/// `path` made absolute (against the current directory) with `.` and `..`
/// resolved lexically. No file-system access on `path`.
fn lexical_absolute(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    #[cfg(windows)]
    let out = windows::plain_drive_path(out);
    Some(out)
}

/// The path as people write it: on Windows `\\?\C:\x` becomes `C:\x`. Elsewhere nothing changes.
pub fn plain_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    return windows::plain_drive_path(path);
    #[cfg(not(windows))]
    path
}

/// Whole-component prefix test, ASCII case-insensitive (macOS volumes are
/// usually case-insensitive, so `/volumes/share` names `/Volumes/share`).
fn path_has_prefix(path: &Path, prefix: &Path) -> bool {
    let mut path = path.components();
    for want in prefix.components() {
        match path.next() {
            Some(have)
                if have
                    .as_os_str()
                    .as_encoded_bytes()
                    .eq_ignore_ascii_case(want.as_os_str().as_encoded_bytes()) => {}
            _ => return false,
        }
    }
    true
}

#[cfg(target_os = "macos")]
fn mount_table() -> Vec<MountIdentity> {
    // SAFETY: a null buffer asks only for the number of mounted file systems.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return Vec::new();
    }
    // Room for mounts added between the two calls.
    let capacity = count as usize + 16;
    let mut buf: Vec<libc::statfs> = Vec::with_capacity(capacity);
    let bytes = (capacity * std::mem::size_of::<libc::statfs>()).min(libc::c_int::MAX as usize);
    // SAFETY: `buf` has room for `capacity` entries and `bytes` does not exceed it;
    // MNT_NOWAIT returns cached information without contacting any server.
    let got = unsafe { libc::getfsstat(buf.as_mut_ptr(), bytes as libc::c_int, libc::MNT_NOWAIT) };
    if got <= 0 {
        return Vec::new();
    }
    // SAFETY: the kernel initialized the first `got` entries (`got <= capacity`).
    unsafe { buf.set_len((got as usize).min(capacity)) };
    buf.iter().map(mount_identity_from_statfs).collect()
}

#[cfg(windows)]
#[path = "mount_windows.rs"]
mod windows;
#[cfg(windows)]
use windows::{mount_table, probe_mount_os};

#[cfg(not(any(target_os = "macos", windows)))]
fn mount_table() -> Vec<MountIdentity> {
    Vec::new()
}

/// Test-only: extra (fake) network mounts seen by [`known_network_mount`] on
/// the current test thread. Not compiled into the product.
#[cfg(test)]
pub(crate) mod test_network_mounts {
    use super::{MountIdentity, MountKind, NetworkProtocol};
    use std::cell::RefCell;
    use std::path::Path;

    thread_local! {
        static FAKE: RefCell<Vec<MountIdentity>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn current() -> Vec<MountIdentity> {
        FAKE.with(|f| f.borrow().clone())
    }

    /// Treats `point` as an SMB mount until the guard is dropped.
    pub(crate) fn fake_smb(point: &Path) -> Guard {
        FAKE.with(|f| {
            f.borrow_mut().push(MountIdentity::new(
                MountKind::Network(NetworkProtocol::Smb),
                "smbfs",
                point.to_path_buf(),
                "//nas.example/share",
                [4242, 4343],
                0,
            ));
        });
        Guard
    }

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            FAKE.with(|f| f.borrow_mut().clear());
        }
    }
}

#[cfg(target_os = "macos")]
fn probe_mount_os(path: &Path) -> io::Result<MountIdentity> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in path"))?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `stat` points to valid writable storage.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `statfs` returned 0, so `stat` is fully initialized by the kernel.
    let stat = unsafe { stat.assume_init() };
    Ok(mount_identity_from_statfs(&stat))
}

#[cfg(target_os = "macos")]
fn mount_identity_from_statfs(stat: &libc::statfs) -> MountIdentity {
    let fs_type = c_buf_to_string(&stat.f_fstypename);
    let mnt_on = c_buf_to_string(&stat.f_mntonname);
    let mnt_from = c_buf_to_string(&stat.f_mntfromname);
    let flags = stat.f_flags;
    let is_local_flag = (flags & (libc::MNT_LOCAL as u32)) != 0;
    let kind = classify_fs_type(&fs_type, Some(is_local_flag));

    const {
        assert!(std::mem::size_of::<libc::fsid_t>() == std::mem::size_of::<[i32; 2]>());
    }
    // SAFETY: macOS `fsid_t` is `struct fsid { int32_t val[2]; }` (8 bytes, no padding),
    // initialized by `statfs`/`fstatfs`, and verified above to match `[i32; 2]` in size.
    let fsid = unsafe {
        std::ptr::read_unaligned((&stat.f_fsid as *const libc::fsid_t).cast::<[i32; 2]>())
    };

    MountIdentity::new(kind, fs_type, PathBuf::from(mnt_on), mnt_from, fsid, flags)
}

#[cfg(target_os = "macos")]
fn c_buf_to_string(buf: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn probe_mount_os(path: &Path) -> io::Result<MountIdentity> {
    // Provisional stub (Linux is deferred):
    // verifies path reachability and fails closed as Unknown (never silently Local).
    let _ = std::fs::symlink_metadata(path)?;
    Ok(MountIdentity::unknown())
}

#[cfg(test)]
mod nas_freeze_tests {
    use super::*;

    /// Every storage entry point refuses a path under a (fake) known network
    /// mount without touching it: the directory below is unreadable (0o000)
    /// and its files would be created by any write, so a refusal that is not
    /// `Unsupported`/`NetworkLocation`, or any change on disk, fails the test.
    #[cfg(unix)]
    #[test]
    fn storage_entry_points_refuse_known_network_paths_before_io() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "momiji-nas-freeze-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let share = base.join("share");
        std::fs::create_dir_all(&share).unwrap();
        let doc = share.join("doc.txt");
        std::fs::write(&doc, b"original\n").unwrap();
        let local = base.join("local");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("a.txt"), b"a\n").unwrap();
        let guard = test_network_mounts::fake_smb(&share);
        assert!(known_network_mount(&doc).is_some());
        assert!(known_network_mount(&local.join("a.txt")).is_none());
        // Make the share unreadable: an attempted open/stat/read below would
        // fail with PermissionDenied instead of the network refusal.
        std::fs::set_permissions(&share, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unsupported = |e: &io::Error| e.kind() == io::ErrorKind::Unsupported;

        let e = crate::sha256::sha256_file_streaming(&doc).unwrap_err();
        assert!(unsupported(&e), "{e:?}");
        let e = crate::FileFingerprint::capture(&doc, 1 << 20).unwrap_err();
        assert!(unsupported(&e), "{e:?}");
        assert!(matches!(
            crate::LoadedFile::open(&doc, None),
            Err(crate::FileError::Conflict(crate::Conflict::NetworkLocation))
        ));
        assert!(matches!(
            crate::save_as_new(share.join("new.txt"), b"x"),
            Err(crate::SaveError::Conflict(crate::Conflict::NetworkLocation))
        ));
        assert!(matches!(
            crate::large_file::LargeFileView::open(
                &doc,
                None,
                true,
                crate::large_file::LargeFileLimits::default()
            ),
            Err(crate::large_file::LargeFileError::Io(ref e)) if unsupported(e)
        ));
        assert!(matches!(
            crate::read_safe_relative_asset(&share, "img.png", 1024),
            Err(crate::SafeReadError::Io(ref e)) if unsupported(e)
        ));
        assert!(matches!(
            crate::sync::validate_sync_root(&share, &[], &[]),
            Err(crate::sync::SyncRootError::Io(_))
        ));
        assert!(matches!(
            crate::sync::resolve_document_path(&doc),
            Err(crate::sync::SyncRootError::Io(_))
        ));
        let e = crate::sync::scan_conflict_candidates(&share, "doc.txt", 8).unwrap_err();
        assert!(unsupported(&e), "{e:?}");
        assert!(matches!(
            crate::outline_meta::load_outline_sidecar(&doc),
            crate::outline_meta::OutlineSidecarLoadResult::Refused(_)
        ));

        // A share mounted below a local root (review cycle 1, H-2): the local
        // root is usable, the share below it is reported and refused.
        let below = network_mount_points_under(&base);
        assert_eq!(below, vec![share.clone()]);
        assert!(is_under_any(&doc, &below));
        assert!(!is_under_any(&local.join("a.txt"), &below));
        assert!(network_mount_points_under(&share).is_empty());
        assert!(matches!(
            crate::read_safe_relative_asset(&base, "share/doc.txt", 1024),
            Err(crate::SafeReadError::Io(ref e)) if unsupported(e)
        ));
        assert_eq!(
            crate::read_safe_relative_asset(&base, "local/a.txt", 1024).unwrap(),
            b"a\n"
        );

        // Folder compare of the local base (review cycle 2, R-1): the share
        // entry is listed as excluded ("network location") and not entered.
        let other = PathBuf::from(format!("{}-other", base.display()));
        std::fs::create_dir_all(other.join("share")).unwrap();
        let result = crate::folder_compare::compare_folders(
            &base,
            &other,
            &crate::folder_compare::FolderCompareConfig::default(),
            &std::sync::atomic::AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        let share_entry = result
            .entries
            .iter()
            .find(|e| e.relative_path == "share")
            .expect("share entry listed");
        assert_eq!(
            share_entry.status,
            crate::folder_compare::FolderEntryStatus::Excluded
        );
        assert_eq!(
            share_entry.detail.as_deref(),
            Some("network location (not supported)")
        );
        assert!(
            !result
                .entries
                .iter()
                .any(|e| e.relative_path.starts_with("share/"))
        );
        std::fs::remove_dir_all(&other).unwrap();

        drop(guard);
        std::fs::set_permissions(&share, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(std::fs::read(&doc).unwrap(), b"original\n");
        let names: Vec<_> = std::fs::read_dir(&share)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("doc.txt")]);
        // A local path is unaffected.
        assert!(crate::sha256::sha256_file_streaming(&local.join("a.txt")).is_ok());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn prefix_is_by_component_and_ascii_case_insensitive() {
        let m = Path::new("/Volumes/share");
        assert!(path_has_prefix(Path::new("/Volumes/share/a.txt"), m));
        assert!(path_has_prefix(Path::new("/volumes/SHARE/a.txt"), m));
        assert!(path_has_prefix(Path::new("/Volumes/share"), m));
        assert!(!path_has_prefix(Path::new("/Volumes/shared/a.txt"), m));
        assert!(!path_has_prefix(Path::new("/Users/a.txt"), m));
    }

    #[test]
    fn lexical_absolute_resolves_dots_without_touching_the_path() {
        #[cfg(unix)]
        assert_eq!(
            lexical_absolute(Path::new("/Users/x/../../Volumes/./share/f")).unwrap(),
            PathBuf::from("/Volumes/share/f")
        );
        #[cfg(windows)]
        assert_eq!(
            lexical_absolute(Path::new(r"\\?\Q:\Users\x\..\..\Volumes\.\share\f")).unwrap(),
            PathBuf::from(r"Q:\Volumes\share\f")
        );
        let rel = lexical_absolute(Path::new("a/b")).unwrap();
        assert!(rel.is_absolute() && rel.ends_with("a/b"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn local_paths_are_not_network_and_the_table_is_readable() {
        assert!(!mount_table().is_empty());
        assert!(known_network_mount(Path::new("/")).is_none());
        assert!(known_network_mount(&std::env::temp_dir().join("x")).is_none());
        // A path that does not exist is still classified without I/O on it.
        assert!(known_network_mount(Path::new("/nonexistent-momiji/x")).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_all_credential_forms_query_and_fragment_without_conflating_shares() {
        // Synthetic credentials only.
        assert_eq!(
            sanitize_mount_source("smb://alice:synth_pw_1@nas-a.example/share/docs?token=tok1#sec"),
            "smb://nas-a.example/share/docs"
        );
        assert_eq!(
            sanitize_mount_source("https://bob:synth_pw_2@dav.example/remote.php/dav?sig=abc#frag"),
            "https://dav.example/remote.php/dav"
        );
        assert_eq!(
            sanitize_mount_source("//carol:synth_pw_3@server-a.example/team"),
            "//server-a.example/team"
        );
        assert_eq!(
            sanitize_mount_source("//carol@server-a.example/team"),
            "//server-a.example/team"
        );
        assert_eq!(
            sanitize_mount_source("\\\\dave:synth_pw_4@server-b.example\\docs"),
            "\\\\server-b.example\\docs"
        );
        assert_eq!(
            sanitize_mount_source("eve:synth_pw_5@nfs.example:/exports/work"),
            "nfs.example:/exports/work"
        );
        // Different shares stay distinct after sanitization.
        assert_ne!(
            sanitize_mount_source("//u1:p1@nas-a.example/share1"),
            sanitize_mount_source("//u1:p1@nas-a.example/share2")
        );
        assert_ne!(
            sanitize_mount_source("//u1:p1@nas-a.example/share1"),
            sanitize_mount_source("//u1:p1@nas-b.example/share1")
        );
        // Debug output of MountIdentity never contains stripped secrets.
        let id = MountIdentity::new(
            MountKind::Network(NetworkProtocol::Smb),
            "smbfs",
            PathBuf::from("/mnt/share"),
            "//alice:SYNTH_SECRET_999@nas.example/share?apikey=SYNTH_KEY_888#SYNTH_FRAG_777",
            [1, 2],
            0,
        );
        let dbg = format!("{id:?}");
        assert!(!dbg.contains("SYNTH_SECRET_999"));
        assert!(!dbg.contains("SYNTH_KEY_888"));
        assert!(!dbg.contains("SYNTH_FRAG_777"));
        assert!(!dbg.contains("alice"));
    }

    #[test]
    fn classify_fs_type_never_guesses_local_when_unknown() {
        assert_eq!(
            classify_fs_type("smbfs", Some(false)),
            MountKind::Network(NetworkProtocol::Smb)
        );
        assert_eq!(
            classify_fs_type("nfs", Some(false)),
            MountKind::Network(NetworkProtocol::Nfs)
        );
        assert_eq!(
            classify_fs_type("webdav", Some(false)),
            MountKind::Network(NetworkProtocol::WebDav)
        );
        assert_eq!(
            classify_fs_type("smbfs", Some(true)),
            MountKind::Network(NetworkProtocol::Smb)
        );
        assert_eq!(classify_fs_type("", Some(true)), MountKind::Unknown);
        assert_eq!(classify_fs_type("apfs", None), MountKind::Unknown);
        assert_eq!(classify_fs_type("apfs", Some(true)), MountKind::Local);
    }

    #[test]
    fn compare_unknown_always_fails_closed_and_detects_disappear_and_replace() {
        let unknown = MountIdentity::unknown();
        let local = MountIdentity::new(
            MountKind::Local,
            "apfs",
            PathBuf::from("/"),
            "/dev/disk3s1",
            [1, 2],
            0x1000,
        );
        let smb_a = MountIdentity::new(
            MountKind::Network(NetworkProtocol::Smb),
            "smbfs",
            PathBuf::from("/mnt/share"),
            "//nas-a/team",
            [10, 20],
            0,
        );
        let smb_b = MountIdentity::new(
            MountKind::Network(NetworkProtocol::Smb),
            "smbfs",
            PathBuf::from("/mnt/share"),
            "//nas-b/other",
            [10, 21],
            0,
        );

        // B-P8-3-01: Unknown MUST NEVER compare as Unchanged.
        assert_eq!(
            unknown.compare_with(&unknown),
            MountChangeReason::UnknownUnverified
        );
        assert_eq!(
            unknown.compare_with(&local),
            MountChangeReason::UnknownUnverified
        );
        assert_eq!(
            unknown.compare_with(&smb_a),
            MountChangeReason::UnknownUnverified
        );
        assert_eq!(
            local.compare_with(&unknown),
            MountChangeReason::UnknownUnverified
        );
        assert_eq!(
            smb_a.compare_with(&unknown),
            MountChangeReason::UnknownUnverified
        );

        assert_eq!(
            smb_a.compare_with(&local),
            MountChangeReason::MountDisappeared
        );
        assert_eq!(smb_a.compare_with(&smb_b), MountChangeReason::ShareReplaced);
        assert_eq!(smb_a.compare_with(&smb_a), MountChangeReason::Unchanged);
        assert_eq!(local.compare_with(&local), MountChangeReason::Unchanged);
    }

    #[test]
    fn network_uncertainty_errors_are_detected() {
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::Interrupted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::NotConnected,
            io::ErrorKind::BrokenPipe,
        ] {
            assert!(is_network_uncertainty_error(&io::Error::new(kind, "net")));
        }
        #[cfg(unix)]
        for code in [
            libc::EIO,
            libc::EINTR,
            libc::ETIMEDOUT,
            libc::ESTALE,
            libc::ENOTCONN,
            libc::EHOSTDOWN,
            libc::EHOSTUNREACH,
        ] {
            assert!(is_network_uncertainty_error(&io::Error::from_raw_os_error(
                code
            )));
        }
    }
}
