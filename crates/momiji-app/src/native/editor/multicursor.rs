// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-6: multiple cursors (Stage B), keyboard rectangles (Stage C), a composition with
//! several targets (Stage D) and background bulk edits (Stages E/F) in the native editor.
//!
//! The document's selections stay the single source of truth; this module only computes new
//! selections (`momiji_core::multicursor`) and routes edits through the common edit path.

use std::ops::Range;
use std::time::Instant;

use gpui::Context;
use momiji_core::{
    BytePos, Column, EditError, LineIndex, Rectangle, Revision, SearchQuery, Selection,
    multicursor as mc,
};

use super::Editor;
use crate::bulk_edit::{BulkEditPrepared, BulkEditTicket, ReplayPrepared};
use crate::bulk_gate::{BulkGate, BulkKind};
use crate::{AppError, CommandArgs, CommandId, CommandResult};

#[derive(Default)]
pub(crate) struct MultiState {
    occurrences: Option<Occurrences>,
    keyboard_rect: Option<KeyboardRect>,
    /// The display column kept by consecutive add-cursor-above/below commands: valid while
    /// the document and the selections are what the last such command left.
    vertical_column: Option<(Revision, Vec<Selection>, Column)>,
    /// A rectangle whose rows are being composed into (committed as a rectangle).
    ime_rectangle: Option<(Revision, Rectangle)>,
    pub(crate) bulk: Option<BulkJob>,
    bulk_outcome: Option<BulkOutcome>,
    /// The timings of the last bulk edit that reached the commit step (measurement only).
    pub(crate) last_bulk_stats: Option<BulkStats>,
    /// A position to bring into view once instead of the primary caret (a newly added
    /// occurrence or caret).
    pub(super) reveal_at: Option<BytePos>,
}

struct Occurrences {
    revision: Revision,
    needle: mc::Needle,
    /// Occurrences added by the commands, most recent last.
    added: Vec<Range<BytePos>>,
}

struct KeyboardRect {
    revision: Revision,
    anchor: (LineIndex, Column),
    head: (LineIndex, Column),
}

pub(crate) struct BulkJob {
    pub(crate) ticket: BulkEditTicket,
    pub(crate) started: Instant,
    /// A bulk command, or a large undo or redo (Phase 8-8-6-R1).
    pub(crate) kind: BulkKind,
}

/// What a background job of the editor sends back to the GUI thread.
enum JobResult {
    Edit(Result<BulkEditPrepared, AppError>),
    Replay(Result<ReplayPrepared, AppError>),
}

/// The timings of one background bulk edit, for the performance harness.
#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(not(feature = "gui-test"), allow(dead_code))]
pub(crate) struct BulkStats {
    /// From the start of the command until the result came back to the GUI thread.
    pub(crate) prepare_micros: u128,
    /// The commit on the GUI thread (the checks and the swap of the prepared state).
    pub(crate) commit_micros: u128,
}

/// How a background bulk edit ended (the shell turns it into a notice).
#[derive(Debug)]
pub(crate) enum BulkOutcome {
    Applied {
        kind: BulkKind,
        count: Option<usize>,
        changed: bool,
        millis: u128,
    },
    Cancelled(BulkKind),
    /// The result was discarded because the target changed meanwhile.
    Discarded(BulkKind, DiscardReason),
    Failed(BulkKind, AppError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscardReason {
    TabSwitched,
    Edited,
    ReadOnly,
    Composing,
}

/// The direction of a keyboard rectangle extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RectDirection {
    Up,
    Down,
    Left,
    Right,
}

impl Editor {
    fn revision(&self) -> Result<Revision, AppError> {
        Ok(self.app.view_state(self.view)?.revision)
    }

    fn selections_now(&self) -> Result<Vec<Selection>, AppError> {
        Ok(self.app.view_state(self.view)?.selections)
    }

    /// Commits a composition (to every target) before a selection command runs.
    fn settle_before_selection_command(&mut self) -> Result<(), AppError> {
        if self.composing() {
            self.unmark_composition()?;
        }
        Ok(())
    }

    fn finish_selection_command(
        &mut self,
        result: Result<(), AppError>,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        self.reveal = result.is_ok();
        cx.notify();
        result
    }

    // ---------------------------------------------------------------- Stage B

    /// Adds a caret one line above / below at the same display column.
    pub(crate) fn add_cursor_vertical(
        &mut self,
        below: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        let result = (|| {
            self.settle_before_selection_command()?;
            let snapshot = self.app.snapshot(self.view)?;
            let selections = self.selections_now()?;
            let kept = self
                .multi
                .vertical_column
                .take()
                .filter(|(revision, last, _)| {
                    *revision == snapshot.revision() && *last == selections
                })
                .map(|(_, _, column)| column);
            let (next, column) = mc::add_caret_vertical_at(
                &snapshot,
                &selections,
                below,
                self.style.tab_width,
                kept,
            )?;
            if let Some(added) = next.get(selections.len()) {
                self.multi.reveal_at = Some(added.head);
            }
            self.rectangle = None;
            self.select(next)?;
            self.multi.vertical_column = Some((self.revision()?, self.selections_now()?, column));
            Ok(())
        })();
        self.finish_selection_command(result, cx)
    }

    /// Adds the next / previous occurrence of the primary word or selected text.
    pub(crate) fn add_occurrence(
        &mut self,
        forward: bool,
        cx: &mut Context<Self>,
    ) -> Result<Option<mc::Occurrence>, AppError> {
        self.add_occurrence_from(forward, None, cx)
    }

    fn add_occurrence_from(
        &mut self,
        forward: bool,
        from_override: Option<Range<BytePos>>,
        cx: &mut Context<Self>,
    ) -> Result<Option<mc::Occurrence>, AppError> {
        let result = (|| {
            self.settle_before_selection_command()?;
            let snapshot = self.app.snapshot(self.view)?;
            let revision = snapshot.revision();
            let selections = self.selections_now()?;
            // A caret only: the first step selects its word (as other editors do).
            if selections.iter().all(|s| s.range().is_empty()) {
                let Some((needle, Some(word))) = mc::occurrence_needle(&snapshot, &selections)?
                else {
                    return Ok(Some(mc::Occurrence::Nothing));
                };
                let mut next = selections.clone();
                next[0] = Selection {
                    anchor: word.start,
                    head: word.end,
                };
                self.rectangle = None;
                self.select(next)?;
                self.multi.occurrences = Some(Occurrences {
                    revision,
                    needle,
                    added: vec![word.clone()],
                });
                return Ok(Some(mc::Occurrence::Added {
                    selections: self.selections_now()?,
                    added: word,
                }));
            }
            let state = match self.multi.occurrences.take() {
                Some(state) if state.revision == revision => state,
                _ => {
                    let Some((needle, _)) = mc::occurrence_needle(&snapshot, &selections)? else {
                        return Ok(Some(mc::Occurrence::Nothing));
                    };
                    let primary = selections
                        .iter()
                        .find(|s| !s.range().is_empty())
                        .map(|s| s.range())
                        .unwrap_or(BytePos(0)..BytePos(0));
                    Occurrences {
                        revision,
                        needle,
                        added: vec![primary],
                    }
                }
            };
            let from = from_override
                .or_else(|| state.added.last().cloned())
                .unwrap_or(BytePos(0)..BytePos(0));
            let outcome = mc::add_occurrence(&snapshot, &selections, &state.needle, from, forward)?;
            let mut state = state;
            if let mc::Occurrence::Added { selections, added } = &outcome {
                self.rectangle = None;
                self.multi.reveal_at = Some(added.start);
                self.select(selections.clone())?;
                state.added.push(added.clone());
            }
            self.multi.occurrences = Some(state);
            Ok(Some(outcome))
        })();
        self.reveal = result.is_ok();
        cx.notify();
        result
    }

    /// Removes the last added occurrence and adds the next one instead.
    pub(crate) fn skip_occurrence(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Option<mc::Occurrence>, AppError> {
        self.settle_before_selection_command()?;
        let revision = self.revision()?;
        let last = self
            .multi
            .occurrences
            .as_mut()
            .filter(|s| s.revision == revision && s.added.len() > 1)
            .and_then(|s| s.added.pop());
        let Some(last) = last else {
            return self.add_occurrence(true, cx);
        };
        let mut selections = self.selections_now()?;
        selections.retain(|s| s.range() != last);
        self.select(selections)?;
        // The search continues after the skipped one, which is no longer selected.
        self.add_occurrence_from(true, Some(last), cx)
    }

    /// Removes the most recently added occurrence or caret.
    pub(crate) fn undo_last_cursor(&mut self, cx: &mut Context<Self>) -> Result<(), AppError> {
        let result = (|| {
            self.settle_before_selection_command()?;
            let revision = self.revision()?;
            let mut selections = self.selections_now()?;
            if selections.len() < 2 {
                return Ok(());
            }
            let last = self
                .multi
                .occurrences
                .as_mut()
                .filter(|s| s.revision == revision && s.added.len() > 1)
                .and_then(|s| s.added.pop());
            match last {
                Some(range) => selections.retain(|s| s.range() != range),
                // Carets added otherwise: the document keeps them sorted, so remove the last.
                None => {
                    selections.pop();
                }
            }
            self.rectangle = None;
            self.select(selections)
        })();
        self.finish_selection_command(result, cx)
    }

    /// Selects every occurrence (bounded by `MAX_SELECTIONS`).
    pub(crate) fn select_all_occurrences(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<usize, AppError> {
        let result = (|| {
            self.settle_before_selection_command()?;
            let snapshot = self.app.snapshot(self.view)?;
            let selections = self.selections_now()?;
            let Some(next) = mc::select_all_occurrences(&snapshot, &selections)? else {
                return Ok(0);
            };
            let count = next.len();
            self.rectangle = None;
            self.multi.occurrences = None;
            self.select(next)?;
            Ok(count)
        })();
        self.reveal = result.is_ok();
        cx.notify();
        result
    }

    /// Selects the matches of `query` inside the current (non-empty) selections.
    pub(crate) fn select_matches_in_selection(
        &mut self,
        query: &SearchQuery,
        cx: &mut Context<Self>,
    ) -> Result<usize, AppError> {
        let result = (|| {
            self.settle_before_selection_command()?;
            let snapshot = self.app.snapshot(self.view)?;
            let scopes: Vec<_> = self
                .selections_now()?
                .into_iter()
                .map(|s| s.range())
                .filter(|r| !r.is_empty())
                .collect();
            if scopes.is_empty() {
                return Err(EditError::InvalidRange.into());
            }
            let mut found = Vec::new();
            for scope in scopes {
                let scan = query.find_all_with_control(
                    &snapshot,
                    Some(scope),
                    mc::MAX_SELECTIONS + 1 - found.len().min(mc::MAX_SELECTIONS),
                    None,
                )?;
                if scan.truncated {
                    return Err(EditError::SizeLimit.into());
                }
                found.extend(
                    scan.matches
                        .into_iter()
                        .filter(|m| !m.range.is_empty())
                        .map(|m| Selection {
                            anchor: m.range.start,
                            head: m.range.end,
                        }),
                );
                if found.len() > mc::MAX_SELECTIONS {
                    return Err(EditError::SizeLimit.into());
                }
            }
            if found.is_empty() {
                return Ok(0);
            }
            let count = found.len();
            self.rectangle = None;
            self.multi.occurrences = None;
            self.select(found)?;
            Ok(count)
        })();
        self.reveal = result.is_ok();
        cx.notify();
        result
    }

    /// A caret at the end of every selected line.
    pub(crate) fn cursors_at_line_ends(&mut self, cx: &mut Context<Self>) -> Result<(), AppError> {
        let result = (|| {
            self.settle_before_selection_command()?;
            let snapshot = self.app.snapshot(self.view)?;
            let next = mc::carets_at_line_ends(&snapshot, &self.selections_now()?)?;
            self.rectangle = None;
            self.multi.occurrences = None;
            self.select(next)
        })();
        self.finish_selection_command(result, cx)
    }

    /// Back to the primary caret only (also clears a rectangle). Whether anything changed.
    pub(crate) fn single_cursor(&mut self, cx: &mut Context<Self>) -> Result<bool, AppError> {
        let selections = self.selections_now()?;
        if selections.len() < 2 && self.rectangle.is_none() {
            return Ok(false);
        }
        self.settle_before_selection_command()?;
        let primary = selections.first().copied().unwrap_or_default();
        self.rectangle = None;
        self.multi.occurrences = None;
        self.multi.keyboard_rect = None;
        self.select(vec![Selection::caret(primary.head)])?;
        self.reveal = true;
        cx.notify();
        Ok(true)
    }

    /// Whether there are several carets / selections or a rectangle (Esc returns to one).
    pub(crate) fn has_multiple_cursors(&self) -> bool {
        self.rectangle.is_some()
            || self
                .app
                .view_state(self.view)
                .is_ok_and(|s| s.selections.len() > 1)
    }

    /// Phase 8-8-6: a ⌘-click on an existing caret / selection removes it (when another
    /// remains); `None` when nothing is there.
    pub(super) fn remove_cursor_at(&mut self, position: BytePos) -> Option<Result<(), AppError>> {
        let selections = self.selections_now().ok()?;
        let next = mc::remove_selection_at(&selections, position)?;
        self.multi.occurrences = None;
        Some(self.select(next))
    }

    // ---------------------------------------------------------------- Stage C

    /// Starts or resizes a rectangle from the keyboard by one row / column.
    pub(crate) fn rect_extend(
        &mut self,
        direction: RectDirection,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        let result = (|| {
            self.settle_before_selection_command()?;
            let snapshot = self.app.snapshot(self.view)?;
            let revision = snapshot.revision();
            let tab_width = self.style.tab_width;
            let mut state = match self.multi.keyboard_rect.take() {
                Some(state) if state.revision == revision && self.rectangle.is_some() => state,
                _ => {
                    let head = self
                        .selections_now()?
                        .first()
                        .map(|s| s.head)
                        .unwrap_or_default();
                    let line = snapshot.byte_to_line(head)?;
                    let column = snapshot.logical_column(head, tab_width)?;
                    KeyboardRect {
                        revision,
                        anchor: (line, column),
                        head: (line, column),
                    }
                }
            };
            let (line, column) = state.head;
            state.head = match direction {
                RectDirection::Up => (LineIndex(line.0.saturating_sub(1)), column),
                RectDirection::Down => (
                    LineIndex((line.0 + 1).min(snapshot.line_count().saturating_sub(1))),
                    column,
                ),
                RectDirection::Left => (line, Column(column.0.saturating_sub(1))),
                RectDirection::Right => (line, Column((column.0 + 1).min(65_536))),
            };
            let (a, h) = (state.anchor, state.head);
            let rectangle = Rectangle {
                rows: a.0.min(h.0)..LineIndex(a.0.max(h.0).0 + 1),
                columns: a.1.min(h.1)..a.1.max(h.1),
            };
            let rows = (rectangle.rows.start.0..rectangle.rows.end.0)
                .map(|row| {
                    let span = rectangle.row_byte_range(&snapshot, LineIndex(row), tab_width)?;
                    Ok(Selection {
                        anchor: span.start,
                        head: span.end,
                    })
                })
                .collect::<Result<Vec<_>, AppError>>()?;
            if rows.len() > mc::MAX_SELECTIONS {
                return Err(EditError::SizeLimit.into());
            }
            self.select(rows)?;
            self.rectangle = Some(rectangle);
            self.multi.occurrences = None;
            self.multi.keyboard_rect = Some(KeyboardRect {
                revision: self.revision()?,
                ..state
            });
            if let Ok(position) = mc::byte_at_column(&snapshot, h.0, h.1, tab_width) {
                self.multi.reveal_at = Some(position);
            }
            Ok(())
        })();
        self.finish_selection_command(result, cx)
    }

    /// Keeps the rectangle's rows as ordinary selections and leaves rectangle mode.
    pub(crate) fn rect_to_cursors(&mut self, cx: &mut Context<Self>) -> Result<bool, AppError> {
        if self.rectangle.is_none() {
            return Ok(false);
        }
        self.settle_before_selection_command()?;
        self.rectangle = None;
        self.multi.keyboard_rect = None;
        cx.notify();
        Ok(true)
    }

    /// Phase 8-8-6 (B-3/G-3): a paste. With as many lines as carets (two or more, no
    /// rectangle) each caret gets its line; a large paste, or one to many carets, is prepared
    /// in the background. Otherwise as before (`replace_inner`).
    pub(super) fn paste_text(
        &mut self,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        let selections = self.selections_now()?;
        let focus = self
            .app
            .snapshot(self.view)
            .ok()
            .and_then(|snapshot| self.effective_focus_range(&snapshot));
        let lines: Vec<&str> = text.lines().collect();
        let distribute = focus.is_none()
            && self.rectangle.is_none()
            && selections.len() > 1
            && lines.len() == selections.len();
        let args = if distribute {
            CommandArgs::Texts(lines.iter().map(|line| (*line).to_owned()).collect())
        } else {
            CommandArgs::Text(text.to_owned())
        };
        if self.wants_background(CommandId::ReplaceSelection, &args) {
            self.start_bulk_edit(CommandId::ReplaceSelection, args, cx)?;
            return Ok(());
        }
        if distribute {
            self.app
                .dispatch(self.view, CommandId::ReplaceSelection, args)
                .map(|_| ())
        } else {
            self.replace_inner(text)
        }
    }

    // ---------------------------------------------------------------- Stage D

    /// Called when a composition starts with several selections or a rectangle.
    pub(super) fn begin_multi_composition(&mut self, state: &crate::ViewState) {
        if self.composing() {
            return;
        }
        if let Some(rectangle) = self.rectangle.take() {
            self.multi.ime_rectangle = Some((state.revision, rectangle));
        }
    }

    /// A commit while a rectangle is being composed into: cancel the overlay and enter the
    /// text as a rectangle (virtual space included). `None` when not applicable.
    pub(super) fn commit_multi_composition(&mut self, text: &str) -> Option<Result<(), AppError>> {
        if !self.composing() {
            return None;
        }
        let (revision, rectangle) = self.multi.ime_rectangle.take()?;
        Some((|| {
            self.app.ime_cancel(self.view)?;
            if self.revision()? != revision {
                return Err(EditError::StaleRevision.into());
            }
            self.rectangle = Some(rectangle);
            if text.is_empty() {
                return Ok(());
            }
            self.replace_inner(text)
        })())
    }

    /// Commits the composition as it stands (a click, a scroll, a command). With a rectangle,
    /// as a rectangle; otherwise through `App::ime_unmark` (to every target).
    pub(super) fn unmark_composition(&mut self) -> Result<(), AppError> {
        if self.held_input.is_some() {
            let text = self.app.ime_marked_text(self.view)?;
            self.held_input.get_or_insert_default().push_str(&text);
            return self.app.ime_cancel(self.view);
        }
        if self.composing() && self.multi.ime_rectangle.is_some() {
            let text = self.app.ime_marked_text(self.view)?;
            return self.commit_multi_composition(&text).unwrap_or(Ok(()));
        }
        self.app.ime_unmark(self.view)
    }

    /// After a cancelled composition, the rectangle comes back (the document is unchanged).
    pub(super) fn settle_multi_composition(&mut self) {
        if self.composing() {
            return;
        }
        if let Some((revision, rectangle)) = self.multi.ime_rectangle.take()
            && self.revision().is_ok_and(|now| now == revision)
        {
            self.rectangle = Some(rectangle);
        }
    }

    /// The number of places the current composition will be committed to (status bar).
    pub(crate) fn composition_targets(&self) -> usize {
        if let Some((_, rectangle)) = &self.multi.ime_rectangle {
            return rectangle.rows.end.0 - rectangle.rows.start.0;
        }
        self.app.ime_target_count(self.view)
    }

    // ---------------------------------------------------------------- Stages E/F

    pub(crate) fn bulk_running(&self) -> bool {
        self.multi.bulk.is_some()
    }

    /// What the running background job is (Phase 8-8-6-R1).
    pub(crate) fn bulk_kind(&self) -> Option<BulkKind> {
        self.multi.bulk.as_ref().map(|job| job.kind)
    }

    pub(crate) fn bulk_cancel_requested(&self) -> bool {
        self.multi
            .bulk
            .as_ref()
            .is_some_and(|job| job.ticket.is_cancelled())
    }

    pub(crate) fn take_bulk_outcome(&mut self) -> Option<BulkOutcome> {
        self.multi.bulk_outcome.take()
    }

    /// Requests cancellation of the running bulk edit (it stops at its next check and its
    /// result is never applied). Whether one was running.
    pub(crate) fn cancel_bulk_edit(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(job) = &self.multi.bulk else {
            return false;
        };
        job.ticket.cancel();
        cx.notify();
        true
    }

    /// Whether `command` would run in the background (large document, many selections or a
    /// large text) here: not inside an outline focus range (those edits are clamped by the
    /// editor and stay synchronous).
    pub(super) fn wants_background(&self, command: CommandId, args: &CommandArgs) -> bool {
        let focus = self
            .app
            .snapshot(self.view)
            .ok()
            .and_then(|snapshot| self.effective_focus_range(&snapshot));
        focus.is_none()
            && self.rectangle.is_none()
            && self.app.bulk_edit_in_background(self.view, command, args)
    }

    /// Starts `command` as a background bulk edit: the target is fixed now, the plan and new
    /// text are prepared on a background thread, and the result is committed when it comes
    /// back only if the target is unchanged (`App::bulk_edit_commit`).
    pub(super) fn start_bulk_edit(
        &mut self,
        command: CommandId,
        args: CommandArgs,
        cx: &mut Context<Self>,
    ) -> Result<CommandResult, AppError> {
        if self.multi.bulk.is_some() {
            return Err(AppError::BulkEditBusy);
        }
        // Phase 8-8-6-R1: one large background edit at a time in the whole application; the
        // permit is held until the result has been committed or dropped.
        let permit = BulkGate::global()
            .try_acquire(BulkKind::Edit)
            .map_err(|_| AppError::BulkEditBusy)?;
        let input = self.app.bulk_edit_begin(self.view, command, args)?;
        let ticket = input.ticket().clone();
        let operation = ticket.operation();
        self.multi.bulk = Some(BulkJob {
            ticket,
            started: Instant::now(),
            kind: BulkKind::Edit,
        });
        let task = cx.background_executor().spawn(async move { input.run() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |editor, cx| {
                editor.finish_bulk_job(operation, JobResult::Edit(result), cx);
            });
            drop(permit);
        })
        .detach();
        cx.notify();
        Ok(CommandResult::Started)
    }

    /// Phase 8-8-7-R1 (IA-05): applies `edits` planned on `expected` as a background bulk edit
    /// (the same job, permit, cancellation and commit checks as a large command). The outcome
    /// comes back as a [`BulkOutcome`] of kind `Edit`.
    pub(crate) fn start_bulk_ranges(
        &mut self,
        expected: momiji_core::Revision,
        edits: Vec<(std::ops::Range<momiji_core::BytePos>, String)>,
        selections: Option<Vec<momiji_core::Selection>>,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        if self.multi.bulk.is_some() {
            return Err(AppError::BulkEditBusy);
        }
        if self.composing() {
            self.unmark_composition()?;
        }
        let permit = BulkGate::global()
            .try_acquire(BulkKind::Edit)
            .map_err(|_| AppError::BulkEditBusy)?;
        let input = self
            .app
            .bulk_ranges_with_selections_begin(self.view, expected, edits, selections)?;
        let ticket = input.ticket().clone();
        let operation = ticket.operation();
        self.multi.bulk = Some(BulkJob {
            ticket,
            started: Instant::now(),
            kind: BulkKind::Edit,
        });
        self.rectangle = None;
        let task = cx.background_executor().spawn(async move { input.run() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |editor, cx| {
                editor.finish_bulk_job(operation, JobResult::Edit(result), cx);
            });
            drop(permit);
        })
        .detach();
        self.last_error = None;
        cx.notify();
        Ok(())
    }

    /// Phase 8-8-6-R1: whether the next undo (`forward == false`) or redo is large enough to
    /// run in the background (`App::replay_in_background`).
    pub(super) fn wants_background_replay(&self, forward: bool) -> bool {
        self.app.replay_in_background(self.view, forward)
    }

    /// Phase 8-8-6-R1: starts a large undo or redo in the background: its text and line-ending
    /// counts are built from a snapshot while the step stays in the history, and the commit
    /// (`App::replay_commit`) moves it only if the document, its revision and the step are
    /// unchanged. Holds the application-wide permit like a bulk edit.
    pub(super) fn start_bulk_replay(
        &mut self,
        forward: bool,
        cx: &mut Context<Self>,
    ) -> Result<CommandResult, AppError> {
        if self.multi.bulk.is_some() {
            return Err(AppError::BulkEditBusy);
        }
        let kind = if forward {
            BulkKind::Redo
        } else {
            BulkKind::Undo
        };
        let permit = BulkGate::global()
            .try_acquire(kind)
            .map_err(|_| AppError::BulkEditBusy)?;
        let Some(input) = self.app.replay_begin(self.view, forward)? else {
            return Ok(CommandResult::Applied);
        };
        let ticket = input.ticket().clone();
        let operation = ticket.operation();
        self.multi.bulk = Some(BulkJob {
            ticket,
            started: Instant::now(),
            kind,
        });
        let task = cx.background_executor().spawn(async move { input.run() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |editor, cx| {
                editor.finish_bulk_job(operation, JobResult::Replay(result), cx);
            });
            drop(permit);
        })
        .detach();
        cx.notify();
        Ok(CommandResult::Started)
    }

    fn finish_bulk_job(&mut self, operation: u64, result: JobResult, cx: &mut Context<Self>) {
        let Some(job) = self
            .multi
            .bulk
            .take_if(|job| job.ticket.operation() == operation)
        else {
            return;
        };
        let kind = job.kind;
        let outcome = match result {
            JobResult::Edit(Err(error)) | JobResult::Replay(Err(error)) => match error {
                AppError::Edit(EditError::Cancelled) => BulkOutcome::Cancelled(kind),
                error => BulkOutcome::Failed(kind, error),
            },
            _ if job.ticket.is_cancelled() => BulkOutcome::Cancelled(kind),
            // E-6: the result is for a view the user left; it is not applied in the
            // background and the focus is not taken back.
            JobResult::Edit(Ok(prepared)) if prepared.view() != self.view => {
                BulkOutcome::Discarded(kind, DiscardReason::TabSwitched)
            }
            JobResult::Replay(Ok(prepared)) if prepared.view() != self.view => {
                BulkOutcome::Discarded(kind, DiscardReason::TabSwitched)
            }
            JobResult::Edit(Ok(prepared)) => {
                self.commit_bulk_job(&job, |app| app.bulk_edit_commit(prepared))
            }
            JobResult::Replay(Ok(prepared)) => {
                self.commit_bulk_job(&job, |app| app.replay_commit(prepared).map(|()| None))
            }
        };
        self.multi.bulk_outcome = Some(outcome);
        cx.notify();
    }

    /// Commits a prepared job with `commit` (which checks the target again) and turns the
    /// result into an outcome; a refused commit changes nothing.
    fn commit_bulk_job(
        &mut self,
        job: &BulkJob,
        commit: impl FnOnce(&mut crate::App) -> Result<Option<usize>, AppError>,
    ) -> BulkOutcome {
        let kind = job.kind;
        let before = self.revision().ok();
        let prepare_micros = job.started.elapsed().as_micros();
        let commit_started = Instant::now();
        let committed = commit(&mut self.app);
        self.multi.last_bulk_stats = Some(BulkStats {
            prepare_micros,
            commit_micros: commit_started.elapsed().as_micros(),
        });
        match committed {
            Ok(count) => {
                self.reveal = true;
                BulkOutcome::Applied {
                    kind,
                    count,
                    changed: self.revision().ok() != before,
                    millis: job.started.elapsed().as_millis(),
                }
            }
            Err(AppError::Edit(EditError::StaleRevision)) => {
                BulkOutcome::Discarded(kind, DiscardReason::Edited)
            }
            Err(AppError::Edit(EditError::ReadOnly)) => {
                BulkOutcome::Discarded(kind, DiscardReason::ReadOnly)
            }
            Err(AppError::CompositionInProgress) => {
                BulkOutcome::Discarded(kind, DiscardReason::Composing)
            }
            Err(AppError::Edit(EditError::Cancelled)) => BulkOutcome::Cancelled(kind),
            Err(error) => BulkOutcome::Failed(kind, error),
        }
    }
}
