// SPDX-License-Identifier: Apache-2.0

//! Text input boundary for the pinned GPUI native adapter.
//!
//! The Phase 0 input example patch remains in research/phase-0/ime/input.patch.
//! Explicit OS replacement takes precedence over the current mark and committed
//! selection. Selection offsets supplied with marked text are relative to the
//! newly inserted UTF-16 text. Candidate geometry is provided by the native view.

use std::ops::Range;

use momiji_core::{BytePos, Edit, EditError, Revision, Selection, Snapshot, Transaction, Utf16Pos};

use crate::{App, AppError, DocumentId, ViewId};

pub const GPUI_VERSION: &str = "0.2.2";
pub const GPUI_ARCHIVE_SHA256: &str =
    "979b45cfa6ec723b6f42330915a1b3769b930d02b2d505f9697f8ca602bee707";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImeState {
    pub selected: Range<Utf16Pos>,
    pub selection_reversed: bool,
    pub marked: Option<Range<Utf16Pos>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImeText {
    pub text: String,
    pub actual: Range<Utf16Pos>,
}

#[derive(Clone)]
enum Piece {
    Original(Range<BytePos>),
    Added(String),
}

impl Piece {
    fn len(&self) -> usize {
        match self {
            Self::Original(span) => span.end.0 - span.start.0,
            Self::Added(text) => text.len(),
        }
    }

    fn slice(&self, relative: Range<usize>) -> Self {
        match self {
            Self::Original(span) => Self::Original(
                BytePos(span.start.0 + relative.start)..BytePos(span.start.0 + relative.end),
            ),
            Self::Added(text) => Self::Added(text[relative].to_owned()),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Composition {
    view: ViewId,
    document: DocumentId,
    committed: Snapshot,
    draft: Snapshot,
    pieces: Vec<Piece>,
    selected: Selection,
    marked: Option<Range<BytePos>>,
    /// Phase 8-8-6 (Stage D, method A): with several carets / selections, the composition is
    /// shown at the primary (first) one only, and the committed text is then entered at every
    /// one of these selections as one transaction (one undo step). The document's selections
    /// are not changed while composing, so cancelling restores all of them.
    targets: Option<Vec<Selection>>,
}

impl Composition {
    fn new(
        view: ViewId,
        document: DocumentId,
        committed: Snapshot,
        selected: Selection,
        targets: Option<Vec<Selection>>,
    ) -> Self {
        let pieces = vec![Piece::Original(BytePos(0)..BytePos(committed.byte_len()))];
        Self {
            view,
            document,
            draft: committed.clone(),
            committed,
            pieces,
            selected,
            marked: None,
            targets,
        }
    }

    /// The number of places the committed text goes to (1 without several selections).
    pub(crate) fn target_count(&self) -> usize {
        self.targets.as_ref().map_or(1, Vec::len)
    }

    /// The composed (marked) text as it currently appears.
    fn marked_text(&self) -> Result<String, EditError> {
        match &self.marked {
            Some(range) => self.draft.text(range.clone()),
            None => Ok(String::new()),
        }
    }

    pub(crate) fn document(&self) -> DocumentId {
        self.document
    }

    fn replace(
        &mut self,
        replacement: Option<Range<Utf16Pos>>,
        text: &str,
        relative_selection: Option<Range<Utf16Pos>>,
        mark_text: bool,
    ) -> Result<(), EditError> {
        let range = if let Some(range) = replacement {
            byte_range(&self.draft, range, true)?
        } else {
            self.marked.clone().unwrap_or_else(|| self.selected.range())
        };
        let next = self.draft.preview_replace(range.clone(), text)?;
        let mark = range.start..BytePos(range.start.0 + text.len());
        if mark_text && !text.is_empty() {
            // An implicit follow-up replacement has to use the entire marked
            // range. Avoid leaving that range inside a newly formed CRLF.
            next.validate_position(mark.start)?;
            next.validate_position(mark.end)?;
        }
        let selection = if let Some(relative) = relative_selection {
            if relative.start > relative.end {
                return Err(EditError::InvalidRange);
            }
            let start = next.byte_to_utf16(mark.start)?.0;
            let limit = text.encode_utf16().count();
            byte_range(
                &next,
                Utf16Pos(start + relative.start.0.min(limit))
                    ..Utf16Pos(start + relative.end.0.min(limit)),
                true,
            )?
        } else {
            let position = editable_byte(&next, mark.end)?;
            position..position
        };

        let mut pieces = Vec::new();
        self.copy_pieces(0..range.start.0, &mut pieces);
        if !text.is_empty() {
            pieces.push(Piece::Added(text.to_owned()));
        }
        self.copy_pieces(range.end.0..self.draft.byte_len(), &mut pieces);

        self.draft = next;
        self.pieces = pieces;
        self.selected = Selection {
            anchor: selection.start,
            head: selection.end,
        };
        self.marked = (mark_text && !text.is_empty()).then_some(mark);
        Ok(())
    }

    fn copy_pieces(&self, range: Range<usize>, result: &mut Vec<Piece>) {
        let mut offset = 0;
        for piece in &self.pieces {
            let end = offset + piece.len();
            let left = range.start.max(offset);
            let right = range.end.min(end);
            if left < right {
                result.push(piece.slice(left - offset..right - offset));
            }
            if end >= range.end {
                break;
            }
            offset = end;
        }
    }

    fn finish(self) -> Transaction {
        let mut edits = Vec::new();
        let mut at = BytePos(0);
        let mut replacement = String::new();
        for piece in self.pieces {
            match piece {
                Piece::Original(span) => {
                    if span.start > at || !replacement.is_empty() {
                        edits.push(Edit {
                            range: at..span.start,
                            replacement: std::mem::take(&mut replacement),
                        });
                    }
                    at = span.end;
                }
                Piece::Added(text) => replacement.push_str(&text),
            }
        }
        let end = BytePos(self.committed.byte_len());
        if at < end || !replacement.is_empty() {
            edits.push(Edit {
                range: at..end,
                replacement,
            });
        }
        Transaction {
            edits,
            selections: Some(vec![self.selected]),
        }
    }
}

impl App {
    /// Returns the display snapshot for the active composition only in its owner view.
    pub fn visible_snapshot(&self, view: ViewId) -> Result<Snapshot, AppError> {
        if let Some(draft) = self.composition.as_ref().filter(|draft| draft.view == view) {
            return Ok(draft.draft.clone());
        }
        self.snapshot(view)
    }

    fn begin_or_continue(&self, view: ViewId) -> Result<Composition, AppError> {
        let doc_id = self.view(view)?.document;
        let doc = &self.document(doc_id)?.editor;
        if self.focus != Some(view) {
            return Err(AppError::InputNotFocused);
        }
        if doc.is_read_only() && !self.files_opening {
            return Err(EditError::ReadOnly.into());
        }
        if let Some(composition) = &self.composition {
            if composition.view != view || composition.committed.revision() != doc.revision() {
                return Err(AppError::StaleComposition);
            }
            return Ok(composition.clone());
        }
        let selections = doc.selections();
        let Some(primary) = selections.first() else {
            return Err(AppError::MultipleImeSelections);
        };
        let targets = if selections.len() > 1 {
            if selections.len() > momiji_core::multicursor::MAX_SELECTIONS {
                return Err(EditError::SizeLimit.into());
            }
            Some(selections.to_vec())
        } else {
            None
        };
        Ok(Composition::new(
            view,
            doc_id,
            doc.snapshot(),
            *primary,
            targets,
        ))
    }

    /// Phase 8-8-6: the composed (marked) text in `view`, empty when nothing is composed there.
    pub fn ime_marked_text(&self, view: ViewId) -> Result<String, AppError> {
        match self.composition.as_ref().filter(|draft| draft.view == view) {
            Some(draft) => Ok(draft.marked_text()?),
            None => Ok(String::new()),
        }
    }

    /// Phase 8-8-6: the number of places a composition in `view` will be committed to (0 when
    /// nothing is being composed there).
    pub fn ime_target_count(&self, view: ViewId) -> usize {
        self.composition
            .as_ref()
            .filter(|draft| draft.view == view)
            .map_or(0, Composition::target_count)
    }

    /// Phase 8-8-6: enters `text` at every target of a multiple-selection composition, as one
    /// transaction through the common edit path (undo capacity, read-only, arbitration). The
    /// composition has already ended; on a refusal nothing changes and all selections remain.
    fn commit_to_targets(
        &mut self,
        document: DocumentId,
        base: Revision,
        targets: &[Selection],
        text: &str,
    ) -> Result<(), AppError> {
        let editor = &self.document(document)?.editor;
        // The targets were taken when the composition began; if the document changed since
        // (an external reload, for example) they may point elsewhere: nothing is entered.
        if editor.revision() != base {
            return Err(momiji_core::EditError::StaleRevision.into());
        }
        let tx = crate::bulk_edit::plan_replace_selections(
            &editor.snapshot(),
            targets,
            |_| text,
            editor.history_limits(),
        )?;
        self.apply_document(document, tx)
    }

    /// The marked overlay is rebuilt without changing the document revision or history.
    pub fn ime_set_marked(
        &mut self,
        view: ViewId,
        replacement: Option<Range<Utf16Pos>>,
        text: &str,
        relative_selection: Option<Range<Utf16Pos>>,
    ) -> Result<(), AppError> {
        let doc_id = self.view(view)?.document;
        self.arbitrate_document_mutation(
            doc_id,
            crate::folder_compare_session::DocumentMutationKind::Ime,
        )?;
        let mut composition = self.begin_or_continue(view)?;
        composition.replace(replacement, text, relative_selection, true)?;
        if composition.marked.is_none() {
            // An empty marked update (e.g. OS IME Escape cancel) ends the overlay
            // and restores the committed text and selection without leaving a stale draft.
            self.composition = None;
        } else {
            self.composition = Some(composition);
        }
        Ok(())
    }

    /// Applies one document transaction for the completed composition.
    pub fn ime_commit(
        &mut self,
        view: ViewId,
        replacement: Option<Range<Utf16Pos>>,
        text: &str,
    ) -> Result<(), AppError> {
        let doc_id = self.view(view)?.document;
        self.arbitrate_document_mutation(
            doc_id,
            crate::folder_compare_session::DocumentMutationKind::Edit,
        )?;
        let mut composition = self.begin_or_continue(view)?;
        if let Some(targets) = composition.targets.clone() {
            // Phase 8-8-6: only a commit of the composed text itself (no other replacement
            // range) can go to every selection; anything else is refused rather than applied
            // to the primary selection alone. The composition ends either way.
            let document = composition.document;
            let marked = composition
                .marked
                .clone()
                .map(|span| utf16_span(&composition.draft, span))
                .transpose()?;
            self.composition = None;
            if replacement.is_some() && replacement != marked {
                return Err(AppError::MultipleImeSelections);
            }
            return self.commit_to_targets(
                document,
                composition.committed.revision(),
                &targets,
                text,
            );
        }
        composition.replace(replacement, text, None, false)?;
        let document = composition.document;
        // Phase 8-8-5 (design review M1): the composition ends whether or not the document
        // accepts the transaction. A refused commit (for example an edit too large to undo)
        // leaves the document as it was, exactly like a cancellation, and the error is
        // reported; it never stays "composing" with no way out but Esc.
        let result = self.apply_document(document, composition.finish());
        self.composition = None;
        result
    }

    /// Commits the text as it currently appears without another replacement.
    pub fn ime_unmark(&mut self, view: ViewId) -> Result<(), AppError> {
        self.view(view)?;
        if self
            .composition
            .as_ref()
            .is_some_and(|draft| draft.view == view)
        {
            let composition = self.begin_or_continue(view)?;
            if let Some(targets) = composition.targets.clone() {
                let text = composition.marked_text()?;
                self.composition = None;
                if text.is_empty() {
                    return Ok(());
                }
                return self.commit_to_targets(
                    composition.document,
                    composition.committed.revision(),
                    &targets,
                    &text,
                );
            }
            // Phase 8-8-5 (review M1): as in `ime_commit`, a refusal ends the composition.
            let result = self.apply_document(composition.document, composition.finish());
            self.composition = None;
            result?;
        }
        Ok(())
    }

    /// Cancellation leaves the original text, selection, history and dirty state intact.
    pub fn ime_cancel(&mut self, view: ViewId) -> Result<(), AppError> {
        self.view(view)?;
        if self
            .composition
            .as_ref()
            .is_some_and(|draft| draft.view == view)
        {
            self.composition = None;
        }
        Ok(())
    }

    pub fn ime_state(&self, view: ViewId) -> Result<ImeState, AppError> {
        let entry = self.document(self.view(view)?.document)?;
        let (visible, selected, marked) =
            if let Some(draft) = self.composition.as_ref().filter(|draft| draft.view == view) {
                (draft.draft.clone(), draft.selected, draft.marked.clone())
            } else {
                // Phase 8-8-6: with several selections the input method sees the primary one.
                let Some(selected) = entry.editor.selections().first() else {
                    return Err(AppError::MultipleImeSelections);
                };
                (entry.editor.snapshot(), *selected, None)
            };
        Ok(ImeState {
            selected: utf16_span(&visible, selected.range())?,
            selection_reversed: selected.is_reversed(),
            marked: marked.map(|span| utf16_span(&visible, span)).transpose()?,
        })
    }

    pub fn ime_text(&self, view: ViewId, range: Range<Utf16Pos>) -> Result<ImeText, AppError> {
        let visible = self.visible_snapshot(view)?;
        let bytes = byte_range(&visible, range, false)?;
        Ok(ImeText {
            text: visible.text(bytes.clone())?,
            actual: utf16_span(&visible, bytes)?,
        })
    }
}

fn utf16_span(snapshot: &Snapshot, span: Range<BytePos>) -> Result<Range<Utf16Pos>, EditError> {
    Ok(snapshot.byte_to_utf16(span.start)?..snapshot.byte_to_utf16(span.end)?)
}

fn byte_range(
    snapshot: &Snapshot,
    range: Range<Utf16Pos>,
    editing: bool,
) -> Result<Range<BytePos>, EditError> {
    if range.start > range.end {
        return Err(EditError::InvalidRange);
    }
    let adjusted = |utf16: Utf16Pos| {
        let candidate = Utf16Pos(utf16.0.min(snapshot.utf16_len()));
        let byte = match snapshot.utf16_to_byte(candidate) {
            // AppKit positions inside a surrogate pair round to the next scalar.
            Err(EditError::NotScalarBoundary) => snapshot.utf16_to_byte(Utf16Pos(candidate.0 + 1)),
            result => result,
        }?;
        if editing {
            editable_byte(snapshot, byte)
        } else {
            Ok(byte)
        }
    };
    Ok(adjusted(range.start)?..adjusted(range.end)?)
}

fn editable_byte(snapshot: &Snapshot, byte: BytePos) -> Result<BytePos, EditError> {
    match snapshot.validate_position(byte) {
        Err(EditError::SplitCrLf) => Ok(BytePos(byte.0 + 1)),
        result => result.map(|()| byte),
    }
}
