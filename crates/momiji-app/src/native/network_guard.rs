//! Phase 8-6-NAS-FREEZE: the app-level refusal of network locations.
//!
//! Momiji supports documents on local disks only. Every entry point that
//! starts file I/O on a user-chosen path (open, save, large-file view,
//! compare, file tree, sync roots, Markdown assets and export, recovery)
//! asks [`is_known_network_path`] first. The check never touches the path:
//! it matches the path lexically against the kernel's cached mount table
//! (`getfsstat(MNT_NOWAIT)`, no server round trip), so an unresponsive share
//! cannot block it.
//!
//! Limits (documented in the NAS-freeze verification): a path that reaches
//! a share through a symlink or a firmlink is not recognized here (the
//! storage layer still refuses it once the open has identified the volume,
//! but that open may already wait on the share); the OS file dialogs and
//! Finder can access shares on their own; a share mounted after the check
//! is seen on the next check.

use std::path::Path;

/// True when `path` is under a mounted network file system (SMB, NFS, AFP,
/// WebDAV, ...). Unknown or unmatched paths are treated as local.
pub(crate) fn is_known_network_path(path: &Path) -> bool {
    #[cfg(feature = "gui-test")]
    if TEST_NETWORK_PREFIX
        .lock()
        .ok()
        .and_then(|p| p.clone())
        .is_some_and(|prefix| path.starts_with(prefix))
    {
        return true;
    }
    momiji_storage::known_network_mount(path).is_some()
}

/// gui-test only (Phase 8-8-3 harness): a local folder treated as a network mount, so the
/// refusal paths can be exercised without a real share.
#[cfg(feature = "gui-test")]
pub(crate) static TEST_NETWORK_PREFIX: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_paths_are_not_network() {
        assert!(!is_known_network_path(Path::new("/")));
        assert!(!is_known_network_path(&std::env::temp_dir()));
        assert!(!is_known_network_path(Path::new("relative/doc.txt")));
    }
}
