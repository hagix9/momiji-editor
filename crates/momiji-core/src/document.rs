// SPDX-License-Identifier: Apache-2.0
use std::{
    collections::VecDeque,
    fmt,
    mem::size_of,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use ropey::Rope;

use crate::{
    BytePos, EditError, LineIndex,
    position::{byte_slice, byte_to_scalar, splits_crlf, validate_position},
};

static NEXT_DOCUMENT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DocumentId(u64);

/// Generation identifies a particular edit sequence position. Content identity
/// is restored by undo/redo, even though the generation always increases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Revision {
    document: DocumentId,
    generation: u64,
    state: u64,
}

impl Revision {
    pub fn document_id(self) -> DocumentId {
        self.document
    }

    pub fn generation(self) -> u64 {
        self.generation
    }

    pub fn content_state(self) -> u64 {
        self.state
    }

    fn next(self, state: Option<u64>) -> Result<Self, EditError> {
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(EditError::RevisionLimit)?;
        Ok(Self {
            generation,
            state: state.unwrap_or(generation),
            ..self
        })
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: BytePos,
    pub head: BytePos,
}

impl Selection {
    pub fn caret(position: BytePos) -> Self {
        Self {
            anchor: position,
            head: position,
        }
    }

    pub fn range(self) -> Range<BytePos> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    pub fn is_reversed(self) -> bool {
        self.head < self.anchor
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub range: Range<BytePos>,
    pub replacement: String,
}

/// Edits use the expected revision's coordinates and apply as a group.
/// Explicit selections use coordinates after the edits.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Transaction {
    pub edits: Vec<Edit>,
    pub selections: Option<Vec<Selection>>,
}

/// Byte ranges in successive versions of one document. Consumers can read the
/// replacement from the resulting snapshot without carrying duplicate text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub before: Range<BytePos>,
    pub after: Range<BytePos>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorAffinity {
    Before,
    After,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    pub revision: Revision,
    pub position: BytePos,
    pub affinity: AnchorAffinity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub previous_revision: Revision,
    pub revision: Revision,
    pub changes: Vec<Change>,
}

impl Applied {
    /// Rebase one validated anchor across this change. An anchor attached to
    /// a removed span moves to the replacement's start or end by its affinity.
    pub fn rebase_anchor(&self, anchor: Anchor, snapshot: &Snapshot) -> Result<Anchor, EditError> {
        if anchor.revision != self.previous_revision || snapshot.revision != self.revision {
            return Err(EditError::StaleRevision);
        }
        let position = map_position(anchor.position, anchor.affinity, &self.changes)?;
        let position = avoid_crlf_split(&snapshot.rope, position, anchor.affinity);
        snapshot.validate_position(position)?;
        Ok(Anchor {
            revision: self.revision,
            position,
            ..anchor
        })
    }
}

#[derive(Clone)]
pub struct Snapshot {
    pub(crate) rope: Rope,
    revision: Revision,
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot")
            .field("revision", &self.revision)
            .field("bytes", &self.byte_len())
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    pub fn revision(&self) -> Revision {
        self.revision
    }

    /// Phase 8-8-7-R2 (R1-IA-01): the text after `edits`, to plan positions on the result of an
    /// edit before it is committed. Built the way a commit builds it (the same deltas; an edit
    /// that changes nothing is skipped), from this snapshot's shared rope; no document is
    /// touched. The result keeps this snapshot's revision: it is not a document revision and
    /// must not be used to commit anything.
    pub fn with_edits(&self, edits: Vec<Edit>) -> Result<Snapshot, EditError> {
        let deltas = prepare_deltas(&self.rope, edits, &|| false)?;
        let rope = apply_deltas(&self.rope, &deltas, true, &|| false)?;
        Ok(Snapshot {
            rope,
            revision: self.revision,
        })
    }

    pub fn anchor(&self, position: BytePos, affinity: AnchorAffinity) -> Result<Anchor, EditError> {
        self.validate_position(position)?;
        Ok(Anchor {
            revision: self.revision,
            position,
            affinity,
        })
    }

    pub fn line_selection(&self, line: LineIndex) -> Result<Selection, EditError> {
        let range = self.line_range(line, true)?;
        Ok(Selection {
            anchor: range.start,
            head: range.end,
        })
    }

    /// Projects a transient replacement, such as IME composition. The
    /// result retains the revision of its source, without recording an edit.
    pub fn preview_replace(
        &self,
        range: Range<BytePos>,
        replacement: &str,
    ) -> Result<Self, EditError> {
        if range.start > range.end {
            return Err(EditError::InvalidRange);
        }
        self.validate_position(range.start)?;
        self.validate_position(range.end)?;
        let mut projected = self.clone();
        replace_bytes(&mut projected.rope, range, replacement)?;
        Ok(projected)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryLimits {
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl HistoryLimits {
    /// Phase 8-8-5 (IA-01): whether an undo entry of `entry_bytes` accounted bytes is retained by
    /// `Document::record` under these limits. `record` evicts older entries until the new one
    /// fits, so the entry itself is kept exactly when this holds.
    pub fn retains_entry(&self, entry_bytes: usize) -> bool {
        self.max_entries > 0 && entry_bytes <= self.max_bytes
    }
}

impl Default for HistoryLimits {
    fn default() -> Self {
        Self {
            max_entries: 1_024,
            max_bytes: 32 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryUsage {
    pub entries: usize,
    /// Accounted allocation capacity of stored deltas and selection payloads.
    pub bytes: usize,
}

pub struct Document {
    rope: Rope,
    revision: Revision,
    saved: Revision,
    read_only: bool,
    selections: Vec<Selection>,
    undo: VecDeque<HistoryEntry>,
    redo: Vec<HistoryEntry>,
    limits: HistoryLimits,
    history_bytes: usize,
}

impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Document")
            .field("revision", &self.revision)
            .field("bytes", &self.rope.len_bytes())
            .field("dirty", &self.is_dirty())
            .field("read_only", &self.read_only)
            .field("history", &self.history_usage())
            .finish_non_exhaustive()
    }
}

impl Document {
    pub fn new(text: &str) -> Self {
        Self::with_history_limits(text, HistoryLimits::default())
    }

    pub fn with_history_limits(text: &str, limits: HistoryLimits) -> Self {
        let revision = Revision {
            document: DocumentId(NEXT_DOCUMENT_ID.fetch_add(1, Ordering::Relaxed)),
            generation: 0,
            state: 0,
        };
        Self {
            rope: Rope::from_str(text),
            revision,
            saved: revision,
            read_only: false,
            selections: vec![Selection::default()],
            undo: VecDeque::new(),
            redo: Vec::new(),
            limits,
            history_bytes: 0,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            rope: self.rope.clone(),
            revision: self.revision,
        }
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn saved_revision(&self) -> Revision {
        self.saved
    }

    pub fn is_dirty(&self) -> bool {
        self.revision.state != self.saved.state
    }

    /// Whether any undo/redo entry is retained. Used to decide if an encoding reinterpretation can
    /// safely keep the existing Rope and history (Phase 8-6-2B-R3E Work D).
    pub fn has_history(&self) -> bool {
        !self.undo.is_empty() || !self.redo.is_empty()
    }

    /// Marks the document as having unsaved state (even when its text is empty),
    /// e.g. when restoring an unsaved crash-recovery draft.
    pub fn mark_unsaved(&mut self) {
        self.saved.state = u64::MAX;
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// Records the revision actually persisted, even if subsequent edits
    /// occurred while the save was in flight. Save completion is serialized
    /// by the caller for a given target.
    pub fn mark_saved(&mut self, revision: Revision) -> Result<(), EditError> {
        if revision.document != self.revision.document
            || revision.generation > self.revision.generation
        {
            return Err(EditError::StaleRevision);
        }
        self.saved = revision;
        Ok(())
    }

    pub fn selections(&self) -> &[Selection] {
        &self.selections
    }

    pub fn set_selections(&mut self, selections: Vec<Selection>) -> Result<(), EditError> {
        self.selections = normalize_selections(&self.rope, selections)?;
        Ok(())
    }

    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    /// Phase 8-10-1-R1: gives up the oldest undo step, as a new step does when the limits are
    /// reached. The newest step always stays. Returns whether there was one to give up.
    pub fn forget_oldest_undo(&mut self) -> bool {
        if self.undo.len() < 2 {
            return false;
        }
        if let Some(evicted) = self.undo.pop_front() {
            self.history_bytes -= evicted.bytes;
        }
        true
    }

    pub fn redo_depth(&self) -> usize {
        self.redo.len()
    }

    pub fn history_bytes(&self) -> usize {
        self.history_bytes
    }

    pub fn history_usage(&self) -> HistoryUsage {
        HistoryUsage {
            entries: self.undo.len() + self.redo.len(),
            bytes: self.history_bytes(),
        }
    }

    /// Content identities still reachable through the current undo/redo chain.
    /// Adjacent entries may mention the same identity more than once.
    pub fn retained_content_states(&self) -> impl Iterator<Item = u64> + '_ {
        std::iter::once(self.revision.state).chain(
            self.undo
                .iter()
                .chain(&self.redo)
                .flat_map(|entry| [entry.before_state, entry.after_state]),
        )
    }

    /// The history limits of this document (Phase 8-8-5, IA-02: callers judge undoability
    /// against the actual document, not the defaults).
    pub fn history_limits(&self) -> HistoryLimits {
        self.limits
    }

    /// Applies `transaction`. An edit too large for the undo history is still applied and
    /// clears the undo chain (`record`). User-facing edits use [`Self::apply_undoable`].
    pub fn apply(
        &mut self,
        transaction: Transaction,
        expected: Revision,
    ) -> Result<Applied, EditError> {
        self.apply_with(transaction, expected, false)
    }

    /// Phase 8-8-5 (IA-01/IA-02): applies `transaction` only if its own undo entry is retained
    /// by this document's history limits. The check uses the entry that would be recorded
    /// (`HistoryEntry::new`, the same accounting as `record`), so an accepted edit can always
    /// be undone in one step. On `SizeLimit` nothing changes: text, selections, revision,
    /// saved state and the undo/redo history are left as they were.
    pub fn apply_undoable(
        &mut self,
        transaction: Transaction,
        expected: Revision,
    ) -> Result<Applied, EditError> {
        self.apply_with(transaction, expected, true)
    }

    /// The quick part of the [`Self::apply_undoable`] capacity check, from the edits and without
    /// copying the text: `Err(SizeLimit)` only if the edit is sure to be refused for
    /// the undo history. Callers with costly preparation of their own (the app's recovery
    /// tracking) call it first; `apply_undoable` still makes the exact check.
    pub fn check_undo_capacity(&self, transaction: &Transaction) -> Result<(), EditError> {
        match HistoryEntry::lower_bound_bytes(&self.rope, &transaction.edits, self.selections.len())
        {
            Some(lower) if !self.limits.retains_entry(lower) => Err(EditError::SizeLimit),
            _ => Ok(()),
        }
    }

    fn apply_with(
        &mut self,
        transaction: Transaction,
        expected: Revision,
        require_undo: bool,
    ) -> Result<Applied, EditError> {
        if self.revision != expected {
            return Err(EditError::StaleRevision);
        }
        if self.read_only && !transaction.edits.is_empty() {
            return Err(EditError::ReadOnly);
        }
        // Phase 8-8-6: the synchronous path prepares and commits in one step; a background
        // edit runs the same two steps on two threads, so both share every safety condition.
        let prepared = PreparedEdit::prepare(
            &self.snapshot(),
            &self.selections,
            self.limits,
            transaction,
            require_undo,
            &|| false,
        )?;
        self.commit_prepared(prepared)
    }

    /// Phase 8-8-6 (Stage E): the undoable preparation of `transaction` against this document's
    /// current state, for callers that prepare on one thread and commit on another. See
    /// [`PreparedEdit::prepare`].
    pub fn prepare_undoable(&self, transaction: Transaction) -> Result<PreparedEdit, EditError> {
        PreparedEdit::prepare(
            &self.snapshot(),
            &self.selections,
            self.limits,
            transaction,
            true,
            &|| false,
        )
    }

    /// Phase 8-8-6 (Stage E): commits an edit prepared by [`PreparedEdit::prepare`]. It is
    /// applied only if the document is exactly where the preparation started: the same
    /// revision (no edit, undo, reload since), the same selections (the undo entry records
    /// them), the same history limits (the capacity check used them) and not read-only. On any
    /// error nothing changes. The commit only swaps the prepared text in and records the
    /// prepared undo entry, so it is quick whatever the size of the edit.
    pub fn commit_prepared(&mut self, prepared: PreparedEdit) -> Result<Applied, EditError> {
        if self.revision != prepared.base
            || self.selections != prepared.before
            || self.limits != prepared.limits
        {
            return Err(EditError::StaleRevision);
        }
        if self.read_only && prepared.had_edits {
            return Err(EditError::ReadOnly);
        }
        let expected = prepared.base;
        match prepared.outcome {
            Prepared::Unchanged { selections } => {
                if let Some(selections) = selections {
                    self.set_selections(selections)?;
                }
                Ok(Applied {
                    previous_revision: expected,
                    revision: expected,
                    changes: Vec::new(),
                })
            }
            Prepared::Changed {
                rope,
                revision,
                changes,
                selections,
                entry,
            } => {
                self.record(entry);
                self.rope = rope;
                self.selections = selections;
                self.revision = revision;
                Ok(Applied {
                    previous_revision: expected,
                    revision,
                    changes,
                })
            }
        }
    }

    pub fn undo(&mut self) -> Result<Option<Applied>, EditError> {
        self.replay(false)
    }

    pub fn redo(&mut self) -> Result<Option<Applied>, EditError> {
        self.replay(true)
    }

    fn replay(&mut self, forward: bool) -> Result<Option<Applied>, EditError> {
        let Some(input) = self.begin_replay(forward)? else {
            return Ok(None);
        };
        let prepared = input.prepare(&|| false)?;
        self.commit_replay(prepared).map(Some)
    }

    /// Phase 8-8-6-R1: the size of the undo (`forward == false`) or redo step that would run
    /// next: its number of changes and the bytes of text it removes and inserts. `None` when
    /// there is nothing to undo or redo. Callers use it to decide whether to replay the step off
    /// the GUI thread.
    pub fn replay_weight(&self, forward: bool) -> Option<(usize, usize)> {
        let entry = if forward {
            self.redo.last()
        } else {
            self.undo.back()
        }?;
        let text = entry
            .deltas
            .iter()
            .map(|delta| delta.removed.len().saturating_add(delta.inserted.len()))
            .fold(0usize, usize::saturating_add);
        Some((entry.deltas.len(), text))
    }

    /// Phase 8-8-6-R1: fixes the undo (`forward == false`) or redo step that would run next, so
    /// that [`ReplayInput::prepare`] can build its text from a snapshot, possibly on a
    /// background thread. The history is not touched: the step stays where it is until
    /// [`Document::commit_replay`] moves it. `ReadOnly` for a read-only document; `None` when
    /// there is nothing to undo or redo.
    pub fn begin_replay(&self, forward: bool) -> Result<Option<ReplayInput>, EditError> {
        if self.read_only {
            return Err(EditError::ReadOnly);
        }
        let entry = if forward {
            self.redo.last()
        } else {
            self.undo.back()
        };
        let Some(entry) = entry else {
            return Ok(None);
        };
        Ok(Some(ReplayInput {
            base: self.snapshot(),
            forward,
            deltas: Arc::clone(&entry.deltas),
            selections: if forward { &entry.after } else { &entry.before }.clone(),
            state: if forward {
                entry.after_state
            } else {
                entry.before_state
            },
        }))
    }

    /// Phase 8-8-6-R1: commits an undo or redo prepared by [`ReplayInput::prepare`], only if
    /// the document is exactly where the preparation started: the same revision (no edit, undo,
    /// redo or reload since), not read-only, and the same step still next in the history (the
    /// same entry, compared by identity). Otherwise `StaleRevision` (or `ReadOnly`) and nothing
    /// changes; the step stays in the history. The commit only swaps the prepared text in and
    /// moves the step to the other stack, so it is quick whatever the size of the step.
    pub fn commit_replay(&mut self, prepared: PreparedReplay) -> Result<Applied, EditError> {
        if self.revision != prepared.base {
            return Err(EditError::StaleRevision);
        }
        if self.read_only {
            return Err(EditError::ReadOnly);
        }
        let next = if prepared.forward {
            self.redo.last()
        } else {
            self.undo.back()
        };
        if !next.is_some_and(|entry| Arc::ptr_eq(&entry.deltas, &prepared.deltas)) {
            return Err(EditError::StaleRevision);
        }
        if prepared.forward {
            self.undo.extend(self.redo.pop());
        } else {
            self.redo.extend(self.undo.pop_back());
        }
        self.rope = prepared.rope;
        self.revision = prepared.revision;
        self.selections = prepared.selections;
        Ok(Applied {
            previous_revision: prepared.base,
            revision: prepared.revision,
            changes: prepared.changes,
        })
    }

    fn record(&mut self, entry: HistoryEntry) {
        self.history_bytes -= self.redo.drain(..).map(|entry| entry.bytes).sum::<usize>();
        // An oversized edit creates an explicit break in the undo chain.
        if self.limits.max_entries == 0 || entry.bytes > self.limits.max_bytes {
            self.undo.clear();
            self.history_bytes = 0;
            return;
        }
        while self.undo.len() >= self.limits.max_entries
            || self.history_bytes > self.limits.max_bytes - entry.bytes
        {
            if let Some(evicted) = self.undo.pop_front() {
                self.history_bytes -= evicted.bytes;
            }
        }
        self.history_bytes += entry.bytes;
        self.undo.push_back(entry);
    }
}

/// Phase 8-8-6-R1: an undo or redo step fixed by [`Document::begin_replay`]: the snapshot it
/// starts from and a shared reference to the step's changes (not a copy). Building its text
/// ([`ReplayInput::prepare`]) reads only these, so it can run on a background thread.
pub struct ReplayInput {
    base: Snapshot,
    forward: bool,
    deltas: Arc<Vec<Delta>>,
    selections: Vec<Selection>,
    state: u64,
}

impl fmt::Debug for ReplayInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplayInput")
            .field("base", &self.base.revision)
            .field("forward", &self.forward)
            .field("changes", &self.deltas.len())
            .finish_non_exhaustive()
    }
}

impl ReplayInput {
    /// Whether this is a redo (`true`) or an undo.
    pub fn forward(&self) -> bool {
        self.forward
    }

    /// The text the step starts from.
    pub fn base(&self) -> &Snapshot {
        &self.base
    }

    /// Builds the text after the step. `cancelled` is polled while the changes are replayed
    /// (`Cancelled`). The document and its history are not touched.
    pub fn prepare(self, cancelled: &dyn Fn() -> bool) -> Result<PreparedReplay, EditError> {
        let base = self.base.revision;
        let revision = base.next(Some(self.state))?;
        let rope = apply_deltas(&self.base.rope, &self.deltas, self.forward, cancelled)?;
        let changes = change_set(&self.deltas, self.forward);
        Ok(PreparedReplay {
            base,
            forward: self.forward,
            deltas: self.deltas,
            rope,
            revision,
            changes,
            selections: self.selections,
        })
    }
}

/// Phase 8-8-6-R1: an undo or redo whose text was built by [`ReplayInput::prepare`], to be
/// committed by [`Document::commit_replay`] (or dropped, which changes nothing).
pub struct PreparedReplay {
    base: Revision,
    forward: bool,
    deltas: Arc<Vec<Delta>>,
    rope: Rope,
    revision: Revision,
    changes: Vec<Change>,
    selections: Vec<Selection>,
}

impl fmt::Debug for PreparedReplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedReplay")
            .field("base", &self.base)
            .field("forward", &self.forward)
            .field("changes", &self.changes.len())
            .finish_non_exhaustive()
    }
}

impl PreparedReplay {
    /// The revision the preparation started from.
    pub fn base_revision(&self) -> Revision {
        self.base
    }

    /// Whether this is a redo (`true`) or an undo.
    pub fn forward(&self) -> bool {
        self.forward
    }

    /// The text after the step, at the revision the commit will create.
    pub fn snapshot_after(&self) -> Snapshot {
        Snapshot {
            rope: self.rope.clone(),
            revision: self.revision,
        }
    }

    /// The `Applied` the commit will return.
    pub fn applied(&self) -> Applied {
        Applied {
            previous_revision: self.base,
            revision: self.revision,
            changes: self.changes.clone(),
        }
    }
}

/// Phase 8-8-6 (Stage E): an edit whose new text and undo entry were built from a snapshot,
/// possibly on a background thread, and that [`Document::commit_prepared`] can apply quickly.
pub struct PreparedEdit {
    base: Revision,
    limits: HistoryLimits,
    before: Vec<Selection>,
    had_edits: bool,
    outcome: Prepared,
}

enum Prepared {
    /// No edit changes the text; only the selections (if any) are set.
    Unchanged { selections: Option<Vec<Selection>> },
    Changed {
        rope: Rope,
        revision: Revision,
        changes: Vec<Change>,
        selections: Vec<Selection>,
        entry: HistoryEntry,
    },
}

impl fmt::Debug for PreparedEdit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let changes = match &self.outcome {
            Prepared::Unchanged { .. } => 0,
            Prepared::Changed { changes, .. } => changes.len(),
        };
        f.debug_struct("PreparedEdit")
            .field("base", &self.base)
            .field("changes", &changes)
            .finish_non_exhaustive()
    }
}

impl PreparedEdit {
    /// The first (cheapest) undo-capacity check of [`PreparedEdit::prepare`] on its own: refuses
    /// (`SizeLimit`) when even the lower bound of the undo entry, from the edits alone, is not
    /// retained under `limits`. Phase 8-8-6: a background bulk edit runs it before any other
    /// costly step (the recovery tracking), so an edit too large to undo is refused quickly.
    /// `prepare` repeats it, so a caller may skip it without weakening the check.
    pub fn precheck(
        base: &Snapshot,
        before: &[Selection],
        limits: HistoryLimits,
        transaction: &Transaction,
    ) -> Result<(), EditError> {
        match HistoryEntry::lower_bound_bytes(&base.rope, &transaction.edits, before.len()) {
            Some(lower) if !limits.retains_entry(lower) => Err(EditError::SizeLimit),
            _ => Ok(()),
        }
    }

    /// Builds `transaction` on `base` with the document's `before` selections and history
    /// `limits` (the values the document has at `base`). With `require_undo` the edit is
    /// refused (`SizeLimit`) unless its own undo entry is retained under `limits`, by the same
    /// accounting as `Document::record` (Phase 8-8-5 IA-01/IA-02): first from the edits alone,
    /// then before the new text is built, then on the finished entry. `cancelled` is polled
    /// while the deltas are extracted and the new text is built (`Cancelled`). Only `base`
    /// (a shared rope) is read; the document is not touched.
    pub fn prepare(
        base: &Snapshot,
        before: &[Selection],
        limits: HistoryLimits,
        transaction: Transaction,
        require_undo: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, EditError> {
        let expected = base.revision;
        let rope = &base.rope;
        let had_edits = !transaction.edits.is_empty();
        // The undo entry stores a copy of the selections (`Vec::clone`: capacity == length).
        let before = before.to_vec();
        // A lower bound of the history entry, from the edits alone: when even that exceeds
        // the limit, refuse before extracting the removed text of every edit (a whole-document
        // edit of a large file; Phase 8-8-5 performance). It never refuses an edit that fits.
        let lower = require_undo
            .then(|| HistoryEntry::lower_bound_bytes(rope, &transaction.edits, before.len()))
            .flatten();
        if lower.is_some_and(|lower| !limits.retains_entry(lower)) {
            return Err(EditError::SizeLimit);
        }
        let deltas = prepare_deltas(rope, transaction.edits, cancelled)?;
        debug_assert!(lower.is_none_or(|lower| {
            deltas.is_empty() || lower <= HistoryEntry::accounted_bytes(&deltas, before.len(), 0)
        }));
        if deltas.is_empty() {
            return Ok(Self {
                base: expected,
                limits,
                before,
                had_edits,
                outcome: Prepared::Unchanged {
                    selections: transaction.selections,
                },
            });
        }
        if require_undo {
            // Everything of the entry except the selections after the edit is known here; if
            // that already exceeds the limit, refuse before building the edited text.
            let partial = HistoryEntry::accounted_bytes(&deltas, before.len(), 0);
            if !limits.retains_entry(partial) {
                return Err(EditError::SizeLimit);
            }
        }
        let revision = expected.next(None)?;
        let new_rope = apply_deltas(rope, &deltas, true, cancelled)?;
        let changes = change_set(&deltas, true);
        let selections = match transaction.selections {
            Some(selections) => normalize_selections(&new_rope, selections)?,
            None => {
                let moved = before
                    .iter()
                    .map(|selection| map_selection(*selection, &changes, &new_rope))
                    .collect::<Result<_, _>>()?;
                normalize_selections(&new_rope, moved)?
            }
        };
        let entry = HistoryEntry::new(
            deltas,
            before.clone(),
            selections.clone(),
            expected.state,
            revision.state,
        );
        if require_undo && !limits.retains_entry(entry.bytes) {
            return Err(EditError::SizeLimit);
        }
        Ok(Self {
            base: expected,
            limits,
            before,
            had_edits,
            outcome: Prepared::Changed {
                rope: new_rope,
                revision,
                changes,
                selections,
                entry,
            },
        })
    }

    /// Phase 8-10-1: replaces the selections the edit leaves, with positions planned on
    /// [`Self::snapshot_after`]. The undo entry is checked against its limits again, as in
    /// [`Self::prepare`].
    pub fn with_selections_after(mut self, after: Vec<Selection>) -> Result<Self, EditError> {
        match &mut self.outcome {
            Prepared::Unchanged { selections } => *selections = Some(after),
            Prepared::Changed {
                rope,
                selections,
                entry,
                ..
            } => {
                let after = normalize_selections(rope, after)?;
                entry.after = after.clone();
                entry.bytes = HistoryEntry::accounted_bytes(
                    &entry.deltas,
                    entry.before.capacity(),
                    entry.after.capacity(),
                );
                if !self.limits.retains_entry(entry.bytes) {
                    return Err(EditError::SizeLimit);
                }
                *selections = after;
            }
        }
        Ok(self)
    }

    /// The revision the preparation started from.
    pub fn base_revision(&self) -> Revision {
        self.base
    }

    /// The changes the commit will report (empty when the text does not change).
    pub fn changes(&self) -> &[Change] {
        match &self.outcome {
            Prepared::Unchanged { .. } => &[],
            Prepared::Changed { changes, .. } => changes,
        }
    }

    /// The text after the edit, as a snapshot at the revision the commit will create (for
    /// metadata such as line-ending counts prepared off the GUI thread). `None` when the text
    /// does not change.
    pub fn snapshot_after(&self) -> Option<Snapshot> {
        match &self.outcome {
            Prepared::Unchanged { .. } => None,
            Prepared::Changed { rope, revision, .. } => Some(Snapshot {
                rope: rope.clone(),
                revision: *revision,
            }),
        }
    }

    /// The `Applied` the commit will return.
    pub fn applied(&self) -> Applied {
        match &self.outcome {
            Prepared::Unchanged { .. } => Applied {
                previous_revision: self.base,
                revision: self.base,
                changes: Vec::new(),
            },
            Prepared::Changed {
                revision, changes, ..
            } => Applied {
                previous_revision: self.base,
                revision: *revision,
                changes: changes.clone(),
            },
        }
    }
}

/// How often (in edits or deltas) the cancellation flag is polled.
const CANCEL_POLL: usize = 1024;

/// Phase 8-8-6: a running lower bound of the undo entry of a plan, for planners that build a
/// large plan piece by piece. It counts, over the changed edits added so far, their removed and
/// inserted bytes and the delta list at the capacity the history accounts it with
/// (`delta_capacity`), which `HistoryEntry::lower_bound_bytes` also counts at least (it counts
/// every edit). When the bound exceeds `HistoryLimits::max_bytes` the edit could never be undone
/// and `PreparedEdit::prepare` would refuse it, so the planner stops early (`SizeLimit`) instead
/// of building the whole plan of a whole-document edit of a large file.
#[derive(Clone, Copy, Debug)]
pub struct UndoBudget {
    max_bytes: usize,
    changed: usize,
    text_bytes: usize,
}

impl UndoBudget {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            changed: 0,
            text_bytes: 0,
        }
    }

    /// Adds one changed edit (`removed` bytes replaced by `inserted` bytes).
    pub fn add(&mut self, removed: usize, inserted: usize) -> Result<(), EditError> {
        self.changed = self.changed.saturating_add(1);
        self.text_bytes = self
            .text_bytes
            .saturating_add(removed)
            .saturating_add(inserted);
        let bound = delta_capacity(self.changed)
            .saturating_mul(size_of::<Delta>())
            .saturating_add(self.text_bytes);
        if bound > self.max_bytes {
            Err(EditError::SizeLimit)
        } else {
            Ok(())
        }
    }
}

struct Delta {
    change: Change,
    removed: String,
    inserted: String,
}

struct HistoryEntry {
    /// Shared (Phase 8-8-6-R1) so a background undo or redo can read the step without copying
    /// it or taking it out of the history.
    deltas: Arc<Vec<Delta>>,
    before: Vec<Selection>,
    after: Vec<Selection>,
    before_state: u64,
    after_state: u64,
    bytes: usize,
}

impl HistoryEntry {
    fn new(
        deltas: Vec<Delta>,
        before: Vec<Selection>,
        after: Vec<Selection>,
        before_state: u64,
        after_state: u64,
    ) -> Self {
        let bytes = Self::accounted_bytes(&deltas, before.capacity(), after.capacity());
        Self {
            deltas: Arc::new(deltas),
            before,
            after,
            before_state,
            after_state,
            bytes,
        }
    }
}

impl HistoryEntry {
    /// Never more than [`Self::accounted_bytes`] of the deltas `prepare_deltas` makes from
    /// `edits` on `rope` (with the same selections before and none after): the delta list is
    /// allocated for every edit (`with_capacity(delta_capacity(..))`, at least that capacity);
    /// an edit that changes the text is kept, with at least its removed text (the range) and
    /// its inserted text. An edit is known to change the text if its replacement differs in
    /// length from its range, or else differs from the text there (compared on the rope, no
    /// copy); an invalid range counts nothing (`prepare_deltas` refuses it). `None` when no edit
    /// is known to change the text (the transaction may change nothing, which is not an edit
    /// and needs no history).
    fn lower_bound_bytes(rope: &Rope, edits: &[Edit], before_capacity: usize) -> Option<usize> {
        let mut any = false;
        let kept = edits
            .iter()
            .filter_map(|edit| {
                let removed = edit.range.end.0.checked_sub(edit.range.start.0)?;
                let changes = removed != edit.replacement.len()
                    || byte_slice(rope, edit.range.clone())
                        .is_ok_and(|text| text != edit.replacement.as_str());
                changes.then(|| {
                    any = true;
                    removed.saturating_add(edit.replacement.len())
                })
            })
            .fold(0usize, usize::saturating_add);
        any.then(|| {
            size_of::<Self>()
                .saturating_add(SHARED_DELTAS_HEADER)
                .saturating_add(delta_capacity(edits.len()).saturating_mul(size_of::<Delta>()))
                .saturating_add(before_capacity.saturating_mul(size_of::<Selection>()))
                .saturating_add(kept)
        })
    }

    /// The bytes an entry is accounted with: its own size, the delta Vec's capacity, the
    /// removed and inserted strings' capacities and the two selection Vecs' capacities. All
    /// sums saturate, so an overflowing entry is never judged to fit.
    fn accounted_bytes(
        deltas: &Vec<Delta>,
        before_capacity: usize,
        after_capacity: usize,
    ) -> usize {
        let sequence_bytes = deltas
            .iter()
            .flat_map(|delta| [delta.removed.capacity(), delta.inserted.capacity()])
            .fold(0usize, usize::saturating_add);
        size_of::<Self>()
            .saturating_add(SHARED_DELTAS_HEADER)
            .saturating_add(deltas.capacity().saturating_mul(size_of::<Delta>()))
            .saturating_add(
                before_capacity
                    .saturating_add(after_capacity)
                    .saturating_mul(size_of::<Selection>()),
            )
            .saturating_add(sequence_bytes)
    }
}

/// The allocation that shares an entry's delta list (`Arc<Vec<Delta>>`): the two reference
/// counts and the `Vec` itself, counted with every entry (Phase 8-8-6-R1).
const SHARED_DELTAS_HEADER: usize = 2 * size_of::<usize>() + size_of::<Vec<Delta>>();

/// The delta list capacity `prepare_deltas` allocates for `edits` edits: the next power of two,
/// as growth by doubling gave (Phase 8-8-4).
fn delta_capacity(edits: usize) -> usize {
    edits.checked_next_power_of_two().unwrap_or(edits)
}

fn prepare_deltas(
    rope: &Rope,
    mut edits: Vec<Edit>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<Delta>, EditError> {
    edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
    let mut previous: Option<Range<BytePos>> = None;
    let mut old_end = 0;
    let mut new_end = 0usize;
    // Allocated once, for every edit (`delta_capacity`: the capacity growth by doubling reached
    // in Phase 8-8-4, so what fits the undo history is unchanged); the quick undo capacity
    // check counts it (`lower_bound_bytes`), as `with_capacity` guarantees at least that much.
    let mut deltas = Vec::with_capacity(delta_capacity(edits.len()));
    for (index, Edit { range, replacement }) in edits.into_iter().enumerate() {
        if index % CANCEL_POLL == CANCEL_POLL - 1 && cancelled() {
            return Err(EditError::Cancelled);
        }
        if range.start > range.end {
            return Err(EditError::InvalidRange);
        }
        validate_position(rope, range.start)?;
        validate_position(rope, range.end)?;
        if let Some(prior) = &previous
            && (range.start < prior.end || range.start == prior.start)
        {
            return Err(EditError::ConflictingEdits);
        }
        previous = Some(range.clone());
        let selected = byte_slice(rope, range.clone())?;
        if selected == replacement.as_str() {
            continue;
        }
        let start = new_end
            .checked_add(range.start.0 - old_end)
            .ok_or(EditError::SizeLimit)?;
        new_end = start
            .checked_add(replacement.len())
            .ok_or(EditError::SizeLimit)?;
        old_end = range.end.0;
        deltas.push(Delta {
            change: Change {
                before: range,
                after: BytePos(start)..BytePos(new_end),
            },
            removed: selected.into(),
            inserted: replacement,
        });
    }
    Ok(deltas)
}

fn replace_bytes(
    rope: &mut Rope,
    range: Range<BytePos>,
    replacement: &str,
) -> Result<(), EditError> {
    let start = byte_to_scalar(rope, range.start)?;
    let end = byte_to_scalar(rope, range.end)?;
    // Internal inverse edits can split a CRLF newly formed at an edit seam.
    // Their scalar positions were determined at commit and remain valid.
    rope.remove(start..end);
    rope.insert(start, replacement);
    Ok(())
}

fn apply_deltas(
    rope: &Rope,
    deltas: &[Delta],
    forward: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Rope, EditError> {
    let mut copy = rope.clone();
    for (index, delta) in deltas.iter().rev().enumerate() {
        if index % CANCEL_POLL == CANCEL_POLL - 1 && cancelled() {
            return Err(EditError::Cancelled);
        }
        let (range, replacement) = if forward {
            (&delta.change.before, &delta.inserted)
        } else {
            (&delta.change.after, &delta.removed)
        };
        replace_bytes(&mut copy, range.clone(), replacement)?;
    }
    Ok(copy)
}

fn change_set(deltas: &[Delta], forward: bool) -> Vec<Change> {
    deltas
        .iter()
        .map(|delta| {
            if forward {
                delta.change.clone()
            } else {
                Change {
                    before: delta.change.after.clone(),
                    after: delta.change.before.clone(),
                }
            }
        })
        .collect()
}

fn map_position(
    position: BytePos,
    affinity: AnchorAffinity,
    changes: &[Change],
) -> Result<BytePos, EditError> {
    let mut old_end = BytePos(0);
    let mut new_end = BytePos(0);
    for change in changes {
        if position < change.before.start {
            break;
        }
        if position == change.before.start && affinity == AnchorAffinity::Before {
            return Ok(change.after.start);
        }
        if position < change.before.end {
            return Ok(match affinity {
                AnchorAffinity::Before => change.after.start,
                AnchorAffinity::After => change.after.end,
            });
        }
        old_end = change.before.end;
        new_end = change.after.end;
    }
    new_end
        .0
        .checked_add(position.0 - old_end.0)
        .map(BytePos)
        .ok_or(EditError::SizeLimit)
}

fn avoid_crlf_split(rope: &Rope, position: BytePos, affinity: AnchorAffinity) -> BytePos {
    if !splits_crlf(rope, position) {
        return position;
    }
    match affinity {
        AnchorAffinity::Before => BytePos(position.0 - 1),
        AnchorAffinity::After => BytePos(position.0 + 1),
    }
}

fn map_selection(
    selection: Selection,
    changes: &[Change],
    rope: &Rope,
) -> Result<Selection, EditError> {
    let range = selection.range();
    let moved = |position, affinity| {
        map_position(position, affinity, changes)
            .map(|position| avoid_crlf_split(rope, position, affinity))
    };
    if range.is_empty() {
        return Ok(Selection::caret(moved(range.start, AnchorAffinity::After)?));
    }
    let start = moved(range.start, AnchorAffinity::Before)?;
    let end = moved(range.end, AnchorAffinity::After)?;
    Ok(if selection.is_reversed() {
        Selection {
            anchor: end,
            head: start,
        }
    } else {
        Selection {
            anchor: start,
            head: end,
        }
    })
}

fn normalize_selections(
    rope: &Rope,
    mut selections: Vec<Selection>,
) -> Result<Vec<Selection>, EditError> {
    for selection in &selections {
        validate_position(rope, selection.anchor)?;
        validate_position(rope, selection.head)?;
    }
    selections.sort_by_key(|selection| selection.range().start);
    let mut normalized: Vec<Selection> = Vec::new();
    for selection in selections {
        let range = selection.range();
        if let Some(prior) = normalized.last_mut() {
            let previous = prior.range();
            if range.start < previous.end
                || range.start == previous.start
                || (range.is_empty() && range.start == previous.end)
            {
                let end = previous.end.max(range.end);
                if prior.is_reversed() {
                    prior.anchor = end;
                } else {
                    prior.head = end;
                }
                continue;
            }
        }
        normalized.push(selection);
    }
    if normalized.is_empty() {
        normalized.push(Selection::default());
    }
    Ok(normalized)
}
