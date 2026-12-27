// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)]

//! Phase 9-4: a file that arrives from another machine, on Windows (macOS: `received.rs`).
//!
//! The bytes go to a hidden temporary file in the folder the user chose. Nobody else can open it
//! while it is written, and its access control list names only the user, the system and the
//! administrators, whatever the folder would hand on. Only when the caller has checked the bytes
//! does [`ReceivedFile::publish`] give the file its name, with a rename that fails if the name
//! exists. There is no other way to a name: a volume without access control lists (FAT, exFAT) or
//! on a network is refused. A file that is not published is removed on drop, by its open handle.
//! What an earlier run left (it was ended by force) stays: a name does not prove who made a file.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::{
    fs::OpenOptionsExt,
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::{
    Foundation as f,
    Security::{self as sec, Authorization as auth},
    Storage::FileSystem as fs,
    System::Threading as th,
};

use crate::file::platform::{
    AccessList, UNTRUSTED_MOUNT_POINT, check_name, delete_open_file, flush_directory, is_remote,
    pin_directory, rename_open_file, wide,
};
use crate::os_meta::{file_metadata, symlink_metadata};

const PREFIX: &str = ".momiji-lan-";
const SUFFIX: &str = ".part";
/// Free space that stays on the volume after a file was received.
const FREE_MARGIN: u64 = 64 * 1024 * 1024;
const MAX_SAME_NAME: u32 = 999;
/// The file system keeps and enforces access control lists, and has named streams.
const NEEDED: u32 = FILE_PERSISTENT_ACLS | FILE_NAMED_STREAMS;
const FILE_PERSISTENT_ACLS: u32 = 0x8;
const FILE_NAMED_STREAMS: u32 = 0x4_0000;

/// Temporary files of this process that could not be removed and that nobody was told about yet.
#[cfg(not(test))]
static LEFT_BEHIND: AtomicUsize = AtomicUsize::new(0);
// Tests run side by side in one process; each looks at its own files.
#[cfg(test)]
thread_local! {
    static LEFT_BEHIND: AtomicUsize = const { AtomicUsize::new(0) };
}

/// How many temporary files could not be removed since the last call. They are not looked for
/// again: a name does not prove who made a file, so Momiji only ever removes a file it holds open.
pub fn take_left_behind() -> usize {
    #[cfg(not(test))]
    return LEFT_BEHIND.swap(0, Ordering::SeqCst);
    #[cfg(test)]
    LEFT_BEHIND.with(|n| n.swap(0, Ordering::SeqCst))
}

fn count_left_behind() {
    #[cfg(not(test))]
    LEFT_BEHIND.fetch_add(1, Ordering::SeqCst);
    #[cfg(test)]
    LEFT_BEHIND.with(|n| n.fetch_add(1, Ordering::SeqCst));
}

/// A received file that is not complete yet.
pub struct ReceivedFile {
    /// Holds the folder: while it lives, neither the folder nor one above it can be renamed,
    /// deleted or exchanged for a link.
    directory: File,
    path: PathBuf,
    /// Where the temporary file is.
    at: PathBuf,
    file: File,
    /// It has its name, or its removal was tried.
    published: bool,
}

fn last<T>() -> io::Result<T> {
    Err(io::Error::last_os_error())
}

fn not_safe<T>() -> io::Result<T> {
    Err(io::Error::from_raw_os_error(f::ERROR_NOT_SUPPORTED as i32))
}

/// Whether `error` says that the folder is no safe place for received files.
pub fn is_unsafe_folder(error: &io::Error) -> bool {
    error.raw_os_error() == Some(f::ERROR_NOT_SUPPORTED as i32)
}

/// Memory the system asks to be given back with `LocalFree`.
struct Local(*mut core::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a function that says so, and is freed once.
        unsafe { f::LocalFree(self.0) };
    }
}

/// The user this process runs as, in text form (`S-1-5-…`).
fn user_sid() -> io::Result<String> {
    let mut token = std::ptr::null_mut();
    // SAFETY: the pseudo handle is always valid and `token` is writable.
    if unsafe { th::OpenProcessToken(th::GetCurrentProcess(), sec::TOKEN_QUERY, &mut token) } == 0 {
        return last();
    }
    // SAFETY: a new handle, owned here.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // A SID has at most 68 bytes; u64 units give the alignment.
    let mut user = [0u64; 32];
    let mut needed = 0;
    // SAFETY: the buffer is writable for the passed size.
    let ok = unsafe {
        sec::GetTokenInformation(
            token.as_raw_handle(),
            sec::TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return last();
    }
    let mut text = std::ptr::null_mut();
    // SAFETY: the call above filled a `TOKEN_USER` whose SID lies in the same buffer.
    let ok = unsafe {
        let user = &*user.as_ptr().cast::<sec::TOKEN_USER>();
        auth::ConvertSidToStringSidW(user.User.Sid, &mut text)
    };
    if ok == 0 {
        return last();
    }
    let _text = Local(text.cast());
    // SAFETY: a NUL-terminated string.
    let units = unsafe {
        let length = (0..).take_while(|i| *text.add(*i) != 0).count();
        std::slice::from_raw_parts(text, length)
    };
    String::from_utf16(units).map_err(|_| io::ErrorKind::InvalidData.into())
}

/// Owned by the user; full access for the user, the system and the administrators; nothing is
/// inherited from the folder.
fn only_for_the_user() -> io::Result<Local> {
    let sid = user_sid()?;
    let text: Vec<u16> = format!("O:{sid}D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: NUL-terminated text; the descriptor is freed by `Local`.
    let ok = unsafe {
        auth::ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text.as_ptr(),
            auth::SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return last();
    }
    Ok(Local(descriptor))
}

/// Creates a file that only this handle can use. An existing one is an error.
fn create_alone(path: &Path, access: &Local) -> io::Result<File> {
    let name = wide(path)?;
    let access = sec::SECURITY_ATTRIBUTES {
        nLength: size_of::<sec::SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: access.0,
        bInheritHandle: 0,
    };
    // SAFETY: NUL-terminated name and a valid descriptor for the time of the call.
    let handle = unsafe {
        fs::CreateFileW(
            name.as_ptr(),
            fs::FILE_GENERIC_READ | fs::FILE_GENERIC_WRITE | fs::DELETE,
            0,
            &access,
            fs::CREATE_NEW,
            fs::FILE_ATTRIBUTE_HIDDEN | fs::FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == f::INVALID_HANDLE_VALUE {
        return last();
    }
    // SAFETY: a new handle, owned here.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Whether `path` is the open `file` now.
fn names_file(path: &Path, file: &File) -> bool {
    match (symlink_metadata(path), file_metadata(file)) {
        (Ok(there), Ok(own)) => {
            !there.is_symlink() && (there.dev(), there.ino()) == (own.dev(), own.ino())
        }
        _ => false,
    }
}

/// Windows does not follow a junction that an ordinary user made. The folder that was chosen is
/// not there any more then.
fn link_is_gone(error: io::Error) -> io::Error {
    if error.raw_os_error() == Some(UNTRUSTED_MOUNT_POINT as i32) {
        io::ErrorKind::NotFound.into()
    } else {
        error
    }
}

/// Opens the folder if it is on a local volume where a file can be published safely.
fn open_folder(folder: &Path) -> io::Result<(File, PathBuf)> {
    let network = |path: &Path| crate::known_network_mount(path).is_some();
    if network(folder) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let path = crate::mount::plain_path(folder.canonicalize().map_err(link_is_gone)?);
    if network(&path) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let directory = pin_directory(&path)?;
    if is_remote(&directory) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut flags = 0;
    // SAFETY: an open handle; only the flags are asked for.
    let ok = unsafe {
        fs::GetVolumeInformationByHandleW(
            directory.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return last();
    }
    if !says_safe(flags) {
        return not_safe();
    }
    Ok((directory, path))
}

/// What a volume does not say about itself counts as no.
fn says_safe(flags: u32) -> bool {
    flags & NEEDED == NEEDED
}

fn free_space(path: &Path) -> io::Result<u64> {
    let name = wide(path)?;
    let mut free = 0;
    // SAFETY: NUL-terminated path and a writable number; the others are not asked for.
    let ok = unsafe {
        fs::GetDiskFreeSpaceExW(
            name.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 { last() } else { Ok(free) }
}

/// Whether received files can be saved in `folder`. [`ReceivedFile::create`] checks it again.
pub fn check_folder(folder: &Path) -> io::Result<()> {
    open_folder(folder).map(drop)
}

/// For checks: whether only the user, the system and the administrators may use the file.
pub fn is_private(path: &Path) -> bool {
    let look = || {
        let file = OpenOptions::new()
            .access_mode(fs::READ_CONTROL)
            .open(path)?;
        let own = AccessList::read(&file)?.parts()?;
        Ok::<_, io::Error>(own == AccessList::copy_of(only_for_the_user()?.0)?.parts()?)
    };
    look().unwrap_or(false)
}

impl ReceivedFile {
    /// Starts a file of `size` bytes in `folder`.
    pub fn create(folder: &Path, size: u64) -> io::Result<Self> {
        Self::create_in(folder, None, size)
    }

    /// Like [`Self::create`], but only if `folder` is still the folder with this volume and file
    /// number (`NotFound` otherwise). A network volume is `Unsupported`, however it was reached,
    /// and a volume where a file cannot be published safely is `ERROR_NOT_SUPPORTED`.
    pub fn create_in(folder: &Path, same: Option<(u64, u64)>, size: u64) -> io::Result<Self> {
        let (directory, path) = open_folder(folder)?;
        let meta = file_metadata(&directory)?;
        if same.is_some_and(|same| same != (meta.dev(), meta.ino())) {
            return Err(io::ErrorKind::NotFound.into());
        }
        if free_space(&path)? < size.saturating_add(FREE_MARGIN) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let access = only_for_the_user()?;
        for _ in 0..16 {
            let mut name = crate::file::platform::random_name(PREFIX)?;
            name.push(SUFFIX);
            let at = path.join(name);
            let file = match create_alone(&at, &access) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            };
            let received = Self {
                directory,
                path,
                at,
                file,
                published: false,
            };
            // Before the first byte.
            received.check_access(&access)?;
            return Ok(received);
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    /// The file has the list it was made with, and nothing from the folder.
    fn check_access(&self, wanted: &Local) -> io::Result<()> {
        let wanted = AccessList::copy_of(wanted.0)?.parts()?;
        if AccessList::read(&self.file)?.parts()? == wanted {
            Ok(())
        } else {
            not_safe()
        }
    }

    /// Appends received bytes.
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)
    }

    /// Gives the complete file its name. If the name exists, `name (2).ext` and so on is used.
    pub fn publish(self, name: &str) -> io::Result<PathBuf> {
        self.publish_when(name, true, &|| true)
    }

    /// Like [`Self::publish`], but fails with `AlreadyExists` if the name exists.
    pub fn publish_exact(self, name: &str) -> io::Result<PathBuf> {
        self.publish_when(name, false, &|| true)
    }

    /// `may_appear` is asked once, after the slow part and right before the file gets its name;
    /// `false` leaves nothing and returns `Interrupted`.
    pub fn publish_when(
        mut self,
        name: &str,
        other_names: bool,
        may_appear: &dyn Fn() -> bool,
    ) -> io::Result<PathBuf> {
        // Also refuses `name:stream`, device names, and names Windows would shorten.
        check_name(OsStr::new(name))?;
        self.mark_as_received()?;
        self.show()?;
        self.file.sync_all()?;
        self.check_access(&only_for_the_user()?)?;
        if !names_file(&self.at, &self.file) || !self.folder_is_there() {
            return Err(io::ErrorKind::NotFound.into());
        }
        if !may_appear() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let (stem, extension) = match name.rfind('.') {
            Some(at) if at > 0 => name.split_at(at),
            _ => (name, ""),
        };
        for n in 1..=MAX_SAME_NAME {
            let candidate = if n == 1 {
                name.to_owned()
            } else {
                format!("{stem} ({n}){extension}")
            };
            let target = self.path.join(&candidate);
            #[cfg(test)]
            tests::before_rename(&target)?;
            match rename_open_file(&self.file, &target, false) {
                Ok(()) => {
                    self.published = true;
                    let there = names_file(&target, &self.file) && self.folder_is_there();
                    let _ = flush_directory(&self.path);
                    if !there {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    return Ok(target);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && other_names => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    /// The complete file without any name, to be read and handed to another program. It is gone
    /// when the returned handle closes, also if this process is ended by force. `may_appear` as
    /// for [`Self::publish_when`].
    pub fn into_unnamed(mut self, may_appear: &dyn Fn() -> bool) -> io::Result<File> {
        if !may_appear() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let file = self.file.try_clone()?;
        self.remove()?;
        Ok(file)
    }

    /// Takes the name away, by the handle: whatever has the name now, only our own file is
    /// removed. Tried once.
    fn remove(&mut self) -> io::Result<()> {
        self.published = true;
        #[cfg(test)]
        let removed = tests::before_removal().and_then(|()| delete_open_file(&self.file));
        #[cfg(not(test))]
        let removed = delete_open_file(&self.file);
        if removed.is_err() {
            count_left_behind();
        }
        removed
    }

    /// Whether the folder is still where it was when the file was started.
    fn folder_is_there(&self) -> bool {
        names_file(&self.path, &self.directory)
    }

    /// The same mark a browser leaves on a download, so Windows asks before such a file is run.
    /// It is a stream of our own file, which nobody else can open or exchange meanwhile.
    fn mark_as_received(&self) -> io::Result<()> {
        let mut stream: OsString = self.at.clone().into();
        stream.push(":Zone.Identifier");
        let mut mark = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE)
            .open(stream)?;
        mark.write_all(b"[ZoneTransfer]\r\nZoneId=3\r\n")?;
        mark.sync_all()
    }

    /// Takes the hidden mark of the temporary file away.
    fn show(&self) -> io::Result<()> {
        // A zero time means "leave as it is".
        let info = fs::FILE_BASIC_INFO {
            FileAttributes: fs::FILE_ATTRIBUTE_NORMAL,
            ..Default::default()
        };
        // SAFETY: an open handle and a complete structure of the asked class.
        let ok = unsafe {
            fs::SetFileInformationByHandle(
                self.file.as_raw_handle(),
                fs::FileBasicInfo,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            )
        };
        if ok == 0 { last() } else { Ok(()) }
    }
}

impl Drop for ReceivedFile {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.remove();
        }
    }
}

#[cfg(test)]
#[path = "received_windows_tests.rs"]
mod tests;
