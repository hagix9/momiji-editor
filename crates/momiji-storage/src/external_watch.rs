//! Phase 7 external file change detection and save-conflict protection (`IO-01` / `SAVE-01`).
//!
//! Detects:
//! - Same-size content changes and mtime-invisible changes via streaming SHA-256 content fingerprints.
//! - Atomic replacements (inode change), rename/delete, recreate after delete.
//! - Symlink substitution, hardlink count changes (`nlink > 1`), and permission/mode changes.
//! - Cleanly distinguishes self-saves from external modifications.
//! - Never allows automatic overwrite of dirty unsaved edits.

use crate::os_meta::OsMetadata as Metadata;
use crate::sha256::sha256_file_streaming;
#[cfg(test)]
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

pub const DEFAULT_HASH_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileFingerprint {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub mode: u32,
    pub nlink: u64,
    pub is_symlink: bool,
    pub sha256: Option<[u8; 32]>,
    /// R8-D: owner and group (0 where the platform has none).
    pub uid: u32,
    pub gid: u32,
}

impl FileFingerprint {
    pub fn capture(path: &Path, hash_threshold_bytes: u64) -> io::Result<Self> {
        // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
        crate::mount::refuse_known_network(path)?;
        let sym_meta = crate::os_meta::symlink_metadata(path)?;
        let is_symlink = sym_meta.file_type().is_symlink();
        if is_symlink {
            return Ok(Self::from_meta(&sym_meta, true, None));
        }
        let sha256 = if sym_meta.is_file() && sym_meta.len() <= hash_threshold_bytes {
            Some(sha256_file_streaming(path)?)
        } else {
            None
        };
        Ok(Self::from_meta(&sym_meta, false, sha256))
    }

    fn from_meta(meta: &Metadata, is_symlink: bool, sha256: Option<[u8; 32]>) -> Self {
        let (dev, ino, mode, nlink, uid, gid) = (
            meta.dev(),
            meta.ino(),
            meta.mode(),
            meta.nlink(),
            meta.uid(),
            meta.gid(),
        );
        Self {
            dev,
            ino,
            size: meta.len(),
            modified: meta.modified().ok(),
            mode,
            nlink,
            is_symlink,
            sha256,
            uid,
            gid,
        }
    }
}

/// R8-D: exactly what this process's last save published, as reported by
/// the storage layer (`LoadedFile::saved_generation`). A delayed attribute
/// refresh after a network self-save is adopted silently only if it shows
/// exactly this.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SelfSaveExpectation {
    pub sha256: [u8; 32],
    pub size: u64,
    /// Identity of the object the save published (for a direct-SMB save the
    /// server FileId, which smbfs reports as `st_ino`).
    pub dev: u64,
    pub ino: u64,
    /// Modification time of the published object, when known.
    pub modified: Option<SystemTime>,
    /// Compare `modified` at 1 us (direct-SMB times are microseconds).
    pub modified_micros_only: bool,
}

/// R8-D: the pending exemption after a network self-save.
#[derive(Clone, Debug)]
struct PendingSelfSave {
    expect: SelfSaveExpectation,
    /// Mode, owner and group the saved file must still have (captured
    /// before the save, or at registration for a Save As destination).
    mode: u32,
    uid: u32,
    gid: u32,
    until: std::time::Instant,
    /// The single stale-object step (old identity, new size/mtime) was
    /// already adopted.
    stale_step_used: bool,
}

fn same_mtime(a: Option<SystemTime>, b: Option<SystemTime>, micros_only: bool) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            let d = |t: SystemTime| {
                t.duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as i128)
                    .unwrap_or_else(|e| -(e.duration().as_nanos() as i128))
            };
            if micros_only {
                d(a).div_euclid(1000) == d(b).div_euclid(1000)
            } else {
                d(a) == d(b)
            }
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalChangeKind {
    Unchanged,
    ContentModifiedSameSize,
    ContentModified,
    ReplacedAtomically,
    Deleted,
    Recreated,
    SymlinkOrUnsafeChanged,
    PermissionsOrAttributesChanged,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalConflictPolicy {
    /// Clean document with auto-reload enabled may reload on safe external update.
    AutoReloadIfClean,
    /// Always notify user and ask before reloading.
    NotifyOnly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalConflictAction {
    None,
    AutoReloadSafe,
    PreserveBothAndPrompt,
}

/// Tracks a file's identity and content fingerprint for focus-return re-verification,
/// polling, and OS file-watch event confirmation.
#[derive(Clone, Debug)]
pub struct ExternalFileWatcher {
    path: PathBuf,
    baseline: Option<FileFingerprint>,
    was_deleted: bool,
    hash_threshold_bytes: u64,
    policy: ExternalConflictPolicy,
    /// Phase 8-6-2C-S2-R6-C: set by `record_self_save` until the first
    /// observed change. Network clients (macOS smbfs) can keep serving the
    /// pre-save attributes of a name for tens of seconds after a save that
    /// replaced the file through another channel (direct SMB), while a read
    /// already returns the saved bytes. The baseline then pairs stale
    /// attributes with the saved content hash, and the later attribute
    /// refresh must not be reported as an external change when the content
    /// is byte-identical to what this process saved.
    self_save_refresh_until: Option<std::time::Instant>,
    /// Mode/owner/group of the baseline before the last self-save.
    pre_save_attrs: Option<(u32, u32, u32)>,
    /// R8-D: the armed exemption (window + exact expectation).
    pending: Option<PendingSelfSave>,
    /// Phase 8-7-2 (B): the fingerprint the most recent `recheck` observed on
    /// disk (`None` after a deletion). With `NotifyOnly` the baseline keeps
    /// the pre-change state, so a conflict must bind THIS observation, not
    /// the baseline, as the disk state the user approves.
    last_observed: Option<FileFingerprint>,
}

/// How long after a network-mount self-save a delayed attribute refresh is
/// still attributed to that save (observed smbfs staleness ~30 s).
pub const SELF_SAVE_REFRESH_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);

impl ExternalFileWatcher {
    pub fn watch(path: impl AsRef<Path>, policy: ExternalConflictPolicy) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let baseline = FileFingerprint::capture(&path, DEFAULT_HASH_THRESHOLD_BYTES)?;
        Ok(Self {
            path,
            baseline: Some(baseline),
            was_deleted: false,
            hash_threshold_bytes: DEFAULT_HASH_THRESHOLD_BYTES,
            policy,
            self_save_refresh_until: None,
            pre_save_attrs: None,
            pending: None,
            last_observed: None,
        })
    }

    /// R6-C: a fresh watcher for the destination of a Save As (including an
    /// approved overwrite) that this process has just written on a network
    /// mount. The registration capture can pair stale smbfs attributes with
    /// the saved bytes exactly like [`Self::record_self_save_on_network_mount`],
    /// so the same single-use, content-identical refresh exemption applies.
    pub fn watch_after_network_self_save(
        path: impl AsRef<Path>,
        policy: ExternalConflictPolicy,
    ) -> io::Result<Self> {
        let mut w = Self::watch(path, policy)?;
        w.self_save_refresh_until = Some(std::time::Instant::now() + SELF_SAVE_REFRESH_WINDOW);
        Ok(w)
    }

    /// R7 (IA-05) / R8-D: pins the baseline to what THIS process saved.
    /// The captured baseline's content hash (when it has one) is replaced by
    /// the saved bytes' SHA-256, so a change made between the save and the
    /// capture is reported. For a network self-save it also arms the single
    /// refresh exemption with the exact expectation (content, size, the
    /// published object's identity and mtime, and the unchanged mode, owner
    /// and group); see `recheck`.
    pub fn pin_self_save(&mut self, expect: SelfSaveExpectation) {
        if let Some(baseline) = self.baseline.as_mut()
            && baseline.sha256.is_some()
        {
            baseline.sha256 = Some(expect.sha256);
        }
        let Some(until) = self.self_save_refresh_until.take() else {
            return;
        };
        let (mode, uid, gid) = match (self.pre_save_attrs, self.baseline.as_ref()) {
            (Some(a), _) => a,
            (None, Some(b)) => (b.mode, b.uid, b.gid),
            (None, None) => return,
        };
        self.pending = Some(PendingSelfSave {
            expect,
            mode,
            uid,
            gid,
            until,
            stale_step_used: false,
        });
    }

    pub fn baseline(&self) -> Option<&FileFingerprint> {
        self.baseline.as_ref()
    }

    /// The fingerprint observed on disk by the most recent [`Self::recheck`]
    /// (`None` before the first recheck and after the file was found
    /// deleted). Read it under the same lock as the `recheck` call it
    /// belongs to.
    pub fn last_observed(&self) -> Option<&FileFingerprint> {
        self.last_observed.as_ref()
    }

    /// The path this watcher was registered for (immutable; a Save As to a new
    /// path registers a fresh watcher instead of retargeting this one).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Updates baseline immediately after a verified self-save so the process does not
    /// misclassify its own save as an external modification.
    pub fn record_self_save(&mut self) -> io::Result<()> {
        let pre = self.baseline.as_ref().map(|b| (b.mode, b.uid, b.gid));
        let fp = FileFingerprint::capture(&self.path, self.hash_threshold_bytes)?;
        self.baseline = Some(fp);
        self.was_deleted = false;
        self.self_save_refresh_until = None;
        self.pending = None;
        self.pre_save_attrs = pre;
        Ok(())
    }

    /// Phase 8-7-2 (B): after an approved discard & reload, the document holds
    /// exactly the content of `loaded` (the fingerprint the reload verified).
    /// It becomes the baseline as is; re-capturing the disk instead would
    /// silently absorb a change made between the reload and the capture.
    pub fn adopt_reloaded(&mut self, loaded: FileFingerprint) {
        self.baseline = Some(loaded);
        self.was_deleted = false;
        self.self_save_refresh_until = None;
        self.pending = None;
        self.pre_save_attrs = None;
        self.last_observed = None;
    }

    /// Like [`Self::record_self_save`], for a document on a network mount
    /// whose client may keep serving pre-save attributes (macOS smbfs). The
    /// first change observed within [`SELF_SAVE_REFRESH_WINDOW`] is adopted
    /// silently only when its content hash is byte-identical to the
    /// self-save baseline (see `recheck`).
    pub fn record_self_save_on_network_mount(&mut self) -> io::Result<()> {
        self.record_self_save()?;
        self.self_save_refresh_until = Some(std::time::Instant::now() + SELF_SAVE_REFRESH_WINDOW);
        Ok(())
    }

    /// Re-verifies the target file on disk (focus return, poll tick, or OS watcher notification).
    /// When `is_dirty` is true, NEVER returns `AutoReloadSafe` — always preserves both versions
    /// and prompts the user (`PreserveBothAndPrompt`).
    pub fn recheck(
        &mut self,
        is_dirty: bool,
    ) -> io::Result<(ExternalChangeKind, ExternalConflictAction)> {
        self.last_observed = None;
        let current = match FileFingerprint::capture(&self.path, self.hash_threshold_bytes) {
            Ok(fp) => fp,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.was_deleted = true;
                self.self_save_refresh_until = None;
                self.pending = None;
                return Ok((
                    ExternalChangeKind::Deleted,
                    ExternalConflictAction::PreserveBothAndPrompt,
                ));
            }
            Err(e) => return Err(e),
        };
        self.last_observed = Some(current.clone());

        if self.was_deleted {
            self.was_deleted = false;
            self.baseline = Some(current);
            return Ok((
                ExternalChangeKind::Recreated,
                ExternalConflictAction::PreserveBothAndPrompt,
            ));
        }

        let Some(prev) = &self.baseline else {
            self.baseline = Some(current);
            return Ok((ExternalChangeKind::Unchanged, ExternalConflictAction::None));
        };

        let kind = if current.is_symlink
            || (!prev.is_symlink && current.nlink > 1 && prev.nlink == 1)
        {
            ExternalChangeKind::SymlinkOrUnsafeChanged
        } else if current.dev != prev.dev || current.ino != prev.ino {
            ExternalChangeKind::ReplacedAtomically
        } else if current.size != prev.size {
            ExternalChangeKind::ContentModified
        } else if current.sha256.is_some() && prev.sha256.is_some() && current.sha256 != prev.sha256
        {
            // Same size (and possibly same mtime!) — caught by SHA-256 content fingerprint.
            ExternalChangeKind::ContentModifiedSameSize
        } else if current.modified != prev.modified {
            ExternalChangeKind::ContentModified
        } else if current.mode != prev.mode || current.uid != prev.uid || current.gid != prev.gid {
            ExternalChangeKind::PermissionsOrAttributesChanged
        } else {
            ExternalChangeKind::Unchanged
        };

        if kind == ExternalChangeKind::Unchanged {
            return Ok((ExternalChangeKind::Unchanged, ExternalConflictAction::None));
        }

        // R8-D: a delayed attribute refresh of this process's own network
        // save (stale smbfs cache) is adopted silently only when the current
        // view is EXACTLY what the save published: the saved content (SHA-256
        // of the captured hash, or hashed on demand above the hash
        // threshold) and size, the published object's mtime, the unchanged
        // mode/owner/group, a single link and no symlink, and either
        //   * the published object's identity (dev + FileId), which ends the
        //     exemption, or
        //   * once, the stale identity the baseline still shows (smbfs first
        //     refreshes size/mtime of the old name, R7 smbfs stat log).
        // Anything else and any change once the published identity was seen
        // is classified normally. There is no count- or time-only exemption.
        //
        // R8-FC-R1 (R1-03, FINDING-C): the window bounds only the stale
        // step. The published identity is not a time-based exemption: it is
        // the server FileId the save obtained through its own handle, and
        // with the exact size, mtime, content, mode/owner/group it proves
        // the object is the one this process published. So when the first
        // recheck happens only after the window while the baseline still
        // shows the old (stale) identity, that exact published object is
        // still adopted (once; it ends the exemption). The stale identity is
        // never adopted after the window, a third-party object (other
        // FileId) never, and identical content alone never.
        if let Some(pending) = self.pending.take() {
            // Monotonic clock: a wall-clock change cannot reopen the window.
            let in_window = std::time::Instant::now() <= pending.until;
            if kind != ExternalChangeKind::SymlinkOrUnsafeChanged {
                let exp = &pending.expect;
                let baseline_stale = !(prev.dev == exp.dev && prev.ino == exp.ino);
                let published = current.dev == exp.dev
                    && current.ino == exp.ino
                    && (in_window || baseline_stale);
                let stale_same_object = in_window
                    && !pending.stale_step_used
                    && current.dev == prev.dev
                    && current.ino == prev.ino
                    && baseline_stale;
                let attrs_ok = !current.is_symlink
                    && current.nlink == 1
                    && current.mode == pending.mode
                    && current.uid == pending.uid
                    && current.gid == pending.gid
                    && current.size == exp.size
                    && same_mtime(current.modified, exp.modified, exp.modified_micros_only);
                if (published || stale_same_object)
                    && attrs_ok
                    && self.content_is(&current, &exp.sha256)?
                {
                    self.baseline = Some(current);
                    if !published {
                        self.pending = Some(PendingSelfSave {
                            stale_step_used: true,
                            ..pending
                        });
                    }
                    return Ok((ExternalChangeKind::Unchanged, ExternalConflictAction::None));
                }
            }
        }

        let action = match (is_dirty, kind, self.policy) {
            (true, _, _) => ExternalConflictAction::PreserveBothAndPrompt,
            (
                false,
                ExternalChangeKind::ContentModified
                | ExternalChangeKind::ContentModifiedSameSize
                | ExternalChangeKind::ReplacedAtomically,
                ExternalConflictPolicy::AutoReloadIfClean,
            ) => {
                self.baseline = Some(current);
                ExternalConflictAction::AutoReloadSafe
            }
            _ => ExternalConflictAction::PreserveBothAndPrompt,
        };

        Ok((kind, action))
    }

    /// Whether the current file's content is exactly `sha256`: the captured
    /// hash when there is one, else a bounded streaming hash on demand.
    fn content_is(&self, current: &FileFingerprint, sha256: &[u8; 32]) -> io::Result<bool> {
        if let Some(h) = current.sha256 {
            return Ok(h == *sha256);
        }
        if current.is_symlink {
            return Ok(false);
        }
        match sha256_file_streaming(&self.path) {
            Ok(actual) => Ok(actual == *sha256),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod r8d_self_save_refresh_tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn dir(label: &str) -> PathBuf {
        let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let d = base.join(format!("momiji-r8d-watch-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Creates the "published" object at a staging name and returns the
    /// exact expectation a save would report for it.
    fn publish_staged(d: &Path, bytes: &[u8]) -> (PathBuf, SelfSaveExpectation) {
        let staged = d.join("published.tmp");
        fs::write(&staged, bytes).unwrap();
        let m = crate::os_meta::metadata(&staged).unwrap();
        let expect = SelfSaveExpectation {
            sha256: crate::sha256::sha256_bytes(bytes),
            size: m.len(),
            dev: m.dev(),
            ino: m.ino(),
            modified: m.modified().ok(),
            modified_micros_only: false,
        };
        (staged, expect)
    }

    /// The baseline still shows the OLD object (stale network view).
    fn armed(path: &Path, old: &[u8], threshold: u64) -> ExternalFileWatcher {
        fs::write(path, old).unwrap();
        let mut w = ExternalFileWatcher::watch(path, ExternalConflictPolicy::NotifyOnly).unwrap();
        w.hash_threshold_bytes = threshold;
        w.record_self_save_on_network_mount().unwrap();
        w
    }

    /// smbfs step 1: the old object shows the new size, content and mtime.
    fn stale_step(path: &Path, bytes: &[u8], expect: &SelfSaveExpectation) {
        fs::write(path, bytes).unwrap();
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(expect.modified.unwrap()).unwrap();
    }

    #[test]
    fn r8d_two_step_refresh_of_own_save_is_absorbed_exactly_once() {
        let d = dir("two-step");
        let path = d.join("doc.txt");
        let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
        let (staged, expect) = publish_staged(&d, b"SAVED-NEW");
        w.pin_self_save(expect);
        stale_step(&path, b"SAVED-NEW", &expect);
        assert_eq!(w.recheck(true).unwrap().0, ExternalChangeKind::Unchanged);
        fs::rename(&staged, &path).unwrap();
        assert_eq!(w.recheck(true).unwrap().0, ExternalChangeKind::Unchanged);
        // The exemption ended at the published identity: an identical-bytes
        // replacement is now reported.
        let (staged2, _) = publish_staged(&d, b"SAVED-NEW");
        fs::rename(&staged2, &path).unwrap();
        assert_eq!(
            w.recheck(true).unwrap().0,
            ExternalChangeKind::ReplacedAtomically
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn r8d_identical_content_from_another_object_is_reported() {
        let d = dir("third-object");
        let path = d.join("doc.txt");
        let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
        let (_staged, expect) = publish_staged(&d, b"SAVED");
        w.pin_self_save(expect);
        // A third party puts the very same bytes at the name (other FileId).
        let tmp = d.join("third.tmp");
        fs::write(&tmp, b"SAVED").unwrap();
        fs::rename(&tmp, &path).unwrap();
        assert_eq!(
            w.recheck(false).unwrap().0,
            ExternalChangeKind::ReplacedAtomically
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn r8d_permission_change_of_published_object_is_reported() {
        let d = dir("chmod");
        let path = d.join("doc.txt");
        let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
        let (staged, expect) = publish_staged(&d, b"SAVED");
        w.pin_self_save(expect);
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o666)).unwrap();
        fs::rename(&staged, &path).unwrap();
        assert_ne!(w.recheck(false).unwrap().0, ExternalChangeKind::Unchanged);
        // Same inode, permission change only (no refresh pending).
        let mut w2 = ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            w2.recheck(false).unwrap().0,
            ExternalChangeKind::PermissionsOrAttributesChanged
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn r8d_same_object_steps_are_absorbed_at_most_once() {
        let d = dir("same-twice");
        let path = d.join("doc.txt");
        let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
        let (_staged, expect) = publish_staged(&d, b"SAVED");
        w.pin_self_save(expect);
        stale_step(&path, b"SAVED", &expect);
        assert_eq!(w.recheck(true).unwrap().0, ExternalChangeKind::Unchanged);
        // A second change of the same object (touch to another mtime and
        // back to identical bytes) is not absorbed.
        fs::write(&path, b"SAVEX").unwrap();
        assert_ne!(w.recheck(true).unwrap().0, ExternalChangeKind::Unchanged);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn r8d_same_content_with_other_mtime_is_reported() {
        let d = dir("mtime");
        let path = d.join("doc.txt");
        let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
        let (staged, expect) = publish_staged(&d, b"SAVED");
        w.pin_self_save(expect);
        let f = fs::OpenOptions::new().write(true).open(&staged).unwrap();
        f.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
            .unwrap();
        fs::rename(&staged, &path).unwrap();
        assert_ne!(w.recheck(false).unwrap().0, ExternalChangeKind::Unchanged);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn r8d_above_hash_threshold_hashes_on_demand() {
        let d = dir("large");
        let path = d.join("doc.txt");
        let mut w = armed(&path, b"OLD-STALE", 4);
        assert!(w.baseline().unwrap().sha256.is_none());
        let (staged, expect) = publish_staged(&d, b"SAVED-LARGE");
        w.pin_self_save(expect);
        fs::rename(&staged, &path).unwrap();
        assert_eq!(w.recheck(false).unwrap().0, ExternalChangeKind::Unchanged);
        // Different bytes at the published identity are reported.
        let mut w2 = armed(&path, b"OLD-STALE", 4);
        let (staged, mut expect2) = publish_staged(&d, b"SAVED-LARGE");
        expect2.sha256 = crate::sha256::sha256_bytes(b"SOMETHING-ELSE");
        w2.pin_self_save(expect2);
        fs::rename(&staged, &path).unwrap();
        assert_ne!(w2.recheck(false).unwrap().0, ExternalChangeKind::Unchanged);
        let _ = fs::remove_dir_all(&d);
    }

    fn expire(w: &mut ExternalFileWatcher) {
        w.pending.as_mut().unwrap().until =
            std::time::Instant::now() - std::time::Duration::from_secs(1);
    }

    /// R8-FC-R1 (R1-03, FINDING-C): first recheck after the window, baseline
    /// still stale, file now shows exactly the published object: adopted
    /// once. Everything else after the window is reported.
    #[test]
    fn r1_03_published_object_after_window_is_adopted_once() {
        let d = dir("r1-03-after");
        let path = d.join("doc.txt");
        let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
        let (staged, expect) = publish_staged(&d, b"SAVED");
        w.pin_self_save(expect);
        expire(&mut w);
        fs::rename(&staged, &path).unwrap();
        assert_eq!(w.recheck(true).unwrap().0, ExternalChangeKind::Unchanged);
        assert!(w.pending.is_none(), "the exemption ended");
        // Later identical-content replacement by a third party is reported.
        let (staged2, _) = publish_staged(&d, b"SAVED");
        fs::rename(&staged2, &path).unwrap();
        assert_eq!(
            w.recheck(true).unwrap().0,
            ExternalChangeKind::ReplacedAtomically
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn r1_03_after_window_stale_step_third_party_and_attr_changes_are_reported() {
        // Stale step (old identity with the new attributes) after the window.
        {
            let d = dir("r1-03-stale");
            let path = d.join("doc.txt");
            let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
            let (_staged, expect) = publish_staged(&d, b"SAVED");
            w.pin_self_save(expect);
            expire(&mut w);
            stale_step(&path, b"SAVED", &expect);
            assert_ne!(w.recheck(true).unwrap().0, ExternalChangeKind::Unchanged);
            let _ = fs::remove_dir_all(&d);
        }
        // Same-content third-party object after the window.
        {
            let d = dir("r1-03-third");
            let path = d.join("doc.txt");
            let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
            let (_staged, expect) = publish_staged(&d, b"SAVED");
            w.pin_self_save(expect);
            expire(&mut w);
            let tmp = d.join("third.tmp");
            fs::write(&tmp, b"SAVED").unwrap();
            let f = fs::OpenOptions::new().write(true).open(&tmp).unwrap();
            f.set_modified(expect.modified.unwrap()).unwrap();
            fs::rename(&tmp, &path).unwrap();
            assert_eq!(
                w.recheck(false).unwrap().0,
                ExternalChangeKind::ReplacedAtomically
            );
            let _ = fs::remove_dir_all(&d);
        }
        // Published object whose content, mode or mtime changed.
        for case in ["content", "mode", "mtime"] {
            let d = dir(&format!("r1-03-{case}"));
            let path = d.join("doc.txt");
            let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
            let (staged, expect) = publish_staged(&d, b"SAVED");
            w.pin_self_save(expect);
            expire(&mut w);
            match case {
                "content" => {
                    fs::write(&staged, b"SAVEX").unwrap();
                    let f = fs::OpenOptions::new().write(true).open(&staged).unwrap();
                    f.set_modified(expect.modified.unwrap()).unwrap();
                }
                "mode" => fs::set_permissions(&staged, fs::Permissions::from_mode(0o666)).unwrap(),
                _ => {
                    let f = fs::OpenOptions::new().write(true).open(&staged).unwrap();
                    f.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(9))
                        .unwrap();
                }
            }
            fs::rename(&staged, &path).unwrap();
            assert_ne!(
                w.recheck(false).unwrap().0,
                ExternalChangeKind::Unchanged,
                "{case}"
            );
            let _ = fs::remove_dir_all(&d);
        }
        // After the published identity was seen in the window, a later stale
        // view is not re-adopted, in or after the window.
        {
            let d = dir("r1-03-seen");
            let path = d.join("doc.txt");
            let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
            let (staged, expect) = publish_staged(&d, b"SAVED");
            w.pin_self_save(expect);
            fs::rename(&staged, &path).unwrap();
            assert_eq!(w.recheck(false).unwrap().0, ExternalChangeKind::Unchanged);
            assert!(w.pending.is_none());
            fs::write(&path, b"CHANGED").unwrap();
            assert_ne!(w.recheck(false).unwrap().0, ExternalChangeKind::Unchanged);
            let _ = fs::remove_dir_all(&d);
        }
        // Consecutive saves: only the latest save's object is expected.
        {
            let d = dir("r1-03-consecutive");
            let path = d.join("doc.txt");
            let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
            let (staged1, expect1) = publish_staged(&d, b"SAVE-1");
            w.pin_self_save(expect1);
            w.record_self_save_on_network_mount().unwrap();
            let staged2 = d.join("published2.tmp");
            fs::write(&staged2, b"SAVE-2").unwrap();
            let m = crate::os_meta::metadata(&staged2).unwrap();
            let expect2 = SelfSaveExpectation {
                sha256: crate::sha256::sha256_bytes(b"SAVE-2"),
                size: m.len(),
                dev: m.dev(),
                ino: m.ino(),
                modified: m.modified().ok(),
                modified_micros_only: false,
            };
            w.pin_self_save(expect2);
            expire(&mut w);
            // The first save's object is not the expected one any more.
            fs::rename(&staged1, &path).unwrap();
            assert_ne!(w.recheck(false).unwrap().0, ExternalChangeKind::Unchanged);
            let _ = fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn r8d_after_window_other_object_is_reported_and_local_saves_get_none() {
        let d = dir("expire");
        let path = d.join("doc.txt");
        let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
        let (staged, expect) = publish_staged(&d, b"OTHER");
        w.pin_self_save(SelfSaveExpectation {
            sha256: crate::sha256::sha256_bytes(b"SAVED"),
            ..expect
        });
        expire(&mut w);
        // R1-03: after the window, an object that is not exactly the
        // published one is reported (published-object adoption is covered
        // by r1_03_*).
        fs::rename(&staged, &path).unwrap();
        assert_eq!(
            w.recheck(true).unwrap().0,
            ExternalChangeKind::ReplacedAtomically
        );
        // Local self-save: pinning arms nothing.
        fs::write(&path, b"OLD").unwrap();
        let mut l = ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly).unwrap();
        l.record_self_save().unwrap();
        let (staged, expect) = publish_staged(&d, b"SAVED");
        l.pin_self_save(expect);
        fs::rename(&staged, &path).unwrap();
        assert_eq!(
            l.recheck(true).unwrap().0,
            ExternalChangeKind::ReplacedAtomically
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn r8d_unchanged_polls_keep_the_exemption() {
        let d = dir("polls");
        let path = d.join("doc.txt");
        // A stale network view reads the saved bytes with old attributes.
        let mut w = armed(&path, b"SAVED", DEFAULT_HASH_THRESHOLD_BYTES);
        let (staged, expect) = publish_staged(&d, b"SAVED");
        w.pin_self_save(expect);
        for _ in 0..3 {
            assert_eq!(w.recheck(true).unwrap().0, ExternalChangeKind::Unchanged);
        }
        fs::rename(&staged, &path).unwrap();
        assert_eq!(w.recheck(true).unwrap().0, ExternalChangeKind::Unchanged);
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn r8d_symlink_and_deletion_are_never_adopted() {
        let d = dir("link");
        let path = d.join("doc.txt");
        let mut w = armed(&path, b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
        let (staged, expect) = publish_staged(&d, b"SAVED");
        w.pin_self_save(expect);
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&staged, &path).unwrap();
        assert_eq!(
            w.recheck(false).unwrap().0,
            ExternalChangeKind::SymlinkOrUnsafeChanged
        );
        let mut w2 = armed(&d.join("doc2.txt"), b"OLD", DEFAULT_HASH_THRESHOLD_BYTES);
        w2.pin_self_save(expect);
        fs::remove_file(d.join("doc2.txt")).unwrap();
        assert_eq!(w2.recheck(false).unwrap().0, ExternalChangeKind::Deleted);
        fs::rename(&staged, d.join("doc2.txt")).unwrap();
        assert_eq!(w2.recheck(false).unwrap().0, ExternalChangeKind::Recreated);
        let _ = fs::remove_dir_all(&d);
    }

    /// Save As destination: the registration capture may show stale
    /// attributes; only the exact published object is adopted, and a change
    /// right after the save (other content) is reported (R7 IA-05).
    #[test]
    fn r8d_save_as_destination_adopts_only_the_published_object() {
        let d = dir("saveas");
        let path = d.join("doc.txt");
        fs::write(&path, b"STALE").unwrap();
        let mut w = ExternalFileWatcher::watch_after_network_self_save(
            &path,
            ExternalConflictPolicy::NotifyOnly,
        )
        .unwrap();
        let (staged, expect) = publish_staged(&d, b"SAVED");
        w.pin_self_save(expect);
        fs::rename(&staged, &path).unwrap();
        assert_eq!(w.recheck(true).unwrap().0, ExternalChangeKind::Unchanged);
        // IA-05: content differing from what we saved is never adopted.
        fs::write(&path, b"THIRD PARTY CHANGED IT").unwrap();
        let mut w2 = ExternalFileWatcher::watch_after_network_self_save(
            &path,
            ExternalConflictPolicy::NotifyOnly,
        )
        .unwrap();
        w2.pin_self_save(SelfSaveExpectation {
            sha256: crate::sha256::sha256_bytes(b"SAVED"),
            ..expect
        });
        assert_ne!(w2.recheck(false).unwrap().0, ExternalChangeKind::Unchanged);
        let _ = fs::remove_dir_all(&d);
    }
}

/// Phase 8-7-2 (B): a conflict raised from `recheck` must bind the disk state
/// that recheck observed. With `NotifyOnly` the baseline keeps the pre-change
/// state, so the baseline must never be used as the approved fingerprint.
#[cfg(test)]
mod p8_7_2_observed_fingerprint_tests {
    use super::*;

    fn dir(label: &str) -> PathBuf {
        let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let d = base.join(format!("momiji-p872-watch-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn capture(path: &Path) -> FileFingerprint {
        FileFingerprint::capture(path, DEFAULT_HASH_THRESHOLD_BYTES).unwrap()
    }

    #[test]
    fn p872_observed_is_current_disk_state_and_baseline_is_kept() {
        for dirty in [false, true] {
            let d = dir(if dirty { "dirty" } else { "clean" });
            let path = d.join("doc.txt");
            fs::write(&path, b"before").unwrap();
            let mut w =
                ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly).unwrap();
            assert!(w.last_observed().is_none());
            let before = w.baseline().cloned().unwrap();
            fs::write(&path, b"changed externally").unwrap();
            let (kind, action) = w.recheck(dirty).unwrap();
            assert_eq!(kind, ExternalChangeKind::ContentModified);
            assert_eq!(action, ExternalConflictAction::PreserveBothAndPrompt);
            // The baseline still is the pre-change state (NotifyOnly) ...
            assert_eq!(w.baseline(), Some(&before));
            // ... and the observation is exactly what is on disk now.
            let now = capture(&path);
            assert_eq!(w.last_observed(), Some(&now));
            assert_ne!(now.sha256, before.sha256);
            let _ = fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn p872_observed_follows_each_later_change() {
        let d = dir("later");
        let path = d.join("doc.txt");
        fs::write(&path, b"v1").unwrap();
        let mut w = ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly).unwrap();
        fs::write(&path, b"v2-longer").unwrap();
        w.recheck(true).unwrap();
        let first = w.last_observed().cloned().unwrap();
        // Same size as v2: only the content hash differs.
        fs::write(&path, b"v3-longer").unwrap();
        let (kind, _) = w.recheck(true).unwrap();
        assert_eq!(kind, ExternalChangeKind::ContentModified);
        let second = w.last_observed().cloned().unwrap();
        assert_ne!(first.sha256, second.sha256);
        assert_eq!(second, capture(&path));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn p872_observed_is_none_after_deletion_and_new_object_after_replace() {
        let d = dir("del-replace");
        let path = d.join("doc.txt");
        fs::write(&path, b"orig").unwrap();
        let mut w = ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly).unwrap();
        fs::write(&path, b"edit").unwrap();
        w.recheck(true).unwrap();
        assert!(w.last_observed().is_some());
        fs::remove_file(&path).unwrap();
        assert_eq!(w.recheck(true).unwrap().0, ExternalChangeKind::Deleted);
        assert!(w.last_observed().is_none());
        // Recreated, then replaced atomically: the observation is the new object.
        fs::write(&path, b"recreated").unwrap();
        assert_eq!(w.recheck(true).unwrap().0, ExternalChangeKind::Recreated);
        let staged = d.join("staged.tmp");
        fs::write(&staged, b"replacement").unwrap();
        let staged_ino = crate::os_meta::metadata(&staged).unwrap().ino();
        fs::rename(&staged, &path).unwrap();
        assert_eq!(
            w.recheck(true).unwrap().0,
            ExternalChangeKind::ReplacedAtomically
        );
        assert_eq!(w.last_observed().map(|f| f.ino), Some(staged_ino));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn p872_adopted_reload_baseline_detects_a_later_change() {
        let d = dir("adopt");
        let path = d.join("doc.txt");
        fs::write(&path, b"v1").unwrap();
        let mut w = ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly).unwrap();
        fs::write(&path, b"v2 reloaded").unwrap();
        w.recheck(true).unwrap();
        let approved = w.last_observed().cloned().unwrap();
        // A change lands after the reload verified `approved` ...
        fs::write(&path, b"v3 right after reload").unwrap();
        w.adopt_reloaded(approved.clone());
        assert_eq!(w.baseline(), Some(&approved));
        // ... and is still reported (a fresh capture would have absorbed it).
        assert_eq!(
            w.recheck(true).unwrap().0,
            ExternalChangeKind::ContentModified
        );
        // The exact loaded state itself is not a change.
        let mut w2 = ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly).unwrap();
        w2.adopt_reloaded(capture(&path));
        assert_eq!(w2.recheck(false).unwrap().0, ExternalChangeKind::Unchanged);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn p872_unsafe_link_is_observed_as_unsafe() {
        let d = dir("hardlink");
        let path = d.join("doc.txt");
        fs::write(&path, b"orig").unwrap();
        let mut w = ExternalFileWatcher::watch(&path, ExternalConflictPolicy::NotifyOnly).unwrap();
        fs::hard_link(&path, d.join("alias.txt")).unwrap();
        assert_eq!(
            w.recheck(true).unwrap().0,
            ExternalChangeKind::SymlinkOrUnsafeChanged
        );
        // The conflict actions refuse an observation with nlink != 1.
        assert_eq!(w.last_observed().map(|f| f.nlink), Some(2));
        let _ = fs::remove_dir_all(&d);
    }
}
