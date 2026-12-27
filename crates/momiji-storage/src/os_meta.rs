// SPDX-License-Identifier: Apache-2.0

//! Phase 9: one name for "the metadata of an object, with its identity".
//!
//! On Unix this is exactly [`std::fs::Metadata`]. On Windows the standard metadata has no stable
//! accessor for the volume serial, the file ID, the link count or the change time, and those are
//! what the save and comparison checks depend on. There [`OsMetadata`] is read from an open
//! handle and offers the same method names, so the checks themselves are written once.

#[cfg(unix)]
use std::{fs::File, io, path::Path};

#[cfg(unix)]
pub use std::fs::Metadata as OsMetadata;

#[cfg(unix)]
pub fn file_metadata(file: &File) -> io::Result<OsMetadata> {
    file.metadata()
}

/// Metadata of the object at `path` itself (a link is not followed).
#[cfg(unix)]
pub fn symlink_metadata(path: &Path) -> io::Result<OsMetadata> {
    std::fs::symlink_metadata(path)
}

/// Metadata of the object `path` leads to.
#[cfg(unix)]
pub fn metadata(path: &Path) -> io::Result<OsMetadata> {
    std::fs::metadata(path)
}

#[cfg(windows)]
pub use win::{OsMetadata, file_metadata, metadata, symlink_metadata};

#[cfg(windows)]
pub(crate) mod win {
    use std::{
        fs::{File, OpenOptions},
        io, mem,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        path::Path,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED},
        Storage::FileSystem as fs,
    };

    /// `IO_REPARSE_TAG_*` bit of a tag that stands for another name (symbolic link, junction,
    /// volume mount folder). Tags without it (cloud placeholders, deduplicated or compressed
    /// files) are the object itself.
    const NAME_SURROGATE: u32 = 0x2000_0000;

    const S_IFREG: u32 = 0o100_000;
    const S_IFDIR: u32 = 0o040_000;
    const S_IFLNK: u32 = 0o120_000;

    /// The attribute bits that describe the file and are not changed by ordinary reading,
    /// backup or indexing (the archive bit is).
    const LASTING_ATTRIBUTES: u32 =
        fs::FILE_ATTRIBUTE_HIDDEN | fs::FILE_ATTRIBUTE_SYSTEM | fs::FILE_ATTRIBUTE_ENCRYPTED;

    #[derive(Clone, Debug)]
    pub struct OsMetadata {
        volume: u64,
        file_id: u64,
        links: u64,
        size: u64,
        attributes: u32,
        surrogate: bool,
        directory: bool,
        pub(crate) created: i64,
        pub(crate) written: i64,
        pub(crate) changed: i64,
    }

    /// 100 ns intervals between 1601-01-01 and 1970-01-01.
    const EPOCH_TICKS: i64 = 116_444_736_000_000_000;

    fn unix_time(ticks: i64) -> (i64, i64) {
        let since = ticks.saturating_sub(EPOCH_TICKS);
        (
            since.div_euclid(10_000_000),
            since.rem_euclid(10_000_000) * 100,
        )
    }

    impl OsMetadata {
        pub fn dev(&self) -> u64 {
            self.volume
        }
        pub fn ino(&self) -> u64 {
            self.file_id
        }
        pub fn nlink(&self) -> u64 {
            self.links
        }
        /// Unix-style type and permission bits. The read-only attribute is the only permission
        /// Windows keeps outside the access control list.
        pub fn mode(&self) -> u32 {
            let kind = if self.surrogate {
                S_IFLNK
            } else if self.directory {
                S_IFDIR | 0o111
            } else {
                S_IFREG
            };
            kind | if self.readonly() { 0o444 } else { 0o644 }
        }
        pub fn readonly(&self) -> bool {
            self.attributes & fs::FILE_ATTRIBUTE_READONLY != 0
        }
        /// Windows has no numeric owner. The lasting attributes take this place, so every check
        /// that compares "mode, owner and group" also sees a changed attribute.
        pub fn uid(&self) -> u32 {
            self.attributes & LASTING_ATTRIBUTES
        }
        pub fn gid(&self) -> u32 {
            0
        }
        pub(crate) fn attributes(&self) -> u32 {
            self.attributes
        }
        // A size is never zero-tested through this type.
        #[allow(clippy::len_without_is_empty)]
        pub fn len(&self) -> u64 {
            self.size
        }
        pub fn is_file(&self) -> bool {
            !self.directory && !self.surrogate
        }
        pub fn is_dir(&self) -> bool {
            self.directory && !self.surrogate
        }
        pub fn is_symlink(&self) -> bool {
            self.surrogate
        }
        pub fn file_type(&self) -> &Self {
            self
        }
        pub fn mtime(&self) -> i64 {
            unix_time(self.written).0
        }
        pub fn mtime_nsec(&self) -> i64 {
            unix_time(self.written).1
        }
        pub fn ctime(&self) -> i64 {
            unix_time(self.changed).0
        }
        pub fn ctime_nsec(&self) -> i64 {
            unix_time(self.changed).1
        }
        pub fn modified(&self) -> io::Result<SystemTime> {
            let (seconds, nanos) = unix_time(self.written);
            let base = if seconds >= 0 {
                UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))
            } else {
                UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))
            };
            base.and_then(|at| at.checked_add(Duration::from_nanos(nanos as u64)))
                .ok_or_else(|| io::Error::other("file time out of range"))
        }
    }

    pub(crate) fn query<T>(file: &File, class: fs::FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
        let mut out = mem::MaybeUninit::<T>::zeroed();
        // SAFETY: the handle is open, and `out` is writable storage of exactly the passed size.
        // Every caller pairs `class` with the plain-data structure Windows defines for it.
        let ok = unsafe {
            fs::GetFileInformationByHandleEx(
                file.as_raw_handle(),
                class,
                out.as_mut_ptr().cast(),
                mem::size_of::<T>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded; the structures are plain data valid for any bit pattern.
        Ok(unsafe { out.assume_init() })
    }

    /// Volume serial and file ID. NTFS IDs fit 64 bits; the 128-bit IDs of ReFS are folded.
    fn identity(file: &File) -> io::Result<(u64, u64)> {
        match query::<fs::FILE_ID_INFO>(file, fs::FileIdInfo) {
            Ok(info) => {
                let id = u128::from_le_bytes(info.FileId.Identifier);
                let (low, high) = (id as u64, (id >> 64) as u64);
                Ok((
                    info.VolumeSerialNumber,
                    low ^ high.wrapping_mul(0x9E37_79B9_7F4A_7C15),
                ))
            }
            Err(error)
                if matches!(
                    error.raw_os_error().map(|code| code as u32),
                    Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION)
                ) =>
            {
                // FAT and exFAT have no 128-bit IDs.
                let mut info = mem::MaybeUninit::<fs::BY_HANDLE_FILE_INFORMATION>::zeroed();
                // SAFETY: open handle and writable storage of the documented type.
                let ok = unsafe {
                    fs::GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr())
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: the call succeeded.
                let info = unsafe { info.assume_init() };
                Ok((
                    u64::from(info.dwVolumeSerialNumber),
                    u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
                ))
            }
            Err(error) => Err(error),
        }
    }

    pub fn file_metadata(file: &File) -> io::Result<OsMetadata> {
        let basic: fs::FILE_BASIC_INFO = query(file, fs::FileBasicInfo)?;
        let standard: fs::FILE_STANDARD_INFO = query(file, fs::FileStandardInfo)?;
        let surrogate = basic.FileAttributes & fs::FILE_ATTRIBUTE_REPARSE_POINT != 0
            && query::<fs::FILE_ATTRIBUTE_TAG_INFO>(file, fs::FileAttributeTagInfo)?.ReparseTag
                & NAME_SURROGATE
                != 0;
        let (volume, file_id) = identity(file)?;
        Ok(OsMetadata {
            volume,
            file_id,
            links: u64::from(standard.NumberOfLinks),
            size: standard.EndOfFile.max(0) as u64,
            attributes: basic.FileAttributes,
            surrogate,
            directory: basic.FileAttributes & fs::FILE_ATTRIBUTE_DIRECTORY != 0,
            created: basic.CreationTime,
            written: basic.LastWriteTime,
            changed: basic.ChangeTime,
        })
    }

    /// Opens for attributes only: takes no part in sharing, so it neither fails because another
    /// program has the file open nor gets in that program's way.
    fn open_attributes(path: &Path, follow: bool) -> io::Result<File> {
        let link = if follow {
            0
        } else {
            fs::FILE_FLAG_OPEN_REPARSE_POINT
        };
        OpenOptions::new()
            .access_mode(fs::FILE_READ_ATTRIBUTES)
            .share_mode(fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE)
            .custom_flags(fs::FILE_FLAG_BACKUP_SEMANTICS | link)
            .open(path)
    }

    pub fn symlink_metadata(path: &Path) -> io::Result<OsMetadata> {
        file_metadata(&open_attributes(path, false)?)
    }

    pub fn metadata(path: &Path) -> io::Result<OsMetadata> {
        file_metadata(&open_attributes(path, true)?)
    }
}
