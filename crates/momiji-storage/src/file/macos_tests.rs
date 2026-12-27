use super::*;
use crate::{Encoding, LoadedFile, save_as_new_with_encoding};
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    time::UNIX_EPOCH,
};

struct Fixture {
    directory: PathBuf,
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let mut random = [0u8; 16];
        // SAFETY: The buffer is writable for the given byte count.
        unsafe { libc::arc4random_buf(random.as_mut_ptr().cast(), random.len()) };
        let directory = parent.join(format!(
            "momiji-storage-{:032x}",
            u128::from_ne_bytes(random)
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("synthetic.txt");
        std::fs::write(&path, b"A\r\nB\nC\r").unwrap();
        Self { directory, path }
    }

    fn contents(&self) -> Vec<u8> {
        std::fs::read(&self.path).unwrap()
    }

    fn hidden_files(&self) -> usize {
        std::fs::read_dir(&self.directory)
            .unwrap()
            .flatten()
            .filter(|item| item.file_name().as_bytes().starts_with(b".momiji-save-"))
            .count()
    }

    fn before(&self) -> Observed {
        open(&self.path).unwrap().1
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

struct FailAt(SaveStage, libc::c_int);

impl SaveSteps for FailAt {
    fn stage(&mut self, stage: SaveStage) -> io::Result<()> {
        if stage == self.0 {
            Err(io::Error::from_raw_os_error(self.1))
        } else {
            Ok(())
        }
    }
}

struct PartialWrite;
impl SaveSteps for PartialWrite {
    fn write(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        file.write_all(&bytes[..bytes.len() / 2])?;
        Err(io::Error::from_raw_os_error(libc::ENOSPC))
    }
}

struct Tamper<F>(SaveStage, F);
impl<F: FnMut() -> io::Result<()>> SaveSteps for Tamper<F> {
    fn stage(&mut self, stage: SaveStage) -> io::Result<()> {
        if stage == self.0 { (self.1)() } else { Ok(()) }
    }
}

#[test]
fn ordinary_save_keeps_name_mode_and_expected_version() {
    let fixture = Fixture::new();
    std::fs::set_permissions(&fixture.path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let mut document = LoadedFile::open(&fixture.path, Some(Encoding::Utf8)).unwrap();
    document.save(b"X\r\nB\nC\r").unwrap();
    assert_eq!(fixture.contents(), b"X\r\nB\nC\r");
    let current = std::fs::metadata(&fixture.path).unwrap();
    assert_eq!(current.permissions().mode() & 0o777, 0o640);
    document.save(b"Y\r\nB\nC\r").unwrap();
    assert_eq!(fixture.contents(), b"Y\r\nB\nC\r");
    assert_eq!(document.decoded().original_bytes(), b"A\r\nB\nC\r");
    assert_eq!(fixture.hidden_files(), 0);
}

#[test]
fn system_root_aliases_reach_the_same_parent_without_following_nested_links() {
    for (alias, direct) in [
        (
            "/var/folders/momiji-path-test",
            "/private/var/folders/momiji-path-test",
        ),
        ("/tmp/momiji-path-test", "/private/tmp/momiji-path-test"),
    ] {
        let aliased_parent = Parent::open(Path::new(alias)).unwrap();
        let direct_parent = Parent::open(Path::new(direct)).unwrap();
        assert_eq!(aliased_parent.identity, direct_parent.identity);
        aliased_parent.reopen().unwrap();
    }

    let fixture = Fixture::new();
    let alias = fixture.directory.join("var");
    symlink(&fixture.directory, &alias).unwrap();
    assert!(matches!(
        LoadedFile::open(alias.join("synthetic.txt"), None),
        Err(FileError::Conflict(Conflict::UnsafePath))
    ));
    assert!(matches!(
        save_as_new_with_encoding(alias.join("new.txt"), b"new", Some(Encoding::Ascii)),
        Err(SaveError::Conflict(Conflict::UnsafePath))
    ));
    assert!(!fixture.directory.join("new.txt").exists());
}

#[test]
fn faults_before_replace_leave_original_and_remove_owned_temp() {
    for (stage, error_code) in [
        (SaveStage::CreateTemporary, libc::EACCES),
        (SaveStage::Write, libc::EIO),
        (SaveStage::ApplyAttributes, libc::EPERM),
        (SaveStage::SyncFile, libc::EIO),
        (SaveStage::Recheck, libc::EIO),
        (SaveStage::Replace, libc::EIO),
    ] {
        let fixture = Fixture::new();
        let error = store_with(
            &fixture.path,
            Some(&fixture.before()),
            b"changed",
            &mut FailAt(stage, error_code),
        )
        .err()
        .unwrap();
        assert!(
            matches!(error, SaveError::Failed { stage: actual, error } if actual == stage && error.raw_os_error() == Some(error_code))
        );
        assert_eq!(fixture.contents(), b"A\r\nB\nC\r");
        assert_eq!(fixture.hidden_files(), 0);
    }
}

#[test]
fn partial_write_with_disk_full_preserves_original() {
    let fixture = Fixture::new();
    let error = store_with(
        &fixture.path,
        Some(&fixture.before()),
        b"partially written payload",
        &mut PartialWrite,
    )
    .err()
    .unwrap();
    assert!(
        matches!(error, SaveError::Failed { stage: SaveStage::Write, error } if error.raw_os_error() == Some(libc::ENOSPC))
    );
    assert_eq!(fixture.contents(), b"A\r\nB\nC\r");
    assert_eq!(fixture.hidden_files(), 0);
}

#[test]
fn same_size_external_write_is_a_conflict() {
    let fixture = Fixture::new();
    let before = fixture.before();
    let mut fault = Tamper(SaveStage::Recheck, || {
        // Set the former mtime on the changed bytes as well.
        std::fs::write(&fixture.path, b"Z\r\nB\nC\r")?;
        let file = File::options().write(true).open(&fixture.path)?;
        let modified = UNIX_EPOCH
            + std::time::Duration::new(
                before.stamp.modified.0 as u64,
                before.stamp.modified.1 as u32,
            );
        file.set_modified(modified)
    });
    assert!(matches!(
        store_with(&fixture.path, Some(&before), b"edited", &mut fault),
        Err(SaveError::Conflict(Conflict::FileChanged))
    ));
    assert_eq!(fixture.contents(), b"Z\r\nB\nC\r");
    assert_eq!(fixture.hidden_files(), 0);
}

#[test]
fn disappeared_target_is_a_conflict() {
    let fixture = Fixture::new();
    let original = fixture.directory.join("retained");
    let before = fixture.before();
    let mut fault = Tamper(SaveStage::Recheck, || {
        std::fs::rename(&fixture.path, &original)
    });
    assert!(matches!(
        store_with(&fixture.path, Some(&before), b"edited", &mut fault),
        Err(SaveError::Conflict(Conflict::MissingTarget))
    ));
    assert!(!fixture.path.exists());
    assert_eq!(std::fs::read(original).unwrap(), b"A\r\nB\nC\r");
    assert_eq!(fixture.hidden_files(), 0);
}

#[test]
fn parent_replacement_cannot_redirect_save() {
    let fixture = Fixture::new();
    let requested = fixture.directory.join("document-dir");
    let relocated = fixture.directory.join("relocated-dir");
    let target = requested.join("example.txt");
    std::fs::create_dir(&requested).unwrap();
    std::fs::write(&target, b"original").unwrap();
    let (_, before, _) = open(&target).unwrap();
    let mut fault = Tamper(SaveStage::Recheck, || {
        std::fs::rename(&requested, &relocated)?;
        std::fs::create_dir(&requested)?;
        std::fs::write(&target, b"other")
    });
    assert!(matches!(
        store_with(&target, Some(&before), b"edited", &mut fault),
        Err(SaveError::Conflict(Conflict::ParentChanged))
    ));
    assert_eq!(std::fs::read(&target).unwrap(), b"other");
    assert_eq!(
        std::fs::read(relocated.join("example.txt")).unwrap(),
        b"original"
    );
    assert_eq!(std::fs::read_dir(relocated).unwrap().count(), 1);
}

#[test]
fn symlink_hardlink_and_read_only_original_are_refused() {
    let fixture = Fixture::new();
    let other = fixture.directory.join("link.txt");
    symlink(&fixture.path, &other).unwrap();
    assert!(matches!(
        LoadedFile::open(&other, None),
        Err(FileError::Conflict(Conflict::UnsafePath))
    ));
    std::fs::remove_file(&other).unwrap();
    std::fs::hard_link(&fixture.path, &other).unwrap();
    assert!(matches!(
        LoadedFile::open(&fixture.path, None),
        Err(FileError::Conflict(Conflict::UnsafePath))
    ));
    std::fs::remove_file(&other).unwrap();
    std::fs::set_permissions(&fixture.path, std::fs::Permissions::from_mode(0o440)).unwrap();
    let mut loaded = LoadedFile::open(&fixture.path, None).unwrap();
    assert!(matches!(
        loaded.save(b"edited"),
        Err(SaveError::Conflict(Conflict::UnsupportedAttributes))
    ));
    assert_eq!(fixture.contents(), b"A\r\nB\nC\r");
    assert_eq!(fixture.hidden_files(), 0);
}

#[test]
fn unknown_extended_attributes_are_not_silently_discarded() {
    let fixture = Fixture::new();
    let original = File::open(&fixture.path).unwrap();
    let value = b"synthetic";
    // SAFETY: The open descriptor, terminated name and input bytes are valid.
    succeeded(unsafe {
        libc::fsetxattr(
            original.as_raw_fd(),
            c"com.example.momiji.fixture".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    })
    .unwrap();
    let mut loaded = LoadedFile::open(&fixture.path, None).unwrap();
    assert!(matches!(
        loaded.save(b"edited"),
        Err(SaveError::Conflict(Conflict::UnsupportedAttributes))
    ));
    assert_eq!(fixture.contents(), b"A\r\nB\nC\r");
    assert_eq!(fixture.hidden_files(), 0);
}

fn set_synthetic_xattr(path: &Path, name: &std::ffi::CStr, value: &[u8]) {
    let original = File::open(path).unwrap();
    // SAFETY: The open descriptor, terminated name and input bytes are valid.
    succeeded(unsafe {
        libc::fsetxattr(
            original.as_raw_fd(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    })
    .unwrap();
}

fn get_xattr(path: &Path, name: &std::ffi::CStr) -> Option<Vec<u8>> {
    let file = File::open(path).unwrap();
    read_known_xattr(file.as_raw_fd(), name).ok()
}

/// Phase 8-8-3: a file opened from Finder carries `com.apple.lastuseddate#PS` (LaunchServices).
/// Saving keeps it byte-for-byte instead of refusing the save, on both bytes save paths
/// (the streaming paths are covered below).
#[test]
fn finder_last_used_date_is_preserved_by_both_save_paths() {
    let value = [7_u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    // In-place save of a loaded document.
    let fixture = Fixture::new();
    set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &value);
    let mut loaded = LoadedFile::open(&fixture.path, None).unwrap();
    loaded.save(b"edited").unwrap();
    assert_eq!(fixture.contents(), b"edited");
    assert_eq!(
        get_xattr(&fixture.path, LAST_USED_XATTR).as_deref(),
        Some(&value[..])
    );
    assert_eq!(fixture.hidden_files(), 0);
    // The store path with an observed original.
    let fixture = Fixture::new();
    set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &value);
    let before = fixture.before();
    store(&fixture.path, Some(&before), b"stored").unwrap();
    assert_eq!(fixture.contents(), b"stored");
    assert_eq!(
        get_xattr(&fixture.path, LAST_USED_XATTR).as_deref(),
        Some(&value[..])
    );
    assert_eq!(fixture.hidden_files(), 0);
}

fn stream_source(text: &str) -> crate::SnapshotSaveSource {
    let document = momiji_core::Document::new(text);
    crate::SnapshotSaveSource::new(document.snapshot(), Encoding::Utf8, false)
}

/// The streaming save paths the editor uses (observed baseline and approved conflict overwrite)
/// keep the Finder attribute byte-for-byte as well.
#[test]
fn finder_last_used_date_is_preserved_by_streaming_save_paths() {
    let value = [9_u8; 16];
    let fixture = Fixture::new();
    std::fs::write(&fixture.path, b"OLD\n").unwrap();
    set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &value);
    let mut loaded = LoadedFile::open(&fixture.path, Some(Encoding::Utf8)).unwrap();
    loaded
        .save_stream_with_mount_probe_and_steps(
            &stream_source("NEW\n"),
            &crate::OsMountProbe,
            &mut (),
        )
        .unwrap();
    assert_eq!(fixture.contents(), b"NEW\n");
    assert_eq!(
        get_xattr(&fixture.path, LAST_USED_XATTR).as_deref(),
        Some(&value[..])
    );
    assert_eq!(fixture.hidden_files(), 0);

    let fixture = Fixture::new();
    std::fs::write(&fixture.path, b"OLD\n").unwrap();
    set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &value);
    let mut loaded = LoadedFile::open(&fixture.path, Some(Encoding::Utf8)).unwrap();
    let approved = crate::FileFingerprint::capture(&fixture.path, u64::MAX).unwrap();
    loaded
        .save_stream_with_approved_disk_fingerprint_and_steps(
            &stream_source("APPROVED\n"),
            &approved,
            &crate::OsMountProbe,
            &mut (),
        )
        .unwrap();
    assert_eq!(fixture.contents(), b"APPROVED\n");
    assert_eq!(
        get_xattr(&fixture.path, LAST_USED_XATTR).as_deref(),
        Some(&value[..])
    );
    assert_eq!(fixture.hidden_files(), 0);
}

/// A change of the Finder attribute in the exchange window is only visible to the post-exchange
/// attribute comparison (the size / identity check there ignores ctime). It must be reported as
/// Uncertain with the original kept under the recovery name, on the bytes path and on the
/// streaming path.
#[test]
fn finder_last_used_date_changed_in_exchange_window_is_uncertain() {
    let fixture = Fixture::new();
    set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &[1_u8; 16]);
    let before = fixture.before();
    let mut fault = Tamper(SaveStage::Replace, || {
        set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &[2_u8; 16]);
        Ok(())
    });
    let error = store_with(&fixture.path, Some(&before), b"edited", &mut fault)
        .err()
        .unwrap();
    let SaveError::Uncertain {
        stage: SaveStage::VerifyReplacement,
        recovery: Some(recovery),
        ..
    } = error
    else {
        panic!("an attribute change in the exchange window must be uncertain: {error:?}");
    };
    assert_eq!(
        get_xattr(&recovery, LAST_USED_XATTR).as_deref(),
        Some(&[2_u8; 16][..])
    );

    let fixture = Fixture::new();
    std::fs::write(&fixture.path, b"OLD\n").unwrap();
    set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &[1_u8; 16]);
    let mut loaded = LoadedFile::open(&fixture.path, Some(Encoding::Utf8)).unwrap();
    let mut fault = Tamper(SaveStage::Replace, || {
        set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &[2_u8; 16]);
        Ok(())
    });
    let error = loaded
        .save_stream_with_mount_probe_and_steps(
            &stream_source("NEW\n"),
            &crate::OsMountProbe,
            &mut fault,
        )
        .err()
        .unwrap();
    assert!(
        matches!(
            error,
            SaveError::Uncertain {
                stage: SaveStage::VerifyReplacement,
                recovery: Some(_),
                ..
            }
        ),
        "streaming: {error:?}"
    );
}

/// The Finder attribute does not open the door for other attributes: one unknown attribute next
/// to it is still refused, and the original stays untouched.
#[test]
fn finder_last_used_date_with_unknown_attribute_is_still_refused() {
    let fixture = Fixture::new();
    set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &[1_u8; 16]);
    set_synthetic_xattr(&fixture.path, c"com.example.momiji.fixture", b"synthetic");
    let mut loaded = LoadedFile::open(&fixture.path, None).unwrap();
    assert!(matches!(
        loaded.save(b"edited"),
        Err(SaveError::Conflict(Conflict::UnsupportedAttributes))
    ));
    assert_eq!(fixture.contents(), b"A\r\nB\nC\r");
    assert_eq!(fixture.hidden_files(), 0);
}

/// A change of the Finder attribute between opening and saving is a change of the file: the save
/// is refused as a conflict rather than writing back the older value.
#[test]
fn finder_last_used_date_changed_after_open_is_a_conflict() {
    let fixture = Fixture::new();
    set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &[1_u8; 16]);
    let before = fixture.before();
    let mut fault = Tamper(SaveStage::Recheck, || {
        set_synthetic_xattr(&fixture.path, LAST_USED_XATTR, &[2_u8; 16]);
        Ok(())
    });
    let result = store_with(&fixture.path, Some(&before), b"edited", &mut fault);
    assert!(matches!(
        result,
        Err(SaveError::Conflict(Conflict::FileChanged))
    ));
    assert_eq!(fixture.contents(), b"A\r\nB\nC\r");
    assert_eq!(
        get_xattr(&fixture.path, LAST_USED_XATTR).as_deref(),
        Some(&[2_u8; 16][..])
    );
}

#[test]
fn external_write_in_exchange_window_is_retained_under_recovery_name() {
    let fixture = Fixture::new();
    let before = fixture.before();
    let mut fault = Tamper(SaveStage::Replace, || {
        std::fs::write(&fixture.path, b"foreign")
    });
    let error = store_with(
        &fixture.path,
        Some(&before),
        b"our edited bytes",
        &mut fault,
    )
    .err()
    .unwrap();
    let SaveError::Uncertain {
        stage: SaveStage::VerifyReplacement,
        recovery: Some(recovery),
        ..
    } = error
    else {
        panic!("the recovered conflicting original must be exposed");
    };
    assert_eq!(fixture.contents(), b"our edited bytes");
    assert_eq!(std::fs::read(recovery).unwrap(), b"foreign");
    assert_eq!(fixture.hidden_files(), 1);
}

#[test]
fn post_exchange_sync_failure_keeps_recovery_and_reports_uncertain() {
    let fixture = Fixture::new();
    let error = store_with(
        &fixture.path,
        Some(&fixture.before()),
        b"edited",
        &mut FailAt(SaveStage::SyncDirectory, libc::EIO),
    )
    .err()
    .unwrap();
    let SaveError::Uncertain {
        stage: SaveStage::SyncDirectory,
        recovery: Some(recovery),
        ..
    } = error
    else {
        panic!("directory sync failure must be uncertain with recovery");
    };
    assert_eq!(std::fs::read(recovery).unwrap(), b"A\r\nB\nC\r");
    assert_eq!(fixture.contents(), b"edited");
}

#[test]
fn save_as_new_never_clobbers_even_with_late_name_collision() {
    let fixture = Fixture::new();
    let new = fixture.directory.join("new.txt");
    assert!(matches!(
        store(&fixture.path, None, b"edited"),
        Err(SaveError::Conflict(Conflict::ExistingTarget))
    ));
    let mut fault = Tamper(SaveStage::Replace, || std::fs::write(&new, b"external"));
    assert!(matches!(
        store_with(&new, None, b"edited", &mut fault),
        Err(SaveError::Conflict(Conflict::ExistingTarget))
    ));
    assert_eq!(std::fs::read(&new).unwrap(), b"external");
    assert_eq!(fixture.hidden_files(), 0);
    let fresh = fixture.directory.join("fresh.txt");
    let loaded = save_as_new_with_encoding(&fresh, b"new", Some(Encoding::Utf8)).unwrap();
    assert_eq!(loaded.decoded().text(), "new");
    assert_eq!(std::fs::read(fresh).unwrap(), b"new");
}

#[test]
fn observe_detects_deterministic_mid_read_external_modification() {
    let fixture = Fixture::new();
    let parent = Parent::open(&fixture.path).unwrap();
    let target = fixture.path.clone();
    // Deterministically overwrite the file between reading bytes and final stamp verification:
    // observe_with_limit_and_hook must reject with Conflict::FileChanged so stale bytes can
    // never be paired with a newer baseline stamp (B-R1-01).
    let result = observe_with_limit_and_hook(&parent, &parent.name, 1024 * 1024, move || {
        std::fs::write(&target, b"externally modified mid-read").unwrap();
    });
    assert!(
        matches!(result, Err(FileError::Conflict(Conflict::FileChanged))),
        "mid-read external modification must fail closed with FileChanged"
    );
    assert_eq!(fixture.contents(), b"externally modified mid-read");
}

fn quarantine_dirs(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().as_bytes().starts_with(b".momiji-rm-"))
        .count()
}

/// R8-C (F-2): our own entry is removed; nothing is left behind.
#[test]
fn r8c_unlink_owned_entry_removes_only_the_expected_object() {
    let fixture = Fixture::new();
    let dir = File::open(&fixture.directory).unwrap();
    let ours = fixture.directory.join(".momiji-save-test");
    std::fs::write(&ours, b"ours").unwrap();
    let id = Identity::from(&std::fs::metadata(&ours).unwrap());
    let name = CString::new(".momiji-save-test").unwrap();
    assert!(matches!(
        unlink_owned_entry(&dir, &name, id),
        UnlinkOutcome::Removed
    ));
    assert!(!ours.exists());
    assert!(matches!(
        unlink_owned_entry(&dir, &name, id),
        UnlinkOutcome::Gone
    ));
    assert_eq!(quarantine_dirs(&fixture.directory), 0);
}

/// R8-C (F-2): another object that took the name between our identity check
/// and the removal (the R7 F-2 race) is put back untouched, never unlinked.
#[test]
fn r8c_foreign_object_at_the_name_is_put_back_not_unlinked() {
    let fixture = Fixture::new();
    let dir = File::open(&fixture.directory).unwrap();
    let ours = fixture.directory.join(".momiji-save-test");
    std::fs::write(&ours, b"ours").unwrap();
    let id = Identity::from(&std::fs::metadata(&ours).unwrap());
    // The race: someone renames their own file onto our temp name.
    let theirs = fixture.directory.join("theirs.txt");
    std::fs::write(&theirs, b"THIRD-PARTY-DATA").unwrap();
    std::fs::rename(&theirs, &ours).unwrap();
    let name = CString::new(".momiji-save-test").unwrap();
    assert!(matches!(
        unlink_owned_entry(&dir, &name, id),
        UnlinkOutcome::NotOurs { stranded: None }
    ));
    assert_eq!(std::fs::read(&ours).unwrap(), b"THIRD-PARTY-DATA");
    assert_eq!(quarantine_dirs(&fixture.directory), 0);
}

/// R8-FC FC-01: where the volume has no exclusive rename (ENOTSUP/EINVAL),
/// there is NO name-based fallback: our entry is left in place (`Kept`) and
/// so is a foreign object at the name. Nothing is unlinked.
#[test]
fn fc01_without_exclusive_rename_nothing_is_unlinked() {
    let fixture = Fixture::new();
    let dir = File::open(&fixture.directory).unwrap();
    let ours = fixture.directory.join(".momiji-save-enotsup");
    std::fs::write(&ours, b"ours").unwrap();
    let id = Identity::from(&std::fs::metadata(&ours).unwrap());
    let name = CString::new(".momiji-save-enotsup").unwrap();
    super::FORCE_EXCL_RENAME_ENOTSUP.with(|f| f.set(true));
    let own = unlink_owned_entry(&dir, &name, id);
    std::fs::write(&ours, b"THIRD-PARTY-DATA").unwrap();
    let foreign = unlink_owned_entry(&dir, &name, id);
    super::FORCE_EXCL_RENAME_ENOTSUP.with(|f| f.set(false));
    assert!(matches!(own, UnlinkOutcome::Kept(_)), "{own:?}");
    assert!(matches!(foreign, UnlinkOutcome::Kept(_)), "{foreign:?}");
    assert_eq!(std::fs::read(&ours).unwrap(), b"THIRD-PARTY-DATA");
    assert_eq!(quarantine_dirs(&fixture.directory), 0);
}

/// Serializes the tests that drain the process-wide kept-temporaries report.
static KEPT_REPORT: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Kept paths under `dir` (other tests may report their own concurrently).
fn kept_under(dir: &Path) -> Vec<(PathBuf, crate::KeptKind)> {
    crate::take_kept_temporaries()
        .0
        .into_iter()
        .filter(|(p, _)| p.starts_with(dir) || p.canonicalize().is_ok_and(|c| c.starts_with(dir)))
        .collect()
}

/// R8-FC FC-01: a temporary that cannot be removed safely on a `Drop` path
/// (a save failing after the temp was written) is left and reported through
/// `take_kept_temporaries`, never silently unlinked or hidden; the document
/// is unchanged and the save is still a failure.
#[test]
fn fc01_drop_leftover_is_reported_not_hidden() {
    let _serial = KEPT_REPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fixture = Fixture::new();
    let before = fixture.before();
    super::FORCE_EXCL_RENAME_ENOTSUP.with(|f| f.set(true));
    let result = store_with_mount_and_steps(
        &fixture.path,
        Some(&before),
        b"new",
        None,
        &crate::OsMountProbe,
        &mut FailAt(SaveStage::SyncFile, libc::EIO),
    );
    super::FORCE_EXCL_RENAME_ENOTSUP.with(|f| f.set(false));
    assert!(
        matches!(result, Err(SaveError::Failed { .. })),
        "{:?}",
        result.as_ref().err()
    );
    assert_eq!(fixture.contents(), b"A\r\nB\nC\r");
    let kept_all = kept_under(&fixture.directory);
    assert!(
        kept_all
            .iter()
            .all(|(_, k)| *k == crate::KeptKind::Temporary),
        "{kept_all:?}"
    );
    let kept: Vec<PathBuf> = kept_all
        .into_iter()
        .map(|(p, _)| p.canonicalize().unwrap())
        .collect();
    let left: Vec<_> = std::fs::read_dir(&fixture.directory)
        .unwrap()
        .flatten()
        .map(|e| e.path().canonicalize().unwrap())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .as_bytes()
                .starts_with(b".momiji-save-")
        })
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(kept, left);
    assert_eq!(quarantine_dirs(&fixture.directory), 0);
}

/// R8-FC FC-01: when the previous content cannot be removed safely after a
/// verified exchange, the save still SUCCEEDS (the new content is published
/// and verified); the previous content stays under the temporary's name and
/// is reported, not deleted and not turned into a failure.
#[test]
fn fc01_verified_save_with_unremovable_previous_content_succeeds_and_reports() {
    let _serial = KEPT_REPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fixture = Fixture::new();
    let mut document = LoadedFile::open(&fixture.path, Some(Encoding::Utf8)).unwrap();
    super::FORCE_EXCL_RENAME_ENOTSUP.with(|f| f.set(true));
    let result = document.save(b"new");
    super::FORCE_EXCL_RENAME_ENOTSUP.with(|f| f.set(false));
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(fixture.contents(), b"new");
    let kept = kept_under(&fixture.directory);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].1, crate::KeptKind::PreviousContent);
    assert_eq!(std::fs::read(&kept[0].0).unwrap(), b"A\r\nB\nC\r");
    assert_eq!(quarantine_dirs(&fixture.directory), 0);
}

/// R8-C: ordinary saves and failed saves leave neither temps nor quarantine
/// directories behind.
#[test]
fn r8c_saves_leave_no_quarantine_directories() {
    let fixture = Fixture::new();
    let mut document = LoadedFile::open(&fixture.path, Some(Encoding::Utf8)).unwrap();
    document.save(b"one").unwrap();
    document.save(b"two").unwrap();
    let before = fixture.before();
    let _ = store_with_mount_and_steps(
        &fixture.path,
        Some(&before),
        b"three",
        None,
        &crate::OsMountProbe,
        &mut FailAt(SaveStage::SyncFile, libc::EIO),
    );
    assert_eq!(fixture.contents(), b"two");
    assert_eq!(fixture.hidden_files(), 0);
    assert_eq!(quarantine_dirs(&fixture.directory), 0);
}

/// Phase 8-6-NAS-FREEZE: an unknown save result is reported to the caller
/// only (no durable kept-file record is written any more).
#[test]
fn nas_freeze_uncertain_result_writes_no_record() {
    let fixture = Fixture::new();
    let p = fixture.directory.join(".momiji-save-uncertain");
    let e = uncertain(
        SaveStage::Replace,
        Some(p.clone()),
        io::Error::other("synthetic"),
    );
    assert!(matches!(e, SaveError::Uncertain { recovery: Some(ref r), .. } if *r == p));
    let names: Vec<_> = std::fs::read_dir(&fixture.directory)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        names
            .iter()
            .all(|n| n.to_string_lossy() != "nas-kept-files"),
        "{names:?}"
    );
}

// Phase 8-8-4 A-2 (8-8-3 IA-01): the content comparison on its own.
//
// On a real file system an in-place write always moves ctime, so at the save level the stamp
// comparison usually sees an external change before the content comparison does (defence in
// depth; this is why the 8-8-3 M4 mutant survived). These tests build cases where only the
// content differs: same size, same inode, modification time restored. The verification
// functions are called directly on real files (they do not compare against the expected
// stamp), and the approved-overwrite save (whose stamp check ignores ctime) is exercised
// end to end.

/// Rewrites `path` in place with `bytes` (same inode) and restores its modification time.
fn rewrite_in_place_keeping_mtime(path: &Path, bytes: &[u8]) {
    use std::io::{Seek, Write};
    let before = std::fs::metadata(path).unwrap();
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(std::io::SeekFrom::Start(0)).unwrap();
    file.write_all(bytes).unwrap();
    file.set_len(bytes.len() as u64).unwrap();
    file.sync_all().unwrap();
    let times = [
        libc::timespec {
            tv_sec: before.atime(),
            tv_nsec: before.atime_nsec(),
        },
        libc::timespec {
            tv_sec: before.mtime(),
            tv_nsec: before.mtime_nsec(),
        },
    ];
    // SAFETY: `file` is an open descriptor and `times` holds two valid timespecs.
    assert_eq!(
        unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) },
        0
    );
    drop(file);
    let after = std::fs::metadata(path).unwrap();
    assert_eq!(after.ino(), before.ino(), "the fixture must keep the inode");
    assert_eq!(after.len(), before.len(), "the fixture must keep the size");
    assert_eq!(
        (after.mtime(), after.mtime_nsec()),
        (before.mtime(), before.mtime_nsec()),
        "the fixture must keep the modification time"
    );
}

#[test]
fn observed_streaming_detects_content_only_change() {
    let fixture = Fixture::new();
    std::fs::write(&fixture.path, b"ABCDEFGH\n").unwrap();
    let parent = Parent::open(&fixture.path).unwrap();
    let identity = {
        let meta = std::fs::metadata(&fixture.path).unwrap();
        (meta.dev() as u64, meta.ino())
    };
    // Unchanged: accepted.
    assert!(
        verify_observed_streaming(
            &parent,
            &parent.name,
            Expected::Bytes(b"ABCDEFGH\n"),
            None,
            MAX_EDITABLE_BYTES,
        )
        .is_ok()
    );
    // Same size, same inode, same modification time, different bytes (first, middle, last).
    for changed in [&b"XBCDEFGH\n"[..], b"ABCDXFGH\n", b"ABCDEFGHX"] {
        rewrite_in_place_keeping_mtime(&fixture.path, changed);
        let meta = std::fs::metadata(&fixture.path).unwrap();
        assert_eq!((meta.dev() as u64, meta.ino()), identity);
        let result = verify_observed_streaming(
            &parent,
            &parent.name,
            Expected::Bytes(b"ABCDEFGH\n"),
            None,
            MAX_EDITABLE_BYTES,
        );
        assert!(
            matches!(result, Err(FileError::Conflict(Conflict::FileChanged))),
            "content-only change {changed:?} must be detected"
        );
        rewrite_in_place_keeping_mtime(&fixture.path, b"ABCDEFGH\n");
    }
}

/// A content-only change beyond the first 64 KiB read chunk is detected too.
#[test]
fn observed_streaming_detects_content_only_change_in_a_later_chunk() {
    let fixture = Fixture::new();
    let original = vec![b'a'; 200 * 1024];
    std::fs::write(&fixture.path, &original).unwrap();
    let parent = Parent::open(&fixture.path).unwrap();
    let mut changed = original.clone();
    changed[150 * 1024] = b'b';
    rewrite_in_place_keeping_mtime(&fixture.path, &changed);
    let result = verify_observed_streaming(
        &parent,
        &parent.name,
        Expected::Bytes(&original),
        None,
        MAX_EDITABLE_BYTES,
    );
    assert!(matches!(
        result,
        Err(FileError::Conflict(Conflict::FileChanged))
    ));
}

#[test]
fn approved_streaming_detects_content_only_change() {
    let fixture = Fixture::new();
    std::fs::write(&fixture.path, b"APPROVED\n").unwrap();
    let approved = crate::FileFingerprint::capture(&fixture.path, u64::MAX).unwrap();
    let parent = Parent::open(&fixture.path).unwrap();
    assert!(
        verify_approved_streaming(&parent, &parent.name, &approved, MAX_EDITABLE_BYTES).is_ok()
    );
    rewrite_in_place_keeping_mtime(&fixture.path, b"APPROVEX\n");
    let result = verify_approved_streaming(&parent, &parent.name, &approved, MAX_EDITABLE_BYTES);
    assert!(matches!(
        result,
        Err(FileError::Conflict(Conflict::FileChanged))
    ));
}

/// End to end: an approved conflict overwrite must not replace a file whose bytes changed after
/// the approval when size, inode and modification time are all unchanged (only the content hash
/// can see it). The file keeps the foreign bytes and no temporary is left.
#[test]
fn approved_overwrite_refuses_content_only_change_after_approval() {
    let fixture = Fixture::new();
    std::fs::write(&fixture.path, b"OLD-1234\n").unwrap();
    let mut loaded = LoadedFile::open(&fixture.path, Some(Encoding::Utf8)).unwrap();
    std::fs::write(&fixture.path, b"DISK-AAA\n").unwrap();
    let approved = crate::FileFingerprint::capture(&fixture.path, u64::MAX).unwrap();
    rewrite_in_place_keeping_mtime(&fixture.path, b"DISK-BBB\n");
    let result = loaded.save_stream_with_approved_disk_fingerprint_and_steps(
        &stream_source("MINE\n"),
        &approved,
        &crate::OsMountProbe,
        &mut (),
    );
    assert!(
        result.is_err(),
        "the content-only change must refuse the overwrite"
    );
    assert_eq!(fixture.contents(), b"DISK-BBB\n");
    assert_eq!(fixture.hidden_files(), 0);
}
