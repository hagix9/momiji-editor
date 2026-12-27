// SPDX-License-Identifier: Apache-2.0

// Unsafe code is denied crate-wide; only the minimal macOS AppKit `NSEventMaskMagnify`
// monitor in `native/pinch.rs` opts in locally (Phase 5-FINAL §10, GPUI 0.2.2 lacks pinch events).
#![deny(unsafe_code)]

//! Shared application state and platform input boundaries.
//! The native view binds its actions to these commands in Phase 3.

use std::collections::BTreeMap;
use std::fmt;

use momiji_core::{
    Anchor, AnchorAffinity, Applied, BytePos, Document, Edit, EditError, FileType, LineIndex,
    Revision, SearchError, SearchOptions, SearchQuery, Selection, Snapshot, Transaction,
};

pub mod ai_client;
pub mod ai_credentials;
pub mod ai_features;
pub mod ai_protocol;
pub mod ai_runtime;
pub mod ai_settings;
pub mod bookmarks;
pub mod bulk_edit;
pub mod bulk_gate;
pub mod diff_session;
pub mod export_job;
pub mod external_reload;
pub mod extras;
pub mod file_tree;
pub mod folder_compare_session;
pub mod grep;
pub mod ime;
pub mod keymap;
pub mod mount_runtime;
#[cfg(all(any(target_os = "macos", windows), feature = "native"))]
pub mod native;
mod os_words;
pub mod search_session;
pub mod settings;
mod storage;
pub mod sync_runtime;

#[cfg(test)]
mod ai_tests;
#[cfg(test)]
mod fixture;

pub use storage::{
    CompletedSave, ExternalCheck, FileInfo, OpenDocument, SaveEncoding, SaveJob, SaveStatus,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyFormat {
    WithLineNumbers,
    Quoted,
    ColoredHtml,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum CommandId {
    SetSelection,
    ReplaceSelection,
    Undo,
    Redo,
    SetMode,
    Save,
    SaveAs,
    DuplicateLines,
    MoveLinesUp,
    MoveLinesDown,
    DeleteLines,
    JoinLines,
    SplitLine,
    Indent,
    Unindent,
    AutoIndentNewline,
    TrimTrailing,
    TrimLeading,
    SortLinesAscending,
    SortLinesDescending,
    DeduplicateLines,
    TransformUppercase,
    TransformLowercase,
    TransformHalfwidth,
    TransformFullwidth,
    TransformHiragana,
    TransformKatakana,
    TabsToSpaces,
    SpacesToTabs,
    GotoLine,
    MatchingBracket,
    JumpBack,
    JumpForward,
    NextModifiedLine,
    PreviousModifiedLine,
    ToggleBookmark,
    NextBookmark,
    PreviousBookmark,
    BookmarkByPattern,
    ClearBookmarks,
    Find,
    FindNext,
    FindPrevious,
    Replace,
    ReplaceAll,
    ExtractMatchingLines,
    ExtractNonMatchingLines,
    Grep,
    ToggleWhitespace,
    CycleFileType,
    ToggleSettings,
    ModeText,
    ModeOutline,
    ModeMarkdownEdit,
    ToggleMarkdownPreview,
    ToggleMarkdownSplit,
    ToggleLineComment,
    TrimTrailingKeepHardBreaks,
    RemoveEmptyLines,
    CollapseBlankLines,
    DeduplicateLinesIgnoreCase,
    TransformAlnumHalfwidth,
    TransformAlnumFullwidth,
    TransformKanaHalfwidth,
    TransformKanaFullwidth,
    TransformSpaceHalfwidth,
    TransformSpaceFullwidth,
}

impl CommandId {
    pub const ALL: [Self; 67] = [
        Self::SetSelection,
        Self::ReplaceSelection,
        Self::Undo,
        Self::Redo,
        Self::SetMode,
        Self::Save,
        Self::SaveAs,
        Self::DuplicateLines,
        Self::MoveLinesUp,
        Self::MoveLinesDown,
        Self::DeleteLines,
        Self::JoinLines,
        Self::SplitLine,
        Self::Indent,
        Self::Unindent,
        Self::AutoIndentNewline,
        Self::TrimTrailing,
        Self::TrimLeading,
        Self::SortLinesAscending,
        Self::SortLinesDescending,
        Self::DeduplicateLines,
        Self::TransformUppercase,
        Self::TransformLowercase,
        Self::TransformHalfwidth,
        Self::TransformFullwidth,
        Self::TransformHiragana,
        Self::TransformKatakana,
        Self::TabsToSpaces,
        Self::SpacesToTabs,
        Self::GotoLine,
        Self::MatchingBracket,
        Self::JumpBack,
        Self::JumpForward,
        Self::NextModifiedLine,
        Self::PreviousModifiedLine,
        Self::ToggleBookmark,
        Self::NextBookmark,
        Self::PreviousBookmark,
        Self::BookmarkByPattern,
        Self::ClearBookmarks,
        Self::Find,
        Self::FindNext,
        Self::FindPrevious,
        Self::Replace,
        Self::ReplaceAll,
        Self::ExtractMatchingLines,
        Self::ExtractNonMatchingLines,
        Self::Grep,
        Self::ToggleWhitespace,
        Self::CycleFileType,
        Self::ToggleSettings,
        Self::ModeText,
        Self::ModeOutline,
        Self::ModeMarkdownEdit,
        Self::ToggleMarkdownPreview,
        Self::ToggleMarkdownSplit,
        Self::ToggleLineComment,
        Self::TrimTrailingKeepHardBreaks,
        Self::RemoveEmptyLines,
        Self::CollapseBlankLines,
        Self::DeduplicateLinesIgnoreCase,
        Self::TransformAlnumHalfwidth,
        Self::TransformAlnumFullwidth,
        Self::TransformKanaHalfwidth,
        Self::TransformKanaFullwidth,
        Self::TransformSpaceHalfwidth,
        Self::TransformSpaceFullwidth,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::SetSelection => "edit.set_selection",
            Self::ReplaceSelection => "edit.replace_selection",
            Self::Undo => "edit.undo",
            Self::Redo => "edit.redo",
            Self::SetMode => "view.set_mode",
            Self::Save => "file.save",
            Self::SaveAs => "file.save_as",
            Self::DuplicateLines => "edit.duplicate_lines",
            Self::MoveLinesUp => "edit.move_lines_up",
            Self::MoveLinesDown => "edit.move_lines_down",
            Self::DeleteLines => "edit.delete_lines",
            Self::JoinLines => "edit.join_lines",
            Self::SplitLine => "edit.split_line",
            Self::Indent => "edit.indent",
            Self::Unindent => "edit.unindent",
            Self::AutoIndentNewline => "edit.auto_indent_newline",
            Self::TrimTrailing => "edit.trim_trailing",
            Self::TrimLeading => "edit.trim_leading",
            Self::SortLinesAscending => "edit.sort_lines_ascending",
            Self::SortLinesDescending => "edit.sort_lines_descending",
            Self::DeduplicateLines => "edit.deduplicate_lines",
            Self::TransformUppercase => "edit.to_upper",
            Self::TransformLowercase => "edit.to_lower",
            Self::TransformHalfwidth => "edit.to_halfwidth",
            Self::TransformFullwidth => "edit.to_fullwidth",
            Self::TransformHiragana => "edit.to_hiragana",
            Self::TransformKatakana => "edit.to_katakana",
            Self::TabsToSpaces => "edit.tabs_to_spaces",
            Self::SpacesToTabs => "edit.spaces_to_tabs",
            Self::GotoLine => "nav.goto_line",
            Self::MatchingBracket => "nav.matching_bracket",
            Self::JumpBack => "nav.jump_back",
            Self::JumpForward => "nav.jump_forward",
            Self::NextModifiedLine => "nav.next_modified_line",
            Self::PreviousModifiedLine => "nav.prev_modified_line",
            Self::ToggleBookmark => "nav.toggle_bookmark",
            Self::NextBookmark => "nav.next_bookmark",
            Self::PreviousBookmark => "nav.prev_bookmark",
            Self::BookmarkByPattern => "nav.bookmark_by_pattern",
            Self::ClearBookmarks => "nav.clear_bookmarks",
            Self::Find => "search.find",
            Self::FindNext => "search.find_next",
            Self::FindPrevious => "search.find_prev",
            Self::Replace => "search.replace",
            Self::ReplaceAll => "search.replace_all",
            Self::ExtractMatchingLines => "search.extract_matching_lines",
            Self::ExtractNonMatchingLines => "search.extract_non_matching_lines",
            Self::Grep => "search.grep",
            Self::ToggleWhitespace => "view.toggle_whitespace",
            Self::CycleFileType => "view.cycle_file_type",
            Self::ToggleSettings => "view.toggle_settings",
            Self::ModeText => "view.mode_text",
            Self::ModeOutline => "view.mode_outline",
            Self::ModeMarkdownEdit => "view.mode_markdown_edit",
            Self::ToggleMarkdownPreview => "view.toggle_markdown_preview",
            Self::ToggleMarkdownSplit => "view.toggle_markdown_split",
            Self::ToggleLineComment => "edit.toggle_line_comment",
            Self::TrimTrailingKeepHardBreaks => "edit.trim_trailing_keep_hard_breaks",
            Self::RemoveEmptyLines => "edit.remove_empty_lines",
            Self::CollapseBlankLines => "edit.collapse_blank_lines",
            Self::DeduplicateLinesIgnoreCase => "edit.deduplicate_lines_ignore_case",
            Self::TransformAlnumHalfwidth => "edit.alnum_to_halfwidth",
            Self::TransformAlnumFullwidth => "edit.alnum_to_fullwidth",
            Self::TransformKanaHalfwidth => "edit.kana_to_halfwidth",
            Self::TransformKanaFullwidth => "edit.kana_to_fullwidth",
            Self::TransformSpaceHalfwidth => "edit.space_to_halfwidth",
            Self::TransformSpaceFullwidth => "edit.space_to_fullwidth",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|command| command.key() == key)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Text,
    Outline,
    Markdown,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct DocumentId(u64);

impl DocumentId {
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ViewId(u64);

impl ViewId {
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

#[derive(Debug)]
pub enum AppError {
    UnknownDocument,
    UnknownView,
    IdLimit,
    CommandArgumentMismatch,
    CompositionInProgress,
    InputNotFocused,
    MultipleImeSelections,
    /// Phase 8-8-6: another bulk edit is still running (or finishing its cancellation).
    BulkEditBusy,
    StaleComposition,
    Edit(EditError),
    Codec(momiji_storage::CodecError),
    Storage(momiji_storage::FileError),
    Save(momiji_storage::SaveError),
    SaveInProgress,
    StaleSave,
    SavePathRequired,
    MissingSourceProvenance,
    ReloadWouldDiscardChanges,
    ReloadTargetMismatch,
    Search(SearchError),
    CopyCommitInProgress,
    /// Phase 10-4: files named at start are still opening; no document changes until they are.
    FilesOpening,
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Storage errors can contain file data or paths. Report categories here.
        f.write_str(match self {
            Self::UnknownDocument => "unknown document",
            Self::UnknownView => "unknown view",
            Self::IdLimit => "application identifier limit",
            Self::CommandArgumentMismatch => "arguments do not match command",
            Self::InputNotFocused => "input view is not focused",
            Self::CompositionInProgress => "input method composition in progress",
            Self::MultipleImeSelections => "input method composition requires a single selection",
            Self::BulkEditBusy => "another large edit is still running",
            Self::StaleComposition => "the composition base changed",
            Self::Edit(_) => "edit rejected",
            Self::Codec(_) => "document encoding rejected",
            Self::Storage(_) => "file open failed",
            Self::Save(_) => "file save did not complete",
            Self::SaveInProgress => "save already in progress",
            Self::StaleSave => "save completion has no matching request",
            Self::SavePathRequired => "save needs a selected path",
            Self::MissingSourceProvenance => "original byte provenance is unavailable",
            Self::ReloadWouldDiscardChanges => "reload would discard document changes",
            Self::ReloadTargetMismatch => "reload target no longer matches the document",
            Self::Search(_) => "search pattern or operation rejected",
            Self::FilesOpening => "files named at start are still opening",
            Self::CopyCommitInProgress => {
                "safe folder copy is committing to this file; retry shortly"
            }
        })
    }
}

impl std::error::Error for AppError {}

impl From<SearchError> for AppError {
    fn from(value: SearchError) -> Self {
        Self::Search(value)
    }
}

impl From<EditError> for AppError {
    fn from(value: EditError) -> Self {
        Self::Edit(value)
    }
}

impl From<momiji_storage::CodecError> for AppError {
    fn from(value: momiji_storage::CodecError) -> Self {
        Self::Codec(value)
    }
}

impl From<momiji_storage::FileError> for AppError {
    fn from(value: momiji_storage::FileError) -> Self {
        Self::Storage(value)
    }
}

impl From<momiji_storage::SaveError> for AppError {
    fn from(value: momiji_storage::SaveError) -> Self {
        Self::Save(value)
    }
}

#[derive(Clone)]
pub enum CommandArgs {
    None,
    Selections(Vec<Selection>),
    Text(String),
    /// Phase 8-8-6: one replacement text per selection (in document order), for a paste whose
    /// lines are distributed to as many carets.
    Texts(Vec<String>),
    Mode(Mode),
    /// The native adapter obtains this path through the file picker.
    SaveAs(std::path::PathBuf),
    SaveAsWithMount(std::path::PathBuf, momiji_storage::MountIdentity),
    TabWidth(usize),
    /// Phase 8-8-4 B-2: indentation unit (a tab, or `tab_width` spaces).
    Indent {
        tab_width: usize,
        use_spaces: bool,
    },
    Line(usize),
    Search {
        pattern: String,
        options: SearchOptions,
    },
    Replace {
        pattern: String,
        replacement: String,
        options: SearchOptions,
    },
}

#[allow(clippy::large_enum_variant)] // SaveJob carries the approved-overwrite fingerprint; boxing would churn every save path
pub enum CommandResult {
    Applied,
    /// Phase 8-8-6: a bulk edit was started in the background; it completes later.
    Started,
    SaveRequested(SaveJob),
    Count(usize),
}

struct View {
    document: DocumentId,
    mode: Mode,
    viewport: Option<Anchor>,
}

struct OpenEntry {
    editor: Document,
    storage: storage::DocumentStorage,
    bookmarks: bookmarks::Bookmarks,
    jump_history: extras::JumpHistory,
    modified_lines: extras::ModifiedLines,
    file_type: FileType,
}

/// Arbitration path paired with cached `(dev, ino)` identity (zero-syscall GUI hint).
pub type CachedArbitrationTarget<'a> = (&'a std::path::Path, Option<(u64, u64)>);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewState {
    pub document: DocumentId,
    pub mode: Mode,
    pub revision: Revision,
    pub saved_revision: Revision,
    pub selections: Vec<Selection>,
    pub viewport: BytePos,
    pub dirty: bool,
    pub read_only: bool,
    pub undo_depth: usize,
    pub redo_depth: usize,
    pub save: SaveStatus,
}

#[derive(Default)]
pub struct App {
    next_id: u64,
    documents: BTreeMap<DocumentId, OpenEntry>,
    views: BTreeMap<ViewId, View>,
    focus: Option<ViewId>,
    composition: Option<ime::Composition>,
    /// Phase 10-4: while set, every edit, undo and redo is refused, and text may be composed
    /// over a read-only document (it is held, not entered there).
    pub(crate) files_opening: bool,
    search_history: Vec<String>,
    replace_history: Vec<String>,
    recent_and_favorites: extras::RecentAndFavorites,
    document_arbitrator: Option<std::sync::Arc<folder_compare_session::LiveDocumentRegistry>>,
}

impl App {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches the process-local [`folder_compare_session::LiveDocumentRegistry`] so ALL
    /// Document edits, Undo/Redo, IME compositions, merges, reloads, saves, and Save As
    /// operations are atomically arbitrated against active safe-copy commit reservations
    /// (B-A5-R1-01).
    pub fn set_document_arbitrator(
        &mut self,
        arbitrator: std::sync::Arc<folder_compare_session::LiveDocumentRegistry>,
    ) {
        self.document_arbitrator = Some(arbitrator);
    }

    pub(crate) fn arbitrate_document_mutation(
        &self,
        document: DocumentId,
        kind: folder_compare_session::DocumentMutationKind,
    ) -> Result<(), AppError> {
        if self.files_opening && matches!(kind, folder_compare_session::DocumentMutationKind::Edit)
        {
            return Err(AppError::FilesOpening);
        }
        let Some(arbitrator) = &self.document_arbitrator else {
            return Ok(());
        };
        let Some(entry) = self.documents.get(&document) else {
            return Ok(());
        };
        let Some(path) = entry.storage.arbitration_path() else {
            return Ok(());
        };
        let cached_id = entry.storage.cached_file_identity();
        arbitrator
            .try_begin_document_mutation_with_identity(path, cached_id, kind)
            .map_err(|_| AppError::CopyCommitInProgress)
    }

    pub(crate) fn arbitrate_save(
        &self,
        document: DocumentId,
        target_path: &std::path::Path,
    ) -> Result<Option<folder_compare_session::SaveReservationGuard>, AppError> {
        let Some(arbitrator) = &self.document_arbitrator else {
            return Ok(None);
        };
        let (current_path, current_id) = self
            .documents
            .get(&document)
            .map(|entry| {
                (
                    entry.storage.arbitration_path(),
                    entry.storage.cached_file_identity(),
                )
            })
            .unwrap_or((None, None));
        let target_id = if current_path.is_some_and(|cp| cp == target_path) {
            current_id
        } else {
            None
        };
        let guard = arbitrator
            .try_begin_save_with_identities(current_path, current_id, target_path, target_id)
            .map_err(|_| AppError::CopyCommitInProgress)?;
        Ok(Some(guard))
    }

    pub fn recent_and_favorites(&self) -> &extras::RecentAndFavorites {
        &self.recent_and_favorites
    }

    pub fn recent_and_favorites_mut(&mut self) -> &mut extras::RecentAndFavorites {
        &mut self.recent_and_favorites
    }

    pub fn search_history(&self) -> &[String] {
        &self.search_history
    }

    pub fn replace_history(&self) -> &[String] {
        &self.replace_history
    }

    pub fn record_search(&mut self, pattern: &str) {
        push_history(&mut self.search_history, pattern);
    }

    pub fn record_replace(&mut self, replacement: &str) {
        push_history(&mut self.replace_history, replacement);
    }

    pub fn file_type(&self, view: ViewId) -> Result<FileType, AppError> {
        Ok(self.document(self.view(view)?.document)?.file_type)
    }

    pub fn set_file_type(&mut self, view: ViewId, file_type: FileType) -> Result<(), AppError> {
        let doc_id = self.view(view)?.document;
        self.document_mut(doc_id)?.file_type = file_type;
        Ok(())
    }

    pub fn bookmarks(&self, view: ViewId) -> Result<Vec<LineIndex>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(entry.bookmarks.lines(&entry.editor.snapshot()))
    }

    pub fn create_document(&mut self, text: &str) -> Result<DocumentId, AppError> {
        self.add_document(
            Document::new(text),
            storage::DocumentStorage::for_new_text(text),
        )
    }

    fn add_document(
        &mut self,
        editor: Document,
        storage: storage::DocumentStorage,
    ) -> Result<DocumentId, AppError> {
        let id = DocumentId(self.allocate_id()?);
        // Bound `first_line` extraction to at most 256 bytes (UTF-8 char-boundary safe) so
        // huge single-line documents never allocate a full-line transient String during
        // `add_document` (`FileType::detect` only inspects `#!` shebang prefixes; B-A3-R3-01).
        let first_line = editor
            .snapshot()
            .line_range(LineIndex(0), false)
            .ok()
            .and_then(|r| {
                let snap = editor.snapshot();
                let mut end = r.end.0.min(r.start.0.saturating_add(256));
                while end > r.start.0 && snap.byte_to_scalar(BytePos(end)).is_err() {
                    end -= 1;
                }
                snap.text(r.start..BytePos(end)).ok()
            });
        let file_type = FileType::detect(storage.path(), first_line.as_deref());
        if let Some(path) = storage.path() {
            self.recent_and_favorites.record_recent(path.to_path_buf());
        }
        self.documents.insert(
            id,
            OpenEntry {
                editor,
                storage,
                bookmarks: bookmarks::Bookmarks::default(),
                jump_history: extras::JumpHistory::default(),
                modified_lines: extras::ModifiedLines::default(),
                file_type,
            },
        );
        Ok(id)
    }

    pub fn bookmark_entries(&self, view: ViewId) -> Result<Vec<(LineIndex, String)>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(entry.bookmarks.list_entries(&entry.editor.snapshot()))
    }

    pub fn modified_lines(&self, view: ViewId) -> Result<Vec<LineIndex>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(entry.modified_lines.lines(&entry.editor.snapshot()))
    }

    pub fn document_path(&self, view: ViewId) -> Result<Option<std::path::PathBuf>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(entry.storage.path().map(std::path::Path::to_path_buf))
    }

    pub fn document_arbitration_path(
        &self,
        view: ViewId,
    ) -> Result<Option<&std::path::Path>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(entry.storage.arbitration_path())
    }

    /// Returns both the arbitration path and the cached `(dev, ino)` identity without issuing
    /// any filesystem syscall on the GUI thread (Phase 8-6-2B A-01 / B-02).
    pub fn document_arbitration_path_and_identity(
        &self,
        view: ViewId,
    ) -> Result<Option<CachedArbitrationTarget<'_>>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(entry
            .storage
            .arbitration_path()
            .map(|p| (p, entry.storage.cached_file_identity())))
    }

    /// Runs line-oriented simple Grep (Phase 4-EXT) on the current document snapshot
    /// without mutating the document.
    pub fn extract_lines_for_view(
        &self,
        view: ViewId,
        pattern: &str,
        options: SearchOptions,
        mode: momiji_core::ExtractMode,
        scope: Option<std::ops::Range<BytePos>>,
    ) -> Result<momiji_core::LineExtractResult, AppError> {
        let query = SearchQuery::compile(pattern, options)?;
        let snap = self.snapshot(view)?;
        Ok(query.extract_lines(
            &snap,
            scope,
            mode,
            momiji_core::search::DEFAULT_EXTRACT_MAX_LINES,
            momiji_core::search::DEFAULT_EXTRACT_MAX_BYTES,
            None,
        )?)
    }

    /// Applies a pre-built transaction only if the document revision still matches `expected_revision`
    /// (B-03 safety: prevents applying stale background replace results after edits/tab switches).
    pub fn apply_checked_transaction(
        &mut self,
        view: ViewId,
        expected_revision: Revision,
        tx: Transaction,
    ) -> Result<(), AppError> {
        let document = self.view(view)?.document;
        self.require_no_composition(document)?;
        let current_rev = self.document(document)?.editor.revision();
        if current_rev != expected_revision {
            return Err(EditError::StaleRevision.into());
        }
        self.apply_document(document, tx)
    }

    /// Phase 8-8-5 Stage C (IA-04): replaces `selections` of `view`'s document with `text`,
    /// only if the document is still at `expected_revision` (no edit, reload or undo since the
    /// selections were taken), not composing and not read-only. Used by asynchronous inserts
    /// whose target was fixed when they started; never redirects to another document.
    pub fn replace_selections_at(
        &mut self,
        view: ViewId,
        expected_revision: Revision,
        selections: &[Selection],
        text: &str,
    ) -> Result<(), AppError> {
        // The revision names its document, so `apply_checked_transaction` also refuses a view
        // that now shows another document.
        let document = self.view(view)?.document;
        let editor = &self.document(document)?.editor;
        let tx = bulk_edit::plan_replace_selections(
            &editor.snapshot(),
            selections,
            |_| text,
            editor.history_limits(),
        )?;
        self.apply_checked_transaction(view, expected_revision, tx)
    }

    /// Phase 8-8-7: replaces several byte ranges of `view`'s document, each with its own
    /// text, as one undo step, only if the document is still at `expected_revision` (same
    /// guards as [`Self::replace_selections_at`]: no composition, not read-only, undo capacity
    /// checked before anything changes). `edits` are sorted and do not overlap.
    pub fn replace_ranges_at(
        &mut self,
        view: ViewId,
        expected_revision: Revision,
        edits: &[(std::ops::Range<BytePos>, String)],
    ) -> Result<(), AppError> {
        self.replace_ranges_with_selections_at(view, expected_revision, edits, None)
    }

    /// Phase 8-8-7-R2 (R1-IA-01): [`Self::replace_ranges_at`] that also leaves `selections`
    /// (positions on the text after the edits, planned before) as the document's selections,
    /// in the same transaction: the edits and the selections are committed together or not at
    /// all (selections that are invalid on the new text refuse the whole edit). With `None`
    /// the selections follow the edits as in `replace_ranges_at`.
    pub fn replace_ranges_with_selections_at(
        &mut self,
        view: ViewId,
        expected_revision: Revision,
        edits: &[(std::ops::Range<BytePos>, String)],
        selections: Option<Vec<Selection>>,
    ) -> Result<(), AppError> {
        if edits.windows(2).any(|pair| pair[0].0.end > pair[1].0.start) {
            return Err(EditError::InvalidRange.into());
        }
        let document = self.view(view)?.document;
        let editor = &self.document(document)?.editor;
        let ranges: Vec<Selection> = edits
            .iter()
            .map(|(range, _)| Selection {
                anchor: range.start,
                head: range.end,
            })
            .collect();
        let mut tx = bulk_edit::plan_replace_selections(
            &editor.snapshot(),
            &ranges,
            |index| edits[index].1.as_str(),
            editor.history_limits(),
        )?;
        if let Some(after) = selections {
            tx.selections = Some(after);
        }
        self.apply_checked_transaction(view, expected_revision, tx)
    }

    /// Runs single replacement within an explicit fixed `scope` (NV-02).
    pub fn replace_one_in_scope(
        &mut self,
        view: ViewId,
        pattern: &str,
        replacement: &str,
        options: SearchOptions,
        scope: Option<std::ops::Range<BytePos>>,
    ) -> Result<usize, AppError> {
        let document = self.view(view)?.document;
        self.require_no_composition(document)?;
        let query = SearchQuery::compile(pattern, options)?;
        self.record_search(pattern);
        self.record_replace(replacement);
        let entry = self.document(document)?;
        let snap = entry.editor.snapshot();
        let sel = entry
            .editor
            .selections()
            .first()
            .copied()
            .unwrap_or(Selection::caret(BytePos(0)));
        if let Some(tx) = query.replace_one_in_scope(&snap, sel.range(), scope, replacement)? {
            self.apply_document(document, tx)?;
            return Ok(1);
        }
        Ok(0)
    }

    /// Runs replace-all within an explicit fixed `scope` (B-01/B-02/NV-02).
    pub fn replace_all_in_scope(
        &mut self,
        view: ViewId,
        pattern: &str,
        replacement: &str,
        options: SearchOptions,
        scope: Option<std::ops::Range<BytePos>>,
    ) -> Result<usize, AppError> {
        let document = self.view(view)?.document;
        self.require_no_composition(document)?;
        let query = SearchQuery::compile(pattern, options)?;
        self.record_search(pattern);
        self.record_replace(replacement);
        let entry = self.document(document)?;
        let snap = entry.editor.snapshot();
        let (tx, count) = query.replace_all_transaction(
            &snap,
            scope,
            replacement,
            momiji_core::search::DEFAULT_REPLACE_MAX_EDITS,
        )?;
        if count > 0 {
            self.apply_document(document, tx)?;
        }
        Ok(count)
    }

    /// S22: Formats the current selection (or whole document) with line numbers, quotes, or escaped HTML.
    pub fn copy_formatted(&self, view: ViewId, format: CopyFormat) -> Result<String, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        let snap = entry.editor.snapshot();
        let range = entry
            .editor
            .selections()
            .first()
            .map(|s| s.range())
            .filter(|r| !r.is_empty());
        let out = match format {
            CopyFormat::WithLineNumbers => {
                momiji_core::phase4_extras::format_copy_with_line_numbers(&snap, range)?
            }
            CopyFormat::Quoted => {
                momiji_core::phase4_extras::format_copy_quoted(&snap, range, "> ")?
            }
            CopyFormat::ColoredHtml => {
                momiji_core::phase4_extras::format_copy_colored_html(&snap, range, entry.file_type)?
            }
        };
        Ok(out)
    }

    /// S38: Computes bounded line diff between two open views.
    pub fn diff_views(
        &self,
        left_view: ViewId,
        right_view: ViewId,
    ) -> Result<momiji_core::phase4_extras::DiffSummary, AppError> {
        let left = self.snapshot(left_view)?;
        let right = self.snapshot(right_view)?;
        Ok(momiji_core::phase4_extras::compute_line_diff(
            &left, &right, 2_000,
        ))
    }

    /// S39 / S46: Extracts read-only outline items for `view`.
    pub fn outline_for_view(
        &self,
        view: ViewId,
    ) -> Result<Vec<momiji_core::phase4_extras::OutlineItem>, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        Ok(momiji_core::phase4_extras::extract_outline(
            &entry.editor.snapshot(),
            entry.file_type,
        ))
    }

    /// S47: Returns local completion candidates at the primary caret without interfering with IME.
    pub fn complete_at_caret(
        &self,
        view: ViewId,
        extra_dict: &[String],
    ) -> Result<(String, Vec<String>), AppError> {
        let doc_id = self.view(view)?.document;
        self.require_no_composition(doc_id)?;
        let entry = self.document(doc_id)?;
        let snap = entry.editor.snapshot();
        let caret = entry
            .editor
            .selections()
            .first()
            .map_or(BytePos(0), |s| s.head);
        Ok(momiji_core::phase4_extras::complete_prefix(
            &snap,
            caret,
            entry.file_type,
            extra_dict,
            32,
        )?)
    }

    /// S64: Extracts and validates a URL or relative file reference at the primary caret.
    pub fn safe_reference_at_caret(
        &self,
        view: ViewId,
    ) -> Result<
        Option<momiji_core::phase4_extras::ReferenceTarget>,
        momiji_core::phase4_extras::ReferenceError,
    > {
        let Ok(v) = self.view(view) else {
            return Ok(None);
        };
        let Ok(entry) = self.document(v.document) else {
            return Ok(None);
        };
        let snap = entry.editor.snapshot();
        let caret = entry
            .editor
            .selections()
            .first()
            .map_or(BytePos(0), |s| s.head);
        let base_dir = entry.storage.path().and_then(|p| p.parent());
        momiji_core::phase4_extras::extract_safe_reference(&snap, caret, base_dir)
    }

    pub fn add_view(&mut self, document: DocumentId, mode: Mode) -> Result<ViewId, AppError> {
        self.document(document)?;
        let id = ViewId(self.allocate_id()?);
        self.views.insert(
            id,
            View {
                document,
                mode,
                viewport: None,
            },
        );
        Ok(id)
    }

    pub fn focus(&mut self, view: ViewId) -> Result<(), AppError> {
        self.view(view)?;
        if self.focus != Some(view) {
            // A change in native focus ends the current transient overlay.
            self.composition = None;
            self.focus = Some(view);
        }
        Ok(())
    }

    /// Marks the document behind `view` read-only. Used for the internal anchor
    /// view of a large-file comparison tab, which must never accept editor input.
    #[cfg(any(test, feature = "native"))]
    pub(crate) fn set_view_read_only(
        &mut self,
        view: ViewId,
        read_only: bool,
    ) -> Result<(), AppError> {
        let document = self.view(view)?.document;
        self.document_mut(document)?.editor.set_read_only(read_only);
        Ok(())
    }

    pub fn focused_view(&self) -> Option<ViewId> {
        self.focus
    }

    pub fn view_state(&self, view: ViewId) -> Result<ViewState, AppError> {
        let view = self.view(view)?;
        let entry = self.document(view.document)?;
        let doc = &entry.editor;
        Ok(ViewState {
            document: view.document,
            mode: view.mode,
            revision: doc.revision(),
            saved_revision: doc.saved_revision(),
            selections: doc.selections().to_vec(),
            viewport: view.viewport.map_or(BytePos(0), |anchor| anchor.position),
            dirty: doc.is_dirty(),
            read_only: doc.is_read_only(),
            undo_depth: doc.undo_depth(),
            redo_depth: doc.redo_depth(),
            save: entry.storage.status(),
        })
    }

    pub fn set_viewport(&mut self, view: ViewId, position: BytePos) -> Result<(), AppError> {
        let anchor = self
            .snapshot(view)?
            .anchor(position, AnchorAffinity::Before)?;
        self.views
            .get_mut(&view)
            .ok_or(AppError::UnknownView)?
            .viewport = Some(anchor);
        Ok(())
    }

    pub fn snapshot(&self, view: ViewId) -> Result<Snapshot, AppError> {
        Ok(self.document(self.view(view)?.document)?.editor.snapshot())
    }

    pub fn dispatch(
        &mut self,
        view: ViewId,
        command: CommandId,
        args: CommandArgs,
    ) -> Result<CommandResult, AppError> {
        let document = self.view(view)?.document;
        match (command, args) {
            (CommandId::SetMode, CommandArgs::Mode(mode)) => {
                self.views.get_mut(&view).ok_or(AppError::UnknownView)?.mode = mode;
            }
            (CommandId::Save, CommandArgs::None) => {
                return Ok(CommandResult::SaveRequested(
                    self.prepare_save(document, None)?,
                ));
            }
            (CommandId::SaveAs, CommandArgs::SaveAs(path)) => {
                return Ok(CommandResult::SaveRequested(
                    self.prepare_save(document, Some(path))?,
                ));
            }
            (CommandId::SaveAs, CommandArgs::SaveAsWithMount(path, mount)) => {
                return Ok(CommandResult::SaveRequested(
                    self.prepare_save_with_mount(document, Some((path, Some(mount))))?,
                ));
            }
            (CommandId::SetSelection, CommandArgs::Selections(selections)) => {
                self.require_no_composition(document)?;
                self.document_mut(document)?
                    .editor
                    .set_selections(selections)?;
            }
            (command, args) if bulk_edit::is_bulk_command(command, &args) => {
                self.require_no_composition(document)?;
                if let CommandArgs::Replace {
                    pattern,
                    replacement,
                    options,
                } = &args
                {
                    SearchQuery::compile(pattern, *options)?;
                    self.record_search(pattern);
                    self.record_replace(replacement);
                }
                // Phase 8-8-6: the same planner a background bulk edit runs (`bulk_edit`).
                let entry = self.document(document)?;
                let planned = bulk_edit::plan_command_edit(
                    &entry.editor.snapshot(),
                    entry.editor.selections(),
                    entry.editor.history_limits(),
                    command,
                    &args,
                    &std::sync::atomic::AtomicBool::new(false),
                )?;
                let count = planned.count;
                if planned.needs_apply() {
                    self.apply_document(document, planned.transaction)?;
                }
                if let Some(count) = count {
                    return Ok(CommandResult::Count(count));
                }
            }
            (CommandId::Undo, CommandArgs::None) => {
                self.require_no_composition(document)?;
                self.arbitrate_document_mutation(
                    document,
                    folder_compare_session::DocumentMutationKind::Edit,
                )?;
                let entry = self.document_mut(document)?;
                let before = entry.editor.snapshot();
                let applied = entry.editor.undo()?;
                entry.storage.prune(&entry.editor);
                if let Some(applied) = applied {
                    entry.update_line_endings(&before, &applied);
                    entry.bookmarks.rebase(&applied, &entry.editor.snapshot());
                    self.rebase_viewports(document, &applied)?;
                }
            }
            (CommandId::Redo, CommandArgs::None) => {
                self.require_no_composition(document)?;
                self.arbitrate_document_mutation(
                    document,
                    folder_compare_session::DocumentMutationKind::Edit,
                )?;
                let entry = self.document_mut(document)?;
                let before = entry.editor.snapshot();
                let applied = entry.editor.redo()?;
                entry.storage.prune(&entry.editor);
                if let Some(applied) = applied {
                    entry.update_line_endings(&before, &applied);
                    entry.bookmarks.rebase(&applied, &entry.editor.snapshot());
                    self.rebase_viewports(document, &applied)?;
                }
            }
            (CommandId::GotoLine, CommandArgs::Line(line_1based)) => {
                self.require_no_composition(document)?;
                let entry = self.document_mut(document)?;
                let snap = entry.editor.snapshot();
                let target_line = line_1based
                    .saturating_sub(1)
                    .min(snap.line_count().saturating_sub(1));
                let pos = snap.line_range(LineIndex(target_line), false)?.start;
                entry.editor.set_selections(vec![Selection::caret(pos)])?;
            }
            (CommandId::MatchingBracket, CommandArgs::None) => {
                self.require_no_composition(document)?;
                let entry = self.document_mut(document)?;
                let snap = entry.editor.snapshot();
                let head = entry
                    .editor
                    .selections()
                    .first()
                    .map_or(BytePos(0), |s| s.head);
                if let Some((_, target)) = momiji_core::ops::matching_bracket(&snap, head)? {
                    let _ = entry.jump_history.record(&snap, head);
                    entry
                        .editor
                        .set_selections(vec![Selection::caret(target.start)])?;
                }
            }
            (CommandId::AutoIndentNewline, CommandArgs::TabWidth(tab_width)) => {
                self.require_no_composition(document)?;
                let entry = self.document(document)?;
                let snap = entry.editor.snapshot();
                let newline = snap
                    .line_range(LineIndex(0), false)
                    .and_then(|lr| {
                        let fr = snap.line_range(LineIndex(0), true)?;
                        snap.text(lr.end..fr.end)
                    })
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "\n".to_owned());
                let tx = momiji_core::phase4_extras::auto_indent_newline_transaction(
                    &snap,
                    entry.editor.selections(),
                    &newline,
                    tab_width,
                    true,
                    entry.file_type,
                )?;
                self.apply_document(document, tx)?;
            }
            (CommandId::JumpBack, CommandArgs::None) => {
                self.require_no_composition(document)?;
                let entry = self.document_mut(document)?;
                let snap = entry.editor.snapshot();
                let head = entry
                    .editor
                    .selections()
                    .first()
                    .map_or(BytePos(0), |s| s.head);
                if let Some(pos) = entry.jump_history.back(&snap, head) {
                    entry.editor.set_selections(vec![Selection::caret(pos)])?;
                }
            }
            (CommandId::JumpForward, CommandArgs::None) => {
                self.require_no_composition(document)?;
                let entry = self.document_mut(document)?;
                if let Some(pos) = entry.jump_history.forward() {
                    entry.editor.set_selections(vec![Selection::caret(pos)])?;
                }
            }
            (CommandId::NextModifiedLine | CommandId::PreviousModifiedLine, CommandArgs::None) => {
                self.require_no_composition(document)?;
                let entry = self.document_mut(document)?;
                let snap = entry.editor.snapshot();
                let head = entry
                    .editor
                    .selections()
                    .first()
                    .map_or(BytePos(0), |s| s.head);
                let current = snap.byte_to_line(head)?;
                let target = if command == CommandId::NextModifiedLine {
                    entry.modified_lines.next(&snap, current)
                } else {
                    entry.modified_lines.previous(&snap, current)
                };
                if let Some(line) = target {
                    let _ = entry.jump_history.record(&snap, head);
                    let pos = snap.line_range(line, false)?.start;
                    entry.editor.set_selections(vec![Selection::caret(pos)])?;
                }
            }
            (CommandId::BookmarkByPattern, CommandArgs::Search { pattern, options }) => {
                self.require_no_composition(document)?;
                let query = SearchQuery::compile(&pattern, options)?;
                let entry = self.document_mut(document)?;
                let snap = entry.editor.snapshot();
                let added = entry.bookmarks.set_by_pattern(&snap, &query)?;
                return Ok(CommandResult::Count(added));
            }
            (CommandId::ClearBookmarks, CommandArgs::None) => {
                self.document_mut(document)?.bookmarks.clear();
            }
            (CommandId::ToggleBookmark, CommandArgs::None) => {
                let entry = self.document_mut(document)?;
                let snap = entry.editor.snapshot();
                let head = entry
                    .editor
                    .selections()
                    .first()
                    .map_or(BytePos(0), |s| s.head);
                let line = snap.byte_to_line(head)?;
                entry.bookmarks.toggle(&snap, line)?;
            }
            (CommandId::NextBookmark | CommandId::PreviousBookmark, CommandArgs::None) => {
                self.require_no_composition(document)?;
                let entry = self.document_mut(document)?;
                let snap = entry.editor.snapshot();
                let head = entry
                    .editor
                    .selections()
                    .first()
                    .map_or(BytePos(0), |s| s.head);
                let current = snap.byte_to_line(head)?;
                let target = if command == CommandId::NextBookmark {
                    entry.bookmarks.next(&snap, current)
                } else {
                    entry.bookmarks.previous(&snap, current)
                };
                if let Some(line) = target {
                    let pos = snap.line_range(line, false)?.start;
                    entry.editor.set_selections(vec![Selection::caret(pos)])?;
                }
            }
            (
                CommandId::FindNext | CommandId::FindPrevious,
                CommandArgs::Search { pattern, options },
            ) => {
                self.require_no_composition(document)?;
                let query = SearchQuery::compile(&pattern, options)?;
                self.record_search(&pattern);
                let entry = self.document_mut(document)?;
                let snap = entry.editor.snapshot();
                let current_sel = entry
                    .editor
                    .selections()
                    .first()
                    .copied()
                    .unwrap_or(Selection::caret(BytePos(0)));
                let scope = options
                    .in_selection
                    .then(|| current_sel.range())
                    .filter(|r| !r.is_empty());
                let found = if command == CommandId::FindNext {
                    let from = if options.in_selection {
                        current_sel.range().start
                    } else {
                        current_sel.range().end
                    };
                    query.find_next(&snap, from, scope)?
                } else {
                    query.find_previous(&snap, current_sel.range().start, scope)?
                };
                if let Some(m) = found {
                    entry.editor.set_selections(vec![Selection {
                        anchor: m.range.start,
                        head: m.range.end,
                    }])?;
                    return Ok(CommandResult::Count(1));
                }
                return Ok(CommandResult::Count(0));
            }
            (
                CommandId::Replace,
                CommandArgs::Replace {
                    pattern,
                    replacement,
                    options,
                },
            ) => {
                self.require_no_composition(document)?;
                let query = SearchQuery::compile(&pattern, options)?;
                self.record_search(&pattern);
                self.record_replace(&replacement);
                let entry = self.document(document)?;
                let snap = entry.editor.snapshot();
                let sel = entry
                    .editor
                    .selections()
                    .first()
                    .copied()
                    .unwrap_or(Selection::caret(BytePos(0)));
                if let Some(tx) = query.replace_one_transaction(&snap, sel.range(), &replacement)? {
                    self.apply_document(document, tx)?;
                    return Ok(CommandResult::Count(1));
                }
                return Ok(CommandResult::Count(0));
            }
            (CommandId::CycleFileType, CommandArgs::None) => {
                let entry = self.document_mut(document)?;
                entry.file_type = entry.file_type.next();
            }
            _ => return Err(AppError::CommandArgumentMismatch),
        }
        Ok(CommandResult::Applied)
    }

    fn apply_document(&mut self, document: DocumentId, tx: Transaction) -> Result<(), AppError> {
        // An edit sure to be too large for the undo history is refused before anything is
        // marked (as in Phase 8-8-4); `OpenEntry::apply` makes the exact check.
        self.document(document)?.editor.check_undo_capacity(&tx)?;
        self.arbitrate_document_mutation(
            document,
            folder_compare_session::DocumentMutationKind::Edit,
        )?;
        let entry = self.document_mut(document)?;
        let applied = entry.apply(tx)?;
        let snap = entry.editor.snapshot();
        entry.bookmarks.rebase(&applied, &snap);
        entry.jump_history.rebase(&applied, &snap);
        entry.modified_lines.record_applied(&applied, &snap);
        self.rebase_viewports(document, &applied)
    }

    fn rebase_viewports(
        &mut self,
        document: DocumentId,
        applied: &Applied,
    ) -> Result<(), AppError> {
        let snapshot = self.document(document)?.editor.snapshot();
        for view in self
            .views
            .values_mut()
            .filter(|view| view.document == document)
        {
            // Invalidate the visual anchor if it cannot be rebased from the known revision.
            view.viewport = view
                .viewport
                .and_then(|anchor| applied.rebase_anchor(anchor, &snapshot).ok());
        }
        Ok(())
    }

    fn allocate_id(&mut self) -> Result<u64, AppError> {
        self.next_id = self.next_id.checked_add(1).ok_or(AppError::IdLimit)?;
        Ok(self.next_id)
    }

    fn require_no_composition(&self, document: DocumentId) -> Result<(), AppError> {
        if self
            .composition
            .as_ref()
            .is_some_and(|ime| ime.document() == document)
        {
            return Err(AppError::CompositionInProgress);
        }
        Ok(())
    }

    fn view(&self, id: ViewId) -> Result<&View, AppError> {
        self.views.get(&id).ok_or(AppError::UnknownView)
    }

    fn document(&self, id: DocumentId) -> Result<&OpenEntry, AppError> {
        self.documents.get(&id).ok_or(AppError::UnknownDocument)
    }

    fn document_mut(&mut self, id: DocumentId) -> Result<&mut OpenEntry, AppError> {
        self.documents.get_mut(&id).ok_or(AppError::UnknownDocument)
    }
}

impl OpenEntry {
    fn apply(&mut self, transaction: Transaction) -> Result<Applied, AppError> {
        if self.editor.is_read_only() && !transaction.edits.is_empty() {
            return Err(EditError::ReadOnly.into());
        }
        let before = self.editor.snapshot();
        let expected = self.editor.revision();
        // Refuse an edit sure to be too large for the undo history before the recovery
        // tracking copies the text for it (Phase 8-8-5 performance; changes nothing).
        self.editor.check_undo_capacity(&transaction)?;
        let tracked = self.storage.prepare_edit(&self.editor, &transaction)?;
        // Phase 8-8-5 (IA-01/IA-02/IA-05): every user-facing edit reaches the document through
        // here (typing, IME commit, paste, replace all, file insert, commands, line endings,
        // diff merges, AI application). It is applied only if its own undo entry is retained by
        // this document's history limits; otherwise nothing changes (`SizeLimit`). Loading,
        // reloading and recovery build a new `Document` instead and are not edits.
        let applied = self.editor.apply_undoable(transaction, expected)?;
        self.storage
            .track_edit(&self.editor, expected, applied.revision, tracked);
        self.update_line_endings(&before, &applied);
        Ok(applied)
    }
}

fn move_carets_past_crlf(
    mut preview: Snapshot,
    edits: &[Edit],
    carets: &mut [Selection],
) -> Result<(), EditError> {
    // Preview adjacent edits together. Applying one adjacent edit on its own
    // could form a CRLF at the next original boundary.
    let mut merged: Vec<Edit> = Vec::new();
    for edit in edits {
        if let Some(previous) = merged.last_mut()
            && previous.range.end == edit.range.start
        {
            previous.range.end = edit.range.end;
            previous.replacement.push_str(&edit.replacement);
        } else {
            merged.push(edit.clone());
        }
    }
    for edit in merged.into_iter().rev() {
        preview = preview.preview_replace(edit.range, &edit.replacement)?;
    }
    for caret in carets {
        match preview.validate_position(caret.head) {
            Err(EditError::SplitCrLf) => *caret = Selection::caret(BytePos(caret.head.0 + 1)),
            result => result?,
        }
    }
    Ok(())
}

fn push_history(history: &mut Vec<String>, item: &str) {
    if item.is_empty() {
        return;
    }
    history.retain(|prev| prev != item);
    history.insert(0, item.to_owned());
    history.truncate(32);
}
