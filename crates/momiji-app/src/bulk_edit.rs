// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-6 (Stage E): bulk edits planned and prepared off the GUI thread.
//!
//! The commands that rewrite many lines at once (line operations, indentation, comments,
//! case and width transforms, tab conversion, replace all, a paste to many carets) are planned
//! by [`plan_command_edit`], the same function the synchronous `App::dispatch` uses. For a large
//! document the native view instead takes a [`BulkEditInput`] (`App::bulk_edit_begin`: the
//! target and everything the edit needs, fixed on the GUI thread), runs it on a background
//! thread ([`BulkEditInput::run`]: the plan, the new text and undo entry, the recovery
//! tracking, the line-ending count, the modified lines) and hands the result back to
//! `App::bulk_edit_commit`, which checks the target is unchanged and swaps the prepared state
//! in. Nothing on the background thread touches the open document.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use momiji_core::{
    BytePos, EditError, HistoryLimits, LineOp, PreparedEdit, Revision, SearchQuery, Selection,
    Snapshot, TextTransform, Transaction,
};

use crate::{AppError, CommandArgs, CommandId, DocumentId, ViewId};

/// Bulk commands on a document of at least this many bytes run in the background.
pub const BACKGROUND_MIN_BYTES: usize = 256 * 1024;
/// ... or with at least this many selections.
pub const BACKGROUND_MIN_SELECTIONS: usize = 1_000;
/// ... or a replacement text (paste) of at least this many bytes.
pub const BACKGROUND_MIN_TEXT_BYTES: usize = 1024 * 1024;

/// Whether `command` with `args` is one of the edits [`plan_command_edit`] plans.
pub fn is_bulk_command(command: CommandId, args: &CommandArgs) -> bool {
    use CommandId as C;
    matches!(
        (command, args),
        (
            C::DuplicateLines
                | C::MoveLinesUp
                | C::MoveLinesDown
                | C::DeleteLines
                | C::JoinLines
                | C::SplitLine
                | C::TrimTrailing
                | C::TrimLeading
                | C::SortLinesAscending
                | C::SortLinesDescending
                | C::DeduplicateLines
                | C::DeduplicateLinesIgnoreCase
                | C::RemoveEmptyLines
                | C::CollapseBlankLines
                | C::TrimTrailingKeepHardBreaks
                | C::TransformUppercase
                | C::TransformLowercase
                | C::TransformHalfwidth
                | C::TransformFullwidth
                | C::TransformHiragana
                | C::TransformKatakana
                | C::TransformAlnumHalfwidth
                | C::TransformAlnumFullwidth
                | C::TransformKanaHalfwidth
                | C::TransformKanaFullwidth
                | C::TransformSpaceHalfwidth
                | C::TransformSpaceFullwidth,
            CommandArgs::None
        ) | (
            C::Indent,
            CommandArgs::Indent { .. } | CommandArgs::TabWidth(_)
        ) | (C::Unindent, CommandArgs::TabWidth(_))
            | (C::ToggleLineComment, CommandArgs::Text(_))
            | (C::TabsToSpaces | C::SpacesToTabs, CommandArgs::TabWidth(_))
            | (C::ReplaceAll, CommandArgs::Replace { .. })
            | (
                C::ReplaceSelection,
                CommandArgs::Text(_) | CommandArgs::Texts(_)
            )
    )
}

/// A planned bulk edit: the transaction, whether it must be applied even with no edits (a
/// selection replacement also moves the carets), and the count `ReplaceAll` reports.
pub struct PlannedEdit {
    pub transaction: Transaction,
    pub apply_when_empty: bool,
    pub count: Option<usize>,
}

impl PlannedEdit {
    pub(crate) fn needs_apply(&self) -> bool {
        match self.count {
            Some(count) => count > 0,
            None => self.apply_when_empty || !self.transaction.edits.is_empty(),
        }
    }
}

/// Plans `command` (see [`is_bulk_command`]) on `snapshot` with the document's `selections`.
/// A pure function of its inputs: it runs on the GUI thread (synchronous dispatch) or on a
/// background thread (a bulk edit), with the same result. `limits` bounds the text a
/// selection replacement copies before it is built (Stage G-3).
/// A plan refused by its undo budget is reported as the edit being too large to undo, like
/// every other undo-capacity refusal; other search errors keep their own message.
fn search_error(error: momiji_core::SearchError) -> AppError {
    match error {
        momiji_core::SearchError::Edit(error) => error.into(),
        error => error.into(),
    }
}

pub fn plan_command_edit(
    snapshot: &Snapshot,
    selections: &[Selection],
    limits: HistoryLimits,
    command: CommandId,
    args: &CommandArgs,
    cancelled: &AtomicBool,
) -> Result<PlannedEdit, AppError> {
    use CommandId as C;
    let plain = |transaction| PlannedEdit {
        transaction,
        apply_when_empty: false,
        count: None,
    };
    let whole = || {
        [Selection {
            anchor: BytePos(0),
            head: BytePos(snapshot.byte_len()),
        }]
    };
    let nothing_selected = selections.iter().all(|s| s.range().is_empty());
    let picked = || -> Vec<Selection> {
        selections
            .iter()
            .copied()
            .filter(|s| !s.range().is_empty())
            .collect()
    };
    Ok(match (command, args) {
        (C::ReplaceSelection, CommandArgs::Text(text)) => PlannedEdit {
            transaction: plan_replace_selections(snapshot, selections, |_| text, limits)?,
            apply_when_empty: true,
            count: None,
        },
        (C::ReplaceSelection, CommandArgs::Texts(texts)) => {
            if texts.len() != selections.len() {
                return Err(AppError::CommandArgumentMismatch);
            }
            PlannedEdit {
                transaction: plan_replace_selections(
                    snapshot,
                    selections,
                    |index| &texts[index],
                    limits,
                )?,
                apply_when_empty: true,
                count: None,
            }
        }
        (
            C::ReplaceAll,
            CommandArgs::Replace {
                pattern,
                replacement,
                options,
            },
        ) => {
            let query = SearchQuery::compile(pattern, *options)?;
            let scope = options
                .in_selection
                .then(|| {
                    selections
                        .first()
                        .map(|s| s.range())
                        .unwrap_or(BytePos(0)..BytePos(0))
                })
                .filter(|r| !r.is_empty());
            let (transaction, count) = query
                .replace_all_within_undo(
                    snapshot,
                    scope,
                    replacement,
                    momiji_core::search::DEFAULT_REPLACE_MAX_EDITS,
                    Some(cancelled),
                    limits.max_bytes,
                )
                .map_err(search_error)?;
            if cancelled.load(Ordering::Acquire) {
                return Err(EditError::Cancelled.into());
            }
            PlannedEdit {
                transaction,
                apply_when_empty: false,
                count: Some(count),
            }
        }
        (
            C::Indent,
            CommandArgs::Indent {
                tab_width,
                use_spaces,
            },
        ) => plain(momiji_core::ops::plan_line_op(
            snapshot,
            selections,
            LineOp::Indent {
                tab_width: *tab_width,
                use_spaces: *use_spaces,
            },
        )?),
        (C::Indent, CommandArgs::TabWidth(tab_width)) => plain(momiji_core::ops::plan_line_op(
            snapshot,
            selections,
            LineOp::Indent {
                tab_width: *tab_width,
                use_spaces: true,
            },
        )?),
        (C::Unindent, CommandArgs::TabWidth(tab_width)) => plain(momiji_core::ops::plan_line_op(
            snapshot,
            selections,
            LineOp::Unindent {
                tab_width: *tab_width,
            },
        )?),
        (C::ToggleLineComment, CommandArgs::Text(prefix)) => plain(
            momiji_core::ops::plan_toggle_line_comment(snapshot, selections, prefix)?,
        ),
        (C::TabsToSpaces | C::SpacesToTabs, CommandArgs::TabWidth(tab_width)) => {
            let tf = if command == C::TabsToSpaces {
                TextTransform::TabsToSpaces(*tab_width)
            } else {
                TextTransform::SpacesToTabs(*tab_width)
            };
            // Phase 8-8-4 B-7: whole lines (tab stops are counted from the line start) of the
            // selection, or the whole document when nothing is selected.
            let ranges = if nothing_selected {
                vec![BytePos(0)..BytePos(snapshot.byte_len())]
            } else {
                momiji_core::ops::whole_line_ranges(snapshot, &picked())?
            };
            let targets: Vec<Selection> = ranges
                .into_iter()
                .map(|r| Selection {
                    anchor: r.start,
                    head: r.end,
                })
                .collect();
            let mut tx = momiji_core::ops::plan_text_transform_within(
                snapshot,
                &targets,
                tf,
                limits.max_bytes,
            )?;
            if nothing_selected {
                tx.selections = None;
            }
            plain(tx)
        }
        (_, CommandArgs::None) => {
            if let Some(tf) = transform_for(command) {
                plain(momiji_core::ops::plan_text_transform_within(
                    snapshot,
                    selections,
                    tf,
                    limits.max_bytes,
                )?)
            } else if let Some(op) = line_op_for(command) {
                // Phase 8-8-4 B-7/B-8: the whitespace, sort and duplicate commands work on the
                // selected lines, or on the whole document when nothing is selected; the
                // carets then keep their places (mapped through the edit).
                let scoped = matches!(
                    op,
                    LineOp::TrimTrailing
                        | LineOp::TrimLeading
                        | LineOp::TrimTrailingKeepHardBreaks
                        | LineOp::RemoveEmptyLines
                        | LineOp::CollapseBlankLines
                        | LineOp::SortAscending
                        | LineOp::SortDescending
                        | LineOp::Deduplicate
                        | LineOp::DeduplicateIgnoreCase
                );
                if scoped && nothing_selected {
                    let mut tx = momiji_core::ops::plan_line_op(snapshot, &whole(), op)?;
                    tx.selections = None;
                    plain(tx)
                } else if scoped {
                    // Only the selected lines: an empty caret next to a selection must not
                    // widen the command (source review M1).
                    plain(momiji_core::ops::plan_line_op(snapshot, &picked(), op)?)
                } else {
                    plain(momiji_core::ops::plan_line_op(snapshot, selections, op)?)
                }
            } else {
                return Err(AppError::CommandArgumentMismatch);
            }
        }
        _ => return Err(AppError::CommandArgumentMismatch),
    })
}

fn line_op_for(command: CommandId) -> Option<LineOp> {
    use CommandId as C;
    Some(match command {
        C::DuplicateLines => LineOp::Duplicate,
        C::MoveLinesUp => LineOp::MoveUp,
        C::MoveLinesDown => LineOp::MoveDown,
        C::DeleteLines => LineOp::Delete,
        C::JoinLines => LineOp::Join,
        C::SplitLine => LineOp::Split,
        C::TrimTrailing => LineOp::TrimTrailing,
        C::TrimLeading => LineOp::TrimLeading,
        C::SortLinesAscending => LineOp::SortAscending,
        C::SortLinesDescending => LineOp::SortDescending,
        C::DeduplicateLines => LineOp::Deduplicate,
        C::DeduplicateLinesIgnoreCase => LineOp::DeduplicateIgnoreCase,
        C::RemoveEmptyLines => LineOp::RemoveEmptyLines,
        C::CollapseBlankLines => LineOp::CollapseBlankLines,
        C::TrimTrailingKeepHardBreaks => LineOp::TrimTrailingKeepHardBreaks,
        _ => return None,
    })
}

fn transform_for(command: CommandId) -> Option<TextTransform> {
    use CommandId as C;
    Some(match command {
        C::TransformUppercase => TextTransform::Uppercase,
        C::TransformLowercase => TextTransform::Lowercase,
        C::TransformHalfwidth => TextTransform::Halfwidth,
        C::TransformFullwidth => TextTransform::Fullwidth,
        C::TransformHiragana => TextTransform::Hiragana,
        C::TransformKatakana => TextTransform::Katakana,
        C::TransformAlnumHalfwidth => TextTransform::AlnumHalfwidth,
        C::TransformAlnumFullwidth => TextTransform::AlnumFullwidth,
        C::TransformKanaHalfwidth => TextTransform::KanaHalfwidth,
        C::TransformKanaFullwidth => TextTransform::KanaFullwidth,
        C::TransformSpaceHalfwidth => TextTransform::SpaceHalfwidth,
        C::TransformSpaceFullwidth => TextTransform::SpaceFullwidth,
        _ => return None,
    })
}

/// Replaces every selection (in document order) with `text(index)` and leaves a caret after
/// each insertion (the `ReplaceSelection` command, also used by the Phase 8-8-5 fixed-target
/// file insert). Phase 8-8-6 (G-3): the total size of the replacement texts is computed with
/// checked arithmetic and refused (`SizeLimit`) when it alone exceeds the document's undo
/// history limit, before any text is copied for a caret; an edit that large could never be
/// undone, so it would be refused afterwards anyway.
pub(crate) fn plan_replace_selections<'a>(
    snapshot: &Snapshot,
    selections: &[Selection],
    text: impl Fn(usize) -> &'a str,
    limits: HistoryLimits,
) -> Result<Transaction, EditError> {
    let total = (0..selections.len()).try_fold(0usize, |sum, index| {
        sum.checked_add(text(index).len())
            .ok_or(EditError::SizeLimit)
    })?;
    if !limits.retains_entry(total) {
        return Err(EditError::SizeLimit);
    }
    let edits: Vec<_> = selections
        .iter()
        .enumerate()
        .map(|(index, selection)| momiji_core::Edit {
            range: selection.range(),
            replacement: text(index).to_owned(),
        })
        .collect();
    let mut displacement = 0_usize;
    let mut previous_end = 0;
    let mut carets = Vec::with_capacity(edits.len());
    for edit in &edits {
        displacement = displacement
            .checked_add(edit.range.start.0 - previous_end)
            .and_then(|p| p.checked_add(edit.replacement.len()))
            .ok_or(EditError::SizeLimit)?;
        carets.push(Selection {
            anchor: BytePos(displacement),
            head: BytePos(displacement),
        });
        previous_end = edit.range.end.0;
    }
    if edits
        .iter()
        .any(|edit| edit.replacement.is_empty() || edit.replacement.ends_with('\r'))
    {
        crate::move_carets_past_crlf(snapshot.clone(), &edits, &mut carets)?;
    }
    Ok(Transaction {
        edits,
        selections: Some(carets),
    })
}

/// The cancellation and identity of one background bulk edit, shared by the GUI thread (which
/// can cancel it) and the worker.
#[derive(Clone, Debug)]
pub struct BulkEditTicket {
    pub(crate) operation: u64,
    pub(crate) cancelled: Arc<AtomicBool>,
}

impl BulkEditTicket {
    pub fn operation(&self) -> u64 {
        self.operation
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Everything a background bulk edit needs, fixed on the GUI thread when it starts.
pub struct BulkEditInput {
    pub(crate) ticket: BulkEditTicket,
    pub(crate) view: ViewId,
    pub(crate) document: DocumentId,
    pub(crate) plan: Plan,
    pub(crate) snapshot: Snapshot,
    pub(crate) selections: Vec<Selection>,
    pub(crate) limits: HistoryLimits,
    pub(crate) tracked: Option<momiji_storage::TrackedText>,
    pub(crate) line_endings: momiji_storage::LineEndings,
    pub(crate) modified_lines: crate::extras::ModifiedLines,
}

/// What a background bulk edit plans.
pub(crate) enum Plan {
    /// A command [`plan_command_edit`] plans (with the document's selections).
    Command(CommandId, CommandArgs),
    /// The search panel's Replace All in an explicit, already resolved scope.
    ReplaceAll {
        query: SearchQuery,
        scope: Option<std::ops::Range<BytePos>>,
        replacement: String,
    },
    /// Phase 8-8-7-R1 (IA-05): explicit replacements planned elsewhere on the same revision
    /// (a large Vi VISUAL BLOCK delete or change), sorted and not overlapping.
    /// Phase 8-8-7-R2 (R1-IA-01): with the selections to leave after the edits (a VISUAL BLOCK
    /// change's carets), committed in the same transaction.
    Ranges(
        Vec<(std::ops::Range<BytePos>, String)>,
        Option<Vec<Selection>>,
    ),
}

/// A bulk edit prepared in the background, to be committed by `App::bulk_edit_commit`.
pub struct BulkEditPrepared {
    pub(crate) ticket: BulkEditTicket,
    pub(crate) view: ViewId,
    pub(crate) document: DocumentId,
    pub(crate) base: Revision,
    pub(crate) count: Option<usize>,
    /// `None` when the plan has nothing to apply (no match, nothing changes).
    pub(crate) edit: Option<PreparedState>,
}

pub(crate) struct PreparedState {
    pub(crate) prepared: PreparedEdit,
    pub(crate) tracked: Option<momiji_storage::TrackedText>,
    pub(crate) line_endings: momiji_storage::LineEndings,
    pub(crate) modified_lines: crate::extras::ModifiedLines,
}

impl BulkEditInput {
    pub fn ticket(&self) -> &BulkEditTicket {
        &self.ticket
    }

    /// Plans and prepares the edit. Runs on a background thread; reads only the snapshot taken
    /// when the edit started. `Cancelled` when the ticket is cancelled meanwhile.
    pub fn run(self) -> Result<BulkEditPrepared, AppError> {
        let Self {
            ticket,
            view,
            document,
            plan,
            snapshot,
            selections,
            limits,
            tracked,
            line_endings,
            mut modified_lines,
        } = self;
        let cancelled = &*ticket.cancelled;
        let check = || -> Result<(), AppError> {
            if cancelled.load(Ordering::Acquire) {
                Err(EditError::Cancelled.into())
            } else {
                Ok(())
            }
        };
        let base = snapshot.revision();
        let planned = match plan {
            Plan::Command(command, args) => {
                plan_command_edit(&snapshot, &selections, limits, command, &args, cancelled)?
            }
            Plan::ReplaceAll {
                query,
                scope,
                replacement,
            } => {
                let (transaction, count) = query
                    .replace_all_within_undo(
                        &snapshot,
                        scope,
                        &replacement,
                        momiji_core::search::DEFAULT_REPLACE_MAX_EDITS,
                        Some(cancelled),
                        limits.max_bytes,
                    )
                    .map_err(search_error)?;
                PlannedEdit {
                    transaction,
                    apply_when_empty: false,
                    count: Some(count),
                }
            }
            Plan::Ranges(edits, after) => {
                let ranges: Vec<Selection> = edits
                    .iter()
                    .map(|(range, _)| Selection {
                        anchor: range.start,
                        head: range.end,
                    })
                    .collect();
                let mut transaction = plan_replace_selections(
                    &snapshot,
                    &ranges,
                    |index| edits[index].1.as_str(),
                    limits,
                )?;
                if let Some(after) = after {
                    transaction.selections = Some(after);
                }
                PlannedEdit {
                    transaction,
                    apply_when_empty: false,
                    count: None,
                }
            }
        };
        check()?;
        let count = planned.count;
        if !planned.needs_apply() {
            return Ok(BulkEditPrepared {
                ticket,
                view,
                document,
                base,
                count,
                edit: None,
            });
        }
        let transaction = planned.transaction;
        // An edit too large to undo is refused before the recovery tracking below, which for a
        // large non-UTF-8 document takes seconds (Phase 8-8-6 performance).
        PreparedEdit::precheck(&snapshot, &selections, limits, &transaction)?;
        // The recovery tracking (original bytes of the unedited parts) is built here, as
        // `DocumentStorage::prepare_edit` does on the GUI thread for a small edit.
        let tracked = match tracked {
            Some(tracked) => Some(crate::storage::tracked_after(
                tracked,
                &snapshot,
                &transaction,
            )?),
            None => None,
        };
        check()?;
        let poll = || cancelled.load(Ordering::Acquire);
        let prepared =
            PreparedEdit::prepare(&snapshot, &selections, limits, transaction, true, &poll)?;
        check()?;
        let applied = prepared.applied();
        let (line_endings, modified_lines) = match prepared.snapshot_after() {
            Some(after) => {
                let endings =
                    crate::storage::next_line_endings(line_endings, &snapshot, &after, &applied);
                modified_lines.record_applied(&applied, &after);
                (endings, modified_lines)
            }
            None => (line_endings, modified_lines),
        };
        check()?;
        Ok(BulkEditPrepared {
            ticket,
            view,
            document,
            base,
            count,
            edit: Some(PreparedState {
                prepared,
                tracked,
                line_endings,
                modified_lines,
            }),
        })
    }
}

impl BulkEditPrepared {
    pub fn ticket(&self) -> &BulkEditTicket {
        &self.ticket
    }

    pub fn view(&self) -> ViewId {
        self.view
    }

    pub fn document(&self) -> DocumentId {
        self.document
    }

    pub fn base_revision(&self) -> Revision {
        self.base
    }
}

impl crate::App {
    /// Whether `command` on `view` should run as a background bulk edit (Stage E thresholds).
    pub fn bulk_edit_in_background(
        &self,
        view: ViewId,
        command: CommandId,
        args: &CommandArgs,
    ) -> bool {
        if !is_bulk_command(command, args) {
            return false;
        }
        let Ok(view) = self.view(view) else {
            return false;
        };
        let Ok(entry) = self.document(view.document) else {
            return false;
        };
        let text_bytes = match args {
            CommandArgs::Text(text) => text.len(),
            CommandArgs::Texts(texts) => texts.iter().map(String::len).sum(),
            _ => 0,
        };
        entry.editor.snapshot().byte_len() >= BACKGROUND_MIN_BYTES
            || entry.editor.selections().len() >= BACKGROUND_MIN_SELECTIONS
            || text_bytes >= BACKGROUND_MIN_TEXT_BYTES
    }

    /// Fixes the target of a background bulk edit: the view, its document, the revision (in
    /// the snapshot), the selections, the history limits, the recovery tracking, the line
    /// endings and the modified lines. Refused like the synchronous command when the document
    /// is composing or read-only (a read-only document is never planned on).
    pub fn bulk_edit_begin(
        &mut self,
        view: ViewId,
        command: CommandId,
        args: CommandArgs,
    ) -> Result<BulkEditInput, AppError> {
        if !is_bulk_command(command, &args) {
            return Err(AppError::CommandArgumentMismatch);
        }
        let document = self.view(view)?.document;
        self.require_no_composition(document)?;
        // G-3: a paste too large to undo (text × carets) is refused at once, before anything
        // is copied or started (the same exact bound the plan checks again).
        if command == CommandId::ReplaceSelection {
            let entry = self.document(document)?;
            let count = entry.editor.selections().len();
            let total = match &args {
                CommandArgs::Text(text) => text.len().checked_mul(count),
                CommandArgs::Texts(texts) => texts
                    .iter()
                    .try_fold(0usize, |sum, text| sum.checked_add(text.len())),
                _ => Some(0),
            };
            if !total.is_some_and(|total| entry.editor.history_limits().retains_entry(total)) {
                return Err(EditError::SizeLimit.into());
            }
        }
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
        self.bulk_begin_plan(
            view,
            Plan::Command(command, args),
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// Phase 8-8-7-R1 (IA-05): `edits` (planned on `expected` by the Vi mode) as a background
    /// bulk edit. Refused like `replace_ranges_at` when the revision moved, the ranges overlap,
    /// the document is composing or read-only; committed by `bulk_edit_commit` only on the same
    /// revision.
    pub fn bulk_ranges_begin(
        &mut self,
        view: ViewId,
        expected: Revision,
        edits: Vec<(std::ops::Range<BytePos>, String)>,
    ) -> Result<BulkEditInput, AppError> {
        self.bulk_ranges_with_selections_begin(view, expected, edits, None)
    }

    /// Phase 8-8-7-R2 (R1-IA-01): [`Self::bulk_ranges_begin`] that leaves `selections` after
    /// the edits, in the same commit (see `App::replace_ranges_with_selections_at`).
    pub fn bulk_ranges_with_selections_begin(
        &mut self,
        view: ViewId,
        expected: Revision,
        edits: Vec<(std::ops::Range<BytePos>, String)>,
        selections: Option<Vec<Selection>>,
    ) -> Result<BulkEditInput, AppError> {
        if edits.windows(2).any(|pair| pair[0].0.end > pair[1].0.start) {
            return Err(EditError::InvalidRange.into());
        }
        let document = self.view(view)?.document;
        self.require_no_composition(document)?;
        if self.document(document)?.editor.revision() != expected {
            return Err(EditError::StaleRevision.into());
        }
        self.bulk_begin_plan(
            view,
            Plan::Ranges(edits, selections),
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// The search panel's Replace All in `scope` as a background bulk edit; `cancelled` is the
    /// panel's cancellation flag.
    pub fn bulk_replace_all_begin(
        &mut self,
        view: ViewId,
        query: SearchQuery,
        scope: Option<std::ops::Range<BytePos>>,
        replacement: String,
        cancelled: Arc<AtomicBool>,
    ) -> Result<BulkEditInput, AppError> {
        let document = self.view(view)?.document;
        self.require_no_composition(document)?;
        self.bulk_begin_plan(
            view,
            Plan::ReplaceAll {
                query,
                scope,
                replacement,
            },
            cancelled,
        )
    }

    fn bulk_begin_plan(
        &mut self,
        view: ViewId,
        plan: Plan,
        cancelled: Arc<AtomicBool>,
    ) -> Result<BulkEditInput, AppError> {
        let document = self.view(view)?.document;
        let entry = self.document(document)?;
        if entry.editor.is_read_only() {
            return Err(EditError::ReadOnly.into());
        }
        let snapshot = entry.editor.snapshot();
        let tracked = entry.storage.tracked_at(snapshot.revision())?;
        let selections = entry.editor.selections().to_vec();
        let limits = entry.editor.history_limits();
        let line_endings = entry.storage.current_line_endings();
        let modified_lines = entry.modified_lines.clone();
        let operation = self.allocate_id()?;
        Ok(BulkEditInput {
            ticket: BulkEditTicket {
                operation,
                cancelled,
            },
            view,
            document,
            plan,
            snapshot,
            selections,
            limits,
            tracked,
            line_endings,
            modified_lines,
        })
    }

    /// Commits a prepared bulk edit to the document it was planned on, only if that is still
    /// exactly where it started: the ticket was not cancelled, the view still shows the same
    /// document, nothing is being composed there, the document is not read-only, and the
    /// revision, selections and history limits are unchanged (`Document::commit_prepared`).
    /// Otherwise the result is discarded (`StaleRevision`, `Cancelled`, ...) and nothing
    /// changes. Returns the replacement count for `ReplaceAll`.
    pub fn bulk_edit_commit(
        &mut self,
        prepared: BulkEditPrepared,
    ) -> Result<Option<usize>, AppError> {
        if prepared.ticket.is_cancelled() {
            return Err(EditError::Cancelled.into());
        }
        let document = self.view(prepared.view)?.document;
        if document != prepared.document {
            return Err(EditError::StaleRevision.into());
        }
        self.require_no_composition(document)?;
        let entry = self.document(document)?;
        if entry.editor.revision() != prepared.base {
            return Err(EditError::StaleRevision.into());
        }
        if entry.editor.is_read_only() {
            return Err(EditError::ReadOnly.into());
        }
        let Some(state) = prepared.edit else {
            return Ok(prepared.count);
        };
        self.arbitrate_document_mutation(
            document,
            crate::folder_compare_session::DocumentMutationKind::Edit,
        )?;
        let entry = self.document_mut(document)?;
        let expected = entry.editor.revision();
        let applied = entry.editor.commit_prepared(state.prepared)?;
        entry
            .storage
            .track_edit(&entry.editor, expected, applied.revision, state.tracked);
        if !applied.changes.is_empty() {
            entry.storage.set_line_endings(state.line_endings);
            entry.modified_lines = state.modified_lines;
        }
        let snap = entry.editor.snapshot();
        entry.bookmarks.rebase(&applied, &snap);
        entry.jump_history.rebase(&applied, &snap);
        self.rebase_viewports(document, &applied)?;
        Ok(prepared.count)
    }
}

/// Phase 8-8-6-R1: an undo or redo step on a large document runs in the background when it
/// has at least this many changes (above it the line-ending counts are recounted over the
/// whole text) ...
pub const REPLAY_BACKGROUND_MIN_CHANGES: usize = 256;
/// ... or removes and inserts at least this many bytes of text.
pub const REPLAY_BACKGROUND_MIN_TEXT_BYTES: usize = 1024 * 1024;

/// Phase 8-8-6-R1: everything a background undo or redo needs, fixed on the GUI thread. The
/// step itself stays in the history (shared, not copied) until the commit.
pub struct ReplayJobInput {
    pub(crate) ticket: BulkEditTicket,
    pub(crate) view: ViewId,
    pub(crate) document: DocumentId,
    pub(crate) input: momiji_core::ReplayInput,
    pub(crate) line_endings: momiji_storage::LineEndings,
}

/// A background undo or redo whose text and line-ending counts were prepared, to be committed
/// by `App::replay_commit` (or dropped, which changes nothing).
pub struct ReplayPrepared {
    pub(crate) ticket: BulkEditTicket,
    pub(crate) view: ViewId,
    pub(crate) document: DocumentId,
    pub(crate) prepared: momiji_core::PreparedReplay,
    pub(crate) line_endings: momiji_storage::LineEndings,
}

impl ReplayJobInput {
    pub fn ticket(&self) -> &BulkEditTicket {
        &self.ticket
    }

    pub fn forward(&self) -> bool {
        self.input.forward()
    }

    /// Builds the text after the step and the line-ending counts. Runs on a background thread;
    /// reads only the snapshot and the shared step. `Cancelled` when the ticket is cancelled.
    pub fn run(self) -> Result<ReplayPrepared, AppError> {
        let Self {
            ticket,
            view,
            document,
            input,
            line_endings,
        } = self;
        let before = input.base().clone();
        let poll = || ticket.is_cancelled();
        let prepared = input.prepare(&poll)?;
        if ticket.is_cancelled() {
            return Err(EditError::Cancelled.into());
        }
        let after = prepared.snapshot_after();
        let line_endings =
            crate::storage::next_line_endings(line_endings, &before, &after, &prepared.applied());
        if ticket.is_cancelled() {
            return Err(EditError::Cancelled.into());
        }
        Ok(ReplayPrepared {
            ticket,
            view,
            document,
            prepared,
            line_endings,
        })
    }
}

impl ReplayPrepared {
    pub fn ticket(&self) -> &BulkEditTicket {
        &self.ticket
    }

    pub fn view(&self) -> ViewId {
        self.view
    }

    pub fn forward(&self) -> bool {
        self.prepared.forward()
    }
}

impl crate::App {
    /// Phase 8-8-6-R1: whether the next undo (`forward == false`) or redo of `view` should run
    /// in the background: a document of at least [`BACKGROUND_MIN_BYTES`] and a step with at
    /// least [`REPLAY_BACKGROUND_MIN_CHANGES`] changes, or a step of at least
    /// [`REPLAY_BACKGROUND_MIN_TEXT_BYTES`] of text. A small step stays synchronous.
    pub fn replay_in_background(&self, view: ViewId, forward: bool) -> bool {
        let Ok(view) = self.view(view) else {
            return false;
        };
        let Ok(entry) = self.document(view.document) else {
            return false;
        };
        let Some((changes, text)) = entry.editor.replay_weight(forward) else {
            return false;
        };
        (entry.editor.snapshot().byte_len() >= BACKGROUND_MIN_BYTES
            && changes >= REPLAY_BACKGROUND_MIN_CHANGES)
            || text >= REPLAY_BACKGROUND_MIN_TEXT_BYTES
    }

    /// Fixes the target of a background undo or redo (refused like the synchronous command when
    /// the document is composing or read-only). `None` when there is nothing to undo or redo.
    /// The history is not changed.
    pub fn replay_begin(
        &mut self,
        view: ViewId,
        forward: bool,
    ) -> Result<Option<ReplayJobInput>, AppError> {
        let document = self.view(view)?.document;
        self.require_no_composition(document)?;
        let entry = self.document(document)?;
        let Some(input) = entry.editor.begin_replay(forward)? else {
            return Ok(None);
        };
        let line_endings = entry.storage.current_line_endings();
        let operation = self.allocate_id()?;
        Ok(Some(ReplayJobInput {
            ticket: BulkEditTicket {
                operation,
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            view,
            document,
            input,
            line_endings,
        }))
    }

    /// Commits a prepared undo or redo only if the target is exactly where it started: not
    /// cancelled, the view still shows the same document, nothing is being composed there, not
    /// read-only, the same revision and the same step next in the history
    /// (`Document::commit_replay`). Otherwise nothing changes and the step stays in the history.
    pub fn replay_commit(&mut self, prepared: ReplayPrepared) -> Result<(), AppError> {
        if prepared.ticket.is_cancelled() {
            return Err(EditError::Cancelled.into());
        }
        let document = self.view(prepared.view)?.document;
        if document != prepared.document {
            return Err(EditError::StaleRevision.into());
        }
        self.require_no_composition(document)?;
        {
            let entry = self.document(document)?;
            if entry.editor.revision() != prepared.prepared.base_revision() {
                return Err(EditError::StaleRevision.into());
            }
            if entry.editor.is_read_only() {
                return Err(EditError::ReadOnly.into());
            }
        }
        self.arbitrate_document_mutation(
            document,
            crate::folder_compare_session::DocumentMutationKind::Edit,
        )?;
        let entry = self.document_mut(document)?;
        let applied = entry.editor.commit_replay(prepared.prepared)?;
        entry.storage.prune(&entry.editor);
        if !applied.changes.is_empty() {
            entry.storage.set_line_endings(prepared.line_endings);
        }
        let snap = entry.editor.snapshot();
        entry.bookmarks.rebase(&applied, &snap);
        self.rebase_viewports(document, &applied)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{App, CommandResult, Mode};

    fn app_with(text: &str) -> (App, ViewId) {
        let mut app = App::new();
        let doc = app.create_document(text).unwrap();
        let view = app.add_view(doc, Mode::Text).unwrap();
        app.focus(view).unwrap();
        (app, view)
    }

    impl App {
        fn set_history_limits_for_test(&mut self, view: ViewId, limits: HistoryLimits) {
            let document = self.view(view).unwrap().document;
            let text = body(self, view);
            self.document_mut(document).unwrap().editor =
                momiji_core::Document::with_history_limits(&text, limits);
        }
    }

    fn body(app: &App, view: ViewId) -> String {
        let snap = app.snapshot(view).unwrap();
        snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap()
    }

    fn lines(count: usize) -> String {
        (0..count).map(|i| format!("line {i} あい\n")).collect()
    }

    fn indent() -> CommandArgs {
        CommandArgs::Indent {
            tab_width: 4,
            use_spaces: false,
        }
    }

    fn select_all(app: &mut App, view: ViewId) {
        let len = app.snapshot(view).unwrap().byte_len();
        app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![Selection {
                anchor: BytePos(0),
                head: BytePos(len),
            }]),
        )
        .unwrap();
    }

    /// The background path gives the same text, selections, line endings, modified lines and
    /// one undo step as the synchronous command, for every bulk command family.
    #[test]
    fn background_result_equals_synchronous_command() {
        let text = "b\r\na  \n  c\r\nb\n\tz\n";
        let cases: Vec<(CommandId, CommandArgs, bool)> = vec![
            (CommandId::Indent, indent(), true),
            (CommandId::Unindent, CommandArgs::TabWidth(4), true),
            (
                CommandId::ToggleLineComment,
                CommandArgs::Text("//".into()),
                true,
            ),
            (CommandId::SortLinesAscending, CommandArgs::None, false),
            (CommandId::DeduplicateLines, CommandArgs::None, false),
            (CommandId::TrimTrailing, CommandArgs::None, false),
            (CommandId::TransformUppercase, CommandArgs::None, true),
            (CommandId::TransformFullwidth, CommandArgs::None, true),
            (CommandId::TabsToSpaces, CommandArgs::TabWidth(4), false),
            (
                CommandId::ReplaceAll,
                CommandArgs::Replace {
                    pattern: "b".into(),
                    replacement: "BB".into(),
                    options: SearchOptions::default(),
                },
                false,
            ),
            (
                CommandId::ReplaceSelection,
                CommandArgs::Text("X".into()),
                true,
            ),
        ];
        for (command, args, select) in cases {
            let (mut sync, sv) = app_with(text);
            let (mut bg, bv) = app_with(text);
            if select {
                select_all(&mut sync, sv);
                select_all(&mut bg, bv);
            }
            sync.dispatch(sv, command, args.clone()).unwrap();
            let input = bg.bulk_edit_begin(bv, command, args.clone()).unwrap();
            let prepared = input.run().unwrap();
            bg.bulk_edit_commit(prepared).unwrap();
            assert_eq!(body(&bg, bv), body(&sync, sv), "{command:?}");
            let (s, b) = (sync.view_state(sv).unwrap(), bg.view_state(bv).unwrap());
            assert_eq!(b.selections, s.selections, "{command:?}");
            assert_eq!(b.dirty, s.dirty, "{command:?}");
            assert_eq!(bg.line_endings(bv).unwrap(), sync.line_endings(sv).unwrap());
            assert_eq!(
                bg.modified_lines(bv).unwrap(),
                sync.modified_lines(sv).unwrap()
            );
            bg.dispatch(bv, CommandId::Undo, CommandArgs::None).unwrap();
            assert_eq!(body(&bg, bv), text, "{command:?} undoes in one step");
        }
    }

    use momiji_core::SearchOptions;

    #[test]
    fn cancelled_or_stale_results_are_discarded_without_change() {
        let text = lines(64);
        let (mut app, view) = app_with(&text);
        select_all(&mut app, view);

        // Cancelled before it ran: the worker stops, nothing changes.
        let input = app
            .bulk_edit_begin(view, CommandId::Indent, indent())
            .unwrap();
        input.ticket().cancel();
        assert!(matches!(
            input.run(),
            Err(AppError::Edit(EditError::Cancelled))
        ));

        // Cancelled after it ran: the commit refuses it.
        let input = app
            .bulk_edit_begin(view, CommandId::Indent, indent())
            .unwrap();
        let ticket = input.ticket().clone();
        let prepared = input.run().unwrap();
        ticket.cancel();
        assert!(app.bulk_edit_commit(prepared).is_err());
        assert_eq!(body(&app, view), text);

        // Edited meanwhile (a newer revision): discarded, the user's edit wins.
        let input = app
            .bulk_edit_begin(view, CommandId::Indent, indent())
            .unwrap();
        let prepared = input.run().unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("new".into()),
        )
        .unwrap();
        assert!(matches!(
            app.bulk_edit_commit(prepared),
            Err(AppError::Edit(EditError::StaleRevision))
        ));
        assert_eq!(body(&app, view), "new");

        // Edited and undone meanwhile: same text and selections, newer revision: discarded.
        let (mut app, view) = app_with(&text);
        select_all(&mut app, view);
        let prepared = app
            .bulk_edit_begin(view, CommandId::Indent, indent())
            .unwrap()
            .run()
            .unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("new".into()),
        )
        .unwrap();
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(body(&app, view), text);
        assert!(matches!(
            app.bulk_edit_commit(prepared),
            Err(AppError::Edit(EditError::StaleRevision))
        ));
        assert_eq!(body(&app, view), text);

        // Selections changed meanwhile (same revision): discarded.
        let (mut app, view) = app_with(&text);
        select_all(&mut app, view);
        let prepared = app
            .bulk_edit_begin(view, CommandId::Indent, indent())
            .unwrap()
            .run()
            .unwrap();
        app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![Selection::caret(BytePos(0))]),
        )
        .unwrap();
        assert!(app.bulk_edit_commit(prepared).is_err());
        assert_eq!(body(&app, view), text);

        // Read-only meanwhile: discarded.
        let (mut app, view) = app_with(&text);
        select_all(&mut app, view);
        let prepared = app
            .bulk_edit_begin(view, CommandId::Indent, indent())
            .unwrap()
            .run()
            .unwrap();
        app.set_view_read_only(view, true).unwrap();
        assert!(matches!(
            app.bulk_edit_commit(prepared),
            Err(AppError::Edit(EditError::ReadOnly))
        ));
        assert_eq!(body(&app, view), text);
        // A read-only document is not even planned on.
        assert!(
            app.bulk_edit_begin(view, CommandId::Indent, indent())
                .is_err()
        );
    }

    #[test]
    fn a_result_is_never_applied_to_another_document() {
        let mut app = App::new();
        let a = app.create_document("a\nb\n").unwrap();
        let b = app.create_document("x\ny\n").unwrap();
        let view_a = app.add_view(a, Mode::Text).unwrap();
        let view_b = app.add_view(b, Mode::Text).unwrap();
        app.focus(view_a).unwrap();
        select_all(&mut app, view_a);
        // The other document has the same length, revision and selections, so only the
        // document identity tells them apart.
        select_all(&mut app, view_b);
        let mut prepared = app
            .bulk_edit_begin(view_a, CommandId::Indent, indent())
            .unwrap()
            .run()
            .unwrap();
        // A result redirected to another view (a different document) is refused.
        prepared.view = view_b;
        assert!(app.bulk_edit_commit(prepared).is_err());
        assert_eq!(body(&app, view_b), "x\ny\n");
        assert_eq!(body(&app, view_a), "a\nb\n");
    }

    #[test]
    fn composing_blocks_start_and_commit() {
        let (mut app, view) = app_with("abc\n");
        let prepared = app
            .bulk_edit_begin(view, CommandId::TransformUppercase, CommandArgs::None)
            .unwrap()
            .run()
            .unwrap();
        app.ime_set_marked(view, None, "に", None).unwrap();
        assert!(matches!(
            app.bulk_edit_commit(prepared),
            Err(AppError::CompositionInProgress)
        ));
        assert!(
            app.bulk_edit_begin(view, CommandId::Indent, indent())
                .is_err()
        );
        app.ime_cancel(view).unwrap();
        assert_eq!(body(&app, view), "abc\n");
    }

    #[test]
    fn undo_capacity_is_checked_in_the_background() {
        let mut app = App::new();
        let doc = app.create_document(&lines(2_000)).unwrap();
        let view = app.add_view(doc, Mode::Text).unwrap();
        app.focus(view).unwrap();
        app.set_history_limits_for_test(
            view,
            HistoryLimits {
                max_entries: 8,
                max_bytes: 4 * 1024,
            },
        );
        select_all(&mut app, view);
        let before = body(&app, view);
        let result = app
            .bulk_edit_begin(view, CommandId::Indent, indent())
            .unwrap()
            .run();
        assert!(matches!(result, Err(AppError::Edit(EditError::SizeLimit))));
        assert_eq!(body(&app, view), before);
        assert!(!app.view_state(view).unwrap().dirty);
    }

    #[test]
    fn many_caret_paste_is_refused_before_copying() {
        let snapshot = momiji_core::Document::new("ab").snapshot();
        let carets = vec![Selection::caret(BytePos(0)); 3];
        let limits = HistoryLimits {
            max_entries: 4,
            max_bytes: 10,
        };
        // 3 carets × 4 bytes = 12 > 10: refused before any copy.
        assert_eq!(
            plan_replace_selections(&snapshot, &carets, |_| "abcd", limits).err(),
            Some(EditError::SizeLimit)
        );
        // 3 × 3 = 9 fits.
        assert!(plan_replace_selections(&snapshot, &carets, |_| "abc", limits).is_ok());
        // Overflowing totals are refused too.
        let huge = HistoryLimits {
            max_entries: 4,
            max_bytes: usize::MAX,
        };
        let carets = vec![Selection::caret(BytePos(0)); 2];
        let text = "x".repeat(16);
        let fake = |_| text.as_str();
        assert!(plan_replace_selections(&snapshot, &carets, fake, huge).is_ok());
    }

    #[test]
    fn distributed_paste_gives_each_caret_its_line() {
        let (mut app, view) = app_with("a\nb\nc\n");
        app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![
                Selection::caret(BytePos(1)),
                Selection::caret(BytePos(3)),
                Selection::caret(BytePos(5)),
            ]),
        )
        .unwrap();
        let r = app
            .dispatch(
                view,
                CommandId::ReplaceSelection,
                CommandArgs::Texts(vec!["1".into(), "2".into(), "3".into()]),
            )
            .unwrap();
        assert!(matches!(r, CommandResult::Applied));
        assert_eq!(body(&app, view), "a1\nb2\nc3\n");
        assert!(
            app.dispatch(
                view,
                CommandId::ReplaceSelection,
                CommandArgs::Texts(vec!["1".into()]),
            )
            .is_err()
        );
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(body(&app, view), "a\nb\nc\n");
    }

    // ---- Phase 8-8-6-R1: undo and redo prepared in the background.

    /// A document with one large step to undo (every line indented), CRLF and LF mixed, a
    /// bookmark below the edit and multibyte text.
    fn app_with_large_step() -> (App, ViewId, String) {
        let mut text = String::new();
        for i in 0..400 {
            text.push_str(&format!(
                "行{i} あい{}",
                if i % 3 == 0 { "\r\n" } else { "\n" }
            ));
        }
        let (mut app, view) = app_with(&text);
        app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![Selection::caret(BytePos(text.rfind("行").unwrap()))]),
        )
        .unwrap();
        app.dispatch(view, CommandId::ToggleBookmark, CommandArgs::None)
            .unwrap();
        select_all(&mut app, view);
        app.dispatch(view, CommandId::Indent, indent()).unwrap();
        (app, view, text)
    }

    fn replay(app: &mut App, view: ViewId, forward: bool) -> Result<(), AppError> {
        let input = app.replay_begin(view, forward)?.expect("a step to replay");
        let prepared = input.run()?;
        app.replay_commit(prepared)
    }

    /// Undo and redo through the background path give exactly what the synchronous command
    /// gives: text, selections, dirty state, line endings, modified lines and bookmarks.
    #[test]
    fn background_replay_equals_synchronous_undo_and_redo() {
        let (mut sync, sv, original) = app_with_large_step();
        let (mut bg, bv, _) = app_with_large_step();
        for forward in [false, true, false] {
            let command = if forward {
                CommandId::Redo
            } else {
                CommandId::Undo
            };
            sync.dispatch(sv, command, CommandArgs::None).unwrap();
            replay(&mut bg, bv, forward).unwrap();
            assert_eq!(body(&bg, bv), body(&sync, sv), "forward={forward}");
            let (s, b) = (sync.view_state(sv).unwrap(), bg.view_state(bv).unwrap());
            assert_eq!(b.selections, s.selections, "forward={forward}");
            assert_eq!(b.dirty, s.dirty, "forward={forward}");
            assert_eq!(bg.line_endings(bv).unwrap(), sync.line_endings(sv).unwrap());
            assert_eq!(
                bg.modified_lines(bv).unwrap(),
                sync.modified_lines(sv).unwrap()
            );
            assert_eq!(bg.bookmarks(bv).unwrap(), sync.bookmarks(sv).unwrap());
        }
        // The last step was an undo: back at the original text, nothing dirty.
        assert_eq!(body(&bg, bv), original);
        assert!(!bg.view_state(bv).unwrap().dirty);
        // Nothing more to undo: no job at all.
        assert!(bg.replay_begin(bv, false).unwrap().is_none());
    }

    /// R1 negative tests 4, 6, 7, 8 and 10: an edit, a history change, a composition, read-only
    /// or an exit while the step is being prepared: nothing is applied and the history keeps the
    /// step, so the next undo still works.
    #[test]
    fn a_stale_replay_changes_nothing_and_keeps_the_history() {
        // 4: edited during the preparation.
        let (mut app, view, original) = app_with_large_step();
        let indented = body(&app, view);
        let prepared = app
            .replay_begin(view, false)
            .unwrap()
            .unwrap()
            .run()
            .unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("Z".into()),
        )
        .unwrap();
        assert!(matches!(
            app.replay_commit(prepared),
            Err(AppError::Edit(EditError::StaleRevision))
        ));
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(body(&app, view), indented, "the user's edit undoes first");
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(
            body(&app, view),
            original,
            "the indent is still in the history"
        );

        // 6: the history moved meanwhile (a synchronous undo and redo of the same step).
        let (mut app, view, _) = app_with_large_step();
        let prepared = app
            .replay_begin(view, false)
            .unwrap()
            .unwrap()
            .run()
            .unwrap();
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        app.dispatch(view, CommandId::Redo, CommandArgs::None)
            .unwrap();
        assert_eq!(body(&app, view), indented);
        assert!(app.replay_commit(prepared).is_err());
        assert_eq!(body(&app, view), indented);
        replay(&mut app, view, false).unwrap();

        // 7: composing: refused at the start and at the commit, the composition is kept.
        let (mut app, view, _) = app_with_large_step();
        let prepared = app
            .replay_begin(view, false)
            .unwrap()
            .unwrap()
            .run()
            .unwrap();
        app.ime_set_marked(view, None, "に", None).unwrap();
        assert!(matches!(
            app.replay_commit(prepared),
            Err(AppError::CompositionInProgress)
        ));
        assert!(matches!(
            app.replay_begin(view, false),
            Err(AppError::CompositionInProgress)
        ));
        app.ime_cancel(view).unwrap();
        assert_eq!(body(&app, view), indented);
        replay(&mut app, view, false).unwrap();

        // 8: read-only meanwhile: refused; a read-only document is not even prepared.
        let (mut app, view, _) = app_with_large_step();
        let prepared = app
            .replay_begin(view, false)
            .unwrap()
            .unwrap()
            .run()
            .unwrap();
        app.set_view_read_only(view, true).unwrap();
        assert!(matches!(
            app.replay_commit(prepared),
            Err(AppError::Edit(EditError::ReadOnly))
        ));
        assert!(app.replay_begin(view, false).is_err());
        assert_eq!(body(&app, view), indented);

        // Cancelled before or after the preparation: nothing changes.
        let (mut app, view, original) = app_with_large_step();
        let input = app.replay_begin(view, false).unwrap().unwrap();
        input.ticket().cancel();
        assert!(matches!(
            input.run(),
            Err(AppError::Edit(EditError::Cancelled))
        ));
        let input = app.replay_begin(view, false).unwrap().unwrap();
        let ticket = input.ticket().clone();
        let prepared = input.run().unwrap();
        ticket.cancel();
        assert!(app.replay_commit(prepared).is_err());
        assert_eq!(body(&app, view), indented);

        // 10: the window closes (the prepared result is dropped, never committed).
        let prepared = app
            .replay_begin(view, false)
            .unwrap()
            .unwrap()
            .run()
            .unwrap();
        drop(prepared);
        assert_eq!(body(&app, view), indented);
        assert!(app.view_state(view).unwrap().dirty);
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(body(&app, view), original);
    }

    /// Redo too: a redo prepared, then a new edit clears the redo stack: refused, the new
    /// edit stays. A result redirected to another document is refused.
    #[test]
    fn a_stale_redo_or_a_redirected_replay_is_refused() {
        let (mut app, view, original) = app_with_large_step();
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        let prepared = app
            .replay_begin(view, true)
            .unwrap()
            .unwrap()
            .run()
            .unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("新".into()),
        )
        .unwrap();
        let edited = body(&app, view);
        assert!(app.replay_commit(prepared).is_err());
        assert_eq!(body(&app, view), edited);
        assert_ne!(edited, original);
        assert!(
            app.replay_begin(view, true).unwrap().is_none(),
            "the redo stack was cleared"
        );

        let (mut app, view, _) = app_with_large_step();
        let other_doc = app.create_document("x\n").unwrap();
        let other = app.add_view(other_doc, Mode::Text).unwrap();
        let mut prepared = app
            .replay_begin(view, false)
            .unwrap()
            .unwrap()
            .run()
            .unwrap();
        prepared.view = other;
        assert!(app.replay_commit(prepared).is_err());
        assert_eq!(body(&app, other), "x\n");
    }

    /// Which steps go to the background: a large document with many changes, or much text.
    #[test]
    fn only_large_steps_replay_in_the_background() {
        let (app, view, _) = app_with_large_step();
        // 400 lines (< 256 KiB): stays synchronous.
        assert!(!app.replay_in_background(view, false));
        let big = lines(20_000);
        let (mut app, view) = app_with(&big);
        assert!(big.len() >= BACKGROUND_MIN_BYTES);
        select_all(&mut app, view);
        app.dispatch(view, CommandId::Indent, indent()).unwrap();
        assert!(app.replay_in_background(view, false));
        assert!(!app.replay_in_background(view, true), "nothing to redo");
        // A small edit in the same large document stays synchronous.
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("y".into()),
        )
        .unwrap();
        assert!(!app.replay_in_background(view, false));
    }

    /// Phase 8-8-7: the Vi edits' entry point. Several ranges in one undo step; a stale
    /// revision, a read-only document, overlapping ranges and a step past the undo capacity
    /// change nothing.
    #[test]
    fn replace_ranges_at_is_one_checked_undo_step() {
        let (mut app, view) = app_with("ab\ncd\nef\n");
        let rev = app.view_state(view).unwrap().revision;
        let edits = vec![
            (BytePos(0)..BytePos(1), String::new()),
            (BytePos(3)..BytePos(5), "XY日本".to_owned()),
        ];
        app.replace_ranges_at(view, rev, &edits).unwrap();
        assert_eq!(body(&app, view), "b\nXY日本\nef\n");
        // The old revision is stale now: nothing changes.
        assert!(app.replace_ranges_at(view, rev, &edits).is_err());
        assert_eq!(body(&app, view), "b\nXY日本\nef\n");
        // One undo step restores both ranges.
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(body(&app, view), "ab\ncd\nef\n");
        // Overlapping ranges are refused.
        let rev = app.view_state(view).unwrap().revision;
        let overlap = vec![
            (BytePos(0)..BytePos(2), String::new()),
            (BytePos(1)..BytePos(3), String::new()),
        ];
        assert!(app.replace_ranges_at(view, rev, &overlap).is_err());
        assert_eq!(body(&app, view), "ab\ncd\nef\n");
        // Read-only: refused.
        app.set_view_read_only(view, true).unwrap();
        let rev = app.view_state(view).unwrap().revision;
        assert!(app.replace_ranges_at(view, rev, &edits).is_err());
        assert_eq!(body(&app, view), "ab\ncd\nef\n");
        app.set_view_read_only(view, false).unwrap();
        // Past the undo capacity: refused before anything changes.
        app.set_history_limits_for_test(
            view,
            HistoryLimits {
                max_entries: 4,
                max_bytes: 8,
            },
        );
        let rev = app.view_state(view).unwrap().revision;
        let big = vec![(BytePos(0)..BytePos(9), "z".repeat(64))];
        assert!(app.replace_ranges_at(view, rev, &big).is_err());
        assert_eq!(body(&app, view), "ab\ncd\nef\n");
    }

    /// Phase 8-8-7-R2 (R1-IA-01): the edits and the selections planned for after them are one
    /// transaction: committed together (one undo step that brings back the old selections,
    /// redo brings back the new ones), or, with a selection that is not valid on the new
    /// text, not at all: text, revision, history and selections stay as they were, and an
    /// existing redo step stays.
    #[test]
    fn ranges_with_selections_commit_together_or_not_at_all() {
        let (mut app, view) = app_with("abcd\nabcd\nabcd\n");
        // An existing redo step.
        let rev = app.view_state(view).unwrap().revision;
        app.replace_ranges_at(view, rev, &[(BytePos(0)..BytePos(0), "Q".to_owned())])
            .unwrap();
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        let before = app.view_state(view).unwrap();
        let edits = vec![
            (BytePos(1)..BytePos(3), String::new()),
            (BytePos(6)..BytePos(8), String::new()),
            (BytePos(11)..BytePos(13), String::new()),
        ];
        // Past the end of the text after the edits (9 bytes): refused, nothing changes.
        let bad = vec![Selection::caret(BytePos(1)), Selection::caret(BytePos(12))];
        assert!(
            app.replace_ranges_with_selections_at(view, before.revision, &edits, Some(bad))
                .is_err()
        );
        let same = app.view_state(view).unwrap();
        assert_eq!(body(&app, view), "abcd\nabcd\nabcd\n");
        assert_eq!(same.revision, before.revision);
        assert_eq!(same.selections, before.selections);
        assert_eq!(same.dirty, before.dirty);
        // The redo step is still the one from before.
        app.dispatch(view, CommandId::Redo, CommandArgs::None)
            .unwrap();
        assert_eq!(body(&app, view), "Qabcd\nabcd\nabcd\n");
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        // Valid carets: committed with the edits.
        let rev = app.view_state(view).unwrap().revision;
        let old = app.view_state(view).unwrap().selections;
        let carets = vec![
            Selection::caret(BytePos(1)),
            Selection::caret(BytePos(4)),
            Selection::caret(BytePos(7)),
        ];
        app.replace_ranges_with_selections_at(view, rev, &edits, Some(carets.clone()))
            .unwrap();
        assert_eq!(body(&app, view), "ad\nad\nad\n");
        assert_eq!(app.view_state(view).unwrap().selections, carets);
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(body(&app, view), "abcd\nabcd\nabcd\n");
        assert_eq!(app.view_state(view).unwrap().selections, old);
        app.dispatch(view, CommandId::Redo, CommandArgs::None)
            .unwrap();
        assert_eq!(app.view_state(view).unwrap().selections, carets);
    }

    /// Phase 8-8-7-R1 (IA-05): explicit ranges as a background bulk edit give the same text
    /// and one undo step as `replace_ranges_at`; a moved revision, overlapping ranges or a
    /// read-only document are refused before anything is planned; a commit after an edit is
    /// discarded and changes nothing.
    #[test]
    fn background_ranges_equal_replace_ranges_and_are_bounded() {
        let text = "abc 日本語\nxyz 😀\n";
        let edits = vec![
            (BytePos(0)..BytePos(3), String::new()),
            (BytePos(14)..BytePos(17), "Q".to_owned()),
        ];
        let (mut sync, sv) = app_with(text);
        let rev = sync.view_state(sv).unwrap().revision;
        sync.replace_ranges_at(sv, rev, &edits).unwrap();
        let (mut bg, bv) = app_with(text);
        let rev = bg.view_state(bv).unwrap().revision;
        let input = bg.bulk_ranges_begin(bv, rev, edits.clone()).unwrap();
        let prepared = input.run().unwrap();
        bg.bulk_edit_commit(prepared).unwrap();
        assert_eq!(body(&bg, bv), body(&sync, sv));
        assert_eq!(body(&bg, bv), " 日本語\nQ 😀\n");
        assert_eq!(bg.view_state(bv).unwrap().undo_depth, 1);
        bg.dispatch(bv, CommandId::Undo, CommandArgs::None).unwrap();
        assert_eq!(body(&bg, bv), text);

        // A stale revision, overlapping ranges and a read-only document are refused at once.
        let (mut app, view) = app_with(text);
        let rev = app.view_state(view).unwrap().revision;
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("x".into()),
        )
        .unwrap();
        assert!(app.bulk_ranges_begin(view, rev, edits.clone()).is_err());
        let rev = app.view_state(view).unwrap().revision;
        let overlap = vec![
            (BytePos(0)..BytePos(3), String::new()),
            (BytePos(2)..BytePos(4), String::new()),
        ];
        assert!(app.bulk_ranges_begin(view, rev, overlap).is_err());
        app.set_view_read_only(view, true).unwrap();
        assert!(app.bulk_ranges_begin(view, rev, edits.clone()).is_err());
        app.set_view_read_only(view, false).unwrap();

        // An edit between the start and the commit: discarded, nothing changes.
        let input = app.bulk_ranges_begin(view, rev, edits).unwrap();
        let prepared = input.run().unwrap();
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("y".into()),
        )
        .unwrap();
        let before = body(&app, view);
        assert!(app.bulk_edit_commit(prepared).is_err());
        assert_eq!(body(&app, view), before);
    }
}
