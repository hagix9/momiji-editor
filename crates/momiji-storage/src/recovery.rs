//! Phase 7 versioned autosave, generational backups, crash recovery, and session persistence
//! (`S53` / `AT-S53` / `SAVE-01` / §9 / §10).
//!
//! Safety invariants:
//! - Private data directory enforced at `0o700`, files at `0o600` (on Unix).
//! - Autosave writes versioned working copies to the private area; never overwrites original files.
//! - Every recovery generation carries a SHA-256 checksum; partial/corrupt generations are detected
//!   and surfaced as `CorruptOrPartial` without silent deletion.
//! - Ambiguous generations (where source file changed externally) are preserved for user choice.
//! - Multi-instance exclusion via atomic `create_new` lock file.
//! - Session restoration never eagerly loads large files and never creates missing files.

use crate::codec::{Encoding, LineEnding};
use crate::sha256::{sha256_file_streaming, sha256_hex};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

mod ledger;
pub use ledger::{DraftSource, DraftTicket};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

pub const DEFAULT_MAX_BACKUP_GENERATIONS: usize = 5;
pub const DEFAULT_MAX_BACKUP_TOTAL_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB
pub const DEFAULT_MAX_RECOVERY_GENERATIONS_PER_DOC: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryStage {
    Draft,
    PendingCommit,
    Committed,
}

impl RecoveryStage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::PendingCommit => "pending_commit",
            Self::Committed => "committed",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "draft" => Some(Self::Draft),
            "pending_commit" => Some(Self::PendingCommit),
            "committed" => Some(Self::Committed),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AutosaveMeta {
    pub doc_id: String,
    pub generation: u64,
    pub source_path: Option<PathBuf>,
    pub source_sha256: Option<String>,
    pub pending_new_sha256: Option<String>,
    pub encoding: Encoding,
    pub has_bom: bool,
    pub line_ending: LineEnding,
    pub doc_revision: u64,
    pub is_untitled: bool,
    pub content_sha256: String,
    pub saved_unix_secs: u64,
    pub stage: RecoveryStage,
    /// Phase 10-1: the start of the program that wrote the record. Revisions are counted from 0
    /// at every start, so only records of one start can be compared by them. `None`: written
    /// by an earlier version (which ignores this field when it reads a newer record).
    pub start_id: Option<String>,
    /// Phase 10-1-R1: the records of earlier starts, as generation and SHA-256 of the text, that
    /// the user restored into the document before this text was taken. This is the only proof
    /// that a text of another start is an earlier state of this one: neither a generation nor a
    /// revision says so. An earlier version ignores this field.
    pub covers: Vec<(u64, String)>,
}

impl AutosaveMeta {
    /// Whether both records are of one start of the program and this text is not newer.
    fn is_no_newer_in_the_same_start(&self, other: &Self) -> bool {
        self.start_id.is_some()
            && self.start_id == other.start_id
            && self.generation <= other.generation
            && self.doc_revision <= other.doc_revision
    }

    /// Whether `newer` names this record as restored into its document.
    fn is_named_by(&self, newer: &Self) -> bool {
        newer
            .covers
            .iter()
            .any(|(g, sha)| *g == self.generation && *sha == self.content_sha256)
    }

    /// Whether the text of this record is proved to be the text of `restored`, or an earlier
    /// state of it, where the user chose `restored` among the candidates of the same document.
    /// Not proved: a record of an earlier version (its generations did not follow the order of
    /// the texts, and it does not say which start wrote it), one of another start that
    /// `restored` does not name, and an unsettled save to another place. Those stay.
    pub fn is_covered_by_the_restored(&self, restored: &Self) -> bool {
        let same_place = self.source_path == restored.source_path;
        let same_record = self.generation == restored.generation;
        let same_text = self.content_sha256 == restored.content_sha256 && same_place;
        let earlier = self.is_no_newer_in_the_same_start(restored)
            && (self.stage == RecoveryStage::Draft || same_place);
        self.doc_id == restored.doc_id
            && (same_record || same_text || earlier || self.is_named_by(restored))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryCandidateStatus {
    /// Checksum verified and source file matches baseline (or untitled).
    Valid,
    /// Metadata or payload file is truncated, malformed, or checksum-mismatched.
    CorruptOrPartial,
    /// Source file was modified or deleted externally after this draft was taken; user must choose.
    AmbiguousSourceChanged,
    /// Normal save started (`PendingCommit`) before crash; destination and draft must be compared.
    InterruptedNormalSave,
}

#[derive(Clone, Debug)]
pub struct RecoveryCandidate {
    pub meta: Option<AutosaveMeta>,
    pub meta_path: PathBuf,
    pub content_path: PathBuf,
    pub status: RecoveryCandidateStatus,
    pub recovered_content: Option<Vec<u8>>,
}

#[derive(Debug)]
pub enum RecoveryError {
    Io(io::Error),
    InvalidDocId(String),
    UnsafePath(String),
    InstanceLocked(PathBuf),
}

impl fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "recovery I/O error: {e}"),
            Self::InvalidDocId(id) => write!(f, "invalid document id: {id}"),
            Self::UnsafePath(msg) => write!(f, "unsafe recovery path: {msg}"),
            Self::InstanceLocked(p) => write!(
                f,
                "recovery store locked by another instance: {}",
                p.display()
            ),
        }
    }
}

impl std::error::Error for RecoveryError {}

impl From<io::Error> for RecoveryError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Exclusive OS-backed RAII lock (`flock(LOCK_EX | LOCK_NB)` on macOS) protecting multi-instance
/// access to a recovery/session root. Automatically released by the OS kernel on SIGKILL/crash
/// without relying on `Drop` or PID reuse checks.
pub struct InstanceLock {
    path: PathBuf,
    _file: File,
}

impl InstanceLock {
    pub fn acquire(lock_path: PathBuf) -> Result<Self, RecoveryError> {
        let Some(mut file) = crate::file::try_lock_exclusive_file(&lock_path)? else {
            return Err(RecoveryError::InstanceLocked(lock_path));
        };
        let now = unix_secs_now();
        let _ = file.set_len(0);
        // Phase 10-4: not flushed to the disk. The lock is the open file; this text is only for a
        // person who looks, and waiting for a busy disk here held up every start.
        let _ = writeln!(file, "pid={}\ntimestamp={now}", std::process::id());
        Ok(Self {
            path: lock_path,
            _file: file,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

// macOS and Windows: the lock is the open file itself, so its name can stay.
#[cfg(not(any(target_os = "macos", windows)))]
impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Manages private `0o700` recovery/autosave/backup directories and crash recovery state.
pub struct RecoveryStore {
    root: PathBuf,
    autosave_dir: PathBuf,
    backup_dir: PathBuf,
    max_recovery_gens_per_doc: usize,
    max_backup_gens: usize,
    max_backup_total_bytes: u64,
    ledger: ledger::Ledger,
    start_id: String,
}

impl RecoveryStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, RecoveryError> {
        let root = root.as_ref().to_path_buf();
        ensure_private_dir(&root)?;
        let autosave_dir = root.join("autosave");
        let backup_dir = root.join("backups");
        ensure_private_dir(&autosave_dir)?;
        ensure_private_dir(&backup_dir)?;
        Ok(Self {
            root,
            autosave_dir,
            backup_dir,
            max_recovery_gens_per_doc: DEFAULT_MAX_RECOVERY_GENERATIONS_PER_DOC,
            max_backup_gens: DEFAULT_MAX_BACKUP_GENERATIONS,
            max_backup_total_bytes: DEFAULT_MAX_BACKUP_TOTAL_BYTES,
            ledger: ledger::Ledger::default(),
            start_id: new_start_id(),
        })
    }

    pub fn with_limits(
        mut self,
        max_recovery_gens_per_doc: usize,
        max_backup_gens: usize,
        max_backup_total_bytes: u64,
    ) -> Self {
        self.max_recovery_gens_per_doc = max_recovery_gens_per_doc.max(1);
        self.max_backup_gens = max_backup_gens.max(1);
        self.max_backup_total_bytes = max_backup_total_bytes.max(1024);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn autosave_dir(&self) -> &Path {
        &self.autosave_dir
    }

    pub fn backup_dir(&self) -> &Path {
        &self.backup_dir
    }

    pub fn acquire_instance_lock(&self) -> Result<InstanceLock, RecoveryError> {
        InstanceLock::acquire(self.root.join("instance.lock"))
    }

    /// Computes the next strictly-monotonic, collision-free generation number for `doc_id`
    /// by scanning existing autosave and backup files on disk (`max_existing + 1`).
    /// Prevents generation collisions across restarts without touching existing recovery data.
    pub fn next_generation_for_doc(&self, doc_id: &str) -> Result<u64, RecoveryError> {
        validate_doc_id(doc_id)?;
        let mut max_gen = 0u64;
        for dir in [&self.autosave_dir, &self.backup_dir] {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str()
                        && let Some((id, generation, _ext)) = parse_autosave_filename(name)
                        && id == doc_id
                    {
                        max_gen = max_gen.max(generation);
                    }
                }
            }
        }
        Ok(max_gen.saturating_add(1))
    }

    /// Saves a versioned autosave working copy in the private area without touching the original file.
    #[allow(clippy::too_many_arguments)]
    pub fn write_autosave(
        &self,
        doc_id: &str,
        generation: u64,
        source_path: Option<&Path>,
        source_sha256: Option<&str>,
        encoding: Encoding,
        line_ending: LineEnding,
        content: &[u8],
    ) -> Result<AutosaveMeta, RecoveryError> {
        self.write_autosave_detailed(
            doc_id,
            generation,
            source_path,
            source_sha256,
            encoding,
            false,
            line_ending,
            0,
            content,
        )
    }

    /// Saves a versioned autosave working copy recording BOM and document revision metadata.
    #[allow(clippy::too_many_arguments)]
    pub fn write_autosave_detailed(
        &self,
        doc_id: &str,
        generation: u64,
        source_path: Option<&Path>,
        source_sha256: Option<&str>,
        encoding: Encoding,
        has_bom: bool,
        line_ending: LineEnding,
        doc_revision: u64,
        content: &[u8],
    ) -> Result<AutosaveMeta, RecoveryError> {
        validate_doc_id(doc_id)?;
        self.ledger.saw(doc_id, generation);
        let content_sha256 = sha256_hex(content);
        let meta = AutosaveMeta {
            doc_id: doc_id.to_owned(),
            generation,
            source_path: source_path.map(Path::to_path_buf),
            source_sha256: source_sha256.map(str::to_owned),
            pending_new_sha256: None,
            encoding,
            has_bom,
            line_ending,
            doc_revision,
            is_untitled: source_path.is_none(),
            content_sha256,
            saved_unix_secs: unix_secs_now(),
            stage: RecoveryStage::Draft,
            start_id: Some(self.start_id.clone()),
            covers: self.ledger.restored(doc_id),
        };
        let content_path = self.content_path(doc_id, generation);
        let meta_path = self.meta_path(doc_id, generation);
        write_private_durable_excl(&content_path, content)?;
        write_private_durable_excl(&meta_path, serialize_autosave_meta(&meta).as_bytes())?;
        self.prune_old_draft_generations(&meta);
        Ok(meta)
    }

    /// Streaming variant of [`Self::write_autosave_detailed`] (R6 R5-02): the content is
    /// written through the existing bounded durable-streaming path while hashing exactly the
    /// accepted bytes, so no document-sized `Vec` is materialized. The on-disk format is
    /// identical (same content/meta files and fields). On any mid-stream failure the staging
    /// file is discarded by the durable writer and nothing is published as a recovery draft.
    #[allow(clippy::too_many_arguments)]
    pub fn write_autosave_streaming(
        &self,
        doc_id: &str,
        generation: u64,
        source_path: Option<&Path>,
        source_sha256: Option<&str>,
        encoding: Encoding,
        has_bom: bool,
        line_ending: LineEnding,
        doc_revision: u64,
        content: &dyn Fn(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<AutosaveMeta, RecoveryError> {
        validate_doc_id(doc_id)?;
        self.ledger.saw(doc_id, generation);
        let content_path = self.content_path(doc_id, generation);
        let meta_path = self.meta_path(doc_id, generation);
        let mut hasher = crate::Sha256::new();
        {
            let mut write_hashing = |w: &mut dyn io::Write| -> io::Result<()> {
                let mut hashing = HashingWriter {
                    inner: w,
                    hasher: &mut hasher,
                };
                content(&mut hashing)
            };
            crate::file::write_private_durable_streaming(&content_path, true, &mut write_hashing)
                .map_err(RecoveryError::Io)?;
        }
        let meta = AutosaveMeta {
            doc_id: doc_id.to_owned(),
            generation,
            source_path: source_path.map(Path::to_path_buf),
            source_sha256: source_sha256.map(str::to_owned),
            pending_new_sha256: None,
            encoding,
            has_bom,
            line_ending,
            doc_revision,
            is_untitled: source_path.is_none(),
            content_sha256: crate::sha256::encode_hex(&hasher.finalize()),
            saved_unix_secs: unix_secs_now(),
            stage: RecoveryStage::Draft,
            start_id: Some(self.start_id.clone()),
            covers: self.ledger.restored(doc_id),
        };
        write_private_durable_excl(&meta_path, serialize_autosave_meta(&meta).as_bytes())?;
        self.prune_old_draft_generations(&meta);
        Ok(meta)
    }

    /// Returns true only when a Draft generation for `doc_id` at `doc_revision` exists on
    /// disk and its content verifies against the recorded SHA-256 (streaming hash, bounded
    /// memory). Used at quit time to decide whether an existing autosave may be relied on
    /// instead of writing a fresh one (R6-R1 R6-02): revision equality in memory alone is
    /// never treated as proof of preservation.
    pub fn has_valid_draft(&self, doc_id: &str, doc_revision: u64) -> bool {
        if validate_doc_id(doc_id).is_err() {
            return false;
        }
        let Ok(entries) = fs::read_dir(&self.autosave_dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.ends_with(".meta") {
                continue;
            }
            let Some((id, generation, _ext)) = parse_autosave_filename(name) else {
                continue;
            };
            if id != doc_id {
                continue;
            }
            let meta_path = self.meta_path(doc_id, generation);
            let Ok(raw_meta) = fs::read_to_string(&meta_path) else {
                continue;
            };
            let Some(meta) = parse_autosave_meta(&raw_meta) else {
                continue;
            };
            if meta.stage != RecoveryStage::Draft || meta.doc_revision != doc_revision {
                continue;
            }
            let content_path = self.content_path(doc_id, generation);
            let Ok(digest) = sha256_file_streaming(&content_path) else {
                continue;
            };
            if crate::sha256::encode_hex(&digest) == meta.content_sha256 {
                return true;
            }
        }
        false
    }

    /// Backs up the pre-overwrite ORIGINAL file bytes from disk into the private generational backup
    /// store and returns `(backup_path, original_sha256)`. Never backs up unsaved buffer text as original.
    pub fn backup_original_file_before_overwrite(
        &self,
        doc_id: &str,
        original_path: &Path,
    ) -> Result<(PathBuf, String), RecoveryError> {
        validate_doc_id(doc_id)?;
        let original_bytes = fs::read(original_path)?;
        let original_sha256 = sha256_hex(&original_bytes);
        let backup_gen = self.next_generation_for_doc(doc_id)?;
        let backup_path = self.create_generational_backup(doc_id, backup_gen, &original_bytes)?;
        Ok((backup_path, original_sha256))
    }

    /// Bounded-memory variant of [`Self::backup_original_file_before_overwrite`]: streams the
    /// pre-overwrite ORIGINAL file through a fixed 64 KiB buffer from an `O_NOFOLLOW`-verified
    /// descriptor into the private generational backup store, invoking `progress` after every
    /// chunk (Phase 8-6-2B-R1 B-02). The original is never loaded whole into memory, and a
    /// failure discards only the staging file, never an existing backup.
    pub fn backup_original_file_streaming(
        &self,
        doc_id: &str,
        original_path: &Path,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(PathBuf, String), RecoveryError> {
        validate_doc_id(doc_id)?;
        let parent = original_path.parent().ok_or_else(|| {
            RecoveryError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "original path has no parent directory",
            ))
        })?;
        let name = original_path.file_name().ok_or_else(|| {
            RecoveryError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "original path has no file name",
            ))
        })?;
        let dir = crate::SafeDir::open_root(parent).map_err(|err| {
            RecoveryError::UnsafePath(format!("original directory verification failed: {err}"))
        })?;
        let (mut file, meta) = dir.open_file_nofollow(name).map_err(|err| {
            RecoveryError::Io(io::Error::other(format!(
                "verified original open failed: {err}"
            )))
        })?;
        if meta.kind != crate::DirEntryKind::File {
            return Err(RecoveryError::UnsafePath(
                "original is not a regular file".to_owned(),
            ));
        }
        let backup_gen = self.next_generation_for_doc(doc_id)?;
        let target_name = format!("{doc_id}.gen{backup_gen:06}.bak");
        let target_path = self.backup_dir.join(&target_name);
        let backup_dir = crate::SafeDir::open_root(&self.backup_dir).map_err(|err| {
            RecoveryError::UnsafePath(format!("backup directory verification failed: {err}"))
        })?;
        let mut temp = backup_dir
            .create_temp_exclusive(".momiji-bak-")
            .map_err(|err| RecoveryError::Io(io::Error::other(err.to_string())))?;
        temp.set_mode(0o600)?;
        let mut hasher = crate::Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = io::Read::read(&mut file, &mut buf)?;
            if n == 0 {
                break;
            }
            total = total.checked_add(n as u64).ok_or_else(|| {
                RecoveryError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "backup byte count overflow",
                ))
            })?;
            if total > meta.size {
                return Err(RecoveryError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "original file grew during backup",
                )));
            }
            hasher.update(&buf[..n]);
            io::Write::write_all(temp.file_mut(), &buf[..n])?;
            progress(total);
        }
        if total != meta.size {
            return Err(RecoveryError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "original file shrank during backup",
            )));
        }
        let digest = hasher.finalize();
        temp.sync_all()?;
        backup_dir
            .publish_new_exclusive(&mut temp, std::ffi::OsStr::new(&target_name))
            .map_err(|err| RecoveryError::Io(io::Error::other(err.to_string())))?;
        backup_dir.sync_dir()?;
        self.prune_backups(doc_id)?;
        Ok((target_path, crate::encode_hex(&digest)))
    }

    /// Streams the pre-overwrite ORIGINAL bytes directly from an already-opened, verified
    /// file descriptor (`reader`) into the private generational backup store using a fixed 64 KiB
    /// buffer, verifying both byte count and SHA-256 against `(expected_size, expected_sha256)`.
    /// Fails closed (discarding the staging file without touching any existing backup) on mismatch
    /// or I/O error (A-5 §7.3 / N-A1-03).
    pub fn backup_original_file_from_reader(
        &self,
        doc_id: &str,
        reader: &mut dyn io::Read,
        expected_size: u64,
        expected_sha256: &[u8; 32],
    ) -> Result<(PathBuf, String), RecoveryError> {
        validate_doc_id(doc_id)?;
        let backup_gen = self.next_generation_for_doc(doc_id)?;
        let target_name = format!("{doc_id}.gen{backup_gen:06}.bak");
        let target_path = self.backup_dir.join(&target_name);
        let backup_dir = crate::SafeDir::open_root(&self.backup_dir).map_err(|err| {
            RecoveryError::UnsafePath(format!("backup directory verification failed: {err}"))
        })?;
        let mut temp = backup_dir
            .create_temp_exclusive(".momiji-bak-")
            .map_err(|err| RecoveryError::Io(io::Error::other(err.to_string())))?;
        temp.set_mode(0o600)?;
        let mut hasher = crate::Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total = total.checked_add(n as u64).ok_or_else(|| {
                RecoveryError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "backup byte count overflow",
                ))
            })?;
            if total > expected_size {
                return Err(RecoveryError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "original file grew during backup",
                )));
            }
            hasher.update(&buf[..n]);
            temp.file_mut().write_all(&buf[..n])?;
        }
        let digest = hasher.finalize();
        if total != expected_size || &digest != expected_sha256 {
            return Err(RecoveryError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "original file content changed during backup",
            )));
        }
        temp.sync_all()?;
        backup_dir
            .publish_new_exclusive(&mut temp, std::ffi::OsStr::new(&target_name))
            .map_err(|err| RecoveryError::Io(io::Error::other(err.to_string())))?;
        backup_dir.sync_dir()?;
        self.prune_backups(doc_id)?;
        Ok((target_path, crate::encode_hex(&digest)))
    }

    /// Records a `PendingCommit` journal entry BEFORE replacing the destination file during normal save.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_normal_save_commit(
        &self,
        doc_id: &str,
        generation: u64,
        source_path: &Path,
        original_sha256: &str,
        new_sha256: &str,
        encoding: Encoding,
        line_ending: LineEnding,
        new_content: &[u8],
    ) -> Result<AutosaveMeta, RecoveryError> {
        self.begin_normal_save_commit_detailed(
            doc_id,
            generation,
            source_path,
            original_sha256,
            new_sha256,
            encoding,
            false,
            line_ending,
            0,
            new_content,
        )
    }

    /// Records a `PendingCommit` journal entry with exact encoded-target SHA-256, BOM, and saved revision.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_normal_save_commit_detailed(
        &self,
        doc_id: &str,
        generation: u64,
        source_path: &Path,
        original_sha256: &str,
        new_sha256: &str,
        encoding: Encoding,
        has_bom: bool,
        line_ending: LineEnding,
        doc_revision: u64,
        new_content: &[u8],
    ) -> Result<AutosaveMeta, RecoveryError> {
        validate_doc_id(doc_id)?;
        self.ledger.saw(doc_id, generation);
        let meta = AutosaveMeta {
            doc_id: doc_id.to_owned(),
            generation,
            source_path: Some(source_path.to_path_buf()),
            source_sha256: Some(original_sha256.to_owned()),
            pending_new_sha256: Some(new_sha256.to_owned()),
            encoding,
            has_bom,
            line_ending,
            doc_revision,
            is_untitled: false,
            content_sha256: sha256_hex(new_content),
            saved_unix_secs: unix_secs_now(),
            stage: RecoveryStage::PendingCommit,
            start_id: Some(self.start_id.clone()),
            covers: self.ledger.restored(doc_id),
        };
        write_private_durable_excl(&self.content_path(doc_id, generation), new_content)?;
        write_private_durable_excl(
            &self.meta_path(doc_id, generation),
            serialize_autosave_meta(&meta).as_bytes(),
        )?;
        Ok(meta)
    }

    /// Bounded-memory variant of [`Self::begin_normal_save_commit_detailed`]: the UTF-8 journal
    /// payload is streamed in chunks through `write_utf8` instead of existing as one full
    /// in-memory copy, and `content_sha256` is computed from exactly the streamed bytes
    /// (Phase 8-6-2B-R2 Work B).
    #[allow(clippy::too_many_arguments)]
    pub fn begin_normal_save_commit_streaming(
        &self,
        doc_id: &str,
        generation: u64,
        source_path: &Path,
        original_sha256: &str,
        new_sha256: &str,
        encoding: Encoding,
        has_bom: bool,
        line_ending: LineEnding,
        doc_revision: u64,
        write_utf8: &mut dyn FnMut(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<AutosaveMeta, RecoveryError> {
        validate_doc_id(doc_id)?;
        self.ledger.saw(doc_id, generation);
        let content_path = self.content_path(doc_id, generation);
        let mut hasher = crate::Sha256::new();
        crate::file::write_private_durable_streaming(&content_path, true, &mut |out| {
            let mut hashing = HashingWriter {
                inner: out,
                hasher: &mut hasher,
            };
            write_utf8(&mut hashing)
        })
        .map_err(RecoveryError::Io)?;
        let content_sha256 = crate::encode_hex(&hasher.finalize());
        let meta = AutosaveMeta {
            doc_id: doc_id.to_owned(),
            generation,
            source_path: Some(source_path.to_path_buf()),
            source_sha256: Some(original_sha256.to_owned()),
            pending_new_sha256: Some(new_sha256.to_owned()),
            encoding,
            has_bom,
            line_ending,
            doc_revision,
            is_untitled: false,
            content_sha256,
            saved_unix_secs: unix_secs_now(),
            stage: RecoveryStage::PendingCommit,
            start_id: Some(self.start_id.clone()),
            covers: self.ledger.restored(doc_id),
        };
        write_private_durable_excl(
            &self.meta_path(doc_id, generation),
            serialize_autosave_meta(&meta).as_bytes(),
        )?;
        Ok(meta)
    }

    /// Updates recovery journal AFTER normal save replace + fsync succeeds, safely removing only
    /// obsolete Draft/PendingCommit generations up to `committed_gen` (and `saved_revision` when provided),
    /// NEVER deleting newer autosave drafts created from edits made during the async save!
    pub fn complete_normal_save_commit_for_revision(
        &self,
        doc_id: &str,
        committed_gen: u64,
        saved_revision: Option<u64>,
    ) -> Result<(), RecoveryError> {
        validate_doc_id(doc_id)?;
        // Only prune recovery entries that belong to the SAME destination as the completed
        // save. A completion for one path (e.g. a local Save As rescue) MUST NOT delete a
        // still-running PendingCommit for another path (R1-B01).
        let committed_source_path = fs::read_to_string(self.meta_path(doc_id, committed_gen))
            .ok()
            .and_then(|raw| parse_autosave_meta(&raw))
            .and_then(|m| m.source_path);
        let mut to_remove_gens: Vec<u64> = Vec::new();
        for entry in fs::read_dir(&self.autosave_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if let Some((id, generation, ext)) = parse_autosave_filename(name_str)
                && id == doc_id
                && ext == "meta"
                && generation <= committed_gen
            {
                let meta = fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|raw| parse_autosave_meta(&raw));
                let same_destination = match (&committed_source_path, meta.as_ref()) {
                    (Some(done), Some(candidate)) => candidate.source_path.as_deref() == Some(done),
                    _ => false,
                };
                if !same_destination {
                    continue;
                }
                let should_remove = match saved_revision {
                    None => true,
                    Some(rev) => meta.map(|m| m.doc_revision <= rev).unwrap_or(false),
                };
                if should_remove {
                    to_remove_gens.push(generation);
                }
            }
        }
        for g in to_remove_gens {
            for path in [self.meta_path(doc_id, g), self.content_path(doc_id, g)] {
                if fs::symlink_metadata(&path)
                    .map(|m| m.is_file() && !m.file_type().is_symlink())
                    .unwrap_or(false)
                {
                    let _ = fs::remove_file(path);
                }
            }
        }
        Ok(())
    }

    pub fn complete_normal_save_commit(
        &self,
        doc_id: &str,
        committed_gen: u64,
    ) -> Result<(), RecoveryError> {
        self.complete_normal_save_commit_for_revision(doc_id, committed_gen, None)
    }

    /// Scans the private autosave directory read-only and classifies every generation.
    /// Re-crash resilient: NEVER deletes any candidate during scanning.
    pub fn scan_recovery_candidates(&self) -> Result<Vec<RecoveryCandidate>, RecoveryError> {
        let mut meta_files = Vec::new();
        for entry in fs::read_dir(&self.autosave_dir)? {
            let entry = entry?;
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.ends_with(".meta")
            {
                meta_files.push(path);
            }
        }
        meta_files.sort();

        let mut out = Vec::new();
        for meta_path in meta_files {
            let content_path = meta_path.with_extension("bin");
            let raw_meta = match fs::read_to_string(&meta_path) {
                Ok(s) => s,
                Err(_) => {
                    out.push(RecoveryCandidate {
                        meta: None,
                        meta_path,
                        content_path,
                        status: RecoveryCandidateStatus::CorruptOrPartial,
                        recovered_content: None,
                    });
                    continue;
                }
            };
            let Some(meta) = parse_autosave_meta(&raw_meta) else {
                out.push(RecoveryCandidate {
                    meta: None,
                    meta_path,
                    content_path,
                    status: RecoveryCandidateStatus::CorruptOrPartial,
                    recovered_content: None,
                });
                continue;
            };
            if meta.stage == RecoveryStage::Committed {
                continue;
            }
            let content = match fs::read(&content_path) {
                Ok(b) => b,
                Err(_) => {
                    out.push(RecoveryCandidate {
                        meta: Some(meta),
                        meta_path,
                        content_path,
                        status: RecoveryCandidateStatus::CorruptOrPartial,
                        recovered_content: None,
                    });
                    continue;
                }
            };
            if sha256_hex(&content) != meta.content_sha256 {
                out.push(RecoveryCandidate {
                    meta: Some(meta),
                    meta_path,
                    content_path,
                    status: RecoveryCandidateStatus::CorruptOrPartial,
                    recovered_content: None,
                });
                continue;
            }

            let status = if meta.stage == RecoveryStage::PendingCommit {
                // If the destination file already matches `pending_new_sha256`, the normal save
                // itself already completed durably (e.g. crash/failure occurred only during post-save
                // journal cleanup). Do not misclassify an already-saved file as an unsaved conflict.
                if let (Some(src), Some(new_sha)) = (&meta.source_path, &meta.pending_new_sha256)
                    && !new_sha.is_empty()
                    && sha256_file_streaming(src)
                        .ok()
                        .map(|d| crate::sha256::encode_hex(&d) == *new_sha)
                        .unwrap_or(false)
                {
                    continue;
                }
                RecoveryCandidateStatus::InterruptedNormalSave
            } else if let Some(src) = &meta.source_path {
                // If a tracked file draft lacks a confirmed baseline fingerprint, do NOT treat
                // the current disk contents as a verified matching original; surface as ambiguous
                // so both disk and draft remain preserved safely.
                match meta.source_sha256.as_deref().filter(|s| !s.is_empty()) {
                    Some(expected_sha) => match sha256_file_streaming(src) {
                        Ok(disk_digest)
                            if crate::sha256::encode_hex(&disk_digest) == expected_sha =>
                        {
                            RecoveryCandidateStatus::Valid
                        }
                        _ => RecoveryCandidateStatus::AmbiguousSourceChanged,
                    },
                    None => RecoveryCandidateStatus::AmbiguousSourceChanged,
                }
            } else {
                RecoveryCandidateStatus::Valid
            };

            out.push(RecoveryCandidate {
                meta: Some(meta),
                meta_path,
                content_path,
                status,
                recovered_content: Some(content),
            });
        }
        // Phase 10-3: the candidates of one document stand together, the newest first, so that
        // the one offered first is the one the user most likely wants. The list says when each
        // was kept: with a clock that was set back, the user still sees and chooses.
        let mut order: Vec<String> = Vec::new();
        out.sort_by_cached_key(|c: &RecoveryCandidate| {
            let Some(m) = &c.meta else {
                return (usize::MAX, std::cmp::Reverse((0, 0)));
            };
            let place = order
                .iter()
                .position(|id| *id == m.doc_id)
                .unwrap_or_else(|| {
                    order.push(m.doc_id.clone());
                    order.len() - 1
                });
            (place, std::cmp::Reverse((m.saved_unix_secs, m.generation)))
        });
        Ok(out)
    }

    /// Phase 10-3: deletes the record the user saw and confirmed, and no other. The record is
    /// read again first; anything different from what was shown keeps it and answers `false`.
    /// A record that cannot be read has no known content to confirm, so it always stays.
    pub fn discard_confirmed(&self, seen: &RecoveryCandidate) -> Result<bool, RecoveryError> {
        let Some(meta) = &seen.meta else {
            return Ok(false);
        };
        validate_doc_id(&meta.doc_id)?;
        let meta_path = self.meta_path(&meta.doc_id, meta.generation);
        let content_path = self.content_path(&meta.doc_id, meta.generation);
        // A copy under another name is not the record that would go.
        if seen.meta_path != meta_path {
            return Ok(false);
        }
        match fs::read_to_string(&meta_path) {
            Ok(raw) if parse_autosave_meta(&raw).as_ref() == Some(meta) => {}
            Ok(_) => return Ok(false),
            // An earlier attempt removed this part and failed on the text.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        match sha256_file_streaming(&content_path) {
            Ok(digest) => {
                let intact = crate::sha256::encode_hex(&digest) == meta.content_sha256;
                if intact != seen.recovered_content.is_some() {
                    return Ok(false);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.discard_candidate(&meta.doc_id, meta.generation)?;
        for path in [&meta_path, &content_path] {
            if fs::symlink_metadata(path).is_ok() {
                return Err(io::Error::other("the recovery record is still there").into());
            }
        }
        Ok(true)
    }

    /// Safely deletes an explicitly acknowledged recovery candidate inside `autosave_dir`.
    pub fn discard_candidate(&self, doc_id: &str, generation: u64) -> Result<(), RecoveryError> {
        validate_doc_id(doc_id)?;
        for path in [
            self.meta_path(doc_id, generation),
            self.content_path(doc_id, generation),
        ] {
            if let Ok(meta) = fs::symlink_metadata(&path)
                && meta.is_file()
                && !meta.file_type().is_symlink()
                && let Err(error) = fs::remove_file(path)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(error.into());
            }
        }
        Ok(())
    }

    /// Phase 8-11-1: removes the `Draft` generations of one document whose drafts are no
    /// longer needed: the document went back to its saved content (an undo to the saved
    /// state) or was closed with "Don't Save". Only `Draft` generations go. A
    /// `PendingCommit` (an in-flight save's journal), a `Committed` record and a generation
    /// whose metadata cannot be read are kept (fail safe). While the document has a
    /// `PendingCommit` or an unreadable record (a save whose outcome is not settled),
    /// nothing at all is removed. Only drafts of a revision up to
    /// `up_to_revision` go: a draft written after the caller decided (a new edit) stays.
    /// Returns the number removed.
    pub fn discard_document_drafts(
        &self,
        doc_id: &str,
        up_to_revision: u64,
    ) -> Result<usize, RecoveryError> {
        validate_doc_id(doc_id)?;
        let mut drafts: Vec<u64> = Vec::new();
        for entry in fs::read_dir(&self.autosave_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some((id, generation, ext)) = parse_autosave_filename(name) else {
                continue;
            };
            if id != doc_id || ext != "meta" {
                continue;
            }
            let meta = fs::read_to_string(self.meta_path(doc_id, generation))
                .ok()
                .and_then(|raw| parse_autosave_meta(&raw));
            match meta {
                Some(m) if m.stage == RecoveryStage::Draft => {
                    if m.doc_revision <= up_to_revision {
                        drafts.push(generation);
                    }
                }
                Some(m) if m.stage == RecoveryStage::Committed => {}
                // A save not settled (or a record that cannot be read): keep everything.
                _ => return Ok(0),
            }
        }
        for generation in &drafts {
            self.discard_candidate(doc_id, *generation)?;
        }
        Ok(drafts.len())
    }

    /// Creates a generational backup in private `backups/` (`0o600`), pruning oldest generations
    /// beyond `max_backup_gens` or `max_backup_total_bytes`.
    pub fn create_generational_backup(
        &self,
        doc_id: &str,
        generation: u64,
        bytes: &[u8],
    ) -> Result<PathBuf, RecoveryError> {
        validate_doc_id(doc_id)?;
        let path = self
            .backup_dir
            .join(format!("{doc_id}.gen{generation:06}.bak"));
        write_private_durable_excl(&path, bytes)?;
        self.prune_backups(doc_id)?;
        Ok(path)
    }

    pub fn list_backups(&self, doc_id: &str) -> Result<Vec<PathBuf>, RecoveryError> {
        validate_doc_id(doc_id)?;
        let prefix = format!("{doc_id}.gen");
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.backup_dir)? {
            let entry = entry?;
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.starts_with(&prefix)
                && name.ends_with(".bak")
            {
                files.push(path);
            }
        }
        files.sort();
        Ok(files)
    }

    fn prune_backups(&self, doc_id: &str) -> Result<(), RecoveryError> {
        let mut files = self.list_backups(doc_id)?;
        while files.len() > self.max_backup_gens {
            let oldest = files.remove(0);
            let _ = fs::remove_file(oldest);
        }
        // Also enforce total backup byte cap across all backups (oldest first, keeping at least 1).
        let mut all_backups: Vec<(PathBuf, u64)> = Vec::new();
        for entry in fs::read_dir(&self.backup_dir)? {
            let entry = entry?;
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path)
                && meta.is_file()
                && !meta.file_type().is_symlink()
            {
                all_backups.push((path, meta.len()));
            }
        }
        all_backups.sort_by(|a, b| a.0.cmp(&b.0));
        let mut total: u64 = all_backups.iter().map(|(_, s)| *s).sum();
        while total > self.max_backup_total_bytes && all_backups.len() > 1 {
            let (oldest, sz) = all_backups.remove(0);
            let _ = fs::remove_file(oldest);
            total = total.saturating_sub(sz);
        }
        Ok(())
    }

    fn meta_path(&self, doc_id: &str, generation: u64) -> PathBuf {
        self.autosave_dir
            .join(format!("{doc_id}.gen{generation:06}.meta"))
    }

    fn content_path(&self, doc_id: &str, generation: u64) -> PathBuf {
        self.autosave_dir
            .join(format!("{doc_id}.gen{generation:06}.bin"))
    }
}

// ============================================================================
// Session Persistence & Safe Restoration (§10)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Clamps saved window coordinates into `display` when display configuration changes.
pub fn clamp_window_rect(saved: WindowRect, display: WindowRect) -> WindowRect {
    let min_w = 470u32.min(display.width);
    let min_h = 320u32.min(display.height);
    let width = saved.width.clamp(min_w, display.width);
    let height = saved.height.clamp(min_h, display.height);
    let max_x = display.x + (display.width - width) as i32;
    let max_y = display.y + (display.height - height) as i32;
    let x = saved.x.clamp(display.x, max_x);
    let y = saved.y.clamp(display.y, max_y);
    WindowRect {
        x,
        y,
        width,
        height,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTab {
    pub doc_id: String,
    pub path: Option<PathBuf>,
    pub display_mode: String,
    pub split_ratio_pct: u8,
    pub caret_byte: u64,
    pub selection_start: u64,
    pub selection_end: u64,
    pub scroll_y: u32,
    pub recovery_doc_id: Option<String>,
    pub is_large_file: bool,
}

/// Lightweight persisted side descriptor for one side of a comparison tab (A-4 §10).
/// NEVER persists diff results, hunks, visual indices, worker states, or clipboard text.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionDiffSide {
    pub doc_id: Option<String>,
    pub path: Option<PathBuf>,
    pub recovery_doc_id: Option<String>,
    pub read_only: bool,
}

/// Lightweight persisted comparison tab metadata (A-4 §10).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionDiffTab {
    pub tab_index: usize,
    pub left: SessionDiffSide,
    pub right: SessionDiffSide,
    pub options_bits: u16,
    pub swapped: bool,
    pub active_pane_right: bool,
    pub sync_scroll: bool,
    pub split_ratio_pct: u8,
    pub visual_top_row: usize,
}

impl SessionDiffTab {
    pub const LARGE_BYTE_COMPARISON: u16 = 1 << 15;

    pub fn is_large_byte_comparison(&self) -> bool {
        self.options_bits & Self::LARGE_BYTE_COMPARISON != 0
            && self.left.read_only
            && self.right.read_only
            && self.left.path.is_some()
            && self.right.path.is_some()
            && self.left.doc_id.is_none()
            && self.right.doc_id.is_none()
            && self.left.recovery_doc_id.is_none()
            && self.right.recovery_doc_id.is_none()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestoredDiffTabStatus {
    Ready,
    MissingOrUnreadable,
    TooLarge,
    Corrupt,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoredDiffTab {
    pub tab: SessionDiffTab,
    pub status: RestoredDiffTabStatus,
}

/// Lightweight persisted folder comparison tab metadata (A-5 §9).
/// NEVER persists comparison results, workers, memory leases, copy plans, or overwrite approvals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionFolderCompareTab {
    pub tab_index: usize,
    pub left_root: PathBuf,
    pub right_root: PathBuf,
    pub method: String,
    pub recursive: bool,
    pub include_hidden: bool,
    pub exclude_patterns: Vec<String>,
    pub filter: String,
    pub sort_column: String,
    pub sort_ascending: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestoredFolderTabStatus {
    Ready,
    MissingOrUnreadable,
    Corrupt,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoredFolderCompareTab {
    pub tab: SessionFolderCompareTab,
    pub status: RestoredFolderTabStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionState {
    pub clean_exit: bool,
    pub active_tab: usize,
    pub window: WindowRect,
    pub tabs: Vec<SessionTab>,
    pub diff_tabs: Vec<SessionDiffTab>,
    pub folder_compare_tabs: Vec<SessionFolderCompareTab>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestoredTabStatus {
    Ready,
    /// Large file tab: restored lazily as metadata/viewport only (never eagerly loaded in full).
    LazyLargeFile,
    /// File no longer exists or lost read permissions; never auto-created.
    MissingOrUnreadable,
    /// Untitled tab linked to a recovery candidate.
    UntitledWithRecovery,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoredTab {
    pub tab: SessionTab,
    pub status: RestoredTabStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoredSession {
    pub was_crash_recovery: bool,
    pub active_tab: usize,
    pub window: WindowRect,
    pub tabs: Vec<RestoredTab>,
    pub diff_tabs: Vec<RestoredDiffTab>,
    pub folder_compare_tabs: Vec<RestoredFolderCompareTab>,
}

pub struct SessionStore {
    path: PathBuf,
}

impl SessionStore {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, RecoveryError> {
        let root = root.as_ref();
        ensure_private_dir(root)?;
        Ok(Self {
            path: root.join("session.v1"),
        })
    }

    pub fn save(&self, state: &SessionState) -> Result<(), RecoveryError> {
        let mut out = String::new();
        out.push_str("MOMIJI_SESSION_V1\n");
        out.push_str(&format!("clean_exit={}\n", state.clean_exit));
        out.push_str(&format!("active_tab={}\n", state.active_tab));
        out.push_str(&format!(
            "window={},{},{},{}\n",
            state.window.x, state.window.y, state.window.width, state.window.height
        ));
        for tab in &state.tabs {
            let path_s = tab
                .path
                .as_ref()
                .map(|p| escape_field(&p.to_string_lossy()))
                .unwrap_or_default();
            let rec_s = tab
                .recovery_doc_id
                .as_deref()
                .map(escape_field)
                .unwrap_or_default();
            out.push_str(&format!(
                "tab={}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                escape_field(&tab.doc_id),
                path_s,
                escape_field(&tab.display_mode),
                tab.split_ratio_pct.clamp(20, 80),
                tab.caret_byte,
                tab.selection_start,
                tab.selection_end,
                tab.scroll_y,
                rec_s,
                tab.is_large_file
            ));
        }
        for dt in &state.diff_tabs {
            let enc_opt =
                |opt: &Option<String>| opt.as_deref().map(escape_field).unwrap_or_default();
            let enc_path = |opt: &Option<PathBuf>| {
                opt.as_ref()
                    .map(|p| escape_field(&p.to_string_lossy()))
                    .unwrap_or_default()
            };
            out.push_str(&format!(
                "diff_tab={}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                dt.tab_index,
                enc_opt(&dt.left.doc_id),
                enc_path(&dt.left.path),
                enc_opt(&dt.left.recovery_doc_id),
                dt.left.read_only,
                enc_opt(&dt.right.doc_id),
                enc_path(&dt.right.path),
                enc_opt(&dt.right.recovery_doc_id),
                dt.right.read_only,
                dt.options_bits,
                dt.swapped,
                dt.active_pane_right,
                dt.sync_scroll,
                dt.split_ratio_pct.clamp(20, 80),
                dt.visual_top_row,
            ));
        }
        for ft in &state.folder_compare_tabs {
            let excludes = ft
                .exclude_patterns
                .iter()
                .map(|p| escape_field(p))
                .collect::<Vec<_>>()
                .join(",");
            out.push_str(&format!(
                "folder_tab={}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                ft.tab_index,
                escape_field(&ft.left_root.to_string_lossy()),
                escape_field(&ft.right_root.to_string_lossy()),
                escape_field(&ft.method),
                ft.recursive,
                ft.include_hidden,
                excludes,
                escape_field(&ft.filter),
                escape_field(&ft.sort_column),
                ft.sort_ascending,
            ));
        }
        write_private_atomic(&self.path, out.as_bytes())
    }

    /// Loads and validates saved session, clamping window coordinates into `display`,
    /// never creating missing files, and marking large files for lazy open.
    pub fn restore(
        &self,
        display: WindowRect,
        large_file_threshold_bytes: u64,
    ) -> Result<Option<RestoredSession>, RecoveryError> {
        self.restore_impl(display, large_file_threshold_bytes, true)
    }

    /// Non-blocking startup restore (Phase 8-6-2B A-04): parses only the local session file
    /// without issuing synchronous `lstat`/`open` probes against restored tab/diff/folder paths
    /// (which may reside on disconnected or slow SMB shares). Actual readability and large-file
    /// classification are delegated to each tab's background materialization worker.
    pub fn restore_without_disk_probe(
        &self,
        display: WindowRect,
        large_file_threshold_bytes: u64,
    ) -> Result<Option<RestoredSession>, RecoveryError> {
        self.restore_impl(display, large_file_threshold_bytes, false)
    }

    fn restore_impl(
        &self,
        display: WindowRect,
        large_file_threshold_bytes: u64,
        probe_disk: bool,
    ) -> Result<Option<RestoredSession>, RecoveryError> {
        if !self.path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&self.path)?;
        let mut lines = raw.lines();
        if lines.next() != Some("MOMIJI_SESSION_V1") {
            return Ok(None);
        }
        let mut clean_exit = false;
        let mut active_tab = 0usize;
        let mut window = WindowRect {
            x: display.x,
            y: display.y,
            width: 1000,
            height: 700,
        };
        let mut tabs = Vec::new();
        let mut diff_tabs = Vec::new();
        let mut folder_compare_tabs = Vec::new();
        for line in lines {
            if let Some(v) = line.strip_prefix("clean_exit=") {
                clean_exit = v == "true";
            } else if let Some(v) = line.strip_prefix("active_tab=") {
                active_tab = v.parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("window=") {
                let parts: Vec<&str> = v.split(',').collect();
                if parts.len() == 4
                    && let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                        parts[0].parse(),
                        parts[1].parse(),
                        parts[2].parse(),
                        parts[3].parse(),
                    )
                {
                    window = WindowRect {
                        x,
                        y,
                        width: w,
                        height: h,
                    };
                }
            } else if let Some(v) = line.strip_prefix("tab=") {
                let f: Vec<&str> = v.split('\t').collect();
                if f.len() == 10 {
                    let path = if f[1].is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(unescape_field(f[1])))
                    };
                    let rec = if f[8].is_empty() {
                        None
                    } else {
                        Some(unescape_field(f[8]))
                    };
                    let is_large_flag = f[9] == "true";
                    let tab = SessionTab {
                        doc_id: unescape_field(f[0]),
                        path: path.clone(),
                        display_mode: unescape_field(f[2]),
                        split_ratio_pct: f[3].parse().unwrap_or(50).clamp(20, 80),
                        caret_byte: f[4].parse().unwrap_or(0),
                        selection_start: f[5].parse().unwrap_or(0),
                        selection_end: f[6].parse().unwrap_or(0),
                        scroll_y: f[7].parse().unwrap_or(0),
                        recovery_doc_id: rec,
                        is_large_file: is_large_flag,
                    };
                    let status = match &path {
                        None => RestoredTabStatus::UntitledWithRecovery,
                        // Phase 8-6-NAS-FREEZE: a tab on a known network mount is
                        // never touched at start-up; its unsaved draft (if any) stays
                        // recoverable through the independent recovery candidates.
                        Some(p) if crate::mount::known_network_mount(p).is_some() => {
                            RestoredTabStatus::MissingOrUnreadable
                        }
                        Some(_) if !probe_disk => {
                            if is_large_flag {
                                RestoredTabStatus::LazyLargeFile
                            } else {
                                RestoredTabStatus::Ready
                            }
                        }
                        Some(p) => match fs::symlink_metadata(p) {
                            Ok(m) if m.is_file() && !m.file_type().is_symlink() => {
                                // Check readability without reading file contents.
                                if File::open(p).is_err() {
                                    RestoredTabStatus::MissingOrUnreadable
                                } else if is_large_flag || m.len() > large_file_threshold_bytes {
                                    RestoredTabStatus::LazyLargeFile
                                } else {
                                    RestoredTabStatus::Ready
                                }
                            }
                            _ => RestoredTabStatus::MissingOrUnreadable,
                        },
                    };
                    tabs.push(RestoredTab { tab, status });
                }
            } else if let Some(v) = line.strip_prefix("diff_tab=") {
                let f: Vec<&str> = v.split('\t').collect();
                if f.len() != 15 {
                    diff_tabs.push(RestoredDiffTab {
                        tab: SessionDiffTab {
                            tab_index: 0,
                            left: SessionDiffSide::default(),
                            right: SessionDiffSide::default(),
                            options_bits: 0,
                            swapped: false,
                            active_pane_right: false,
                            sync_scroll: true,
                            split_ratio_pct: 50,
                            visual_top_row: 0,
                        },
                        status: RestoredDiffTabStatus::Corrupt,
                    });
                    continue;
                }
                let dec_opt = |s: &str| (!s.is_empty()).then(|| unescape_field(s));
                let dec_path = |s: &str| (!s.is_empty()).then(|| PathBuf::from(unescape_field(s)));
                let parse_ok = f[0].parse::<usize>().ok().and_then(|tab_index| {
                    Some(SessionDiffTab {
                        tab_index,
                        left: SessionDiffSide {
                            doc_id: dec_opt(f[1]),
                            path: dec_path(f[2]),
                            recovery_doc_id: dec_opt(f[3]),
                            read_only: f[4] == "true",
                        },
                        right: SessionDiffSide {
                            doc_id: dec_opt(f[5]),
                            path: dec_path(f[6]),
                            recovery_doc_id: dec_opt(f[7]),
                            read_only: f[8] == "true",
                        },
                        options_bits: f[9].parse().ok()?,
                        swapped: f[10] == "true",
                        active_pane_right: f[11] == "true",
                        sync_scroll: f[12] != "false",
                        split_ratio_pct: f[13].parse::<u8>().ok()?.clamp(20, 80),
                        visual_top_row: f[14].parse().ok()?,
                    })
                });
                let Some(dt) = parse_ok else {
                    diff_tabs.push(RestoredDiffTab {
                        tab: SessionDiffTab {
                            tab_index: 0,
                            left: SessionDiffSide::default(),
                            right: SessionDiffSide::default(),
                            options_bits: 0,
                            swapped: false,
                            active_pane_right: false,
                            sync_scroll: true,
                            split_ratio_pct: 50,
                            visual_top_row: 0,
                        },
                        status: RestoredDiffTabStatus::Corrupt,
                    });
                    continue;
                };
                // Validate both sides WITHOUT auto-creating missing files or eagerly loading large files.
                let mut status = RestoredDiffTabStatus::Ready;
                for side in [&dt.left, &dt.right] {
                    if let Some(p) = &side.path {
                        // Phase 8-6-NAS-FREEZE: never touch a known network mount.
                        if crate::mount::known_network_mount(p).is_some() {
                            status = RestoredDiffTabStatus::MissingOrUnreadable;
                            break;
                        }
                        if !probe_disk {
                            continue;
                        }
                        match fs::symlink_metadata(p) {
                            Ok(m) if m.is_file() && !m.file_type().is_symlink() => {
                                if File::open(p).is_err() {
                                    status = RestoredDiffTabStatus::MissingOrUnreadable;
                                    break;
                                } else if m.len() > large_file_threshold_bytes
                                    && !dt.is_large_byte_comparison()
                                {
                                    status = RestoredDiffTabStatus::TooLarge;
                                    break;
                                }
                            }
                            _ => {
                                status = RestoredDiffTabStatus::MissingOrUnreadable;
                                break;
                            }
                        }
                    } else if side.recovery_doc_id.is_none() && side.doc_id.is_none() {
                        status = RestoredDiffTabStatus::MissingOrUnreadable;
                        break;
                    }
                }
                diff_tabs.push(RestoredDiffTab { tab: dt, status });
            } else if let Some(v) = line.strip_prefix("folder_tab=") {
                let f: Vec<&str> = v.split('\t').collect();
                if f.len() != 10 {
                    folder_compare_tabs.push(RestoredFolderCompareTab {
                        tab: SessionFolderCompareTab {
                            tab_index: 0,
                            left_root: PathBuf::new(),
                            right_root: PathBuf::new(),
                            method: "quick".to_owned(),
                            recursive: true,
                            include_hidden: false,
                            exclude_patterns: Vec::new(),
                            filter: "all".to_owned(),
                            sort_column: "path".to_owned(),
                            sort_ascending: true,
                        },
                        status: RestoredFolderTabStatus::Corrupt,
                    });
                    continue;
                }
                let Ok(tab_index) = f[0].parse::<usize>() else {
                    folder_compare_tabs.push(RestoredFolderCompareTab {
                        tab: SessionFolderCompareTab {
                            tab_index: 0,
                            left_root: PathBuf::new(),
                            right_root: PathBuf::new(),
                            method: "quick".to_owned(),
                            recursive: true,
                            include_hidden: false,
                            exclude_patterns: Vec::new(),
                            filter: "all".to_owned(),
                            sort_column: "path".to_owned(),
                            sort_ascending: true,
                        },
                        status: RestoredFolderTabStatus::Corrupt,
                    });
                    continue;
                };
                let left_root = PathBuf::from(unescape_field(f[1]));
                let right_root = PathBuf::from(unescape_field(f[2]));
                let exclude_patterns = if f[6].is_empty() {
                    Vec::new()
                } else {
                    f[6].split(',')
                        .filter(|s| !s.is_empty())
                        .map(unescape_field)
                        .collect()
                };
                let tab = SessionFolderCompareTab {
                    tab_index,
                    left_root: left_root.clone(),
                    right_root: right_root.clone(),
                    method: unescape_field(f[3]),
                    recursive: f[4] != "false",
                    include_hidden: f[5] == "true",
                    exclude_patterns,
                    filter: unescape_field(f[7]),
                    sort_column: unescape_field(f[8]),
                    sort_ascending: f[9] != "false",
                };
                // Validate both roots WITHOUT auto-creating missing directories or eagerly scanning.
                let status = if !probe_disk {
                    RestoredFolderTabStatus::Ready
                } else {
                    let left_ok = crate::SafeDir::open_root(&left_root).is_ok();
                    let right_ok = crate::SafeDir::open_root(&right_root).is_ok();
                    if left_ok && right_ok {
                        RestoredFolderTabStatus::Ready
                    } else {
                        RestoredFolderTabStatus::MissingOrUnreadable
                    }
                };
                folder_compare_tabs.push(RestoredFolderCompareTab { tab, status });
            }
        }
        let total_tabs = tabs.len() + diff_tabs.len() + folder_compare_tabs.len();
        let clamped_active = if total_tabs == 0 {
            0
        } else {
            active_tab.min(total_tabs - 1)
        };
        Ok(Some(RestoredSession {
            was_crash_recovery: !clean_exit,
            active_tab: clamped_active,
            window: clamp_window_rect(window, display),
            tabs,
            diff_tabs,
            folder_compare_tabs,
        }))
    }
}

// ============================================================================
// Private helpers
// ============================================================================

fn ensure_private_dir(path: &Path) -> Result<(), RecoveryError> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(RecoveryError::UnsafePath(format!(
                "refused symlink or non-directory at {}",
                path.display()
            )));
        }
        #[cfg(unix)]
        {
            let mode = meta.permissions().mode() & 0o777;
            if mode != 0o700 {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
        }
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn write_private_atomic(target: &Path, bytes: &[u8]) -> Result<(), RecoveryError> {
    crate::file::write_private_durable(target, bytes, false).map_err(RecoveryError::Io)
}

fn write_private_durable_excl(target: &Path, bytes: &[u8]) -> Result<(), RecoveryError> {
    crate::file::write_private_durable(target, bytes, true).map_err(RecoveryError::Io)
}

/// Forwards writes to the durable content file while hashing exactly the bytes that were
/// accepted by the underlying writer (short writes are hashed correctly).
struct HashingWriter<'a> {
    inner: &'a mut dyn io::Write,
    hasher: &'a mut crate::Sha256,
}

/// Bounded hash sink used by the file module for streaming save baselines.
pub(crate) struct HashingSink<'a> {
    pub(crate) hasher: &'a mut crate::Sha256,
}

impl io::Write for HashingSink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl io::Write for HashingWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn validate_doc_id(id: &str) -> Result<(), RecoveryError> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(RecoveryError::InvalidDocId(id.to_owned()));
    }
    Ok(())
}

fn parse_autosave_filename(name: &str) -> Option<(&str, u64, &str)> {
    let (stem, ext) = name.rsplit_once('.')?;
    let (id, gen_str) = stem.rsplit_once(".gen")?;
    let generation = gen_str.parse::<u64>().ok()?;
    Some((id, generation, ext))
}

fn serialize_autosave_meta(meta: &AutosaveMeta) -> String {
    let mut out = String::new();
    out.push_str("MOMIJI_RECOVERY_V1\n");
    out.push_str(&format!("doc_id={}\n", meta.doc_id));
    out.push_str(&format!("generation={}\n", meta.generation));
    out.push_str(&format!("stage={}\n", meta.stage.as_str()));
    out.push_str(&format!("encoding={:?}\n", meta.encoding));
    out.push_str(&format!("has_bom={}\n", meta.has_bom));
    out.push_str(&format!("line_ending={:?}\n", meta.line_ending));
    out.push_str(&format!("doc_revision={}\n", meta.doc_revision));
    out.push_str(&format!("is_untitled={}\n", meta.is_untitled));
    out.push_str(&format!("content_sha256={}\n", meta.content_sha256));
    out.push_str(&format!("saved_unix_secs={}\n", meta.saved_unix_secs));
    if let Some(p) = &meta.source_path {
        out.push_str(&format!(
            "source_path={}\n",
            escape_field(&p.to_string_lossy())
        ));
    }
    if let Some(s) = &meta.source_sha256 {
        out.push_str(&format!("source_sha256={s}\n"));
    }
    if let Some(s) = &meta.pending_new_sha256 {
        out.push_str(&format!("pending_new_sha256={s}\n"));
    }
    if let Some(s) = &meta.start_id {
        out.push_str(&format!("start_id={s}\n"));
    }
    if !meta.covers.is_empty() {
        let covers: Vec<String> = meta
            .covers
            .iter()
            .map(|(g, s)| format!("{g}:{s}"))
            .collect();
        out.push_str(&format!("covers={}\n", covers.join(",")));
    }
    out
}

fn parse_autosave_meta(raw: &str) -> Option<AutosaveMeta> {
    let mut lines = raw.lines();
    if lines.next()? != "MOMIJI_RECOVERY_V1" {
        return None;
    }
    let mut doc_id = None;
    let mut generation = None;
    let mut stage = None;
    let mut encoding = Encoding::Utf8;
    let mut has_bom = false;
    let mut line_ending = LineEnding::Lf;
    let mut doc_revision = 0u64;
    let mut is_untitled = true;
    let mut content_sha256 = None;
    let mut saved_unix_secs = 0u64;
    let mut source_path = None;
    let mut source_sha256 = None;
    let mut pending_new_sha256 = None;
    let mut start_id = None;
    let mut covers = Vec::new();

    for line in lines {
        let (k, v) = line.split_once('=')?;
        match k {
            "doc_id" => doc_id = Some(v.to_owned()),
            "generation" => generation = v.parse().ok(),
            "stage" => stage = RecoveryStage::parse(v),
            "encoding" => encoding = parse_encoding(v)?,
            "has_bom" => has_bom = v == "true",
            "line_ending" => line_ending = parse_line_ending(v)?,
            "doc_revision" => doc_revision = v.parse().ok()?,
            "is_untitled" => is_untitled = v == "true",
            "content_sha256" => content_sha256 = Some(v.to_owned()),
            "saved_unix_secs" => saved_unix_secs = v.parse().ok()?,
            "source_path" => source_path = Some(PathBuf::from(unescape_field(v))),
            "source_sha256" => source_sha256 = Some(v.to_owned()),
            "pending_new_sha256" => pending_new_sha256 = Some(v.to_owned()),
            "start_id" => start_id = Some(v.to_owned()),
            // An entry that cannot be read proves nothing; the record stays usable.
            "covers" => {
                covers = v
                    .split(',')
                    .filter_map(|c| c.split_once(':'))
                    .filter_map(|(g, sha)| Some((g.parse().ok()?, sha.to_owned())))
                    .collect();
            }
            _ => {}
        }
    }

    Some(AutosaveMeta {
        doc_id: doc_id?,
        generation: generation?,
        source_path,
        source_sha256,
        pending_new_sha256,
        encoding,
        has_bom,
        line_ending,
        doc_revision,
        is_untitled,
        content_sha256: content_sha256?,
        saved_unix_secs,
        stage: stage?,
        start_id,
        covers,
    })
}

/// Different at every start: the time with the process id, and a counter for a second store of
/// one process.
fn new_start_id() -> String {
    static OPENED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = OPENED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{time:x}-{:x}-{n:x}", std::process::id())
}

fn parse_encoding(s: &str) -> Option<Encoding> {
    match s {
        "Ascii" => Some(Encoding::Ascii),
        "Utf8" => Some(Encoding::Utf8),
        "Utf8Bom" => Some(Encoding::Utf8Bom),
        "Utf16Le" => Some(Encoding::Utf16Le),
        "Utf16Be" => Some(Encoding::Utf16Be),
        "ShiftJis" => Some(Encoding::ShiftJis),
        "Cp932" => Some(Encoding::Cp932),
        "EucJp" => Some(Encoding::EucJp),
        "Iso2022Jp" => Some(Encoding::Iso2022Jp),
        _ => None,
    }
}

fn parse_line_ending(s: &str) -> Option<LineEnding> {
    match s {
        "Lf" => Some(LineEnding::Lf),
        "CrLf" => Some(LineEnding::CrLf),
        "Cr" => Some(LineEnding::Cr),
        _ => None,
    }
}

pub(crate) fn escape_field(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

pub(crate) fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
