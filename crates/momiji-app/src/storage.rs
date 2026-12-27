// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use momiji_core::{
    Applied, BytePos, Document, Edit, EditError, Revision, ScalarPos, Snapshot, Transaction,
};
use momiji_storage::{
    Detection, Encoding, LineEnding, LineEndings, LoadedFile, SaveError, TextEdit, TrackedText,
};

use crate::{App, AppError, DocumentId, OpenEntry, ViewId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SaveStatus {
    Unnamed,
    Ready,
    InProgress,
    Saved,
    Failed,
    Conflicted,
    Uncertain,
}

/// R7 (IA-08): document status after a network save's logical timeout.
pub(crate) const fn timeout_save_status(cancelled_before_publish: bool) -> SaveStatus {
    if cancelled_before_publish {
        SaveStatus::Failed
    } else {
        SaveStatus::Uncertain
    }
}

// =========================================================================
// Phase 8-6-2B-R2 Work A: logical publication boundary
// =========================================================================

const PUBLISH_PENDING: u8 = 0;
const PUBLISH_STARTED: u8 = 1;
const PUBLISH_CANCELLED: u8 = 2;

/// Result of the worker's attempt to cross the publication boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishBegin {
    /// The worker won the race: the atomic replace may start. Cancellation can no longer
    /// guarantee that no publication happens.
    Started,
    /// A logical cancellation won the race: the worker MUST NOT start the replace.
    Cancelled,
}

/// Result of the timeout path's attempt to cancel before publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishCancel {
    /// Cancellation won: no publication will start for this save.
    CancelledBeforePublish,
    /// The worker already crossed the publication boundary: outcome is uncertain.
    AlreadyPublishing,
    /// A previous cancellation already won.
    AlreadyCancelled,
}

/// Linearizable publication-boundary control shared between the GUI timeout path and the real
/// save worker (Phase 8-6-2B-R2 Work A).
///
/// The boundary is the point immediately after the strict save's final on-disk recheck and
/// immediately before the atomic replace syscall. Both sides perform a single
/// compare-and-exchange on the same atomic, so exactly one of the following is guaranteed:
/// - the timeout wins: the worker observes `Cancelled` and never starts the replace;
/// - the worker wins: the timeout observes `Started` and treats the outcome as uncertain.
///
/// This never claims that an already-issued syscall can be rolled back.
#[derive(Clone, Default)]
pub struct SavePublishControl {
    state: Arc<std::sync::atomic::AtomicU8>,
}

impl SavePublishControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Called by the real save worker immediately before the atomic replace.
    pub fn try_begin(&self) -> PublishBegin {
        match self.state.compare_exchange(
            PUBLISH_PENDING,
            PUBLISH_STARTED,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) {
            Ok(_) => PublishBegin::Started,
            Err(PUBLISH_CANCELLED) => PublishBegin::Cancelled,
            Err(_) => PublishBegin::Started,
        }
    }

    /// Called by the GUI timeout path. Returns whether publication can still be prevented.
    pub fn cancel_before_publish(&self) -> PublishCancel {
        match self.state.compare_exchange(
            PUBLISH_PENDING,
            PUBLISH_CANCELLED,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) {
            Ok(_) => PublishCancel::CancelledBeforePublish,
            Err(PUBLISH_STARTED) => PublishCancel::AlreadyPublishing,
            Err(_) => PublishCancel::AlreadyCancelled,
        }
    }

    pub fn is_publish_started(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::SeqCst) == PUBLISH_STARTED
    }

    /// True when both handles share the same underlying publication-boundary state.
    pub fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }
}

/// Production `SaveSteps` enforcing the publication boundary for every save path.
#[cfg(not(feature = "gui-test"))]
struct PublishBoundarySteps {
    control: SavePublishControl,
}

#[cfg(not(feature = "gui-test"))]
impl momiji_storage::SaveSteps for PublishBoundarySteps {
    fn before_replace(&mut self) -> std::io::Result<()> {
        match self.control.try_begin() {
            PublishBegin::Started => Ok(()),
            PublishBegin::Cancelled => Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "save logically cancelled before publication",
            )),
        }
    }
}

/// File loading can run outside the app state before attachment to a view.
///
/// The second part is the editing text made ahead of the attachment (see `prepared`).
pub struct OpenDocument(LoadedFile, Option<Box<Document>>);

impl OpenDocument {
    pub fn load(path: impl AsRef<Path>, encoding: Option<Encoding>) -> Result<Self, AppError> {
        Ok(Self(
            LoadedFile::open_limited_with_mount_probe(
                path,
                encoding,
                momiji_storage::DEFAULT_MAX_EDITABLE_BYTES,
                &crate::mount_runtime::AppMountProbe,
            )?,
            None,
        ))
    }

    /// Phase 9-2: decodes a file that is not UTF-8 into its editing text here, on the loading
    /// thread. Done while attaching, it held the window for about a second per 32 MiB.
    /// UTF-8 text needs no decoding and is left as it is.
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    pub(crate) fn prepared(mut self) -> Self {
        if self.1.is_none()
            && let std::borrow::Cow::Owned(text) = self.0.decoded().text()
        {
            self.1 = Some(Box::new(Document::new(&text)));
        }
        self
    }

    pub fn mount_identity(&self) -> &momiji_storage::MountIdentity {
        self.0.mount_identity()
    }

    /// Re-interprets an already-loaded generation with a newly selected encoding. The live file is
    /// re-verified with a bounded comparison and the original bytes are shared, so the raw
    /// generation is never read or allocated a second time (Phase 8-6-2B-R3E Work D).
    pub fn reinterpret_from(
        existing: &LoadedFile,
        encoding: Option<Encoding>,
    ) -> Result<Self, AppError> {
        Ok(Self(
            existing.reinterpret_encoding(encoding, &crate::mount_runtime::AppMountProbe)?,
            None,
        ))
    }

    /// Cheap clone of the wrapped loaded generation (Arc-shared) for measurement comparisons.
    #[cfg(feature = "gui-test")]
    pub(crate) fn loaded_clone(&self) -> LoadedFile {
        self.0.clone()
    }

    pub(crate) fn from_loaded(loaded: LoadedFile) -> Self {
        Self(loaded, None)
    }

    pub fn load_limited_matching_fingerprint(
        path: impl AsRef<Path>,
        fallback_encoding: Option<Encoding>,
        max_bytes: u64,
        approved: &momiji_storage::FileFingerprint,
    ) -> Result<Self, AppError> {
        Ok(Self(
            LoadedFile::open_limited_matching_fingerprint(
                path,
                fallback_encoding,
                max_bytes,
                approved,
            )?,
            None,
        ))
    }

    pub fn matches_approved_fingerprint(&self, approved: &momiji_storage::FileFingerprint) -> bool {
        self.0.matches_approved_fingerprint(approved)
    }

    pub fn is_read_only_invalid(&self) -> bool {
        self.0.decoded().first_invalid_byte().is_some()
    }

    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        self.0.decoded().text()
    }

    pub fn capacity_breakdown(&self) -> momiji_storage::DecodedCapacityBreakdown {
        self.0.decoded().capacity_breakdown()
    }

    pub fn allocated_bytes(&self) -> usize {
        self.0.decoded().allocated_bytes()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileInfo {
    pub path: Option<PathBuf>,
    pub encoding: Encoding,
    pub has_bom: bool,
    pub detected: Option<Detection>,
    pub original_line_endings: LineEndings,
    pub recovered_source_path: Option<PathBuf>,
    /// Authoritative SHA-256 of the exact bytes loaded at open or durably written at last save
    /// (or preserved from a recovered draft's baseline). Never re-read asynchronously from disk.
    pub baseline_sha256: Option<String>,
}

/// Immutable disk check for a background worker. It does not reset the save
/// baseline or change the document when an external writer is detected.
pub struct ExternalCheck(LoadedFile);

impl ExternalCheck {
    pub fn run(self) -> Result<(), AppError> {
        Ok(self
            .0
            .verify_current_with_mount_probe(&crate::mount_runtime::AppMountProbe)?)
    }
}

struct SaveTicket {
    document: DocumentId,
    revision: Revision,
    /// RAII save reservation guard keeping `LiveDocumentRegistry::active_saves` protected
    /// atomically from `prepare_save` through save completion, abort, error, or drop (B-A5-R1-01).
    _save_guard: Option<crate::folder_compare_session::SaveReservationGuard>,
}

enum SaveTarget {
    Replace(Box<LoadedFile>),
    ApprovedConflictReplace(Box<LoadedFile>, momiji_storage::FileFingerprint),
    Create(PathBuf, Encoding, Option<momiji_storage::MountIdentity>),
    /// Save As onto an existing destination after explicit user approval of the
    /// destination's captured fingerprint (Phase 8-6-2C-2-R1 Work R1-G). The
    /// destination is (re)opened and fingerprint-verified inside the save worker;
    /// any post-approval change fails closed.
    ApprovedSaveAs(
        PathBuf,
        Encoding,
        momiji_storage::FileFingerprint,
        Option<momiji_storage::MountIdentity>,
    ),
}

/// Phase 8-8-1: an explicit encoding chosen by the user for one save.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SaveEncoding {
    pub encoding: Encoding,
    /// Byte order mark. Always true for `Utf8Bom`, false for UTF-8 and the
    /// legacy encodings; a choice for UTF-16.
    pub bom: bool,
}

impl SaveEncoding {
    /// Normalizes the BOM flag to what `encoding` can carry.
    pub fn new(encoding: Encoding, bom: bool) -> Self {
        let bom = match encoding {
            Encoding::Utf8Bom => true,
            Encoding::Utf16Le | Encoding::Utf16Be => bom,
            _ => false,
        };
        Self { encoding, bom }
    }
}

fn encoding_and_bom_for(
    target: &SaveTarget,
    recovered_encoding: Option<(Encoding, bool)>,
    encoding_override: Option<SaveEncoding>,
) -> (Encoding, bool) {
    if let Some(chosen) = encoding_override {
        return (chosen.encoding, chosen.bom);
    }
    if let Some((encoding, bom)) = recovered_encoding {
        return (encoding, bom);
    }
    match target {
        SaveTarget::Replace(file) | SaveTarget::ApprovedConflictReplace(file, _) => {
            (file.decoded().encoding(), file.decoded().has_bom())
        }
        SaveTarget::Create(_, encoding, _) | SaveTarget::ApprovedSaveAs(_, encoding, _, _) => {
            (*encoding, *encoding == Encoding::Utf8Bom)
        }
    }
}

#[cfg(feature = "gui-test")]
fn target_path_of(target: &SaveTarget) -> PathBuf {
    match target {
        SaveTarget::Replace(file) | SaveTarget::ApprovedConflictReplace(file, _) => {
            file.path().to_path_buf()
        }
        SaveTarget::Create(path, _, _) | SaveTarget::ApprovedSaveAs(path, _, _, _) => path.clone(),
    }
}

/// Immutable edit snapshot and a distinct completion capability for the worker.
pub struct SaveJob {
    ticket: Arc<SaveTicket>,
    target: SaveTarget,
    snapshot: Snapshot,
    tracked: Option<TrackedText>,
    recovered_encoding: Option<(Encoding, bool)>,
    /// Phase 8-8-1: set by [`SaveJob::with_encoding`]; the whole snapshot is
    /// re-encoded in this encoding (no byte provenance is reused).
    encoding_override: Option<SaveEncoding>,
    /// Phase 8-8-1 (review L-5): the document was read-only when the job was
    /// prepared, so its text may hold substitutions for undecodable bytes. A
    /// Save As keeps the original bytes through `tracked`; a save in a chosen
    /// encoding would write the substituted text instead and is refused.
    source_read_only: bool,
    publish: SavePublishControl,
}

#[cfg(feature = "gui-test")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SaveTestFailpoint {
    BeforeWrite,
    MidWrite,
    PartialWrite,
    BeforeReplace,
    ReplaceNetworkError,
    AfterReplaceVerify,
    AfterWrite,
}

#[cfg(feature = "gui-test")]
mod save_test_hook {
    use super::SaveTestFailpoint;
    use momiji_storage::{SaveStage, SaveSteps};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, OnceLock, RwLock};

    static MODE: AtomicU8 = AtomicU8::new(0);
    static HOLD: AtomicBool = AtomicBool::new(false);
    static ENTERED: AtomicUsize = AtomicUsize::new(0);
    static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);
    static GATE: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
    static TARGET_PATH: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();

    /// Deterministic stop positions inside the REAL save pipeline (Phase 8-6-2B-R1 B-01).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum SaveStageGate {
        /// Blocks in the middle of `SaveSteps::write` after the first half was written.
        MidWrite,
        /// Blocks after the temporary file's `fsync`, before the final on-disk recheck.
        AfterSyncFile,
        /// Blocks after the final recheck, immediately before the atomic replace syscall.
        BeforeReplace,
        /// Blocks after the atomic replace syscall started, before replacement verification.
        AfterReplace,
    }

    /// Stop positions in the pre-publish save preparation done by the app worker.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum SavePrepGate {
        /// Blocks after the original-file backup streamed its first chunk.
        Backup,
        /// Blocks immediately after the PendingCommit journal is durably persisted.
        PendingCommit,
    }

    static STAGE_GATE: AtomicU8 = AtomicU8::new(0);
    static PREP_GATE: AtomicU8 = AtomicU8::new(0);
    static STAGE_HOLD: AtomicBool = AtomicBool::new(false);
    static STAGE_ENTERED: AtomicUsize = AtomicUsize::new(0);
    static STAGE_TARGET: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
    static STAGE_CV: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();

    fn stage_cv() -> &'static (Mutex<()>, Condvar) {
        STAGE_CV.get_or_init(|| (Mutex::new(()), Condvar::new()))
    }

    fn stage_target() -> &'static RwLock<Option<PathBuf>> {
        STAGE_TARGET.get_or_init(|| RwLock::new(None))
    }

    fn stage_code(gate: SaveStageGate) -> u8 {
        match gate {
            SaveStageGate::MidWrite => 1,
            SaveStageGate::AfterSyncFile => 2,
            SaveStageGate::BeforeReplace => 3,
            SaveStageGate::AfterReplace => 4,
        }
    }

    fn prep_code(gate: SavePrepGate) -> u8 {
        match gate {
            SavePrepGate::Backup => 1,
            SavePrepGate::PendingCommit => 2,
        }
    }

    pub(super) fn set_stage_gate(gate: SaveStageGate, hold: bool, target: Option<PathBuf>) {
        *stage_target().write().unwrap_or_else(|e| e.into_inner()) = target;
        STAGE_GATE.store(stage_code(gate), Ordering::SeqCst);
        STAGE_HOLD.store(hold, Ordering::SeqCst);
        STAGE_ENTERED.store(0, Ordering::SeqCst);
        if !hold {
            release_stage_gate();
        }
    }

    pub(super) fn set_prep_gate(gate: SavePrepGate, hold: bool, target: Option<PathBuf>) {
        *stage_target().write().unwrap_or_else(|e| e.into_inner()) = target;
        PREP_GATE.store(prep_code(gate), Ordering::SeqCst);
        STAGE_HOLD.store(hold, Ordering::SeqCst);
        STAGE_ENTERED.store(0, Ordering::SeqCst);
        if !hold {
            release_stage_gate();
        }
    }

    pub(super) fn release_stage_gate() {
        STAGE_HOLD.store(false, Ordering::SeqCst);
        let (lock, cv) = stage_cv();
        let _guard = lock.lock().ok();
        cv.notify_all();
    }

    pub(super) fn clear_stage_gate() {
        STAGE_HOLD.store(false, Ordering::SeqCst);
        STAGE_GATE.store(0, Ordering::SeqCst);
        PREP_GATE.store(0, Ordering::SeqCst);
        *stage_target().write().unwrap_or_else(|e| e.into_inner()) = None;
        let (lock, cv) = stage_cv();
        let _guard = lock.lock().ok();
        cv.notify_all();
    }

    pub(super) fn stage_entered() -> usize {
        STAGE_ENTERED.load(Ordering::SeqCst)
    }

    fn wait_at_gate(path: &Path) {
        if !STAGE_HOLD.load(Ordering::SeqCst) {
            return;
        }
        let target = stage_target()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(ref t) = target
            && path != t
            && !path.starts_with(t)
        {
            return;
        }
        STAGE_ENTERED.fetch_add(1, Ordering::SeqCst);
        let (lock, cv) = stage_cv();
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while STAGE_HOLD.load(Ordering::SeqCst) {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn wait_at_stage(gate: SaveStageGate, path: &Path) {
        if STAGE_GATE.load(Ordering::SeqCst) == stage_code(gate) {
            wait_at_gate(path);
        }
    }

    pub(super) fn wait_at_prep(gate: SavePrepGate, path: &Path) {
        if PREP_GATE.load(Ordering::SeqCst) == prep_code(gate) {
            wait_at_gate(path);
        }
    }

    fn gate() -> &'static (Mutex<()>, Condvar) {
        GATE.get_or_init(|| (Mutex::new(()), Condvar::new()))
    }

    fn target_slot() -> &'static RwLock<Option<PathBuf>> {
        TARGET_PATH.get_or_init(|| RwLock::new(None))
    }

    pub(super) fn set(mode: SaveTestFailpoint, hold: bool) {
        set_for_path(mode, hold, None);
    }

    pub(super) fn set_for_path(mode: SaveTestFailpoint, hold: bool, target: Option<PathBuf>) {
        MODE.store(
            match mode {
                SaveTestFailpoint::BeforeWrite => 1,
                SaveTestFailpoint::AfterWrite => 2,
                SaveTestFailpoint::MidWrite => 3,
                SaveTestFailpoint::ReplaceNetworkError => 4,
                SaveTestFailpoint::PartialWrite => 5,
                SaveTestFailpoint::BeforeReplace => 6,
                SaveTestFailpoint::AfterReplaceVerify => 7,
            },
            Ordering::SeqCst,
        );
        HOLD.store(hold, Ordering::SeqCst);
        ENTERED.store(0, Ordering::SeqCst);
        EXECUTIONS.store(0, Ordering::SeqCst);
        *target_slot().write().unwrap_or_else(|e| e.into_inner()) = target;
    }

    pub(super) fn clear() {
        MODE.store(0, Ordering::SeqCst);
        HOLD.store(false, Ordering::SeqCst);
        *target_slot().write().unwrap_or_else(|e| e.into_inner()) = None;
        let (lock, cv) = gate();
        let _guard = lock.lock().ok();
        cv.notify_all();
    }

    pub(super) fn entered() -> usize {
        ENTERED.load(Ordering::SeqCst)
    }

    pub(super) fn executions() -> usize {
        EXECUTIONS.load(Ordering::SeqCst)
    }

    pub(super) fn record_execution() {
        EXECUTIONS.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn release() {
        HOLD.store(false, Ordering::SeqCst);
        let (lock, cv) = gate();
        let _guard = lock.lock().ok();
        cv.notify_all();
    }

    pub(super) fn take_for_path(path: &Path) -> Option<SaveTestFailpoint> {
        let target = target_slot()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(ref t) = target
            && t != path
        {
            return None;
        }
        match MODE.load(Ordering::SeqCst) {
            1 => Some(SaveTestFailpoint::BeforeWrite),
            2 => Some(SaveTestFailpoint::AfterWrite),
            3 => Some(SaveTestFailpoint::MidWrite),
            4 => Some(SaveTestFailpoint::ReplaceNetworkError),
            5 => Some(SaveTestFailpoint::PartialWrite),
            6 => Some(SaveTestFailpoint::BeforeReplace),
            7 => Some(SaveTestFailpoint::AfterReplaceVerify),
            _ => None,
        }
    }

    pub(super) fn wait_if_held() {
        ENTERED.fetch_add(1, Ordering::SeqCst);
        if !HOLD.load(Ordering::SeqCst) {
            return;
        }
        let (lock, cv) = gate();
        let mut guard = lock.lock().unwrap_or_else(|error| error.into_inner());
        while HOLD.load(Ordering::SeqCst) {
            guard = cv.wait(guard).unwrap_or_else(|error| error.into_inner());
        }
    }

    /// Real `SaveSteps` implementation that injects faults INSIDE `platform::store_with_mount_and_steps`
    /// without skipping prior real filesystem steps (B-P8-3-R1-04).
    pub(super) struct GuiTestSaveSteps {
        pub(super) failpoint: Option<SaveTestFailpoint>,
        pub(super) path: PathBuf,
        pub(super) publish: super::SavePublishControl,
    }

    impl SaveSteps for GuiTestSaveSteps {
        fn stage(&mut self, stage: SaveStage) -> std::io::Result<()> {
            super::record_save_timeline(super::stage_name(stage));
            match (self.failpoint, stage) {
                (Some(SaveTestFailpoint::BeforeReplace), SaveStage::Recheck) => {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "gui-test real stage fault after sync_all before replace",
                    ))
                }
                (Some(SaveTestFailpoint::AfterReplaceVerify), SaveStage::VerifyReplacement) => {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "gui-test real stage fault after atomic rename before verification",
                    ))
                }
                _ => {
                    // Deterministic B-01 stop gates at real pipeline stages.
                    if stage == SaveStage::SyncFile {
                        wait_at_stage(SaveStageGate::AfterSyncFile, &self.path);
                    } else if stage == SaveStage::VerifyReplacement {
                        wait_at_stage(SaveStageGate::AfterReplace, &self.path);
                    }
                    Ok(())
                }
            }
        }

        fn write(&mut self, file: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
            if matches!(self.failpoint, Some(SaveTestFailpoint::PartialWrite)) {
                let half = (bytes.len() / 2).max(1).min(bytes.len());
                file.write_all(&bytes[..half])?;
                file.flush()?;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "gui-test real partial write disconnect",
                ));
            }
            // B-01: stop in the MIDDLE of the real temp-file write, then finish after release.
            if STAGE_GATE.load(Ordering::SeqCst) == stage_code(SaveStageGate::MidWrite)
                && STAGE_HOLD.load(Ordering::SeqCst)
            {
                let half = (bytes.len() / 2).max(1).min(bytes.len());
                file.write_all(&bytes[..half])?;
                file.flush()?;
                wait_at_gate(&self.path);
                file.write_all(&bytes[half..])?;
                return Ok(());
            }
            file.write_all(bytes)
        }

        fn write_stream(
            &mut self,
            file: &mut std::fs::File,
            source: &dyn momiji_storage::SaveByteSource,
        ) -> std::io::Result<()> {
            // R6 R5-03: parity with the whole-buffer path's failpoint injections, which the
            // streaming migration had left ineffective (Phase 8-3 item 5/12 silently saved
            // successfully instead of failing). MidWrite fails the write stage outright;
            // PartialWrite writes only the first half of the temp file, then disconnects.
            // In both cases the platform discards the temp file and the original is intact.
            if matches!(self.failpoint, Some(SaveTestFailpoint::MidWrite)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "gui-test injected mid-write network disconnect",
                ));
            }
            if matches!(self.failpoint, Some(SaveTestFailpoint::PartialWrite)) {
                let total = source
                    .len()
                    .map_err(|e| std::io::Error::other(format!("{e}")))?;
                let half = (total / 2).max(1).min(total);
                struct HalfSink<'a> {
                    file: &'a mut std::fs::File,
                    remaining: usize,
                }
                impl std::io::Write for HalfSink<'_> {
                    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                        if self.remaining == 0 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::ConnectionReset,
                                "gui-test real partial write disconnect",
                            ));
                        }
                        let n = buf.len().min(self.remaining);
                        self.file.write_all(&buf[..n])?;
                        self.remaining -= n;
                        Ok(n)
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        self.file.flush()
                    }
                }
                let mut sink = HalfSink {
                    file,
                    remaining: half,
                };
                match source.write_to(&mut sink) {
                    Ok(()) => Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "gui-test real partial write disconnect",
                    )),
                    Err(e) => Err(e),
                }
            } else {
                // Phase 8-6-2B-R3D B-05: no full save Vec here either. The deterministic mid-write
                // gate is placed after the first bounded chunk has actually reached the temp file.
                let mid_write_gate = STAGE_GATE.load(Ordering::SeqCst)
                    == stage_code(SaveStageGate::MidWrite)
                    && STAGE_HOLD.load(Ordering::SeqCst);
                let mut written = 0usize;
                let mut gate_armed = mid_write_gate;
                let path = self.path.clone();
                source.write_to(&mut super::ChunkSink {
                    file,
                    on_chunk: &mut |len: usize| {
                        written = written.saturating_add(len);
                        if gate_armed && written > 0 {
                            gate_armed = false;
                            wait_at_gate(&path);
                        }
                    },
                })
            }
        }

        fn before_replace(&mut self) -> std::io::Result<()> {
            if matches!(self.failpoint, Some(SaveTestFailpoint::ReplaceNetworkError)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "gui-test real replace-boundary network timeout",
                ));
            }
            wait_at_stage(SaveStageGate::BeforeReplace, &self.path);
            // Same production publication boundary as `PublishBoundarySteps` (not test-only).
            match self.publish.try_begin() {
                super::PublishBegin::Started => Ok(()),
                super::PublishBegin::Cancelled => Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "save logically cancelled before publication",
                )),
            }
        }
    }
}

#[cfg(feature = "gui-test")]
pub(crate) use save_test_hook::{SavePrepGate, SaveStageGate};

/// Bounded, allocation-free save stage timeline for R3E measurement (gui-test only). It records
/// real stage transitions of the production save pipeline; it never changes the save behaviour.
#[cfg(feature = "gui-test")]
mod save_timeline {
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    static EVENTS: OnceLock<Mutex<Vec<(&'static str, Instant)>>> = OnceLock::new();

    fn events() -> &'static Mutex<Vec<(&'static str, Instant)>> {
        EVENTS.get_or_init(|| Mutex::new(Vec::new()))
    }

    pub(crate) fn reset() {
        events().lock().unwrap_or_else(|e| e.into_inner()).clear();
        record("START");
    }

    pub(crate) fn record(name: &'static str) {
        events()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((name, Instant::now()));
    }

    pub(crate) fn snapshot() -> Vec<(&'static str, u128)> {
        let guard = events().lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, first)) = guard.first() else {
            return Vec::new();
        };
        guard
            .iter()
            .map(|(name, at)| (*name, at.saturating_duration_since(*first).as_micros()))
            .collect()
    }
}

#[cfg(feature = "gui-test")]
pub(crate) fn reset_save_timeline() {
    save_timeline::reset();
}

#[cfg(feature = "gui-test")]
pub(crate) fn record_save_timeline(name: &'static str) {
    save_timeline::record(name);
}

#[cfg(feature = "gui-test")]
pub(crate) fn save_timeline() -> Vec<(&'static str, u128)> {
    save_timeline::snapshot()
}

#[cfg(feature = "gui-test")]
pub(crate) fn stage_name(stage: momiji_storage::SaveStage) -> &'static str {
    match stage {
        momiji_storage::SaveStage::OpenParent => "STAGE_OPEN_PARENT",
        momiji_storage::SaveStage::Inspect => "STAGE_INSPECT",
        momiji_storage::SaveStage::CreateTemporary => "STAGE_CREATE_TEMP",
        momiji_storage::SaveStage::Write => "STAGE_WRITE_START",
        momiji_storage::SaveStage::ApplyAttributes => "STAGE_WRITE_DONE",
        momiji_storage::SaveStage::SyncFile => "STAGE_SYNC_FILE",
        momiji_storage::SaveStage::Recheck => "STAGE_RECHECK",
        momiji_storage::SaveStage::Replace => "STAGE_REPLACE",
        momiji_storage::SaveStage::VerifyReplacement => "STAGE_VERIFY_REPLACEMENT",
        momiji_storage::SaveStage::SyncDirectory => "STAGE_SYNC_DIRECTORY",
    }
}

#[cfg(feature = "gui-test")]
pub(crate) fn set_save_test_failpoint(mode: SaveTestFailpoint, hold: bool) {
    save_test_hook::set(mode, hold);
}

#[cfg(feature = "gui-test")]
pub(crate) fn set_save_test_failpoint_for_path(
    mode: SaveTestFailpoint,
    hold: bool,
    target: PathBuf,
) {
    save_test_hook::set_for_path(mode, hold, Some(target));
}

#[cfg(feature = "gui-test")]
pub(crate) fn release_save_test_hold() {
    save_test_hook::release();
}

#[cfg(feature = "gui-test")]
pub(crate) fn clear_save_test_failpoint() {
    save_test_hook::clear();
}

#[cfg(feature = "gui-test")]
pub(crate) fn save_test_entered() -> usize {
    save_test_hook::entered()
}

#[cfg(feature = "gui-test")]
pub(crate) fn save_test_executions() -> usize {
    save_test_hook::executions()
}

/// Installs a deterministic stop gate inside the REAL save pipeline (Phase 8-6-2B-R1 B-01).
#[cfg(feature = "gui-test")]
pub(crate) fn set_save_stage_gate(gate: SaveStageGate, hold: bool, target: Option<PathBuf>) {
    save_test_hook::set_stage_gate(gate, hold, target);
}

/// Installs a deterministic stop gate in the pre-publish save preparation (backup/journal).
#[cfg(feature = "gui-test")]
pub(crate) fn set_save_prep_gate(gate: SavePrepGate, hold: bool, target: Option<PathBuf>) {
    save_test_hook::set_prep_gate(gate, hold, target);
}

#[cfg(feature = "gui-test")]
pub(crate) fn release_save_stage_gate() {
    save_test_hook::release_stage_gate();
}

#[cfg(feature = "gui-test")]
pub(crate) fn clear_save_stage_gate() {
    save_test_hook::clear_stage_gate();
}

#[cfg(feature = "gui-test")]
pub(crate) fn save_stage_gate_entered() -> usize {
    save_test_hook::stage_entered()
}

/// Waits at a pre-publish preparation gate (called from the real save worker only).
#[cfg(feature = "gui-test")]
pub(crate) fn wait_at_save_prep_gate(gate: SavePrepGate, path: &Path) {
    save_test_hook::wait_at_prep(gate, path);
}

pub struct CompletedSave {
    ticket: Arc<SaveTicket>,
    result: Result<LoadedFile, AppError>,
    /// Phase 8-8-1: the save wrote a user-chosen encoding.
    reencoded: bool,
}

/// Production save steps that write directly from the bounded source, avoiding the
/// whole-file encoded Vec (Phase 8-6-2B-R3C Work B). It enforces the same publication
/// cancellation boundary as the gui-test steps (Phase 8-6-2B-R3D B-04).
#[cfg(not(feature = "gui-test"))]
struct StreamingSaveSteps {
    publish: SavePublishControl,
}

#[cfg(not(feature = "gui-test"))]
impl momiji_storage::SaveSteps for StreamingSaveSteps {
    fn write_stream(
        &mut self,
        file: &mut std::fs::File,
        source: &dyn momiji_storage::SaveByteSource,
    ) -> std::io::Result<()> {
        source.write_to(file)
    }

    fn before_replace(&mut self) -> std::io::Result<()> {
        match self.publish.try_begin() {
            PublishBegin::Started => Ok(()),
            PublishBegin::Cancelled => Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "save logically cancelled before publication",
            )),
        }
    }
}

/// Bounded `Write` adapter feeding the save SHA-256 without buffering the stream.
struct HasherWriter<'a>(&'a mut momiji_storage::Sha256);
impl std::io::Write for HasherWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Counts the exact bounded save stream while observing logical cancellation between chunks.
struct CancelCounter<'a> {
    cancel: &'a std::sync::atomic::AtomicBool,
    total: usize,
}

impl std::io::Write for CancelCounter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.cancel.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other(
                "save cancelled during reservation measurement",
            ));
        }
        self.total = self.total.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Forwards bounded chunks to the temp file and reports each accepted chunk length so test
/// stop gates can be placed deterministically without materializing the whole save output.
#[cfg(feature = "gui-test")]
struct ChunkSink<'a, F: FnMut(usize)> {
    file: &'a mut std::fs::File,
    on_chunk: &'a mut F,
}

#[cfg(feature = "gui-test")]
impl<F: FnMut(usize)> std::io::Write for ChunkSink<'_, F> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.file.write_all(buf)?;
        (self.on_chunk)(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SaveJob {
    /// Conservative pre-allocation memory estimate for bounded network save accounting
    /// (Phase 8-6-2B-R1 B-02, corrected in R3E Work C).
    ///
    /// The estimate now matches the actual save mechanism for every target: the encoded output is
    /// streamed from an immutable generation (TrackedText or a state-holding snapshot encoder),
    /// so there is no full encoded `Vec` and no full UTF-8 journal payload. The only new
    /// document-sized allocation is the published `Observed` generation returned by the strict
    /// save. `Arc`-shared state (snapshot Rope, tracked pieces, the source `LoadedFile`) is not
    /// re-counted. Save As additionally decodes the published generation into a `LoadedFile`
    /// text view for non-UTF-8 encodings, which is included below.
    pub fn estimated_memory_bytes(&self) -> usize {
        let utf8_len = self.snapshot.byte_len();
        // Exact encoded output length from the same bounded encoder used by the save. This pass
        // materializes no document-sized buffer and keeps the reservation aligned with the actual
        // save mechanism (R3E Work C). This method is NOT called on the GUI thread in R4; the
        // product acquires a zero-byte admission lease and grows it inside the save worker.
        let mut snapshot_source = None;
        let encoded_len = self
            .save_source(&mut snapshot_source)
            .len()
            .unwrap_or_else(|_| utf8_len.saturating_mul(2));
        self.reservation_for_encoded(encoded_len)
    }

    /// Cancellation-aware exact reservation for the background save worker (R4 E-02/E-03).
    /// The same bounded encoder is streamed into a counting sink; the GUI thread never scans the
    /// document. Cancellation is observed between bounded chunks, before any destructive write.
    pub fn estimated_memory_bytes_cancellable(
        &self,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<usize, AppError> {
        let mut snapshot_source = None;
        let source = self.save_source(&mut snapshot_source);
        let mut counter = CancelCounter { cancel, total: 0 };
        source.write_to(&mut counter).map_err(|error| {
            AppError::Save(momiji_storage::SaveError::Failed {
                stage: momiji_storage::SaveStage::Write,
                error,
            })
        })?;
        Ok(self.reservation_for_encoded(counter.total))
    }

    fn reservation_for_encoded(&self, encoded_len: usize) -> usize {
        let (encoding, _) = self.encoding_and_bom();
        let decoded_bound = match &self.target {
            _ if self.encoding_override.is_some()
                && !matches!(encoding, Encoding::Utf8 | Encoding::Utf8Bom) =>
            {
                // Phase 8-8-1: a re-encoded save (in place or Save As) decodes the
                // published generation into the document's new `LoadedFile`.
                self.snapshot.byte_len()
            }
            SaveTarget::Create(_, _, _)
                if !matches!(encoding, Encoding::Utf8 | Encoding::Utf8Bom) =>
            {
                // The published bytes are a lossless encoding of the same snapshot text, so the
                // re-decoded document text is bounded by the snapshot's UTF-8 length. An
                // unrepresentable/invalid encoding fails before publication.
                self.snapshot.byte_len()
            }
            _ => 0,
        };
        // Simultaneously live bounded buffers in the strict save: 64 KiB SaveEmitter during the
        // temporary-file write/recheck regeneration, 64 KiB CompareSink scratch, 64 KiB stack
        // chunk for the observed-original streaming comparison, and constant metadata/attributes.
        // 256 KiB is a conservative fixed bound, not a document-sized buffer.
        encoded_len
            .saturating_add(decoded_bound)
            .saturating_add(256 * 1024)
            .max(4096)
    }

    /// Exact encoded byte sequence (whole-buffer compatibility path). The product save worker uses
    /// [`Self::save_source`] and never materializes this for document-sized data.
    pub fn bytes_to_write(&self) -> Result<Vec<u8>, AppError> {
        if let Some(chosen) = self.encoding_override {
            let text = self.snapshot_text_utf8()?;
            return Ok(momiji_storage::encode(
                &text,
                chosen.encoding,
                chosen.bom,
                None,
            )?);
        }
        if let Some(tracked) = &self.tracked {
            return Ok(tracked.bytes_for_save()?);
        }
        let text = self.snapshot_text_utf8()?;
        if let Some((encoding, has_bom)) = self.recovered_encoding {
            return Ok(momiji_storage::encode(&text, encoding, has_bom, None)?);
        }
        Ok(text.into_bytes())
    }

    /// Builds the bounded save-byte source for this job's immutable generation. When original-byte
    /// provenance exists the existing `TrackedText` encoder is reused; otherwise a state-holding
    /// snapshot encoder produces the same bytes without a full text or output buffer.
    fn save_source<'a>(
        &'a self,
        snapshot_source: &'a mut Option<momiji_storage::SnapshotSaveSource>,
    ) -> &'a dyn momiji_storage::SaveByteSource {
        if let Some(tracked) = &self.tracked {
            return tracked;
        }
        let (encoding, bom) = self.encoding_and_bom();
        *snapshot_source = Some(momiji_storage::SnapshotSaveSource::new(
            self.snapshot.clone(),
            encoding,
            bom,
        ));
        snapshot_source
            .as_ref()
            .expect("snapshot save source was just initialized")
    }

    /// Extracts the canonical UTF-8 text of the snapshot being saved (for recovery journal payload).
    pub fn snapshot_text_utf8(&self) -> Result<String, AppError> {
        let mut text = String::with_capacity(self.snapshot.byte_len());
        for chunk in self.snapshot.chunks() {
            text.push_str(chunk);
        }
        Ok(text)
    }

    /// Streams the canonical UTF-8 text of the snapshot into `writer` in bounded chunks so the
    /// recovery journal never needs a second full in-memory copy (Phase 8-6-2B-R2 Work B).
    pub fn write_utf8_payload(&self, writer: &mut dyn std::io::Write) -> std::io::Result<()> {
        for chunk in self.snapshot.chunks() {
            writer.write_all(chunk.as_bytes())?;
        }
        Ok(())
    }

    /// Returns the recovery-journal UTF-8 payload without a redundant full copy when the
    /// on-disk encoding is already UTF-8: in that case the payload is a BOM-stripped view of
    /// the exact encoded save bytes (Phase 8-6-2B-R1 B-02). Otherwise the UTF-8 text is
    /// materialized from the shared snapshot chunks.
    pub fn utf8_journal_payload<'a>(
        &self,
        encoded: &'a [u8],
    ) -> Result<std::borrow::Cow<'a, [u8]>, AppError> {
        let (encoding, has_bom) = self.encoding_and_bom();
        if matches!(encoding, Encoding::Utf8 | Encoding::Utf8Bom) {
            let skip = if has_bom { 3 } else { 0 };
            if encoded.len() >= skip {
                return Ok(std::borrow::Cow::Borrowed(&encoded[skip..]));
            }
        }
        Ok(std::borrow::Cow::Owned(
            self.snapshot_text_utf8()?.into_bytes(),
        ))
    }

    /// Returns the exact `(Encoding, has_bom)` that governs this save job.
    pub fn encoding_and_bom(&self) -> (Encoding, bool) {
        encoding_and_bom_for(
            &self.target,
            self.recovered_encoding,
            self.encoding_override,
        )
    }

    /// Phase 8-8-1: turns this prepared job into a save in `chosen`. The
    /// target path, arbitration and save ticket are unchanged; only the bytes
    /// differ: the whole snapshot is re-encoded (the original-byte tracker is
    /// dropped) and, for an in-place save, the document's file afterwards
    /// describes the new encoding.
    ///
    /// The job stays an ordinary save, which copies the unedited original
    /// bytes, when it already writes exactly `chosen`: an in-place save in the
    /// file's own encoding and BOM, or a Save As whose tracked source has that
    /// encoding and BOM. Otherwise (Save As keeps no BOM of its own, and the
    /// tracker would copy the original BOM) the choice is written by
    /// re-encoding. Conflict overwrites keep their own approval flow and are
    /// not converted: such a job is refused when it runs.
    #[must_use]
    pub fn with_encoding(mut self, chosen: SaveEncoding) -> Self {
        let wanted = (chosen.encoding, chosen.bom);
        let already = self.encoding_override.is_none()
            && match &self.target {
                SaveTarget::Replace(..) => self.encoding_and_bom() == wanted,
                SaveTarget::Create(_, encoding, _)
                | SaveTarget::ApprovedSaveAs(_, encoding, _, _) => {
                    *encoding == chosen.encoding
                        && self.recovered_encoding.is_none()
                        && self
                            .tracked
                            .as_ref()
                            .is_some_and(|tracked| tracked.source_encoding() == wanted)
                }
                SaveTarget::ApprovedConflictReplace(..) => false,
            };
        if already {
            return self;
        }
        self.tracked = None;
        self.encoding_override = Some(chosen);
        self.target = match self.target {
            SaveTarget::Create(path, _, mount) => SaveTarget::Create(path, chosen.encoding, mount),
            SaveTarget::ApprovedSaveAs(path, _, fingerprint, mount) => {
                SaveTarget::ApprovedSaveAs(path, chosen.encoding, fingerprint, mount)
            }
            other => other,
        };
        self
    }

    /// Phase 8-8-1: for a save in a chosen encoding, refuses text that cannot be
    /// written in it or would read back as different characters.
    pub fn check_chosen_encoding(&self) -> Result<(), AppError> {
        if self.encoding_override.is_some() && self.source_read_only {
            return Err(momiji_storage::CodecError::EncodingNeedsSelection.into());
        }
        match self.encoding_override {
            Some(chosen) => Ok(momiji_storage::check_encodable(
                self.snapshot.chunks(),
                chosen.encoding,
                chosen.bom,
            )?),
            None => Ok(()),
        }
    }

    /// Phase 8-8-1: whether this job writes a user-chosen encoding.
    pub fn encoding_override(&self) -> Option<SaveEncoding> {
        self.encoding_override
    }

    pub fn target_path(&self) -> &Path {
        match &self.target {
            SaveTarget::Replace(file) | SaveTarget::ApprovedConflictReplace(file, _) => file.path(),
            SaveTarget::Create(path, _, _) | SaveTarget::ApprovedSaveAs(path, _, _, _) => {
                path.as_path()
            }
        }
    }

    pub fn expected_mount(&self) -> Option<&momiji_storage::MountIdentity> {
        match &self.target {
            SaveTarget::Replace(_) | SaveTarget::ApprovedConflictReplace(_, _) => None,
            SaveTarget::Create(_, _, mount) | SaveTarget::ApprovedSaveAs(_, _, _, mount) => {
                mount.as_ref()
            }
        }
    }

    /// Phase 8-6-2C-2: the mount identity governing this save's destination, usable
    /// for per-share SMB policy resolution without any filesystem I/O.
    pub fn target_mount_identity(&self) -> Option<momiji_storage::MountIdentity> {
        match &self.target {
            SaveTarget::Replace(file) | SaveTarget::ApprovedConflictReplace(file, _) => {
                Some(file.mount_identity().clone())
            }
            SaveTarget::Create(_, _, mount) | SaveTarget::ApprovedSaveAs(_, _, _, mount) => {
                mount.clone()
            }
        }
    }

    /// Encoded byte length of this job's immutable save generation (no I/O). Used
    /// for the size-aware network logical timeout (Phase 8-6-2C-2-R1 Work R1-F).
    /// For a non-UTF-8 target this encodes the whole document, so callers must not
    /// run it on the GUI thread for large documents (Phase 8-8-1).
    pub fn encoded_len_estimate(&self) -> u64 {
        let mut slot = None;
        self.save_source(&mut slot).len().unwrap_or(0) as u64
    }

    pub fn is_create_target(&self) -> bool {
        matches!(self.target, SaveTarget::Create(..))
    }

    pub fn revision(&self) -> Revision {
        self.ticket.revision
    }

    /// Shared publication-boundary control. The GUI timeout path uses it to prevent a save
    /// that was logically cancelled before publication from ever starting the atomic replace.
    pub fn publish_control(&self) -> SavePublishControl {
        self.publish.clone()
    }

    /// SHA-256 of the exact streamed save bytes, computed without materializing them.
    pub fn stream_sha256(&self) -> Result<String, AppError> {
        // Phase 8-8-1: report an unconvertible character for what it is before
        // any backup, journal or write stage (the same check runs again in
        // `run_streaming`, the stage that writes).
        self.check_chosen_encoding()?;
        let mut hasher = momiji_storage::Sha256::new();
        let mut snapshot_source = None;
        let source = self.save_source(&mut snapshot_source);
        source
            .write_to(&mut HasherWriter(&mut hasher))
            .map_err(|error| {
                AppError::Save(momiji_storage::SaveError::Failed {
                    stage: momiji_storage::SaveStage::Write,
                    error,
                })
            })?;
        Ok(momiji_storage::sha256::encode_hex(&hasher.finalize()))
    }

    /// Runs the save from an immutable generation using bounded chunks for EVERY reachable save
    /// target, including Save As / new / recovered documents (Phase 8-6-2B-R3E Work B).
    pub fn run_streaming(self) -> CompletedSave {
        #[cfg(feature = "gui-test")]
        let failpoint = save_test_hook::take_for_path(self.target_path());
        #[cfg(feature = "gui-test")]
        if failpoint.is_some() {
            save_test_hook::record_execution();
            save_test_hook::wait_if_held();
        }
        // Phase 8-7-2 (§5): the streaming path (the normal save since
        // Phase 8-6-2B-R3E) honours the same pre-write failpoints as
        // `run_with_bytes`; without them the P8-2-R1/R2 "before write"
        // harness checks saved for real instead of injecting the failure.
        #[cfg(feature = "gui-test")]
        if matches!(failpoint, Some(SaveTestFailpoint::BeforeWrite)) {
            return CompletedSave {
                reencoded: self.encoding_override.is_some(),
                ticket: self.ticket,
                result: Err(AppError::Save(SaveError::Uncertain {
                    stage: momiji_storage::SaveStage::VerifyReplacement,
                    recovery: None,
                    error: std::io::Error::other(
                        "gui-test injected save uncertainty before publish",
                    ),
                })),
            };
        }
        let SaveJob {
            ticket,
            target,
            snapshot,
            tracked,
            recovered_encoding,
            encoding_override,
            source_read_only,
            publish,
        } = self;
        let reencoded = encoding_override.is_some();
        let (encoding, bom) = encoding_and_bom_for(&target, recovered_encoding, encoding_override);
        // Phase 8-8-1: a save in a chosen encoding is refused before anything is
        // written when a character cannot be written, or would read back as a
        // different character. The original file and the document are untouched.
        if reencoded {
            let refused =
                if matches!(target, SaveTarget::ApprovedConflictReplace(..)) || source_read_only {
                    Err(momiji_storage::CodecError::EncodingNeedsSelection)
                } else {
                    momiji_storage::check_encodable(snapshot.chunks(), encoding, bom)
                };
            if let Err(error) = refused {
                return CompletedSave {
                    ticket,
                    result: Err(AppError::Codec(error)),
                    reencoded,
                };
            }
        }
        let snapshot_source = if tracked.is_none() {
            Some(momiji_storage::SnapshotSaveSource::new(
                snapshot, encoding, bom,
            ))
        } else {
            None
        };
        let source: &dyn momiji_storage::SaveByteSource = match tracked.as_ref() {
            Some(tracked) => tracked,
            None => snapshot_source
                .as_ref()
                .expect("untracked save has a snapshot source"),
        };
        #[cfg(feature = "gui-test")]
        let mut steps = save_test_hook::GuiTestSaveSteps {
            failpoint,
            path: target_path_of(&target),
            publish: publish.clone(),
        };
        #[cfg(not(feature = "gui-test"))]
        let mut steps = StreamingSaveSteps { publish };
        let probe = crate::mount_runtime::AppMountProbe;
        let result = match target {
            SaveTarget::Replace(mut file) if reencoded => file
                .save_stream_reencoded_with_mount_probe_and_steps(
                    source, encoding, &probe, &mut steps,
                )
                .map(|()| *file)
                .map_err(Into::into),
            SaveTarget::Replace(mut file) => file
                .save_stream_with_mount_probe_and_steps(source, &probe, &mut steps)
                .map(|()| *file)
                .map_err(Into::into),
            SaveTarget::ApprovedConflictReplace(mut file, approved_fp) => file
                .save_stream_with_approved_disk_fingerprint_and_steps(
                    source,
                    &approved_fp,
                    &probe,
                    &mut steps,
                )
                .map(|()| *file)
                .map_err(Into::into),
            SaveTarget::ApprovedSaveAs(path, encoding, approved_fp, expected_mount) => {
                momiji_storage::save_as_overwrite_with_approved_and_stream_steps(
                    path,
                    source,
                    &approved_fp,
                    Some(encoding),
                    expected_mount.as_ref(),
                    &probe,
                    &mut steps,
                )
                .map_err(Into::into)
            }
            SaveTarget::Create(path, encoding, expected_mount) => {
                momiji_storage::save_as_new_with_expected_mount_and_stream_steps(
                    path,
                    source,
                    Some(encoding),
                    expected_mount.as_ref(),
                    &probe,
                    &mut steps,
                )
                .map_err(Into::into)
            }
        };
        #[cfg(feature = "gui-test")]
        if matches!(failpoint, Some(SaveTestFailpoint::AfterWrite)) && result.is_ok() {
            // R6 R5-03 parity with run_with_bytes: post-publish uncertainty injection.
            return CompletedSave {
                ticket,
                reencoded,
                result: Err(AppError::Save(SaveError::Uncertain {
                    stage: momiji_storage::SaveStage::SyncDirectory,
                    recovery: None,
                    error: std::io::Error::other(
                        "gui-test injected save uncertainty after publish",
                    ),
                })),
            };
        }
        CompletedSave {
            ticket,
            result,
            reencoded,
        }
    }

    /// Completes the save job using pre-computed encoded bytes (guaranteed identical to journal SHA-256).
    pub fn run_with_bytes(self, bytes: Vec<u8>) -> CompletedSave {
        // Phase 8-8-1: saves in a chosen encoding run only through the
        // streaming path, which checks the text and re-describes the file.
        if self.encoding_override.is_some() {
            return CompletedSave {
                ticket: self.ticket,
                result: Err(AppError::Codec(
                    momiji_storage::CodecError::EncodingNeedsSelection,
                )),
                reencoded: true,
            };
        }
        #[cfg(feature = "gui-test")]
        let failpoint = save_test_hook::take_for_path(self.target_path());
        #[cfg(feature = "gui-test")]
        if failpoint.is_some() {
            save_test_hook::record_execution();
            save_test_hook::wait_if_held();
        }
        #[cfg(feature = "gui-test")]
        if matches!(failpoint, Some(SaveTestFailpoint::BeforeWrite)) {
            return CompletedSave {
                reencoded: false,
                ticket: self.ticket,
                result: Err(AppError::Save(SaveError::Uncertain {
                    stage: momiji_storage::SaveStage::VerifyReplacement,
                    recovery: None,
                    error: std::io::Error::other(
                        "gui-test injected save uncertainty before publish",
                    ),
                })),
            };
        }
        #[cfg(feature = "gui-test")]
        if matches!(failpoint, Some(SaveTestFailpoint::MidWrite)) {
            return CompletedSave {
                reencoded: false,
                ticket: self.ticket,
                result: Err(AppError::Save(SaveError::Failed {
                    stage: momiji_storage::SaveStage::Write,
                    error: std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "gui-test injected mid-write network disconnect",
                    ),
                })),
            };
        }
        let probe = crate::mount_runtime::AppMountProbe;
        #[cfg(feature = "gui-test")]
        let steps_path = self.target_path().to_path_buf();
        #[cfg(feature = "gui-test")]
        let mut steps = save_test_hook::GuiTestSaveSteps {
            failpoint,
            path: steps_path,
            publish: self.publish.clone(),
        };
        #[cfg(not(feature = "gui-test"))]
        let mut steps = PublishBoundarySteps {
            control: self.publish.clone(),
        };

        let result = match self.target {
            SaveTarget::Replace(mut file) => file
                .save_with_mount_probe_and_steps(&bytes, &probe, &mut steps)
                .map(|()| *file)
                .map_err(Into::into),
            SaveTarget::ApprovedConflictReplace(mut file, approved_fp) => file
                .save_with_approved_disk_fingerprint_and_steps(
                    &bytes,
                    &approved_fp,
                    &probe,
                    &mut steps,
                )
                .map(|()| *file)
                .map_err(Into::into),
            SaveTarget::ApprovedSaveAs(path, encoding, approved_fp, expected_mount) => {
                momiji_storage::save_as_overwrite_with_approved_and_steps(
                    path,
                    &bytes,
                    &approved_fp,
                    Some(encoding),
                    expected_mount.as_ref(),
                    &probe,
                    &mut steps,
                )
                .map_err(Into::into)
            }
            SaveTarget::Create(path, encoding, expected_mount) => {
                momiji_storage::save_as_new_with_expected_mount_and_steps(
                    path,
                    &bytes,
                    Some(encoding),
                    expected_mount.as_ref(),
                    &probe,
                    &mut steps,
                )
                .map_err(Into::into)
            }
        };
        #[cfg(feature = "gui-test")]
        if matches!(failpoint, Some(SaveTestFailpoint::AfterWrite)) && result.is_ok() {
            return CompletedSave {
                reencoded: false,
                ticket: self.ticket,
                result: Err(AppError::Save(SaveError::Uncertain {
                    stage: momiji_storage::SaveStage::SyncDirectory,
                    recovery: None,
                    error: std::io::Error::other(
                        "gui-test injected save uncertainty after publish",
                    ),
                })),
            };
        }
        CompletedSave {
            ticket: self.ticket,
            result,
            reencoded: false,
        }
    }

    /// Aborts the save job before writing to disk, preserving the pending ticket lifecycle.
    pub fn abort_with_error(self, error: AppError) -> CompletedSave {
        CompletedSave {
            reencoded: self.encoding_override.is_some(),
            ticket: self.ticket,
            result: Err(error),
        }
    }

    pub fn run(self) -> CompletedSave {
        // Phase 8-8-1: a save in a chosen encoding always runs streaming (it
        // checks the text first and re-describes the published file).
        if self.encoding_override.is_some() {
            return self.run_streaming();
        }
        match self.bytes_to_write() {
            Ok(bytes) => self.run_with_bytes(bytes),
            Err(error) => self.abort_with_error(error),
        }
    }
}

#[derive(Default)]
pub(crate) struct DocumentStorage {
    file: Option<LoadedFile>,
    source: SourceBytes,
    line_endings: LineEndings,
    pending: Weak<SaveTicket>,
    last: Option<SaveStatus>,
    save_path_generation: u64,
    /// Phase 8-10-1: the saved revision while the file is missing on disk. The document counts
    /// as unsaved meanwhile (it may hold the only copy); the revision comes back with the file.
    missing_saved: Option<Revision>,
    /// Phase 8-10-1-R1: the revision of the last change brought in from the file, and the undo
    /// steps there were then if all of them came from the file (else 0).
    followed: Option<(Revision, usize)>,
}

#[derive(Default)]
enum SourceBytes {
    /// Documents created in the editor use canonical UTF-8, even after Save As.
    #[default]
    NewUtf8,
    /// Crash-recovered documents preserve original encoding, BOM, mixed newlines, source identity,
    /// and original baseline SHA-256 without binding to or modifying the original file on disk.
    Recovered {
        encoding: Encoding,
        has_bom: bool,
        source_path: Option<PathBuf>,
        baseline_sha256: Option<String>,
    },
    Opened(BTreeMap<u64, TrackedText>),
}

impl DocumentStorage {
    pub(crate) fn path(&self) -> Option<&Path> {
        self.file.as_ref().map(|f| f.path())
    }

    /// Phase 8-10-1: the loaded or saved generation the document is compared with.
    pub(crate) fn loaded_file(&self) -> Option<&LoadedFile> {
        self.file.as_ref()
    }

    pub(crate) fn save_pending(&self) -> bool {
        self.pending.strong_count() > 0
    }

    pub(crate) fn missing_saved(&self) -> Option<Revision> {
        self.missing_saved
    }

    pub(crate) fn set_missing_saved(&mut self, saved: Option<Revision>) {
        self.missing_saved = saved;
    }

    /// Phase 8-10-1: an external reload: `file` is what the document now holds.
    pub(crate) fn adopt_external(&mut self, file: LoadedFile) {
        self.file = Some(file);
        self.last = None;
        self.missing_saved = None;
    }

    /// Phase 8-10-1-R1: the document was brought up to date from its file at least once.
    pub(crate) fn followed(&self) -> bool {
        self.followed.is_some()
    }

    /// Phase 8-10-1-R1: every undo step of `editor` is a change brought in from the file (or
    /// there is none): the user made none of them.
    pub(crate) fn only_followed_steps(&self, editor: &Document) -> bool {
        editor.undo_depth() == 0 || self.followed == Some((editor.revision(), editor.undo_depth()))
    }

    /// Phase 8-10-1-R1: a change was brought in; `only`: [`Self::only_followed_steps`] held
    /// before it.
    pub(crate) fn set_followed(&mut self, editor: &Document, only: bool) {
        let steps = if only { editor.undo_depth() } else { 0 };
        self.followed = Some((editor.revision(), steps));
    }

    /// Phase 8-10-1-R1: what the document keeps in memory besides its text and its file: the undo
    /// steps, the piece lists and added text of their states, and the old file content they refer
    /// to when the document has a newer one.
    pub(crate) fn retained_bytes(&self, editor: &Document) -> usize {
        let SourceBytes::Opened(states) = &self.source else {
            return editor.history_bytes();
        };
        let old_source = states
            .get(&editor.revision().content_state())
            .filter(|now| {
                self.file
                    .as_ref()
                    .is_some_and(|file| !now.has_source_of(file.decoded()))
            })
            .map_or(0, TrackedText::source_len);
        self.steps_bytes(editor).saturating_add(old_source)
    }

    /// [`Self::retained_bytes`] without the old file content.
    pub(crate) fn steps_bytes(&self, editor: &Document) -> usize {
        let SourceBytes::Opened(states) = &self.source else {
            return editor.history_bytes();
        };
        // The oldest state also holds what states that are gone had added.
        let mut states = states.values();
        let oldest = states.next().map_or(0, TrackedText::kept_bytes);
        states
            .map(TrackedText::edit_bytes)
            .fold(editor.history_bytes(), usize::saturating_add)
            .saturating_add(oldest)
    }

    /// Phase 8-10-1: the same content bound to the file's new on-disk version.
    pub(crate) fn rebind_file(&mut self, file: LoadedFile) {
        self.file = Some(file);
    }

    pub(crate) fn mount_identity(&self) -> Option<&momiji_storage::MountIdentity> {
        self.file.as_ref().map(|f| f.mount_identity())
    }

    /// A recovered draft still protects its source without becoming a normal save target.
    pub(crate) fn arbitration_path(&self) -> Option<&Path> {
        self.path().or(match &self.source {
            SourceBytes::Recovered { source_path, .. } => source_path.as_deref(),
            _ => None,
        })
    }

    /// Cached `(dev, ino)` captured when `LoadedFile` was opened or last saved (zero syscalls).
    pub(crate) fn cached_file_identity(&self) -> Option<(u64, u64)> {
        self.file
            .as_ref()
            .and_then(LoadedFile::cached_file_identity)
    }

    pub(crate) fn for_new_text(text: &str) -> Self {
        Self {
            line_endings: LineEndings::count(text),
            ..Self::default()
        }
    }

    pub(crate) fn status(&self) -> SaveStatus {
        if self.pending.strong_count() > 0 {
            return SaveStatus::InProgress;
        }
        self.last.unwrap_or(if self.file.is_some() {
            SaveStatus::Ready
        } else {
            SaveStatus::Unnamed
        })
    }

    pub(crate) fn prepare_edit(
        &self,
        editor: &Document,
        tx: &Transaction,
    ) -> Result<Option<TrackedText>, AppError> {
        let Some(tracked) = self.tracker(editor.revision())? else {
            return Ok(None);
        };
        Ok(Some(tracked_after(
            tracked.clone(),
            &editor.snapshot(),
            tx,
        )?))
    }

    /// Phase 8-8-6: the recovery tracking at `revision` (a shared copy) for a background bulk
    /// edit to update.
    pub(crate) fn tracked_at(&self, revision: Revision) -> Result<Option<TrackedText>, AppError> {
        Ok(self.tracker(revision)?.cloned())
    }

    pub(crate) fn current_line_endings(&self) -> LineEndings {
        self.line_endings
    }

    /// Phase 8-8-6: installs the line-ending count a background bulk edit prepared.
    pub(crate) fn set_line_endings(&mut self, line_endings: LineEndings) {
        self.line_endings = line_endings;
    }

    pub(crate) fn track_edit(
        &mut self,
        editor: &Document,
        before: Revision,
        after: Revision,
        tracked: Option<TrackedText>,
    ) {
        if let SourceBytes::Opened(states) = &mut self.source
            && before.content_state() != after.content_state()
            && let Some(tracked) = tracked
        {
            states.insert(after.content_state(), tracked);
        }
        self.prune(editor);
    }

    pub(crate) fn prune(&mut self, editor: &Document) {
        if let SourceBytes::Opened(states) = &mut self.source {
            let retained: BTreeSet<_> = editor.retained_content_states().collect();
            states.retain(|state, _| retained.contains(state));
        }
    }

    fn tracker(&self, revision: Revision) -> Result<Option<&TrackedText>, AppError> {
        match &self.source {
            SourceBytes::NewUtf8 | SourceBytes::Recovered { .. } => Ok(None),
            SourceBytes::Opened(states) => states
                .get(&revision.content_state())
                .map(Some)
                .ok_or(AppError::MissingSourceProvenance),
        }
    }
}

impl App {
    pub fn attach_opened(&mut self, document: OpenDocument) -> Result<DocumentId, AppError> {
        let OpenEntry {
            editor, storage, ..
        } = opened_entry(document);
        self.add_document(editor, storage)
    }

    /// Attaches a crash-recovered document preserving its original encoding, BOM presence,
    /// exact line endings (including mixed newlines), and source file identity while marking
    /// it unsaved (`is_dirty() == true`) and leaving the original file on disk untouched.
    pub fn attach_recovered(
        &mut self,
        text: &str,
        encoding: Encoding,
        has_bom: bool,
        source_path: Option<PathBuf>,
    ) -> Result<DocumentId, AppError> {
        self.attach_recovered_with_fingerprint(text, encoding, has_bom, source_path, None)
    }

    /// Attaches a crash-recovered document preserving its original encoding, BOM presence,
    /// exact line endings (including mixed newlines), source file identity, and load/save
    /// baseline SHA-256 while marking it unsaved (`is_dirty() == true`).
    pub fn attach_recovered_with_fingerprint(
        &mut self,
        text: &str,
        encoding: Encoding,
        has_bom: bool,
        source_path: Option<PathBuf>,
        baseline_sha256: Option<String>,
    ) -> Result<DocumentId, AppError> {
        if let (Some(path), Some(registry)) = (&source_path, &self.document_arbitrator) {
            registry
                .try_begin_document_mutation_with_identity(
                    path,
                    None,
                    crate::folder_compare_session::DocumentMutationKind::Edit,
                )
                .map_err(|_| AppError::CopyCommitInProgress)?;
        }
        let mut editor = Document::new(text);
        editor.mark_unsaved();
        let storage = DocumentStorage {
            file: None,
            source: SourceBytes::Recovered {
                encoding,
                has_bom,
                source_path,
                baseline_sha256,
            },
            line_endings: LineEndings::count(text),
            ..DocumentStorage::default()
        };
        self.add_document(editor, storage)
    }

    pub fn document_mount_identity(
        &self,
        view: ViewId,
    ) -> Result<Option<momiji_storage::MountIdentity>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(entry.storage.mount_identity().cloned())
    }

    /// Returns a cheap clone of the loaded generation (Arc-shared bytes/text) for a background
    /// encoding reinterpretation without touching the GUI-thread document (R3E Work D).
    pub fn document_loaded_file(&self, view: ViewId) -> Result<Option<LoadedFile>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(entry.storage.file.clone())
    }

    /// Monotonic counter incremented whenever this document completes a save to a different
    /// path (e.g. Save As or first save of an unnamed document). Used to invalidate stale AI
    /// proposals across Save As (Phase 8-5 design §4.2 #6).
    pub fn save_path_generation(&self, view: ViewId) -> Result<u64, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(entry.storage.save_path_generation)
    }

    pub fn file_info(&self, view: ViewId) -> Result<FileInfo, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        let Some(file) = &entry.storage.file else {
            return match &entry.storage.source {
                SourceBytes::Recovered {
                    encoding,
                    has_bom,
                    source_path,
                    baseline_sha256,
                } => Ok(FileInfo {
                    path: None,
                    encoding: *encoding,
                    has_bom: *has_bom,
                    detected: None,
                    original_line_endings: entry.storage.line_endings,
                    recovered_source_path: source_path.clone(),
                    baseline_sha256: baseline_sha256.clone(),
                }),
                _ => Ok(FileInfo {
                    path: None,
                    encoding: Encoding::Utf8,
                    has_bom: false,
                    detected: None,
                    original_line_endings: LineEndings::default(),
                    recovered_source_path: None,
                    baseline_sha256: None,
                }),
            };
        };
        Ok(FileInfo {
            path: Some(file.path().to_path_buf()),
            encoding: file.decoded().encoding(),
            has_bom: file.decoded().has_bom(),
            detected: Some(file.decoded().detection().clone()),
            original_line_endings: file.line_endings(),
            recovered_source_path: None,
            baseline_sha256: Some(file.baseline_sha256().to_owned()),
        })
    }

    /// Returns the current line endings, including edits and history replay.
    pub fn line_endings(&self, view: ViewId) -> Result<LineEndings, AppError> {
        Ok(self
            .document(self.view(view)?.document)?
            .storage
            .line_endings)
    }

    /// Applies only newline edits. Unrelated bytes retain their provenance,
    /// and one Undo returns the document to its original line endings.
    pub fn convert_line_endings(
        &mut self,
        view: ViewId,
        ending: LineEnding,
    ) -> Result<(), AppError> {
        let document = self.view(view)?.document;
        self.require_no_composition(document)?;
        let snapshot = self.snapshot(view)?;
        let replacement = ending.as_str();
        let mut bytes = snapshot
            .chunks()
            .flat_map(str::bytes)
            .enumerate()
            .peekable();
        let mut edits = Vec::new();
        while let Some((at, byte)) = bytes.next() {
            let previous = match byte {
                b'\r' if bytes.peek() == Some(&(at + 1, b'\n')) => {
                    bytes.next();
                    "\r\n"
                }
                b'\r' => "\r",
                b'\n' => "\n",
                _ => continue,
            };
            if previous != replacement {
                edits.push(Edit {
                    range: BytePos(at)..BytePos(at + previous.len()),
                    replacement: replacement.to_owned(),
                });
            }
        }
        if !edits.is_empty() {
            self.apply_document(
                document,
                Transaction {
                    edits,
                    selections: None,
                },
            )?;
        }
        Ok(())
    }

    pub fn external_check(&self, view: ViewId) -> Result<Option<ExternalCheck>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        if entry.storage.pending.strong_count() > 0 {
            return Ok(None);
        }
        Ok(entry.storage.file.clone().map(ExternalCheck))
    }

    /// R8-FC-R1 (R1-02): applies a reinterpretation computed off the GUI
    /// thread from `base`. Refused unless the document still holds exactly
    /// that generation (no save, reload or Save As happened meanwhile) and
    /// the usual reload conditions (same path, revision, not dirty, no save
    /// in progress) hold.
    pub fn reload_reinterpreted(
        &mut self,
        view: ViewId,
        expected: Revision,
        base: &LoadedFile,
        document: OpenDocument,
    ) -> Result<(), AppError> {
        let id = self.view(view)?.document;
        let current = self.document(id)?.storage.file.as_ref();
        if !current.is_some_and(|f| f.is_same_generation(base)) || base.path() != document.0.path()
        {
            return Err(AppError::ReloadTargetMismatch);
        }
        self.reload_opened(view, expected, document)
    }

    /// Reinterprets a selected on-disk file in another encoding. A late load
    /// cannot discard newer edits, nor replace a tab that has since saved as.
    ///
    /// When the reinterpretation yields exactly the same text (for example, an ambiguous UTF-8
    /// document explicitly confirmed as UTF-8), the existing Rope and history are reused and only
    /// the encoding metadata / read-only state are updated (Phase 8-6-2B-R3E Work D).
    pub fn reload_opened(
        &mut self,
        view: ViewId,
        expected: Revision,
        document: OpenDocument,
    ) -> Result<(), AppError> {
        let id = self.view(view)?.document;
        self.require_no_composition(id)?;
        self.arbitrate_document_mutation(
            id,
            crate::folder_compare_session::DocumentMutationKind::Reload,
        )?;
        let entry = self.document_mut(id)?;
        if entry.editor.is_dirty() || entry.editor.revision() != expected {
            return Err(AppError::ReloadWouldDiscardChanges);
        }
        if entry.storage.pending.strong_count() > 0 {
            return Err(AppError::SaveInProgress);
        }
        if entry.storage.file.as_ref().map(LoadedFile::path) != Some(document.0.path()) {
            return Err(AppError::ReloadTargetMismatch);
        }
        let same_text = match &document.1 {
            Some(ready) => snapshots_equal(&entry.editor.snapshot(), &ready.snapshot()),
            None => snapshot_equals_text(&entry.editor.snapshot(), &document.0.decoded().text()),
        };
        if same_text && !entry.editor.has_history() {
            let file = document.0;
            let revision = entry.editor.revision();
            entry.editor.set_read_only(file.decoded().is_read_only());
            entry.storage.line_endings = file.decoded().line_endings();
            entry.storage.source = SourceBytes::Opened(BTreeMap::from([(
                revision.content_state(),
                file.decoded().track(),
            )]));
            entry.storage.file = Some(file);
            return Ok(());
        }
        *entry = opened_entry(document);
        for view in self.views.values_mut().filter(|view| view.document == id) {
            view.viewport = None;
        }
        Ok(())
    }

    /// Explicitly discards unsaved edits of the document bound to `(view, expected_doc, expected_rev)`
    /// and replaces it with an ALREADY-LOADED and validated `OpenDocument` (B-A4-01).
    /// Fails closed without mutating the document if doc/revision/path changed, save is in progress,
    /// or IME composition is active.
    pub fn discard_and_reload_opened(
        &mut self,
        view: ViewId,
        expected_doc: DocumentId,
        expected_rev: Revision,
        document: OpenDocument,
    ) -> Result<(), AppError> {
        let id = self.view(view)?.document;
        if id != expected_doc {
            return Err(AppError::ReloadTargetMismatch);
        }
        self.require_no_composition(id)?;
        self.arbitrate_document_mutation(
            id,
            crate::folder_compare_session::DocumentMutationKind::Reload,
        )?;
        let entry = self.document_mut(id)?;
        if entry.editor.revision() != expected_rev {
            return Err(AppError::ReloadWouldDiscardChanges);
        }
        if entry.storage.pending.strong_count() > 0 {
            return Err(AppError::SaveInProgress);
        }
        if entry.storage.file.as_ref().map(LoadedFile::path) != Some(document.0.path()) {
            return Err(AppError::ReloadTargetMismatch);
        }
        *entry = opened_entry(document);
        for v in self.views.values_mut().filter(|v| v.document == id) {
            v.viewport = None;
        }
        Ok(())
    }

    /// Prepares an explicit conflict-resolution atomic replacement bound to
    /// `(view, expected_doc, expected_rev, approved_fp)` (B-A4-01).
    /// Uses `SaveTarget::ApprovedConflictReplace` (NEVER `SaveTarget::Create`).
    pub fn prepare_approved_conflict_overwrite(
        &mut self,
        view: ViewId,
        expected_doc: DocumentId,
        expected_rev: Revision,
        approved_fp: momiji_storage::FileFingerprint,
    ) -> Result<SaveJob, AppError> {
        let id = self.view(view)?.document;
        if id != expected_doc {
            return Err(AppError::StaleSave);
        }
        self.require_no_composition(id)?;
        let file = {
            let entry = self.document(id)?;
            if entry.storage.pending.strong_count() > 0 {
                return Err(AppError::SaveInProgress);
            }
            if entry.editor.is_read_only() {
                return Err(momiji_core::EditError::ReadOnly.into());
            }
            if entry.editor.revision() != expected_rev {
                return Err(AppError::StaleSave);
            }
            entry
                .storage
                .file
                .clone()
                .ok_or(AppError::SavePathRequired)?
        };
        let save_guard = self.arbitrate_save(id, file.path())?;
        let entry = self.document_mut(id)?;
        let recovered_encoding = match &entry.storage.source {
            SourceBytes::Recovered {
                encoding, has_bom, ..
            } => Some((*encoding, *has_bom)),
            _ => None,
        };
        let revision = entry.editor.revision();
        let tracked = entry.storage.tracker(revision)?.cloned();
        let ticket = Arc::new(SaveTicket {
            document: id,
            revision,
            _save_guard: save_guard,
        });
        entry.storage.pending = Arc::downgrade(&ticket);
        Ok(SaveJob {
            ticket,
            target: SaveTarget::ApprovedConflictReplace(Box::new(file), approved_fp),
            snapshot: entry.editor.snapshot(),
            tracked,
            recovered_encoding,
            encoding_override: None,
            source_read_only: entry.editor.is_read_only(),
            publish: SavePublishControl::new(),
        })
    }

    /// Prepares a Save As onto an existing destination after explicit user approval
    /// of that destination's captured fingerprint (Phase 8-6-2C-2-R1 Work R1-G).
    /// The destination is opened and re-verified inside the save worker; preparing
    /// this job performs no filesystem I/O on the GUI thread.
    pub fn prepare_save_as_overwrite(
        &mut self,
        view: ViewId,
        dest_path: PathBuf,
        approved_fp: momiji_storage::FileFingerprint,
        expected_mount: Option<momiji_storage::MountIdentity>,
    ) -> Result<SaveJob, AppError> {
        let id = self.view(view)?.document;
        self.require_no_composition(id)?;
        let encoding = {
            let entry = self.document(id)?;
            if entry.storage.pending.strong_count() > 0 {
                return Err(AppError::SaveInProgress);
            }
            if entry.editor.is_read_only() {
                return Err(momiji_core::EditError::ReadOnly.into());
            }
            match &entry.storage.source {
                SourceBytes::Recovered { encoding, .. } => *encoding,
                _ => entry
                    .storage
                    .file
                    .as_ref()
                    .map(|file| file.decoded().encoding())
                    .unwrap_or(Encoding::Utf8),
            }
        };
        let save_guard = self.arbitrate_save(id, &dest_path)?;
        let entry = self.document_mut(id)?;
        let recovered_encoding = match &entry.storage.source {
            SourceBytes::Recovered {
                encoding, has_bom, ..
            } => Some((*encoding, *has_bom)),
            _ => None,
        };
        let revision = entry.editor.revision();
        let tracked = entry.storage.tracker(revision)?.cloned();
        let ticket = Arc::new(SaveTicket {
            document: id,
            revision,
            _save_guard: save_guard,
        });
        entry.storage.pending = Arc::downgrade(&ticket);
        Ok(SaveJob {
            ticket,
            target: SaveTarget::ApprovedSaveAs(dest_path, encoding, approved_fp, expected_mount),
            snapshot: entry.editor.snapshot(),
            tracked,
            recovered_encoding,
            encoding_override: None,
            source_read_only: entry.editor.is_read_only(),
            publish: SavePublishControl::new(),
        })
    }

    /// Counts how many live views currently share the same `DocumentId` (for conflict/discard disclosure).
    pub fn document_view_count(&self, document: DocumentId) -> usize {
        self.views
            .values()
            .filter(|v| v.document == document)
            .count()
    }

    pub(crate) fn prepare_save(
        &mut self,
        document: DocumentId,
        alternate_path: Option<PathBuf>,
    ) -> Result<SaveJob, AppError> {
        self.prepare_save_with_mount(document, alternate_path.map(|p| (p, None)))
    }

    pub(crate) fn prepare_save_with_mount(
        &mut self,
        document: DocumentId,
        alternate_path_and_mount: Option<(PathBuf, Option<momiji_storage::MountIdentity>)>,
    ) -> Result<SaveJob, AppError> {
        self.require_no_composition(document)?;
        let (target, target_path_for_arb, recovered_encoding) = {
            let entry = self.document(document)?;
            if entry.storage.pending.strong_count() > 0 {
                return Err(AppError::SaveInProgress);
            }
            if alternate_path_and_mount.is_none() && entry.editor.is_read_only() {
                return Err(momiji_core::EditError::ReadOnly.into());
            }
            let recovered_encoding = match &entry.storage.source {
                SourceBytes::Recovered {
                    encoding, has_bom, ..
                } => Some((*encoding, *has_bom)),
                _ => None,
            };
            let target = match alternate_path_and_mount {
                Some((path, expected_mount)) => SaveTarget::Create(
                    path,
                    entry
                        .storage
                        .file
                        .as_ref()
                        .map(|file| file.decoded().encoding())
                        .or_else(|| recovered_encoding.map(|(enc, _)| enc))
                        .unwrap_or(Encoding::Utf8),
                    expected_mount,
                ),
                None => SaveTarget::Replace(Box::new(
                    entry
                        .storage
                        .file
                        .clone()
                        .ok_or(AppError::SavePathRequired)?,
                )),
            };
            let target_path = match &target {
                SaveTarget::Replace(f) | SaveTarget::ApprovedConflictReplace(f, _) => {
                    f.path().to_path_buf()
                }
                SaveTarget::Create(p, _, _) | SaveTarget::ApprovedSaveAs(p, _, _, _) => p.clone(),
            };
            (target, target_path, recovered_encoding)
        };
        let save_guard = self.arbitrate_save(document, &target_path_for_arb)?;
        let entry = self.document_mut(document)?;
        let revision = entry.editor.revision();
        let tracked = entry.storage.tracker(revision)?.cloned();
        let ticket = Arc::new(SaveTicket {
            document,
            revision,
            _save_guard: save_guard,
        });
        entry.storage.pending = Arc::downgrade(&ticket);
        Ok(SaveJob {
            ticket,
            target,
            snapshot: entry.editor.snapshot(),
            tracked,
            recovered_encoding,
            encoding_override: None,
            source_read_only: entry.editor.is_read_only(),
            publish: SavePublishControl::new(),
        })
    }

    /// Detaches the GUI's pending save handle after a logical network timeout (Phase 8-6-2B B-01):
    /// - Transitions `SaveStatus` to `SaveStatus::Uncertain` so `request_quit` is not permanently
    ///   blocked by `BlockedSaveInProgress` and the user can immediately rescue via local Save As.
    /// - Preserves `dirty`, `baseline_sha256`, and Undo/Redo history untouched.
    /// - Any late completion from the detached worker will fail `Weak::ptr_eq` in `complete_save`
    ///   with `AppError::StaleSave`, while the worker's `SaveReservationGuard` continues blocking
    ///   concurrent writes to the same destination until the worker actually exits.
    ///
    /// `cancelled_before_publish`: the logical timeout won the publication
    /// boundary, so nothing was published (R7 IA-08: the status says "save
    /// failed", consistent with the "cancelled before publication" notice,
    /// instead of "outcome uncertain").
    pub fn detach_pending_save_on_timeout(
        &mut self,
        view: ViewId,
        cancelled_before_publish: bool,
    ) -> Result<(), AppError> {
        let document = self.view(view)?.document;
        let entry = self.document_mut(document)?;
        if entry.storage.pending.strong_count() > 0 {
            entry.storage.pending = Weak::new();
            entry.storage.last = Some(timeout_save_status(cancelled_before_publish));
        }
        Ok(())
    }

    pub fn complete_save(&mut self, completion: CompletedSave) -> Result<(), AppError> {
        let entry = self.document_mut(completion.ticket.document)?;
        if !entry
            .storage
            .pending
            .ptr_eq(&Arc::downgrade(&completion.ticket))
        {
            return Err(AppError::StaleSave);
        }
        entry.storage.pending = Weak::new();
        match completion.result {
            Ok(file) => {
                let path_changed =
                    entry.storage.file.as_ref().map(|f| f.path()) != Some(file.path());
                if matches!(entry.storage.source, SourceBytes::Recovered { .. })
                    && entry.editor.revision() == completion.ticket.revision
                {
                    entry.storage.source = SourceBytes::Opened(BTreeMap::from([(
                        completion.ticket.revision.content_state(),
                        file.decoded().track(),
                    )]));
                }
                if completion.reencoded {
                    // Phase 8-8-1: the file now holds `encode(snapshot)` in the new
                    // encoding, so byte provenance of the old original no longer
                    // applies. Track the published generation when nothing was
                    // edited meanwhile; otherwise later saves re-encode the whole
                    // snapshot in the file's (new) encoding.
                    entry.storage.source = if entry.editor.revision() == completion.ticket.revision
                    {
                        SourceBytes::Opened(BTreeMap::from([(
                            completion.ticket.revision.content_state(),
                            file.decoded().track(),
                        )]))
                    } else {
                        SourceBytes::NewUtf8
                    };
                }
                entry.storage.file = Some(file);
                if path_changed {
                    entry.storage.save_path_generation =
                        entry.storage.save_path_generation.saturating_add(1);
                }
                entry.editor.mark_saved(completion.ticket.revision)?;
                entry.storage.missing_saved = None;
                entry.storage.last = Some(SaveStatus::Saved);
                Ok(())
            }
            Err(error) => {
                entry.storage.last = Some(match error {
                    AppError::Save(SaveError::Conflict(_)) => SaveStatus::Conflicted,
                    AppError::Save(SaveError::Uncertain { .. }) => SaveStatus::Uncertain,
                    _ => SaveStatus::Failed,
                });
                Err(error)
            }
        }
    }
}

/// Compares a snapshot to a text view in bounded chunks without allocating a full copy.
fn snapshot_equals_text(snapshot: &Snapshot, text: &str) -> bool {
    if snapshot.byte_len() != text.len() {
        return false;
    }
    let mut remaining = text;
    for chunk in snapshot.chunks() {
        if !remaining.starts_with(chunk) {
            return false;
        }
        remaining = &remaining[chunk.len()..];
    }
    remaining.is_empty()
}

/// Compares two snapshots chunk by chunk, whatever the chunk borders are.
fn snapshots_equal(left: &Snapshot, right: &Snapshot) -> bool {
    if left.byte_len() != right.byte_len() {
        return false;
    }
    let (mut left, mut right) = (left.chunks(), right.chunks());
    let (mut a, mut b): (&[u8], &[u8]) = (&[], &[]);
    loop {
        if a.is_empty() {
            a = left.next().unwrap_or_default().as_bytes();
        }
        if b.is_empty() {
            b = right.next().unwrap_or_default().as_bytes();
        }
        let n = a.len().min(b.len());
        if n == 0 {
            return a.is_empty() && b.is_empty();
        }
        if a[..n] != b[..n] {
            return false;
        }
        (a, b) = (&a[n..], &b[n..]);
    }
}

pub(crate) fn opened_entry(document: OpenDocument) -> OpenEntry {
    let OpenDocument(file, ready) = document;
    let mut editor = ready.map_or_else(|| Document::new(&file.decoded().text()), |ready| *ready);
    editor.set_read_only(file.decoded().is_read_only());
    let storage = DocumentStorage {
        line_endings: file.decoded().line_endings(),
        source: SourceBytes::Opened(BTreeMap::from([(
            editor.revision().content_state(),
            file.decoded().track(),
        )])),
        file: Some(file),
        ..DocumentStorage::default()
    };
    // Bound `first_line` extraction to at most 256 bytes (UTF-8 char-boundary safe) so
    // huge single-line files never allocate a full-line transient String during `attach_opened`
    // (`FileType::detect` only inspects `#!` shebang prefixes; B-A3-R3-01).
    let first_line = editor
        .snapshot()
        .line_range(momiji_core::LineIndex(0), false)
        .ok()
        .and_then(|r| {
            let snap = editor.snapshot();
            let mut end = r.end.0.min(r.start.0.saturating_add(256));
            while end > r.start.0 && snap.byte_to_scalar(BytePos(end)).is_err() {
                end -= 1;
            }
            snap.text(r.start..BytePos(end)).ok()
        });
    let file_type = momiji_core::FileType::detect(
        storage.file.as_ref().map(|f| f.path()),
        first_line.as_deref(),
    );
    OpenEntry {
        editor,
        storage,
        bookmarks: crate::bookmarks::Bookmarks::default(),
        jump_history: crate::extras::JumpHistory::default(),
        modified_lines: crate::extras::ModifiedLines::default(),
        file_type,
    }
}

impl OpenEntry {
    pub(crate) fn update_line_endings(&mut self, before: &Snapshot, applied: &Applied) {
        if applied.changes.is_empty() {
            return;
        }
        let after = self.editor.snapshot();
        self.storage.line_endings =
            next_line_endings(self.storage.line_endings, before, &after, applied);
    }
}

/// The recovery tracking after `tx` (applied to `snapshot`): the changed edits replace their
/// ranges, the rest keeps the original bytes. Pure; Phase 8-8-6 bulk edits run it in the
/// background.
pub(crate) fn tracked_after(
    mut tracked: TrackedText,
    snapshot: &Snapshot,
    tx: &Transaction,
) -> Result<TrackedText, AppError> {
    let mut changes = Vec::new();
    for edit in &tx.edits {
        let old_len = edit.range.end.0.checked_sub(edit.range.start.0);
        if old_len != Some(edit.replacement.len())
            || snapshot.text(edit.range.clone())? != edit.replacement
        {
            changes.push(TextEdit {
                range: edit.range.clone(),
                replacement: &edit.replacement,
            });
        }
    }
    tracked.edit(&changes)?;
    Ok(tracked)
}

/// The line-ending counts after `applied` took `before` to `after`, from the `prior` counts.
/// Pure; Phase 8-8-6 bulk edits run it in the background.
pub(crate) fn next_line_endings(
    prior: LineEndings,
    before: &Snapshot,
    after: &Snapshot,
    applied: &Applied,
) -> LineEndings {
    if applied.changes.is_empty() {
        return prior;
    }
    // Phase 8-8-4: a transaction with many changes (indent / comment of a whole document)
    // costs more to count change by change than one linear pass over the text; the
    // full count is exact as well.
    if applied.changes.len() > LINE_ENDING_RECOUNT_CHANGES {
        return LineEndings::count_chunks(after.chunks());
    }
    changed_endings(prior, before, after, applied)
        .unwrap_or_else(|| LineEndings::count_chunks(after.chunks()))
}

/// Above this many changes, `update_line_endings` recounts the whole text.
const LINE_ENDING_RECOUNT_CHANGES: usize = 256;

fn changed_endings(
    prior: LineEndings,
    before: &Snapshot,
    after: &Snapshot,
    applied: &Applied,
) -> Option<LineEndings> {
    // Add one scalar on both sides of each edit to account for forming or
    // breaking CRLF. Merge overlapping ranges so shared neighbors count once.
    let removed = expanded_endings(
        before,
        applied.changes.iter().map(|change| change.before.clone()),
    )
    .ok()?;
    let added = expanded_endings(
        after,
        applied.changes.iter().map(|change| change.after.clone()),
    )
    .ok()?;
    Some(LineEndings {
        lf: prior.lf.checked_add(added.lf)?.checked_sub(removed.lf)?,
        crlf: prior
            .crlf
            .checked_add(added.crlf)?
            .checked_sub(removed.crlf)?,
        cr: prior.cr.checked_add(added.cr)?.checked_sub(removed.cr)?,
    })
}

fn expanded_endings(
    snapshot: &Snapshot,
    ranges: impl Iterator<Item = Range<BytePos>>,
) -> Result<LineEndings, EditError> {
    let mut counts = LineEndings::default();
    let mut pending: Option<Range<BytePos>> = None;
    let mut count = |range| -> Result<(), EditError> {
        let portion = LineEndings::count(&snapshot.text(range)?);
        counts.lf += portion.lf;
        counts.crlf += portion.crlf;
        counts.cr += portion.cr;
        Ok(())
    };
    for range in ranges {
        let start = snapshot.byte_to_scalar(range.start)?.0.saturating_sub(1);
        let end = (snapshot.byte_to_scalar(range.end)?.0 + 1).min(snapshot.scalar_len());
        let expanded =
            snapshot.scalar_to_byte(ScalarPos(start))?..snapshot.scalar_to_byte(ScalarPos(end))?;
        if let Some(current) = &mut pending
            && current.end >= expanded.start
        {
            current.end = current.end.max(expanded.end);
            continue;
        }
        if let Some(current) = pending.replace(expanded) {
            count(current)?;
        }
    }
    if let Some(current) = pending {
        count(current)?;
    }
    Ok(counts)
}

#[cfg(test)]
mod r7_timeout_status_tests {
    use super::*;

    /// R7 (IA-08): a timeout that won the publication boundary is a plain
    /// failure (matches the "cancelled before publication" notice); only a
    /// timeout after publication started is "outcome uncertain".
    #[test]
    fn timeout_status_matches_the_publication_boundary() {
        assert_eq!(timeout_save_status(true), SaveStatus::Failed);
        assert_eq!(timeout_save_status(false), SaveStatus::Uncertain);
    }
}

#[cfg(test)]
mod tests {
    use crate::{CommandArgs, CommandId, Mode};

    use super::*;

    /// Phase 9-2: what is decoded ahead of the attachment is the same text, and only a file
    /// that needs decoding is made ready (UTF-8 keeps its memory use).
    #[test]
    fn a_legacy_file_is_decoded_before_it_is_attached() {
        let folder = std::env::temp_dir().join(format!("momiji-prepared-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let text = "日本語の行と ABC\r\n".repeat(5000);
        let legacy = folder.join("legacy.txt");
        let bytes = momiji_storage::encode(&text, Encoding::ShiftJis, false, None).unwrap();
        std::fs::write(&legacy, &bytes).unwrap();
        let utf8 = folder.join("utf8.txt");
        std::fs::write(&utf8, &text).unwrap();
        let load = |path: &Path, encoding| OpenDocument::load(path, Some(encoding)).unwrap();

        assert!(load(&utf8, Encoding::Utf8).prepared().1.is_none());
        let ready = load(&legacy, Encoding::ShiftJis).prepared();
        assert!(ready.1.is_some());

        let mut app = crate::App::new();
        let document = app.attach_opened(ready).unwrap();
        let view = app.add_view(document, crate::Mode::Text).unwrap();
        let shown = app.snapshot(view).unwrap();
        assert!(snapshot_equals_text(&shown, &text));
        assert_eq!(app.file_info(view).unwrap().encoding, Encoding::ShiftJis);

        // Choosing the encoding again: the same text keeps the document as it is.
        let revision = shown.revision();
        let again = load(&legacy, Encoding::ShiftJis).prepared();
        app.reload_opened(view, revision, again).unwrap();
        assert_eq!(app.snapshot(view).unwrap().revision(), revision);

        let other = Document::new(&text.replacen("ABC", "ABD", 1)).snapshot();
        assert!(snapshots_equal(&shown, &Document::new(&text).snapshot()));
        assert!(!snapshots_equal(&shown, &other));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn missing_opened_provenance_cannot_fall_back_to_utf8() {
        let mut app = App::new();
        let id = app
            .add_document(
                Document::new("仮"),
                DocumentStorage {
                    source: SourceBytes::Opened(BTreeMap::new()),
                    ..Default::default()
                },
            )
            .unwrap();
        let view = app.add_view(id, Mode::Text).unwrap();
        assert!(matches!(
            app.dispatch(
                view,
                CommandId::ReplaceSelection,
                CommandArgs::Text("東京".into())
            ),
            Err(AppError::MissingSourceProvenance)
        ));
        assert!(matches!(
            app.prepare_save(id, Some(PathBuf::from("synthetic.txt"))),
            Err(AppError::MissingSourceProvenance)
        ));
        assert_eq!(
            app.snapshot(view).unwrap().chunks().collect::<String>(),
            "仮"
        );
        assert_eq!(app.view_state(view).unwrap().undo_depth, 0);
    }
}
