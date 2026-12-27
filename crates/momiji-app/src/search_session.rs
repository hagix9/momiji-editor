// SPDX-License-Identifier: Apache-2.0

//! Fail-closed search/replace session coordination and Simple Grep safe save (Phase 4-R2 / 4-R3):
//! - B-R1-01 / B-R2-03: Strict encoding, line-ending modes, same-file rejection, and reuse of
//!   `momiji-storage` (`save_as_new_with_encoding` / `LoadedFile::save`) for Simple Grep save.
//! - B-R1-04: Fail-closed selection-scoped search/replace/extract.
//! - B-R1-05 / B-R2-01: Request-ID / revision / search-condition / cancel coordination for
//!   async Find, Single Replace, and Replace All.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use momiji_core::{BytePos, LineExtractResult, Revision, SearchOptions};
use momiji_storage::{
    CodecError, Encoding, FileError, LoadedFile, SaveError, encode, save_as_new_with_encoding,
};

use crate::{DocumentId, ViewId};

/// Threshold above which `do_find` / `do_replace_one` offload scanning to a background thread (B-R1-02).
pub const ASYNC_SEARCH_THRESHOLD_BYTES: usize = 256 * 1024;

// ---------------------------------------------------------------------------
// B-R1-04: Fail-closed selection-scoped search
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LockedSelectionScope {
    pub view: ViewId,
    pub doc: DocumentId,
    pub revision: Revision,
    pub range: Range<BytePos>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopeError {
    NotLocked,
    EmptySelection,
    TabChanged,
    DocumentChanged,
    RevisionChanged,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScopeResolution {
    /// `in_selection == false`: search applies to the whole document.
    WholeDocument,
    /// `in_selection == true` and a valid locked scope matches current view/doc/revision.
    Locked(Range<BytePos>),
    /// `in_selection == true` but no valid locked scope exists. Caller MUST stop (fail-closed)
    /// and MUST NOT silently fall back to the whole document.
    Invalid(ScopeError),
}

/// Resolves the effective search scope with fail-closed semantics (B-R1-04).
pub fn resolve_search_scope(
    in_selection: bool,
    locked: Option<&LockedSelectionScope>,
    current_view: ViewId,
    current_doc: DocumentId,
    current_rev: Revision,
) -> ScopeResolution {
    if !in_selection {
        return ScopeResolution::WholeDocument;
    }
    let Some(lock) = locked else {
        return ScopeResolution::Invalid(ScopeError::NotLocked);
    };
    if lock.range.start >= lock.range.end {
        return ScopeResolution::Invalid(ScopeError::EmptySelection);
    }
    if lock.view != current_view {
        return ScopeResolution::Invalid(ScopeError::TabChanged);
    }
    if lock.doc != current_doc {
        return ScopeResolution::Invalid(ScopeError::DocumentChanged);
    }
    if lock.revision != current_rev {
        return ScopeResolution::Invalid(ScopeError::RevisionChanged);
    }
    ScopeResolution::Locked(lock.range.clone())
}

// ---------------------------------------------------------------------------
// B-R1-01 / B-R2-03: Strict encoding, line-ending modes, and safe save reuse
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ExtractLineEndingMode {
    /// Preserves each extracted line's original line ending (including mixed EOLs).
    #[default]
    PreserveOriginal,
    Lf,
    CrLf,
    Cr,
}

impl ExtractLineEndingMode {
    pub const fn next(self) -> Self {
        match self {
            Self::PreserveOriginal => Self::Lf,
            Self::Lf => Self::CrLf,
            Self::CrLf => Self::Cr,
            Self::Cr => Self::PreserveOriginal,
        }
    }

    pub const fn label(self, japanese: bool) -> &'static str {
        match (japanese, self) {
            (true, Self::PreserveOriginal) => "元の改行維持",
            (false, Self::PreserveOriginal) => "Preserve EOL",
            (_, Self::Lf) => "LF",
            (_, Self::CrLf) => "CRLF",
            (_, Self::Cr) => "CR",
        }
    }
}

/// Formats a `LineExtractResult` according to explicit line-ending conversion and
/// optional 1-based source line numbers. Defaults (`PreserveOriginal`, `false`) match
/// `LineExtractResult::to_output_text()` exactly.
pub fn format_extract_output(
    result: &LineExtractResult,
    eol_mode: ExtractLineEndingMode,
    include_line_numbers: bool,
) -> String {
    if eol_mode == ExtractLineEndingMode::PreserveOriginal && !include_line_numbers {
        return result.to_output_text();
    }
    let mut out = String::new();
    for line in &result.lines {
        if include_line_numbers {
            out.push_str(&format!("{}: ", line.line.0 + 1));
        }
        out.push_str(&line.text);
        let eol = match eol_mode {
            ExtractLineEndingMode::PreserveOriginal => line.line_ending.as_str(),
            ExtractLineEndingMode::Lf => {
                if line.line_ending.is_empty() {
                    ""
                } else {
                    "\n"
                }
            }
            ExtractLineEndingMode::CrLf => {
                if line.line_ending.is_empty() {
                    ""
                } else {
                    "\r\n"
                }
            }
            ExtractLineEndingMode::Cr => {
                if line.line_ending.is_empty() {
                    ""
                } else {
                    "\r"
                }
            }
        };
        out.push_str(eol);
    }
    out
}

/// Encodes extracted text strictly using the chosen `encoding` and `bom`.
/// Never falls back silently to UTF-8 on unrepresentable characters.
pub fn encode_extract_strict(
    text: &str,
    encoding: Encoding,
    bom: bool,
) -> Result<Vec<u8>, CodecError> {
    encode(text, encoding, bom, None)
}

/// Returns `true` if `target` refers to the same file as `source` (checking lexical equality,
/// canonicalized path equality, and Unix `(dev, ino)` identity to catch symlinks / aliases).
pub fn is_same_file_target(source: Option<&Path>, target: &Path) -> bool {
    let Some(src) = source else {
        return false;
    };
    if src == target {
        return true;
    }
    if let (Ok(c1), Ok(c2)) = (std::fs::canonicalize(src), std::fs::canonicalize(target))
        && c1 == c2
    {
        return true;
    }
    {
        use momiji_storage::os_meta::metadata;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        if let (Ok(m1), Ok(m2)) = (metadata(src), metadata(target))
            && m1.dev() == m2.dev()
            && m1.ino() == m2.ino()
        {
            return true;
        }
    }
    false
}

#[derive(Debug)]
pub enum ExtractSaveError {
    SameAsSource,
    IncompleteResult,
    Encoding(CodecError),
    TargetExists,
    OpenExisting(FileError),
    Save(SaveError),
}

impl std::fmt::Display for ExtractSaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SameAsSource => f.write_str("refused to overwrite source document"),
            Self::IncompleteResult => f.write_str("refused to save truncated or cancelled result"),
            Self::Encoding(e) => write!(f, "encoding failed: {e}"),
            Self::TargetExists => {
                f.write_str("target file already exists (overwrite not confirmed)")
            }
            Self::OpenExisting(e) => write!(f, "failed to inspect existing target: {e}"),
            Self::Save(e) => write!(f, "save failed: {e}"),
        }
    }
}

/// Snapshot of an extract-save destination captured *before* asking the user
/// for overwrite confirmation (B-R3-01).
///
/// For existing files, this holds the `LoadedFile` baseline (device/inode/mtime/
/// size/content fingerprint) captured prior to user confirmation so that
/// [`commit_prepared_extract_save`] detects any external modification,
/// same-size content rewrite, replacement, deletion, or symlink swap that
/// occurs while the confirmation dialog is open.
pub enum PreparedExtractTarget {
    CreateNew(std::path::PathBuf),
    Overwrite(Box<LoadedFile>),
}

impl std::fmt::Debug for PreparedExtractTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CreateNew(path) => f.debug_tuple("CreateNew").field(path).finish(),
            Self::Overwrite(loaded) => f.debug_tuple("Overwrite").field(&loaded.path()).finish(),
        }
    }
}

impl PreparedExtractTarget {
    pub fn requires_overwrite_confirmation(&self) -> bool {
        matches!(self, Self::Overwrite(_))
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::CreateNew(path) => path.as_path(),
            Self::Overwrite(loaded) => loaded.path(),
        }
    }
}

/// Inspects `target_path` before showing any overwrite confirmation dialog:
/// - Rejects `source_path` same-file targets.
/// - If `target_path` does not exist (via `symlink_metadata`, so dangling
///   symlinks are not mistaken for missing paths), returns `CreateNew`.
/// - If `target_path` exists, opens it via `LoadedFile::open` to capture its
///   identity and content baseline (and reject symlinks / non-regular files).
pub fn prepare_extract_save_target(
    source_path: Option<&Path>,
    target_path: &Path,
) -> Result<PreparedExtractTarget, ExtractSaveError> {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    if momiji_storage::known_network_mount(target_path).is_some() {
        return Err(ExtractSaveError::Save(SaveError::Conflict(
            momiji_storage::Conflict::NetworkLocation,
        )));
    }
    if is_same_file_target(source_path, target_path) {
        return Err(ExtractSaveError::SameAsSource);
    }
    match std::fs::symlink_metadata(target_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok(PreparedExtractTarget::CreateNew(target_path.to_path_buf()))
        }
        Ok(_) => {
            let loaded =
                LoadedFile::open(target_path, None).map_err(ExtractSaveError::OpenExisting)?;
            Ok(PreparedExtractTarget::Overwrite(Box::new(loaded)))
        }
        Err(err) => Err(ExtractSaveError::OpenExisting(FileError::Io(err))),
    }
}

/// Commits an extraction result against a previously prepared destination
/// baseline (B-R3-01).
pub fn commit_prepared_extract_save(
    prepared: PreparedExtractTarget,
    result: &LineExtractResult,
    encoding: Encoding,
    bom: bool,
    eol_mode: ExtractLineEndingMode,
    include_line_numbers: bool,
) -> Result<(), ExtractSaveError> {
    if result.truncated || result.cancelled {
        return Err(ExtractSaveError::IncompleteResult);
    }
    let formatted = format_extract_output(result, eol_mode, include_line_numbers);
    let bytes =
        encode_extract_strict(&formatted, encoding, bom).map_err(ExtractSaveError::Encoding)?;

    match prepared {
        PreparedExtractTarget::CreateNew(path) => {
            save_as_new_with_encoding(&path, &bytes, Some(encoding))
                .map_err(ExtractSaveError::Save)?;
        }
        PreparedExtractTarget::Overwrite(mut loaded) => {
            loaded.save(&bytes).map_err(ExtractSaveError::Save)?;
        }
    }
    Ok(())
}

/// Saves an extraction result using the existing `momiji-storage` safe save substrate:
/// - Refuses saving truncated/cancelled results or overwriting `source_path`.
/// - Encodes strictly without UTF-8 fallback.
/// - Creates new files via `save_as_new_with_encoding`.
/// - For existing files, requires `allow_overwrite == true` (after explicit UI confirmation)
///   and reuses `LoadedFile::open` + `LoadedFile::save` for atomic replacement, conflict
///   detection, and original preservation.
#[allow(clippy::too_many_arguments)]
pub fn save_extract_to_path(
    result: &LineExtractResult,
    source_path: Option<&Path>,
    target_path: &Path,
    encoding: Encoding,
    bom: bool,
    eol_mode: ExtractLineEndingMode,
    include_line_numbers: bool,
    allow_overwrite: bool,
) -> Result<(), ExtractSaveError> {
    if result.truncated || result.cancelled {
        return Err(ExtractSaveError::IncompleteResult);
    }
    let prepared = prepare_extract_save_target(source_path, target_path)?;
    if prepared.requires_overwrite_confirmation() && !allow_overwrite {
        return Err(ExtractSaveError::TargetExists);
    }
    commit_prepared_extract_save(
        prepared,
        result,
        encoding,
        bom,
        eol_mode,
        include_line_numbers,
    )
}

// ---------------------------------------------------------------------------
// B-R1-05 / B-R2-01: Async Replace-All & Single-Replace request coordinator
// ---------------------------------------------------------------------------

/// Snapshot of search/replace criteria used to detect mid-flight condition changes
/// even when the document revision has not changed (B-R2-01).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchConditionSnapshot {
    pub pattern: String,
    pub replacement: String,
    pub options: SearchOptions,
    pub scope: Option<Range<BytePos>>,
}

#[derive(Clone, Debug)]
pub struct ReplaceAllTicket {
    pub request_id: u64,
    pub view: ViewId,
    pub doc: DocumentId,
    pub revision: Revision,
    pub condition: SearchConditionSnapshot,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReplaceAllState {
    #[default]
    Idle,
    Preparing(u64),
    Cancelled,
}

#[derive(Default)]
pub struct ReplaceAllCoordinator {
    next_id: u64,
    active: Option<ReplaceAllTicket>,
    state: ReplaceAllState,
}

impl ReplaceAllCoordinator {
    pub fn state(&self) -> ReplaceAllState {
        self.state
    }

    pub fn is_running(&self) -> bool {
        matches!(self.state, ReplaceAllState::Preparing(_))
    }

    /// Starts a new Replace-All preparation job, cancelling any previous in-flight job.
    pub fn begin(
        &mut self,
        view: ViewId,
        doc: DocumentId,
        revision: Revision,
        condition: SearchConditionSnapshot,
    ) -> ReplaceAllTicket {
        if let Some(prev) = self.active.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        self.next_id = self.next_id.wrapping_add(1);
        let ticket = ReplaceAllTicket {
            request_id: self.next_id,
            view,
            doc,
            revision,
            condition,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        self.active = Some(ticket.clone());
        self.state = ReplaceAllState::Preparing(ticket.request_id);
        ticket
    }

    /// User-initiated cancel: cancels the active job and marks state as Cancelled.
    pub fn cancel_user(&mut self) -> bool {
        if let Some(prev) = self.active.take() {
            prev.cancel.store(true, Ordering::Relaxed);
            self.next_id = self.next_id.wrapping_add(1);
            self.state = ReplaceAllState::Cancelled;
            true
        } else {
            false
        }
    }

    /// Invalidates any in-flight job due to search criteria change, tab switch,
    /// document edit, single-replace start, or panel close (B-R2-01).
    pub fn invalidate(&mut self) {
        if let Some(prev) = self.active.take() {
            prev.cancel.store(true, Ordering::Relaxed);
            self.next_id = self.next_id.wrapping_add(1);
        }
        if matches!(self.state, ReplaceAllState::Preparing(_)) {
            self.state = ReplaceAllState::Cancelled;
        }
    }

    /// Validates whether a completed background job is still current and eligible to apply.
    /// Verifies request_id, cancellation flag, view, document, revision, AND full search
    /// condition snapshot (B-R2-01: rejects stale replace even if document revision is unchanged).
    pub fn finish_and_validate(
        &mut self,
        ticket: &ReplaceAllTicket,
        current_view: ViewId,
        current_doc: DocumentId,
        current_rev: Revision,
        current_condition: &SearchConditionSnapshot,
    ) -> Result<(), &'static str> {
        let Some(ref active) = self.active else {
            return Err("replace-all was cancelled or invalidated");
        };
        if active.request_id != ticket.request_id {
            return Err("stale replace-all request ignored");
        }
        if ticket.cancel.load(Ordering::Relaxed) {
            self.active = None;
            self.state = ReplaceAllState::Cancelled;
            return Err("replace-all cancelled");
        }
        self.active = None;
        self.state = ReplaceAllState::Idle;
        if ticket.view != current_view
            || ticket.doc != current_doc
            || ticket.revision != current_rev
        {
            return Err("document or tab changed during replace-all preparation");
        }
        if &ticket.condition != current_condition {
            return Err("search/replace criteria changed during replace-all preparation");
        }
        Ok(())
    }

    /// Marks completion of a failed/cancelled background job without disturbing a newer job.
    pub fn finish_error(&mut self, request_id: u64, was_cancelled: bool) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.request_id == request_id)
        {
            self.active = None;
            self.state = if was_cancelled {
                ReplaceAllState::Cancelled
            } else {
                ReplaceAllState::Idle
            };
            true
        } else {
            false
        }
    }
}
