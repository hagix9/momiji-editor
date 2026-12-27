// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)]

//! Phase 8-10-2: a file that arrives from another machine.
//!
//! The bytes go to a private temporary file in the folder the user chose. Only when the caller
//! has checked them does [`ReceivedFile::publish`] give the file its name, with a rename that
//! fails if the name exists. There is no other way to a name: a folder where this rename does not
//! work, or where others may read new files, is refused with `ENOTSUP`. A file that is not
//! published is removed on drop. What an earlier run left (it was ended by force) stays: a name
//! does not prove who made a file.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const PREFIX: &str = ".momiji-lan-";
const SUFFIX: &str = ".part";
/// Free space that stays on the volume after a file was received.
const FREE_MARGIN: u64 = 64 * 1024 * 1024;
const MAX_SAME_NAME: u32 = 999;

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
    directory: File,
    path: PathBuf,
    name: CString,
    file: File,
    published: bool,
}

fn last<T>() -> io::Result<T> {
    Err(io::Error::last_os_error())
}

fn c_name(name: &str) -> io::Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    CString::new(name).map_err(|_| io::ErrorKind::InvalidInput.into())
}

/// Whether `name` is the open `file` now. Both are asked at the same time: exFAT gives a file
/// another number when its first bytes are written.
fn names_file(directory: &File, name: &CString, file: &File) -> bool {
    // SAFETY: an all-zero `stat` is a valid value to be overwritten.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor, the NUL-terminated name and the buffer are valid.
    let rc = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    rc == 0
        && file
            .metadata()
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == (st.st_dev as u64, st.st_ino))
}

fn not_safe<T>() -> io::Result<T> {
    Err(io::Error::from_raw_os_error(libc::ENOTSUP))
}

/// Whether the volume says that it has a rename that fails if the name exists (exFAT and FAT have
/// none). What a volume does not know about itself counts as no.
fn can_rename_exclusively(directory: &File) -> io::Result<bool> {
    #[repr(C)]
    struct Answer {
        length: u32,
        volume: libc::vol_capabilities_attr_t,
    }
    // SAFETY: all-zero values of these plain C structures are valid.
    let (mut wanted, mut answer): (libc::attrlist, Answer) = unsafe { std::mem::zeroed() };
    wanted.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    wanted.volattr = libc::ATTR_VOL_INFO | libc::ATTR_VOL_CAPABILITIES;
    // SAFETY: the descriptor is valid, and both structures are writable for their size.
    let rc = unsafe {
        libc::fgetattrlist(
            directory.as_raw_fd(),
            (&raw mut wanted).cast(),
            (&raw mut answer).cast(),
            size_of::<Answer>(),
            0,
        )
    };
    if rc != 0 {
        return last();
    }
    Ok(answer.length as usize == size_of::<Answer>() && says_exclusive(&answer.volume))
}

/// Both that the volume knows about this rename and that it has it.
fn says_exclusive(volume: &libc::vol_capabilities_attr_t) -> bool {
    let has = |set: &[libc::attrgroup_t; 4]| {
        set[libc::VOL_CAPABILITIES_INTERFACES] & libc::VOL_CAP_INT_RENAME_EXCL != 0
    };
    has(&volume.valid) && has(&volume.capabilities)
}

unsafe extern "C" {
    fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_uint) -> *mut libc::c_void;
    fn acl_get_entry(
        acl: *mut libc::c_void,
        index: libc::c_int,
        entry: *mut *mut libc::c_void,
    ) -> libc::c_int;
    fn acl_get_tag_type(entry: *mut libc::c_void, tag: *mut libc::c_int) -> libc::c_int;
    fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
}

/// Fails with `ENOTSUP` if anybody but the owner may use the file: by its mode, or by an entry
/// that allows something in its access control list, as a folder can hand it on to new files.
fn only_for_the_user(file: &File) -> io::Result<()> {
    const ACL_TYPE_EXTENDED: libc::c_uint = 0x100;
    const ACL_FIRST_ENTRY: libc::c_int = 0;
    const ACL_NEXT_ENTRY: libc::c_int = -1;
    const ACL_EXTENDED_DENY: libc::c_int = 2;
    if file.metadata()?.mode() & 0o177 != 0 {
        return not_safe();
    }
    // SAFETY: the descriptor is valid.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOENT) => Ok(()),
            _ => Err(error),
        };
    }
    let mut only_denied = true;
    let mut which = ACL_FIRST_ENTRY;
    let mut entry = std::ptr::null_mut();
    // SAFETY: `acl` is the list from above, and `entry` is one of its entries after a 0.
    while unsafe { acl_get_entry(acl, which, &mut entry) } == 0 {
        let mut tag = 0;
        // SAFETY: as above.
        let known = unsafe { acl_get_tag_type(entry, &mut tag) } == 0;
        only_denied &= known && tag == ACL_EXTENDED_DENY;
        which = ACL_NEXT_ENTRY;
    }
    // SAFETY: `acl` is freed once, and no entry is used any more.
    unsafe { acl_free(acl) };
    if only_denied { Ok(()) } else { not_safe() }
}

/// Opens the folder if it is on a local volume where a file can be published safely.
fn open_folder(folder: &Path) -> io::Result<(File, PathBuf, libc::statfs)> {
    let path = folder.canonicalize()?;
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: the path is NUL terminated; only a directory is opened.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return last();
    }
    // SAFETY: `fd` is a new descriptor owned here.
    let directory = unsafe { File::from_raw_fd(fd) };
    // SAFETY: an all-zero `statfs` is a valid value to be overwritten.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor and the buffer are valid.
    if unsafe { libc::fstatfs(directory.as_raw_fd(), &mut fs) } != 0 {
        return last();
    }
    if fs.f_flags & libc::MNT_LOCAL as u32 == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    if !can_rename_exclusively(&directory)? {
        return not_safe();
    }
    Ok((directory, path, fs))
}

/// Whether `error` says that the folder is no safe place for received files.
pub fn is_unsafe_folder(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ENOTSUP)
}

/// Whether received files can be saved in `folder`. [`ReceivedFile::create`] and the rename at the
/// end check it again.
pub fn check_folder(folder: &Path) -> io::Result<()> {
    open_folder(folder).map(drop)
}

impl ReceivedFile {
    /// Starts a file of `size` bytes in `folder`.
    pub fn create(folder: &Path, size: u64) -> io::Result<Self> {
        Self::create_in(folder, None, size)
    }

    /// Like [`Self::create`], but only if `folder` is still the folder with this device and file
    /// number (`NotFound` otherwise). A network volume is `Unsupported`, however it was reached, and
    /// a folder where a file cannot be published safely is `ENOTSUP`.
    pub fn create_in(folder: &Path, same: Option<(u64, u64)>, size: u64) -> io::Result<Self> {
        let (directory, path, fs) = open_folder(folder)?;
        let meta = directory.metadata()?;
        if same.is_some_and(|same| same != (meta.dev(), meta.ino())) {
            return Err(io::ErrorKind::NotFound.into());
        }
        let free = fs.f_bavail.saturating_mul(u64::from(fs.f_bsize));
        if free < size.saturating_add(FREE_MARGIN) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        for _ in 0..16 {
            let mut random = [0u8; 16];
            // SAFETY: the buffer is writable for its length.
            unsafe { libc::arc4random_buf(random.as_mut_ptr().cast(), random.len()) };
            let name = CString::new(format!(
                "{PREFIX}{:032x}{SUFFIX}",
                u128::from_ne_bytes(random)
            ))
            .expect("the generated name has no NUL");
            // The lock keeps away older versions of Momiji, which removed what looked left over. It
            // comes a moment after the creation, so see below whether the file was taken.
            // SAFETY: the descriptor and the name are valid.
            let fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_NONBLOCK
                        | libc::O_CLOEXEC
                        | libc::O_EXLOCK,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                // The lock comes after the creation: if it fails, an empty file may be left.
                // SAFETY: the descriptor and the name are valid, and `found` is written before use.
                let there = unsafe {
                    let mut found: libc::stat = std::mem::zeroed();
                    libc::fstatat(
                        directory.as_raw_fd(),
                        name.as_ptr(),
                        &mut found,
                        libc::AT_SYMLINK_NOFOLLOW,
                    ) == 0
                };
                if there {
                    count_left_behind();
                }
                if error.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                return Err(error);
            }
            // SAFETY: `fd` is a new descriptor owned here.
            let file = unsafe { File::from_raw_fd(fd) };
            if !names_file(&directory, &name, &file) {
                if file.metadata().map_or(true, |meta| meta.nlink() > 0) {
                    count_left_behind();
                }
                continue;
            }
            let received = Self {
                directory,
                path,
                name,
                file,
                published: false,
            };
            // Before the first byte: who opened the file before could read all that follows.
            only_for_the_user(&received.file)?;
            return Ok(received);
        }
        Err(io::ErrorKind::AlreadyExists.into())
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
        c_name(name)?;
        self.file.sync_all()?;
        self.mark_as_received();
        // SAFETY: the descriptor is valid.
        if unsafe { libc::fchmod(self.file.as_raw_fd(), 0o600) } != 0 {
            return last();
        }
        only_for_the_user(&self.file)?;
        if !names_file(&self.directory, &self.name, &self.file) || !self.folder_is_there() {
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
            let target = c_name(&candidate)?;
            match self.rename_to(&target) {
                Ok(()) => {
                    self.published = true;
                    // Moved away in this moment: the caller must not look for it there. What
                    // has the name now stays, since it may be somebody else's.
                    let there =
                        names_file(&self.directory, &target, &self.file) && self.folder_is_there();
                    let _ = self.directory.sync_all();
                    if !there {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    return Ok(self.path.join(candidate));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && other_names => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    /// Whether the folder is still where it was when the file was started.
    fn folder_is_there(&self) -> bool {
        match (
            std::fs::symlink_metadata(&self.path),
            self.directory.metadata(),
        ) {
            (Ok(now), Ok(own)) => (now.dev(), now.ino()) == (own.dev(), own.ino()),
            _ => false,
        }
    }

    /// Fails if `target` exists: nothing is ever replaced.
    fn rename_to(&self, target: &CString) -> io::Result<()> {
        let flags = libc::RENAME_EXCL;
        #[cfg(test)]
        tests::before_rename(flags)?;
        // SAFETY: the descriptor and both names are valid.
        let rc = unsafe {
            libc::renameatx_np(
                self.directory.as_raw_fd(),
                self.name.as_ptr(),
                self.directory.as_raw_fd(),
                target.as_ptr(),
                flags,
            )
        };
        if rc == 0 { Ok(()) } else { last() }
    }

    /// The same mark a browser leaves on a download, so macOS asks before such a file is run.
    /// Volumes without extended attributes do not keep it.
    fn mark_as_received(&self) {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let value = format!("0081;{seconds:08x};Momiji Editor;");
        // SAFETY: the descriptor, the name and the value with its length are valid.
        unsafe {
            libc::fsetxattr(
                self.file.as_raw_fd(),
                c"com.apple.quarantine".as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
    }
}

impl Drop for ReceivedFile {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        if names_file(&self.directory, &self.name, &self.file) {
            // SAFETY: the descriptor and the name are valid.
            unsafe { libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0) };
        }
        // Asked of the open file itself: it may have been moved or its folder closed to us.
        if self.file.metadata().map_or(true, |meta| meta.nlink() > 0) {
            count_left_behind();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "momiji-received-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                // Where a volume has no extended attributes, macOS keeps them in such files.
                .filter(|name| !name.starts_with("._"))
                .collect();
            names.sort();
            names
        }
    }

    // Phase 8-11-1: a test folder is removed at the end of its test, also when an ACL entry
    // (for example one that forbids deleting) was placed on it or on a file in it: the ACL
    // entries are taken away first (`chmod -R -N`), then the folder goes.
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::process::Command::new("/bin/chmod")
                .args(["-R", "-N"])
                .arg(&self.0)
                .status();
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_existing_file_is_never_replaced() {
        let d = Dir::new("exists");
        std::fs::write(d.0.join("日本 語.txt"), b"mine").unwrap();
        std::os::unix::fs::symlink(d.0.join("outside"), d.0.join("日本 語 (2).txt")).unwrap();
        let mut f = ReceivedFile::create(&d.0, 5).unwrap();
        f.write(b"other").unwrap();
        let at = f.publish("日本 語.txt").unwrap();
        assert_eq!(at, d.0.join("日本 語 (3).txt"));
        assert_eq!(std::fs::read(d.0.join("日本 語.txt")).unwrap(), b"mine");
        assert!(!d.0.join("outside").exists());
        let f = ReceivedFile::create(&d.0, 0).unwrap();
        let error = f.publish_exact("日本 語.txt").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(d.0.join("日本 語.txt")).unwrap(), b"mine");
        assert_eq!(d.names().len(), 3);
    }

    type Answer = Box<dyn Fn(libc::c_uint) -> Option<i32>>;

    thread_local! {
        /// Asked before every rename of this thread, with its flags; an answer is the error.
        static BEFORE_RENAME: std::cell::RefCell<Option<Answer>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn before_rename(flags: libc::c_uint) -> io::Result<()> {
        match BEFORE_RENAME.with_borrow(|f| f.as_ref().and_then(|f| f(flags))) {
            Some(errno) => Err(io::Error::from_raw_os_error(errno)),
            None => Ok(()),
        }
    }

    /// Runs `work` while an exclusive rename fails with `errno`, as on exFAT. Any other rename
    /// first meets a file that somebody else put at `target` in the last moment.
    fn without_exclusive_rename<T>(errno: i32, target: PathBuf, work: impl FnOnce() -> T) -> T {
        let answer = move |flags| {
            if flags & libc::RENAME_EXCL != 0 {
                return Some(errno);
            }
            let _ = std::fs::remove_file(&target);
            std::fs::write(&target, b"mine").unwrap();
            None
        };
        at_the_rename(Box::new(answer), work)
    }

    fn at_the_rename<T>(answer: Answer, work: impl FnOnce() -> T) -> T {
        BEFORE_RENAME.set(Some(answer));
        let end = work();
        BEFORE_RENAME.set(None);
        end
    }

    #[test]
    fn a_volume_must_say_that_it_has_an_exclusive_rename() {
        let set = |has| {
            let mut set = [0; 4];
            set[libc::VOL_CAPABILITIES_INTERFACES] = if has {
                libc::VOL_CAP_INT_RENAME_EXCL
            } else {
                !libc::VOL_CAP_INT_RENAME_EXCL
            };
            set
        };
        for (capable, known) in [(true, true), (true, false), (false, true), (false, false)] {
            let volume = libc::vol_capabilities_attr_t {
                capabilities: set(capable),
                valid: set(known),
            };
            assert_eq!(says_exclusive(&volume), capable && known);
        }
        check_folder(&Dir::new("says").0).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    #[test]
    fn without_an_exclusive_rename_nothing_appears_and_nothing_is_replaced() {
        for errno in [libc::ENOTSUP, libc::EINVAL, libc::ENOSYS, libc::EIO] {
            for other_names in [true, false] {
                let d = Dir::new("no-excl");
                let target = d.0.join("a.txt");
                let mut f = ReceivedFile::create(&d.0, 5).unwrap();
                f.write(b"other").unwrap();
                let end = without_exclusive_rename(errno, target.clone(), || {
                    f.publish_when("a.txt", other_names, &|| true)
                });
                // Not even an empty file with the final name.
                assert_eq!(d.names(), [""; 0], "{errno} {other_names}");
                assert_eq!(end.unwrap_err().raw_os_error(), Some(errno));
            }
        }
    }

    #[test]
    fn a_file_put_there_in_the_last_moment_stays() {
        let d = Dir::new("last-moment");
        let target = d.0.join("a.txt");
        let mut f = ReceivedFile::create(&d.0, 5).unwrap();
        f.write(b"other").unwrap();
        let end = without_exclusive_rename(libc::ENOTSUP, target.clone(), || f.publish("a.txt"));
        let there = std::fs::read(&target).ok();
        assert!(there.is_none_or(|b| b == b"mine"), "a file was replaced");
        assert!(end.is_err());
    }

    #[test]
    fn links_and_folders_with_the_name_stay_as_they_are() {
        let d = Dir::new("links");
        let outside = Dir::new("links-outside");
        let kept = outside.0.join("kept");
        std::fs::write(&kept, b"mine").unwrap();
        std::os::unix::fs::symlink(&kept, d.0.join("a")).unwrap();
        std::fs::create_dir(d.0.join("a (2)")).unwrap();
        let mut f = ReceivedFile::create(&d.0, 5).unwrap();
        f.write(b"other").unwrap();
        assert_eq!(f.publish("a").unwrap(), d.0.join("a (3)"));
        let f = ReceivedFile::create(&d.0, 0).unwrap();
        assert!(f.publish_exact("a").is_err());
        assert_eq!(std::fs::read(&kept).unwrap(), b"mine");
        assert_eq!(std::fs::read_link(d.0.join("a")).unwrap(), kept);
        assert_eq!(d.names(), ["a", "a (2)", "a (3)"]);
    }

    /// Another folder comes to the place of the folder while the file arrives.
    #[test]
    fn a_folder_swapped_on_the_way_is_not_touched() {
        let d = Dir::new("swapped-folder");
        let (folder, moved) = (d.0.join("folder"), d.0.join("moved"));
        std::fs::create_dir(&folder).unwrap();
        let mut f = ReceivedFile::create(&folder, 5).unwrap();
        f.write(b"other").unwrap();
        std::fs::rename(&folder, &moved).unwrap();
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), b"mine").unwrap();
        let end = f.publish("a.txt");
        assert_eq!(std::fs::read(folder.join("a.txt")).unwrap(), b"mine");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        // Not a success: nothing of it is where the caller was told.
        assert_eq!(end.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(std::fs::read_dir(&moved).unwrap().count(), 0);
    }

    /// The same, so late that only the moment after the rename can show it.
    #[test]
    fn what_is_swapped_at_the_rename_is_no_success() {
        let d = Dir::new("swapped-late");
        let (folder, moved) = (d.0.join("folder"), d.0.join("moved"));
        std::fs::create_dir(&folder).unwrap();
        let mut f = ReceivedFile::create(&folder, 5).unwrap();
        f.write(b"other").unwrap();
        let (from, to) = (folder.clone(), moved.clone());
        let swap = move |_| {
            std::fs::rename(&from, &to).unwrap();
            None
        };
        let end = at_the_rename(Box::new(swap), || f.publish("a.txt"));
        assert_eq!(end.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(moved.join("a.txt")).unwrap(), b"other");

        // Another file takes the place of the temporary one.
        let mut f = ReceivedFile::create(&moved, 5).unwrap();
        f.write(b"other").unwrap();
        let mut names = std::fs::read_dir(&moved).unwrap().map(|e| e.unwrap());
        let temporary = names
            .find(|e| e.file_name().as_bytes().starts_with(PREFIX.as_bytes()))
            .unwrap()
            .path();
        let swap = move |_| {
            std::fs::remove_file(&temporary).unwrap();
            std::fs::write(&temporary, b"not checked").unwrap();
            None
        };
        let end = at_the_rename(Box::new(swap), || f.publish("b.txt"));
        assert_eq!(end.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(moved.join("b.txt")).unwrap(), b"not checked");
    }

    #[test]
    fn only_the_user_may_read_a_received_file() {
        let d = Dir::new("mode");
        let at = ReceivedFile::create(&d.0, 0).unwrap().publish("a").unwrap();
        assert_eq!(mode(&at), 0o600);
        // Also if somebody opened it up on the way.
        let f = ReceivedFile::create(&d.0, 0).unwrap();
        let temporary = d.names().into_iter().find(|n| n != "a").unwrap();
        let open = std::os::unix::fs::PermissionsExt::from_mode(0o777);
        std::fs::set_permissions(d.0.join(temporary), open).unwrap();
        assert_eq!(mode(&f.publish_exact("b").unwrap()), 0o600);
    }

    fn add_acl(path: &Path, entry: &str) {
        let end = std::process::Command::new("/bin/chmod")
            .args(["+a", entry])
            .arg(path)
            .status();
        assert!(end.unwrap().success());
    }

    #[test]
    fn a_folder_that_lets_others_read_new_files_is_refused() {
        let d = Dir::new("acl");
        add_acl(&d.0, "everyone allow read,file_inherit");
        let end = ReceivedFile::create(&d.0, 0).map(|f| f.publish("a"));
        assert!(end.is_err(), "others may read the file");
        assert!(d.names().is_empty());
        // An entry that only forbids something is no reason.
        let d = Dir::new("acl-deny");
        add_acl(&d.0, "everyone deny delete,file_inherit");
        let f = ReceivedFile::create(&d.0, 0).unwrap();
        // Opened up on the way.
        let temporary = d.0.join(&d.names()[0]);
        add_acl(&temporary, "everyone allow read");
        assert!(f.publish("a").is_err(), "others may read the file");
        assert!(!d.0.join("a").exists());
    }

    #[test]
    fn an_unpublished_file_is_private_and_leaves_nothing() {
        let d = Dir::new("drop");
        let mut f = ReceivedFile::create(&d.0, 3).unwrap();
        f.write(b"abc").unwrap();
        let names = d.names();
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with(PREFIX) && names[0].ends_with(SUFFIX));
        let mode = std::fs::metadata(d.0.join(&names[0])).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(f);
        assert!(d.names().is_empty());
    }

    #[test]
    fn a_file_that_may_not_appear_any_more_leaves_nothing() {
        let d = Dir::new("may-not");
        let f = ReceivedFile::create(&d.0, 0).unwrap();
        let error = f.publish_when("a.txt", true, &|| false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(d.names().is_empty());
    }

    #[test]
    fn another_folder_in_the_place_of_the_chosen_one_is_refused() {
        let d = Dir::new("folder");
        let (chosen, other) = (d.0.join("chosen"), d.0.join("other"));
        std::fs::create_dir(&chosen).unwrap();
        std::fs::create_dir(&other).unwrap();
        let meta = std::fs::metadata(&chosen).unwrap();
        let same = Some((meta.dev(), meta.ino()));
        assert!(ReceivedFile::create_in(&chosen, same, 0).is_ok());
        std::fs::remove_dir(&chosen).unwrap();
        std::os::unix::fs::symlink(&other, &chosen).unwrap();
        let error = ReceivedFile::create_in(&chosen, same, 0).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(std::fs::read_dir(&other).unwrap().next().is_none());
    }

    #[test]
    fn a_swapped_temporary_is_neither_published_nor_removed() {
        let d = Dir::new("swap");
        let f = ReceivedFile::create(&d.0, 0).unwrap();
        let temporary = d.0.join(&d.names()[0]);
        std::fs::remove_file(&temporary).unwrap();
        std::fs::write(&temporary, b"someone else").unwrap();
        assert!(f.publish("a.txt").is_err());
        assert!(!d.0.join("a.txt").exists());
        assert_eq!(std::fs::read(&temporary).unwrap(), b"someone else");
    }

    /// Whatever looks like a file of an earlier run stays: nothing proves who made it.
    #[test]
    fn nothing_that_lies_in_the_folder_is_removed() {
        let d = Dir::new("kept");
        let name = |c: &str| format!("{PREFIX}{}{SUFFIX}", c.repeat(32));
        let put = |name: &str| std::fs::write(d.0.join(name), name).unwrap();
        // Exactly our form with one link and our owner, a similar one, and an ordinary file.
        let plain = [name("0"), name("z"), "a.part".to_owned()];
        plain.iter().for_each(|n| put(n));
        // One that another program has open, one with two names, a link and a folder.
        put(&name("1"));
        let _open = File::open(d.0.join(name("1"))).unwrap();
        put("two names");
        std::fs::hard_link(d.0.join("two names"), d.0.join(name("2"))).unwrap();
        std::os::unix::fs::symlink("two names", d.0.join(name("3"))).unwrap();
        std::fs::create_dir(d.0.join(name("4"))).unwrap();
        let before = d.names();
        let first = ReceivedFile::create(&d.0, 0).unwrap();
        let second = ReceivedFile::create(&d.0, 0).unwrap();
        assert_eq!(d.names().len(), before.len() + 2);
        drop(first);
        second.publish("b.txt").unwrap();
        let mut after = d.names();
        after.retain(|n| n != "b.txt");
        assert_eq!(after, before);
        for n in &plain {
            assert_eq!(std::fs::read_to_string(d.0.join(n)).unwrap(), *n);
        }
    }

    /// A temporary file that cannot be removed is said once, and nothing succeeds.
    #[test]
    fn a_file_that_cannot_be_removed_is_counted() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dir::new("left");
        let folder = |mode| {
            std::fs::set_permissions(&d.0, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let file = || ReceivedFile::create(&d.0, 0).unwrap();
        take_left_behind();
        let (one, two) = (file(), file());
        folder(0o500);
        drop(one);
        assert!(two.publish("a.txt").is_err());
        folder(0o700);
        assert_eq!(take_left_behind(), 2);
        assert_eq!(take_left_behind(), 0);
        assert_eq!(d.names().len(), 2);
        assert!(!d.0.join("a.txt").exists());
        // Moved away by somebody: it is still there, under a name we do not know.
        let moved = file();
        let known = d.names();
        std::fs::rename(d.0.join(moved.name.to_str().unwrap()), d.0.join("moved")).unwrap();
        drop(moved);
        assert_eq!(take_left_behind(), 1);
        assert_eq!(d.names().len(), known.len());
        // The normal ends say nothing.
        drop(file());
        file().publish("a.txt").unwrap();
        assert_eq!(take_left_behind(), 0);
    }

    #[test]
    fn files_started_at_the_same_time_do_not_remove_each_other() {
        let d = Dir::new("same-time");
        std::thread::scope(|scope| {
            for t in 0..6 {
                let folder = &d.0;
                scope.spawn(move || {
                    for i in 0..60 {
                        let f = ReceivedFile::create(folder, 0).expect("created");
                        f.publish(&format!("{t}-{i}")).expect("published");
                    }
                });
            }
        });
        assert_eq!(d.names().len(), 360);
    }

    #[test]
    fn names_that_leave_the_folder_are_refused() {
        let d = Dir::new("names");
        for name in ["", ".", "..", "a/b", "../a", "/a", "a\0b"] {
            let f = ReceivedFile::create(&d.0, 0).unwrap();
            assert!(f.publish(name).is_err(), "{name:?}");
        }
        assert!(d.names().is_empty());
    }

    #[test]
    fn a_file_larger_than_the_free_space_is_refused_before_writing() {
        let d = Dir::new("full");
        let error = ReceivedFile::create(&d.0, u64::MAX / 2).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(d.names().is_empty());
    }

    #[test]
    fn the_result_is_marked_as_received() {
        let d = Dir::new("mark");
        let at = ReceivedFile::create(&d.0, 0)
            .unwrap()
            .publish("a.command")
            .unwrap();
        let path = CString::new(at.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid path and name; a null buffer of size 0 asks for the length.
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                c"com.apple.quarantine".as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                0,
            )
        };
        assert!(n > 0);
        assert_eq!(std::fs::metadata(&at).unwrap().mode() & 0o111, 0);
    }
}
