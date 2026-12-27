// SPDX-License-Identifier: Apache-2.0

//! Phase 9: which volume a path is on, for Windows.
//!
//! A path is a network location when it is a UNC path or its drive letter leads to one. This is
//! decided from the path and the drive table of this session, before anything on the path is
//! touched, so no server is contacted.

use super::{MountIdentity, MountKind, NetworkProtocol};
use std::{
    io,
    os::windows::ffi::OsStrExt,
    path::{Component, Path, PathBuf, Prefix},
};
use windows_sys::Win32::{Storage::FileSystem as fs, System::WindowsProgramming as wp};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn text(units: &[u16]) -> String {
    let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn network(protocol: NetworkProtocol, point: PathBuf, source: &str) -> MountIdentity {
    MountIdentity::new(
        MountKind::Network(protocol),
        "network",
        point,
        source,
        [0, 0],
        0,
    )
}

/// What a drive letter stands for in this session (`\Device\HarddiskVolume3`, `\??\C:\folder`
/// for `subst`, `\Device\Mup\…` for a connected share). Asks only the local object manager.
fn dos_device(letter: u8) -> Option<String> {
    let name = wide(&format!("{}:", char::from(letter)));
    let mut out = [0u16; 1024];
    // SAFETY: NUL-terminated name and a writable buffer of the passed length.
    let n = unsafe { fs::QueryDosDeviceW(name.as_ptr(), out.as_mut_ptr(), out.len() as u32) };
    (n != 0).then(|| text(&out))
}

/// Whether the drive letter leads to a network location, through `subst` too.
fn drive_is_network(letter: u8) -> bool {
    let mut letter = letter;
    for _ in 0..8 {
        let root = wide(&format!("{}:\\", char::from(letter)));
        // SAFETY: NUL-terminated root path.
        if unsafe { fs::GetDriveTypeW(root.as_ptr()) } == wp::DRIVE_REMOTE {
            return true;
        }
        let Some(target) = dos_device(letter) else {
            return false;
        };
        let lower = target.to_ascii_lowercase();
        if lower.starts_with(r"\??\unc\")
            || lower.starts_with(r"\device\mup")
            || lower.starts_with(r"\device\lanmanredirector")
            || lower.starts_with(r"\device\webdavredirector")
        {
            return true;
        }
        match lower.strip_prefix(r"\??\").map(str::as_bytes) {
            Some([next, b':', ..]) if next.is_ascii_alphabetic() => letter = *next,
            _ => return false,
        }
    }
    // A loop of substitutions leads nowhere that can be trusted.
    true
}

/// The network location a path names by itself, without any look at the system's drives.
pub(super) fn unc_location(path: &Path) -> Option<MountIdentity> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => Some(network(
            NetworkProtocol::Smb,
            PathBuf::from(prefix.as_os_str()),
            &prefix.as_os_str().to_string_lossy().replace('?', ""),
        )),
        _ => None,
    }
}

fn drive_letter(path: &Path) -> Option<u8> {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        },
        _ => None,
    }
}

/// `\\?\C:\x` as `C:\x`, so that one place has one spelling in lexical comparisons.
pub(super) fn plain_drive_path(path: PathBuf) -> PathBuf {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path;
    };
    let Prefix::VerbatimDisk(letter) = prefix.kind() else {
        return path;
    };
    let mut out = PathBuf::from(format!("{}:\\", char::from(letter)));
    out.extend(components.filter(|c| !matches!(c, Component::RootDir)));
    out
}

/// The network drives of this session.
pub(super) fn mount_table() -> Vec<MountIdentity> {
    // SAFETY: no preconditions.
    let drives = unsafe { fs::GetLogicalDrives() };
    (0..26u8)
        .filter(|bit| drives & (1 << bit) != 0)
        .map(|bit| b'A' + bit)
        .filter(|letter| drive_is_network(*letter))
        .map(|letter| {
            let root = format!("{}:\\", char::from(letter));
            network(NetworkProtocol::Other, PathBuf::from(&root), &root)
        })
        .collect()
}

pub(super) fn probe_mount_os(path: &Path) -> io::Result<MountIdentity> {
    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"));
    }
    let path = std::path::absolute(path)?;
    if let Some(found) = unc_location(&path) {
        return Ok(found);
    }
    let Some(letter) = drive_letter(&path) else {
        return Ok(MountIdentity::unknown());
    };
    let root = format!("{}:\\", char::from(letter));
    if drive_is_network(letter) {
        return Ok(network(NetworkProtocol::Other, PathBuf::from(&root), &root));
    }
    // A missing path is an error and never "the drive it would be on".
    let _ = crate::os_meta::symlink_metadata(&path)?;
    let root_wide = wide(&root);
    let (mut serial, mut longest, mut flags) = (0u32, 0u32, 0u32);
    let mut fs_name = [0u16; 64];
    // SAFETY: NUL-terminated root; every out pointer is writable for the passed length.
    let ok = unsafe {
        fs::GetVolumeInformationW(
            root_wide.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            &mut longest,
            &mut flags,
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut guid = [0u16; 64];
    // SAFETY: as above. This fails for a `subst` drive, which then has its target as source.
    let named = unsafe {
        fs::GetVolumeNameForVolumeMountPointW(
            root_wide.as_ptr(),
            guid.as_mut_ptr(),
            guid.len() as u32,
        )
    } != 0;
    let source = if named {
        text(&guid)
    } else {
        dos_device(letter).unwrap_or_default()
    };
    Ok(MountIdentity::new(
        MountKind::Local,
        text(&fs_name),
        PathBuf::from(root),
        // `?` would be taken for the start of a URL query.
        source.replace(r"\\?\", "").replace(r"\??\", ""),
        [serial as i32, 0],
        flags,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unc_paths_are_network_locations_without_a_look_at_the_disk() {
        for path in [
            r"\\server.invalid\share\a.txt",
            r"\\?\UNC\server.invalid\share\a.txt",
            r"//server.invalid/share/a.txt",
        ] {
            assert!(
                crate::mount::known_network_mount(Path::new(path)).is_some(),
                "{path}"
            );
            assert!(probe_mount_os(Path::new(path)).unwrap().is_network());
        }
        assert!(crate::mount::known_network_mount(&std::env::temp_dir()).is_none());
    }

    #[test]
    fn the_local_volume_has_a_stable_verified_identity() {
        let dir = std::env::temp_dir();
        let first = probe_mount_os(&dir).unwrap();
        assert!(first.is_local() && first.is_verified(), "{first:?}");
        assert!(
            !first
                .compare_with(&probe_mount_os(&dir).unwrap())
                .is_changed()
        );
        let long = PathBuf::from(format!(r"\\?\{}", dir.display()));
        assert_eq!(first, probe_mount_os(&long).unwrap());
        assert!(probe_mount_os(&dir.join("momiji-missing")).is_err());
    }
}
