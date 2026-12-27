// SPDX-License-Identifier: Apache-2.0

//! Files this machine offers. Only files the user named are offered, and only while they are
//! the same file with the same content stamp.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use momiji_storage::os_meta::{OsMetadata, file_metadata, symlink_metadata};

use crate::limits::MAX_FILE_BYTES;
use crate::state::{FileId, LocalFile, RejectReason, TransferError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Stamp {
    size: u64,
    modified: Option<SystemTime>,
    identity: (u64, u64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(meta: &OsMetadata) -> Self {
        #[cfg(unix)]
        let (identity, changed) = {
            use std::os::unix::fs::MetadataExt;
            ((meta.dev(), meta.ino()), (meta.ctime(), meta.ctime_nsec()))
        };
        #[cfg(windows)]
        let (identity, changed) = ((meta.dev(), meta.ino()), (meta.ctime(), meta.ctime_nsec()));
        Self {
            size: meta.len(),
            modified: meta.modified().ok(),
            identity,
            changed,
        }
    }

    /// The change time also moves when the file is only renamed or its attributes change (Finder
    /// tags), so it is compared during one transfer and not since the file was offered.
    fn same_content(&self, other: &Self) -> bool {
        // exFAT has no lasting number for an empty file, and there is nothing in it to confuse.
        (self.size, self.modified) == (other.size, other.modified)
            && (self.size == 0 || self.identity == other.identity)
    }
}

/// Reading it would fetch it from a cloud first.
#[cfg(windows)]
fn online_only(attributes: u32) -> bool {
    use windows_sys::Win32::Storage::FileSystem as fs;
    let online = fs::FILE_ATTRIBUTE_OFFLINE
        | fs::FILE_ATTRIBUTE_RECALL_ON_OPEN
        | fs::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    attributes & online != 0
}

#[derive(Clone, Debug)]
pub(crate) struct Offered {
    pub id: FileId,
    pub order: u64,
    pub name: String,
    path: PathBuf,
    stamp: Stamp,
}

impl Offered {
    /// Examines a file the user named. Disk work; not for the GUI thread. Whether the path leads
    /// to a network volume is the caller's check: it knows the mounts of the system.
    pub fn examine(path: &Path) -> Result<Self, RejectReason> {
        let meta = symlink_metadata(path).map_err(|_| RejectReason::Unreadable)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(RejectReason::Unreadable)?;
        if meta.file_type().is_symlink() {
            return Err(RejectReason::Link);
        }
        if meta.is_dir() {
            return Err(RejectReason::Folder);
        }
        if !meta.is_file() {
            return Err(RejectReason::Special);
        }
        #[cfg(target_os = "macos")]
        let hidden = {
            const UF_HIDDEN: u32 = 0x8000;
            std::os::macos::fs::MetadataExt::st_flags(&meta) & UF_HIDDEN != 0
        };
        #[cfg(windows)]
        let hidden = {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem as fs;
            let attributes = std::fs::symlink_metadata(path)
                .map_err(|_| RejectReason::Unreadable)?
                .file_attributes();
            // `name:stream` is a part of a file, not a file.
            if name.contains(':') {
                return Err(RejectReason::Special);
            }
            if online_only(attributes) {
                return Err(RejectReason::OnlineOnly);
            }
            attributes & (fs::FILE_ATTRIBUTE_HIDDEN | fs::FILE_ATTRIBUTE_SYSTEM) != 0
        };
        #[cfg(not(any(target_os = "macos", windows)))]
        let hidden = false;
        if hidden || name.starts_with('.') {
            return Err(RejectReason::Hidden);
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(RejectReason::TooLarge);
        }
        let offered = Self {
            id: 0,
            order: 0,
            name: crate::name::safe_file_name(name),
            path: path.to_path_buf(),
            stamp: Stamp::of(&meta),
        };
        offered.open().map_err(|_| RejectReason::Unreadable)?;
        Ok(offered)
    }

    pub fn size(&self) -> u64 {
        self.stamp.size
    }

    pub fn same_file(&self, other: &Self) -> bool {
        self.path == other.path && self.stamp.same_content(&other.stamp)
    }

    pub fn same_path(&self, other: &Self) -> bool {
        self.path == other.path
    }

    pub fn view(&self) -> LocalFile {
        LocalFile {
            id: self.id,
            name: self.name.clone(),
            size: self.stamp.size,
            order: self.order,
        }
    }

    /// Opens the file without following a link, and only if it is still what was offered.
    pub fn open(&self) -> Result<OpenSource, TransferError> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // O_NONBLOCK: a pipe put in the file's place must not block the thread.
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem as fs;
            // A link or a folder in its place is opened itself, and refused below. Like a copy in Explorer, nobody may
            // write into the file meanwhile: Windows records such a change only when the writer
            // closes it, so it could not be seen here. Replacing or deleting the file works.
            options
                .custom_flags(fs::FILE_FLAG_OPEN_REPARSE_POINT | fs::FILE_FLAG_BACKUP_SEMANTICS)
                .share_mode(fs::FILE_SHARE_READ | fs::FILE_SHARE_DELETE);
        }
        let file = options.open(&self.path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => TransferError::SourceChanged,
            #[cfg(unix)]
            _ if e.raw_os_error() == Some(libc::ELOOP) => TransferError::SourceChanged,
            _ => TransferError::SourceUnreadable,
        })?;
        let meta = file_metadata(&file).map_err(|_| TransferError::SourceUnreadable)?;
        let stamp = Stamp::of(&meta);
        if !meta.is_file() || !stamp.same_content(&self.stamp) {
            return Err(TransferError::SourceChanged);
        }
        // Its content may have gone to the cloud after it was offered, with the same stamp.
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let now = file
                .metadata()
                .map_err(|_| TransferError::SourceUnreadable)?;
            if online_only(now.file_attributes()) {
                return Err(TransferError::SourceUnreadable);
            }
        }
        Ok(OpenSource { file, stamp })
    }
}

pub(crate) struct OpenSource {
    pub file: File,
    stamp: Stamp,
}

impl OpenSource {
    /// Whether the open file was left alone while it was read.
    pub fn unchanged(&self) -> bool {
        file_metadata(&self.file).is_ok_and(|meta| Stamp::of(&meta) == self.stamp)
    }
}
