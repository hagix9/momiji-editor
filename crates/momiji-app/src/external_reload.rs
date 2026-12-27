// SPDX-License-Identifier: Apache-2.0

//! Phase 8-10-1: bringing a file another program changed into an open document.
//!
//! [`App::external_inspect_begin`] takes a document's state on the GUI thread,
//! [`ExternalInspect::run`] examines the file and prepares the new text on a background thread,
//! and the commit functions apply the result only if the document and its on-disk baseline are
//! still exactly the ones the preparation started from. Unsaved edits are never replaced and no
//! file is ever written here.

use std::ops::Range;
use std::path::PathBuf;

use momiji_core::diff::{DiffBudget, DiffContext, DiffOptions, compute_diff};
use momiji_core::{
    BytePos, Edit, HistoryLimits, LineIndex, PreparedEdit, Revision, Selection, Snapshot,
    Transaction,
};
use momiji_storage::{
    DiskLook, Encoding, ExternalChangeKind, FileFingerprint, LineEndings, LoadedFile, TrackedText,
};

use crate::folder_compare_session::DocumentMutationKind;
use crate::storage::{next_line_endings, tracked_after};
use crate::{App, AppError, DocumentId, OpenEntry, ViewId};

/// A file larger than this is never reloaded by itself; the user is told instead.
pub const AUTO_RELOAD_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// What the documents that follow their files may keep in memory, all together, when another
/// change is brought in: their undo steps with the piece lists and text of those, and the old file
/// contents they refer to. Beyond it a change is reported instead. (The user's own later edits
/// are not held back by it.)
pub const FOLLOW_RETAINED_MAX_BYTES: usize = 64 * 1024 * 1024;
/// The same for one document: a 32 MiB file and 8 MiB of changes. Older changes brought in from
/// the file are given up for newer ones; with a step of the user's own in the history nothing is,
/// so such a step goes no earlier than at the ordinary undo limits ([`HistoryLimits`]).
pub const FOLLOW_DOCUMENT_MAX_BYTES: usize = 40 * 1024 * 1024;
/// The changed middle part is split into separate changes up to this size (each side).
const FINE_DIFF_MAX_BYTES: usize = 512 * 1024;
/// Lines longer than this are not compared to place a position inside them.
const LINE_COMPARE_MAX_BYTES: usize = 64 * 1024;

/// What an open document is compared with, for the periodic look at the disk.
#[derive(Clone, Debug)]
pub struct ExternalTarget {
    pub document: DocumentId,
    pub view: ViewId,
    pub path: PathBuf,
    /// The on-disk version the document was read from or saved as.
    pub baseline: DiskLook,
    /// The document may be reloaded without asking (no unsaved edits, no redo steps).
    pub reloadable: bool,
    pub revision: Revision,
    /// The document counts as unsaved because its file is missing.
    pub missing: bool,
}

/// A document's state taken on the GUI thread for a background inspection.
pub struct ExternalInspect {
    document: DocumentId,
    base: LoadedFile,
    look: DiskLook,
    reload: bool,
    snapshot: Snapshot,
    selections: Vec<Selection>,
    limits: HistoryLimits,
    tracked: Option<TrackedText>,
    line_endings: LineEndings,
    read_only: bool,
    /// What must stay in memory of what the document keeps now.
    kept: usize,
    /// What this document may keep.
    room: usize,
}

/// What a background inspection concluded.
pub enum ExternalFinding {
    /// The file changed again (or could not be read in one piece): look again later.
    Unstable,
    /// The file holds exactly the same content; only its on-disk version is new.
    SameContent(Box<ExternalRebind>),
    /// The new text is ready to be applied.
    Reload(Box<ExternalReload>),
    /// The user has to decide.
    Attention {
        kind: ExternalChangeKind,
        fingerprint: Option<FileFingerprint>,
    },
}

pub struct ExternalRebind {
    document: DocumentId,
    base: LoadedFile,
    file: LoadedFile,
    pub fingerprint: FileFingerprint,
}

pub struct ExternalReload {
    document: DocumentId,
    base: LoadedFile,
    file: LoadedFile,
    pub fingerprint: FileFingerprint,
    map: PositionMap,
    change: ReloadChange,
}

/// Always an edit with an undo step of its own: what is brought in unasked can be undone.
struct ReloadChange {
    prepared: Box<PreparedEdit>,
    tracked: Option<TrackedText>,
    line_endings: LineEndings,
}

/// The version of a document's file that an examination started from. What was found is applied
/// only while the document still has exactly that version ([`App::external_origin_holds`]).
///
/// The text's revision is deliberately not part of it: that a file was deleted or changed stays
/// true while the user goes on typing. A prepared reload checks the revision on its own.
#[derive(Clone)]
pub struct ExternalOrigin {
    document: DocumentId,
    base: LoadedFile,
}

impl ExternalOrigin {
    pub fn document(&self) -> DocumentId {
        self.document
    }

    /// Whether `fingerprint` shows the very content the document's file had.
    pub fn has_content_of(&self, fingerprint: &FileFingerprint) -> bool {
        fingerprint.sha256 == Some(self.base.baseline_sha256_raw())
    }
}

/// Where the positions of the old text are in the new one.
#[derive(Clone, Debug)]
pub struct PositionMap {
    /// Changed ranges, ascending: old and new bytes. Each starts at a line start on both sides.
    hunks: Vec<(Range<usize>, Range<usize>)>,
    before: Snapshot,
    after: Snapshot,
}

impl PositionMap {
    /// The position in the new text that stands for `at`: text that did not change keeps its
    /// place, and a position inside a changed part keeps its line and column as far as they
    /// exist. Always a valid position of the new text.
    pub fn map(&self, at: BytePos) -> BytePos {
        let index = self
            .hunks
            .partition_point(|(old, _)| old.end < at.0 || (old.end == at.0 && !old.is_empty()));
        let end = self.before.byte_len();
        // A position at the very end of the text belongs to a change that reaches the end.
        let index = if at.0 == end && index > 0 && self.hunks[index - 1].0.end == end {
            index - 1
        } else {
            index
        };
        let mapped = match self.hunks.get(index) {
            Some((old, new)) if old.start <= at.0 && !old.is_empty() => self.inside(old, new, at.0),
            // Lines put in right before the position: it stays with the text after them.
            Some((old, new)) if old.start == at.0 && at.0 != end => new.end,
            _ => {
                let (old_end, new_end) = index
                    .checked_sub(1)
                    .and_then(|i| self.hunks.get(i))
                    .map_or((0, 0), |(old, new)| (old.end, new.end));
                new_end + at.0.saturating_sub(old_end)
            }
        };
        self.valid(mapped)
    }

    fn inside(&self, old: &Range<usize>, new: &Range<usize>, at: usize) -> usize {
        let line_of = |snapshot: &Snapshot, at: usize| {
            snapshot.byte_to_line(BytePos(at)).map_or(0, |line| line.0)
        };
        let old_line = line_of(&self.before, at);
        let offset = old_line - line_of(&self.before, old.start);
        let Ok(old_range) = self.before.line_range(LineIndex(old_line), false) else {
            return new.start;
        };
        let new_line = line_of(&self.after, new.start) + offset;
        let Ok(new_range) = self.after.line_range(LineIndex(new_line), false) else {
            return new.end;
        };
        if new_range.start.0 > new.end
            || (new_range.start.0 == new.end && new.end != self.after.byte_len())
        {
            return new.end;
        }
        let column = at - old_range.start.0;
        let old_len = old_range.end.0 - old_range.start.0;
        let new_len = new_range.end.0 - new_range.start.0;
        let column = if old_len.max(new_len) <= LINE_COMPARE_MAX_BYTES
            && let Ok(old_text) = self.before.text(old_range)
            && let Ok(new_text) = self.after.text(new_range.clone())
        {
            let prefix = common_prefix(old_text.as_bytes(), new_text.as_bytes());
            let suffix = common_suffix(
                &old_text.as_bytes()[prefix..],
                &new_text.as_bytes()[prefix..],
            );
            if column <= prefix {
                column
            } else if old_len - column <= suffix {
                new_len - (old_len - column)
            } else {
                column.min(new_len - suffix)
            }
        } else {
            column.min(new_len)
        };
        new_range.start.0 + column
    }

    /// The nearest caret position at or before `at` (a character and grapheme boundary that
    /// does not split a CRLF).
    fn valid(&self, at: usize) -> BytePos {
        let mut at = at.min(self.after.byte_len());
        while at > 0 && self.after.validate_position(BytePos(at)).is_err() {
            at -= 1;
        }
        if let Ok(Some(previous)) = self.after.previous_grapheme(BytePos(at))
            && let Ok(Some(next)) = self.after.next_grapheme(previous)
            && next.0 > at
        {
            return previous;
        }
        BytePos(at)
    }

    fn selections(&self, selections: &[Selection]) -> Vec<Selection> {
        selections
            .iter()
            .map(|s| Selection {
                anchor: self.map(s.anchor),
                head: self.map(s.head),
            })
            .collect()
    }

    /// The line start at or before the mapped position, for a scroll position.
    pub fn map_line_start(&self, at: BytePos) -> BytePos {
        let mapped = self.map(at);
        // A scroll position inside a wrapped line keeps its place; a line start stays one.
        let at_line_start = self
            .before
            .byte_to_line(at)
            .and_then(|line| self.before.line_range(line, false))
            .is_ok_and(|range| range.start == at);
        if at_line_start
            && let Ok(line) = self.after.byte_to_line(mapped)
            && let Ok(range) = self.after.line_range(line, false)
        {
            return range.start;
        }
        mapped
    }
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    a.iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

/// The changes that turn `before` into `after`, each from line start to line start: the common
/// lines at both ends are left out, and a small middle part is split further.
fn changed_ranges(before: &Snapshot, after: &str) -> Vec<(Range<usize>, Range<usize>)> {
    let chunks: Vec<&str> = before.chunks().collect();
    let new = after.as_bytes();
    let old_len = before.byte_len();
    let mut prefix = 0;
    for chunk in &chunks {
        let same = common_prefix(chunk.as_bytes(), &new[prefix..]);
        prefix += same;
        if same < chunk.len() {
            break;
        }
    }
    if prefix == old_len && prefix == new.len() {
        return Vec::new();
    }
    // A line start after `\n`, or after a `\r` that no `\n` follows, in both texts.
    let line_start = |before_byte: Option<u8>, next: [Option<u8>; 2]| match before_byte {
        None | Some(b'\n') => true,
        Some(b'\r') => next.iter().all(|byte| *byte != Some(b'\n')),
        _ => false,
    };
    let old_next = (prefix < old_len).then(|| chunk_byte(&chunks, old_len, old_len - prefix));
    let mut start = prefix;
    while start > 0
        && !line_start(
            Some(new[start - 1]),
            if start == prefix {
                [new.get(start).copied(), old_next]
            } else {
                [Some(new[start]), None]
            },
        )
    {
        start -= 1;
    }
    let room = (old_len - start).min(new.len() - start);
    let mut suffix = 0;
    for chunk in chunks.iter().rev() {
        let bytes = chunk.as_bytes();
        let limit = room - suffix;
        let take = bytes.len().min(limit);
        let same = common_suffix(
            &bytes[bytes.len() - take..],
            &new[new.len() - suffix - take..new.len() - suffix],
        );
        suffix += same;
        if same < bytes.len() {
            break;
        }
    }
    // Only a tail that starts at a line start on both sides is left out.
    let starts_line = |suffix: usize| {
        if suffix == 0 {
            return true;
        }
        let (old, new_at) = (old_len - suffix, new.len() - suffix);
        let next = [Some(new[new_at]), None];
        let previous_old = (old > start).then(|| chunk_byte(&chunks, old_len, suffix + 1));
        let previous_new = (new_at > start).then(|| new[new_at - 1]);
        line_start(previous_old, next) && line_start(previous_new, next)
    };
    while suffix > 0 && !starts_line(suffix) {
        // Inside the common tail both texts are the same: go to the next line break.
        let tail = &new[new.len() - suffix..];
        let step = tail
            .iter()
            .position(|byte| matches!(byte, b'\n' | b'\r'))
            .map_or(tail.len(), |at| at + 1);
        suffix -= step;
    }
    let (old_mid, new_mid) = (start..old_len - suffix, start..new.len() - suffix);
    if old_mid.len().max(new_mid.len()) <= FINE_DIFF_MAX_BYTES
        && !old_mid.is_empty()
        && !new_mid.is_empty()
        && let Ok(old_text) = before.text(BytePos(old_mid.start)..BytePos(old_mid.end))
    {
        let options = DiffOptions::default();
        let budget = DiffBudget {
            max_edit_distance: 2_000,
            max_steps: 4_000_000,
            max_memory_bytes: 16 * 1024 * 1024,
            max_intraline_pairs: 0,
            max_hunks: 5_000,
            max_duration_ms: Some(200),
            ..DiffBudget::default()
        };
        let result = compute_diff(
            &old_text,
            &after[new_mid.clone()],
            options,
            budget,
            None,
            DiffContext::default(),
        );
        // Used only when it is complete and says exactly the same as the two texts.
        if result.meta.completeness.is_complete() && !result.hunks.is_empty() {
            let fine: Vec<_> = result
                .hunks
                .iter()
                .map(|hunk| {
                    (
                        start + hunk.left_bytes.start.0..start + hunk.left_bytes.end.0,
                        start + hunk.right_bytes.start.0..start + hunk.right_bytes.end.0,
                    )
                })
                .collect();
            if covers(&fine, &old_mid, &new_mid, &old_text, after) {
                return fine;
            }
        }
    }
    vec![(old_mid, new_mid)]
}

/// The byte `back` bytes before the end of the chunks' text.
fn chunk_byte(chunks: &[&str], len: usize, back: usize) -> u8 {
    let mut end = len;
    for chunk in chunks.iter().rev() {
        let start = end - chunk.len();
        if len - back >= start {
            return chunk.as_bytes()[len - back - start];
        }
        end = start;
    }
    0
}

/// True when `hunks` are ordered, separate and leave only equal text between them.
fn covers(
    hunks: &[(Range<usize>, Range<usize>)],
    old_mid: &Range<usize>,
    new_mid: &Range<usize>,
    old_text: &str,
    after: &str,
) -> bool {
    let (mut old_at, mut new_at) = (old_mid.start, new_mid.start);
    let last = (old_mid.end..old_mid.end, new_mid.end..new_mid.end);
    let mut previous_start = None;
    for (old, new) in hunks.iter().chain(std::iter::once(&last)) {
        let same = old.start >= old_at
            && new.start >= new_at
            && old.start - old_at == new.start - new_at
            && old_text.get(old_at - old_mid.start..old.start - old_mid.start)
                == after.get(new_at..new.start);
        if !same || previous_start == Some(old.start) && !std::ptr::eq(old, &last.0) {
            return false;
        }
        previous_start = Some(old.start);
        (old_at, new_at) = (old.end, new.end);
    }
    true
}

/// True when saving `tracked` would write exactly `bytes`.
fn saves_exactly(tracked: &TrackedText, bytes: &[u8]) -> bool {
    let mut at = 0usize;
    let streamed = tracked.stream_for_save(&mut |part: &[u8]| {
        if bytes.get(at..at + part.len()) == Some(part) {
            at += part.len();
            Ok(())
        } else {
            Err(std::io::ErrorKind::InvalidData.into())
        }
    });
    streamed.is_ok() && at == bytes.len()
}

/// Encodings whose one-byte ASCII text reads the same in UTF-8.
fn ascii_compatible(encoding: Encoding) -> bool {
    matches!(
        encoding,
        Encoding::ShiftJis | Encoding::Cp932 | Encoding::EucJp | Encoding::Iso2022Jp
    )
}

impl ExternalInspect {
    pub fn document(&self) -> DocumentId {
        self.document
    }

    /// Examines the file and prepares what follows from it. Reads the file (and may take long
    /// for a large one): never call it on the GUI thread.
    pub fn run(self) -> ExternalFinding {
        let path = self.base.path().to_path_buf();
        if DiskLook::at(&path) != self.look {
            return ExternalFinding::Unstable;
        }
        let stable = || DiskLook::at(&path) == self.look;
        let attention = |kind, fingerprint| ExternalFinding::Attention { kind, fingerprint };
        let stamp = match self.look {
            DiskLook::Missing => return attention(ExternalChangeKind::Deleted, None),
            DiskLook::Unknown => return ExternalFinding::Unstable,
            DiskLook::Unsafe => {
                let fingerprint = FileFingerprint::capture(&path, 0).ok();
                return attention(ExternalChangeKind::SymlinkOrUnsafeChanged, fingerprint);
            }
            DiskLook::Present(stamp) => stamp,
        };
        let Ok(fingerprint) =
            FileFingerprint::capture(&path, momiji_storage::DEFAULT_HASH_THRESHOLD_BYTES)
        else {
            return ExternalFinding::Unstable;
        };
        if !stable() {
            return ExternalFinding::Unstable;
        }
        let base_stamp = self.base.disk_stamp();
        if fingerprint.sha256 == Some(self.base.baseline_sha256_raw()) {
            let same_attributes = base_stamp.is_some_and(|base| {
                (base.mode, base.uid, base.gid) == (stamp.mode, stamp.uid, stamp.gid)
            });
            if !same_attributes {
                return attention(
                    ExternalChangeKind::PermissionsOrAttributesChanged,
                    Some(fingerprint),
                );
            }
            return match self
                .base
                .rebound_to_same_content(&crate::mount_runtime::AppMountProbe)
            {
                Ok(file) if file.disk_stamp() == Some(stamp) => {
                    ExternalFinding::SameContent(Box::new(ExternalRebind {
                        document: self.document,
                        base: self.base,
                        file,
                        fingerprint,
                    }))
                }
                Ok(_) => ExternalFinding::Unstable,
                Err(_) if !stable() => ExternalFinding::Unstable,
                Err(_) => attention(
                    ExternalChangeKind::SymlinkOrUnsafeChanged,
                    Some(fingerprint),
                ),
            };
        }
        let kind = match base_stamp {
            Some(base) if base.ino != stamp.ino || base.dev != stamp.dev => {
                ExternalChangeKind::ReplacedAtomically
            }
            Some(base) if base.size == stamp.size => ExternalChangeKind::ContentModifiedSameSize,
            _ => ExternalChangeKind::ContentModified,
        };
        if !self.reload || fingerprint.sha256.is_none() || stamp.size > AUTO_RELOAD_MAX_BYTES {
            return attention(kind, Some(fingerprint));
        }
        let encoding = self.base.decoded().encoding();
        // A read-only document (it waits for the user to choose its encoding) takes no edit.
        if self.read_only || self.base.decoded().is_read_only() {
            return attention(kind, Some(fingerprint));
        }
        let loaded = LoadedFile::open_limited_matching_fingerprint(
            &path,
            Some(encoding),
            AUTO_RELOAD_MAX_BYTES,
            &fingerprint,
        )
        .and_then(|file| {
            // Plain ASCII reads as UTF-8; the document keeps the encoding it has.
            if file.decoded().encoding() != encoding
                && ascii_compatible(encoding)
                && file.decoded().text().is_ascii()
            {
                file.reinterpret_encoding(Some(encoding), &crate::mount_runtime::AppMountProbe)
            } else {
                Ok(file)
            }
        });
        let file = match loaded {
            Ok(file) => file,
            Err(_) if !stable() => return ExternalFinding::Unstable,
            Err(_) => return attention(kind, Some(fingerprint)),
        };
        if file.disk_stamp() != Some(stamp)
            || fingerprint.sha256 != Some(file.baseline_sha256_raw())
        {
            return ExternalFinding::Unstable;
        }
        // The mount must be the one the document was opened from.
        if file.mount_identity() != self.base.mount_identity() {
            return attention(
                ExternalChangeKind::SymlinkOrUnsafeChanged,
                Some(fingerprint),
            );
        }
        match self.prepare(file, fingerprint.clone()) {
            Some(reload) => ExternalFinding::Reload(Box::new(reload)),
            None => attention(kind, Some(fingerprint)),
        }
    }

    /// `None`: the change cannot be brought in as one undo step (another encoding or byte order
    /// mark, a read-only document, a change too large for the undo history or for what the
    /// following documents may keep), or what the document would save could differ from the file.
    fn prepare(self, file: LoadedFile, fingerprint: FileFingerprint) -> Option<ExternalReload> {
        let same_reading = file.decoded().encoding() == self.base.decoded().encoding()
            && file.decoded().has_bom() == self.base.decoded().has_bom()
            && !file.decoded().is_read_only();
        if !same_reading {
            return None;
        }
        let text = file.decoded().text();
        let (change, map) = self.prepare_edit(&file, text.as_ref())?;
        drop(text);
        Some(ExternalReload {
            document: self.document,
            base: self.base,
            file,
            fingerprint,
            map,
            change,
        })
    }

    fn prepare_edit(&self, file: &LoadedFile, text: &str) -> Option<(ReloadChange, PositionMap)> {
        let hunks = changed_ranges(&self.snapshot, text);
        // Before any text is copied: the step itself, then what the document would keep.
        let step = hunks
            .iter()
            .map(|(old, new)| old.len().saturating_add(new.len()))
            .fold(0usize, usize::saturating_add);
        let source = self.tracked.as_ref().map_or(0, TrackedText::source_len);
        let needed = step.saturating_add(source).saturating_add(self.kept);
        if !self.limits.retains_entry(step) || needed > self.room {
            return None;
        }
        let transaction = Transaction {
            edits: hunks
                .iter()
                .map(|(old, new)| Edit {
                    range: BytePos(old.start)..BytePos(old.end),
                    replacement: text[new.clone()].to_owned(),
                })
                .collect(),
            selections: None,
        };
        PreparedEdit::precheck(&self.snapshot, &self.selections, self.limits, &transaction).ok()?;
        let tracked = match self.tracked.clone() {
            Some(tracked) => {
                let tracked = tracked_after(tracked, &self.snapshot, &transaction).ok()?;
                if needed.saturating_add(tracked.edit_bytes()) > self.room
                    || !saves_exactly(&tracked, file.decoded().original_bytes())
                {
                    return None;
                }
                Some(tracked)
            }
            // A document made in the editor is saved as plain UTF-8.
            None if text.as_bytes() == file.decoded().original_bytes() => None,
            None => return None,
        };
        let prepared = PreparedEdit::prepare(
            &self.snapshot,
            &self.selections,
            self.limits,
            transaction,
            true,
            &|| false,
        )
        .ok()?;
        // The same text with other bytes cannot happen here (`saves_exactly`); without a change
        // of the text there is nothing to apply.
        let after = prepared.snapshot_after()?;
        let map = PositionMap {
            hunks,
            before: self.snapshot.clone(),
            after: after.clone(),
        };
        let prepared = prepared
            .with_selections_after(map.selections(&self.selections))
            .ok()?;
        let line_endings = next_line_endings(
            self.line_endings,
            &self.snapshot,
            &after,
            &prepared.applied(),
        );
        Some((
            ReloadChange {
                prepared: Box::new(prepared),
                tracked,
                line_endings,
            },
            map,
        ))
    }
}

impl App {
    /// The open documents among `views` that have a local file, each once (with the first view
    /// given for it). A document whose save is running is left out, and so is one shown
    /// read-only on purpose (a comparison snapshot).
    pub fn external_targets(&self, views: impl IntoIterator<Item = ViewId>) -> Vec<ExternalTarget> {
        let mut seen = std::collections::BTreeSet::new();
        let mut targets = Vec::new();
        for id in views {
            let Ok(view) = self.view(id) else { continue };
            let document = view.document;
            if !seen.insert(document) {
                continue;
            }
            let Ok(entry) = self.document(document) else {
                continue;
            };
            let Some(file) = entry.storage.loaded_file() else {
                continue;
            };
            let shown_read_only = entry.editor.is_read_only() && !file.decoded().is_read_only();
            if entry.storage.save_pending() || file.mount_identity().is_network() || shown_read_only
            {
                continue;
            }
            let Some(stamp) = file.disk_stamp() else {
                continue;
            };
            targets.push(ExternalTarget {
                document,
                view: id,
                path: file.path().to_path_buf(),
                baseline: DiskLook::Present(stamp),
                reloadable: reloadable(entry),
                revision: entry.editor.revision(),
                missing: entry.storage.missing_saved().is_some(),
            });
        }
        targets
    }

    /// Takes `document`'s state for a background inspection of the on-disk version `look`.
    /// With `auto_reload` the new text is prepared when the document may be reloaded; without
    /// it, or with unsaved edits, only the kind of the change is found.
    pub fn external_inspect_begin(
        &self,
        document: DocumentId,
        look: DiskLook,
        auto_reload: bool,
    ) -> Result<Option<ExternalInspect>, AppError> {
        let entry = self.document(document)?;
        if entry.storage.save_pending() {
            return Ok(None);
        }
        let Some(base) = entry.storage.loaded_file().cloned() else {
            return Ok(None);
        };
        let snapshot = entry.editor.snapshot();
        Ok(Some(ExternalInspect {
            document,
            base,
            look,
            reload: auto_reload && reloadable(entry),
            room: self.external_room(document),
            selections: entry.editor.selections().to_vec(),
            limits: entry.editor.history_limits(),
            tracked: entry.storage.tracked_at(snapshot.revision())?,
            line_endings: entry.storage.current_line_endings(),
            read_only: entry.editor.is_read_only(),
            kept: if entry.storage.only_followed_steps(&entry.editor) {
                // All older steps can go; the state before the new step stays with it.
                entry
                    .storage
                    .tracked_at(snapshot.revision())?
                    .map_or(0, |tracked| tracked.kept_bytes())
            } else {
                entry.storage.steps_bytes(&entry.editor)
            },
            snapshot,
        }))
    }

    /// What `document` is compared with now, to check later that it still is.
    pub fn external_origin(&self, document: DocumentId) -> Option<ExternalOrigin> {
        let base = self.document(document).ok()?.storage.loaded_file()?.clone();
        Some(ExternalOrigin { document, base })
    }

    /// The file of `document` and the on-disk version of it the document has.
    pub fn external_disk_version(&self, document: DocumentId) -> Option<(PathBuf, DiskLook)> {
        let file = self.document(document).ok()?.storage.loaded_file()?;
        let stamp = file.disk_stamp()?;
        Some((file.path().to_path_buf(), DiskLook::Present(stamp)))
    }

    /// Whether what was found for `origin` still is about the document's file: the document is
    /// open, no save of it is running, and it has the same file in the same on-disk version, read
    /// in the same way (not saved, saved elsewhere, reloaded or read anew since).
    pub fn external_origin_holds(&self, origin: &ExternalOrigin) -> bool {
        self.document(origin.document)
            .is_ok_and(|entry| same_generation(entry, &origin.base).is_ok())
    }

    /// What `document` may keep for following its file, beside the others that do.
    fn external_room(&self, document: DocumentId) -> usize {
        let others = self
            .documents
            .iter()
            .filter(|(id, entry)| **id != document && entry.storage.followed())
            .map(|(_, entry)| entry.storage.retained_bytes(&entry.editor))
            .fold(0, usize::saturating_add);
        FOLLOW_RETAINED_MAX_BYTES
            .saturating_sub(others)
            .min(FOLLOW_DOCUMENT_MAX_BYTES)
    }

    #[cfg(feature = "gui-test")]
    pub(crate) fn external_kept_for_test(&self, document: DocumentId) -> usize {
        self.document(document)
            .map_or(0, |entry| entry.storage.retained_bytes(&entry.editor))
    }

    /// Binds the document to the new on-disk version of the same content. Nothing the user sees
    /// changes; unsaved edits stay unsaved.
    pub fn external_rebind_commit(&mut self, rebind: ExternalRebind) -> Result<(), AppError> {
        let entry = self.document_mut(rebind.document)?;
        same_generation(entry, &rebind.base)?;
        entry.storage.rebind_file(rebind.file);
        self.external_clear_missing(rebind.document)?;
        Ok(())
    }

    /// Applies a prepared reload, only if the document still is exactly where the preparation
    /// started: no unsaved edits, no redo steps, no composition, no save in progress, the same
    /// on-disk baseline, revision and selections. Otherwise nothing changes.
    pub fn external_reload_commit(
        &mut self,
        reload: ExternalReload,
    ) -> Result<PositionMap, AppError> {
        let document = reload.document;
        self.require_no_composition(document)?;
        let entry = self.document(document)?;
        same_generation(entry, &reload.base)?;
        if !reloadable(entry) {
            return Err(AppError::ReloadWouldDiscardChanges);
        }
        self.arbitrate_document_mutation(document, DocumentMutationKind::Reload)?;
        let map = reload.map;
        let room = self.external_room(document);
        let entry = self.document_mut(document)?;
        let only_followed = entry.storage.only_followed_steps(&entry.editor);
        let ReloadChange {
            prepared,
            tracked,
            line_endings,
        } = reload.change;
        let before = entry.editor.revision();
        let applied = entry.editor.commit_prepared(*prepared)?;
        entry
            .storage
            .track_edit(&entry.editor, before, applied.revision, tracked);
        entry.storage.set_line_endings(line_endings);
        entry.editor.mark_saved(applied.revision)?;
        entry.storage.adopt_external(reload.file);
        // Older changes from the file make room for this one.
        // (More at a time each round: the sizes of up to 1,024 steps are added up every time.)
        let mut steps = 1;
        while only_followed && entry.storage.retained_bytes(&entry.editor) > room {
            let gone = (0..steps)
                .take_while(|_| entry.editor.forget_oldest_undo())
                .count();
            if gone == 0 {
                break;
            }
            entry.storage.prune(&entry.editor);
            steps *= 2;
        }
        entry.storage.set_followed(&entry.editor, only_followed);
        let snapshot = entry.editor.snapshot();
        entry.jump_history.rebase(&applied, &snapshot);
        entry.modified_lines.rebase(&applied, &snapshot);
        entry.bookmarks = entry.bookmarks.remapped(&snapshot, |at| map.map(at));
        let snapshot = self.document(document)?.editor.snapshot();
        for view in self.views.values_mut().filter(|v| v.document == document) {
            view.viewport = view.viewport.and_then(|anchor| {
                snapshot
                    .anchor(
                        map.map_line_start(anchor.position),
                        momiji_core::AnchorAffinity::Before,
                    )
                    .ok()
            });
        }
        Ok(map)
    }

    /// The document's file is missing: the document counts as unsaved until the file is back or
    /// the document is saved somewhere, because it may hold the only copy. Returns whether this
    /// changed anything.
    pub fn external_mark_missing(&mut self, document: DocumentId) -> Result<bool, AppError> {
        let entry = self.document_mut(document)?;
        if entry.storage.missing_saved().is_some() || entry.storage.save_pending() {
            return Ok(false);
        }
        let saved = entry.editor.saved_revision();
        entry.storage.set_missing_saved(Some(saved));
        entry.editor.mark_unsaved();
        Ok(true)
    }

    /// The file of a document marked by [`Self::external_mark_missing`] is back: the document is
    /// again compared with what it was loaded from or saved as.
    pub fn external_clear_missing(&mut self, document: DocumentId) -> Result<bool, AppError> {
        let entry = self.document_mut(document)?;
        let Some(saved) = entry.storage.missing_saved() else {
            return Ok(false);
        };
        entry.editor.mark_saved(saved)?;
        entry.storage.set_missing_saved(None);
        Ok(true)
    }
}

/// No unsaved edits and no redo steps. A document that counts as unsaved only because its file
/// was gone is compared with the revision it had on disk.
fn reloadable(entry: &OpenEntry) -> bool {
    let unedited = match entry.storage.missing_saved() {
        Some(saved) => entry.editor.revision() == saved,
        None => !entry.editor.is_dirty(),
    };
    unedited && entry.editor.redo_depth() == 0
}

fn same_generation(entry: &OpenEntry, base: &LoadedFile) -> Result<(), AppError> {
    if entry.storage.save_pending() {
        return Err(AppError::SaveInProgress);
    }
    if !entry.storage.loaded_file().is_some_and(|file| {
        let (now, then) = (file.decoded(), base.decoded());
        file.is_same_generation(base)
            && now.encoding() == then.encoding()
            && now.has_bom() == then.has_bom()
            && now.is_read_only() == then.is_read_only()
    }) {
        return Err(AppError::ReloadTargetMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpenDocument;
    use crate::{CommandArgs, CommandId, Mode};
    use momiji_core::Document;
    use std::fs;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("momiji-ext-{}-{n}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn file(&self, name: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
        /// Writes a temporary file and renames it over `name`, as careful writers do.
        fn replace(&self, name: &str, bytes: impl AsRef<[u8]>) {
            let temporary = self.file(&format!("{name}.tmp"), bytes);
            fs::rename(temporary, self.0.join(name)).unwrap();
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open(app: &mut App, path: &std::path::Path) -> (DocumentId, ViewId) {
        let document = app
            .attach_opened(OpenDocument::load(path, None).unwrap())
            .unwrap();
        let view = app.add_view(document, Mode::Text).unwrap();
        app.focus(view).unwrap();
        (document, view)
    }

    /// As closing the last tab of a document does.
    fn close(app: &mut App, (document, view): (DocumentId, ViewId)) {
        app.views.remove(&view).unwrap();
        app.documents.remove(&document).unwrap();
    }

    fn text(app: &App, view: ViewId) -> String {
        app.snapshot(view).unwrap().chunks().collect()
    }

    fn inspect(app: &App, view: ViewId, path: &std::path::Path) -> ExternalFinding {
        let document = app.view(view).unwrap().document;
        app.external_inspect_begin(document, DiskLook::at(path), true)
            .unwrap()
            .unwrap()
            .run()
    }

    fn reload(app: &mut App, view: ViewId, path: &std::path::Path) -> PositionMap {
        match inspect(app, view, path) {
            ExternalFinding::Reload(reload) => app.external_reload_commit(*reload).unwrap(),
            _ => panic!("a reload was expected"),
        }
    }

    fn insert(app: &mut App, view: ViewId, text: &str) {
        app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(text.into()),
        )
        .unwrap();
    }

    fn select(app: &mut App, view: ViewId, anchor: usize, head: usize) {
        app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![Selection {
                anchor: BytePos(anchor),
                head: BytePos(head),
            }]),
        )
        .unwrap();
    }

    fn map_of(old: &str, new: &str) -> PositionMap {
        let before = Document::new(old).snapshot();
        PositionMap {
            hunks: changed_ranges(&before, new),
            before,
            after: Document::new(new).snapshot(),
        }
    }

    #[test]
    fn changed_ranges_rebuild_the_new_text_for_many_shapes() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let pieces = [
            "a\n",
            "b\n",
            "日本\n",
            "x\r\n",
            "\r\n",
            "\n",
            "c\r",
            "\r",
            "e\u{301}z\n",
            "tail",
            "😀",
        ];
        for _ in 0..4_000 {
            let old: Vec<&str> = (0..next(12)).map(|_| pieces[next(pieces.len())]).collect();
            let mut new = old.clone();
            for _ in 0..next(4) {
                let at = next(new.len() + 1);
                match next(3) {
                    0 => new.insert(at, pieces[next(pieces.len())]),
                    1 if at < new.len() => {
                        new.remove(at);
                    }
                    _ if at < new.len() => new[at] = pieces[next(pieces.len())],
                    _ => {}
                }
            }
            let (old, new) = (old.concat(), new.concat());
            let map = map_of(&old, &new);
            let (mut rebuilt, mut at) = (String::new(), 0);
            for (before, after) in &map.hunks {
                rebuilt.push_str(&old[at..before.start]);
                rebuilt.push_str(&new[after.clone()]);
                at = before.end;
            }
            rebuilt.push_str(&old[at..]);
            assert_eq!(rebuilt, new, "{old:?} -> {new:?}: {:?}", map.hunks);
            // A core edit accepts the ranges, and every position has a valid counterpart.
            let mut document = Document::new(&old);
            let snapshot = document.snapshot();
            let edits = map
                .hunks
                .iter()
                .map(|(before, after)| Edit {
                    range: BytePos(before.start)..BytePos(before.end),
                    replacement: new[after.clone()].to_owned(),
                })
                .collect();
            document
                .apply(
                    Transaction {
                        edits,
                        selections: None,
                    },
                    snapshot.revision(),
                )
                .unwrap_or_else(|e| panic!("{e}: {old:?} -> {new:?}: {:?}", map.hunks));
            for at in 0..=old.len() {
                if snapshot.validate_position(BytePos(at)).is_ok() {
                    let mapped = map.map(BytePos(at));
                    assert!(map.after.validate_position(mapped).is_ok());
                    // Text outside the changes keeps its place exactly.
                    if let Some(c) = old[at..].chars().next()
                        && !map.hunks.iter().any(|(b, _)| b.contains(&at))
                    {
                        let there = new[mapped.0..].chars().next();
                        assert!(
                            there == Some(c) || there.is_some_and(|t| t != c && c == '\u{301}')
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn positions_keep_line_and_column_around_changes() {
        // Lines put in before the caret: the caret stays with its text.
        assert_eq!(
            map_of("a\nbc\n", "new\na\nbc\n").map(BytePos(3)),
            BytePos(7)
        );
        // The caret at the start of the line the new lines go in front of.
        assert_eq!(map_of("a\nb\n", "a\nnew\nb\n").map(BytePos(2)), BytePos(6));
        // Text added after the caret's line, and at the end of the file.
        assert_eq!(
            map_of("a\nbc\n", "a\nbc\nnew\n").map(BytePos(3)),
            BytePos(3)
        );
        assert_eq!(map_of("abc", "abc\nnew\n").map(BytePos(3)), BytePos(3));
        // The line itself changed before, and after, the caret.
        assert_eq!(
            map_of("x = one; y\n", "xyz = one; y\n").map(BytePos(9)),
            BytePos(11)
        );
        assert_eq!(
            map_of("one two\n", "one three\n").map(BytePos(3)),
            BytePos(3)
        );
        // The caret's line went away.
        assert_eq!(map_of("a\nb\nc\n", "a\nc\n").map(BytePos(2)), BytePos(2));
        assert_eq!(map_of("a\nb\nc", "").map(BytePos(4)), BytePos(0));
    }

    #[test]
    fn unmodified_document_is_reloaded_as_one_undo_step_with_positions() {
        let dir = Dir::new();
        let path = dir.file("a.txt", "one\ntwo\nthree\nfour\n");
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        // "th|ree" selected from 8 to 10, a bookmark on "four".
        select(&mut app, view, 8, 10);
        let snapshot = app.snapshot(view).unwrap();
        app.document_mut(document)
            .unwrap()
            .bookmarks
            .toggle(&snapshot, LineIndex(3))
            .unwrap();
        dir.replace("a.txt", "zero\none\nTWO\nthree\nfour\n");
        reload(&mut app, view, &path);
        assert_eq!(text(&app, view), "zero\none\nTWO\nthree\nfour\n");
        let state = app.view_state(view).unwrap();
        assert!(!state.dirty);
        assert_eq!(state.selections[0].range(), BytePos(13)..BytePos(15));
        let entry = app.document(document).unwrap();
        assert_eq!(
            entry.bookmarks.lines(&entry.editor.snapshot()),
            vec![LineIndex(4)]
        );
        assert!(
            entry
                .modified_lines
                .lines(&entry.editor.snapshot())
                .is_empty()
        );
        app.external_check(view).unwrap().unwrap().run().unwrap();
        // Undo gives the old text back (now unsaved); redo is the file's text again (saved).
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(text(&app, view), "one\ntwo\nthree\nfour\n");
        assert!(app.view_state(view).unwrap().dirty);
        app.dispatch(view, CommandId::Redo, CommandArgs::None)
            .unwrap();
        assert!(!app.view_state(view).unwrap().dirty);
    }

    #[test]
    fn unsaved_edits_and_redo_steps_are_never_replaced() {
        let dir = Dir::new();
        let path = dir.file("a.txt", "one\n");
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        insert(&mut app, view, "mine ");
        dir.replace("a.txt", "theirs\n");
        let finding = inspect(&app, view, &path);
        assert!(matches!(
            finding,
            ExternalFinding::Attention {
                kind: ExternalChangeKind::ReplacedAtomically,
                fingerprint: Some(_)
            }
        ));
        assert_eq!(text(&app, view), "mine one\n");
        // Undone back to the saved text: a redo step is left, which a reload would drop.
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert!(!app.view_state(view).unwrap().dirty);
        assert!(matches!(
            inspect(&app, view, &path),
            ExternalFinding::Attention { .. }
        ));
        // The save is still refused, as before.
        let job = app
            .prepare_save(app.view(view).unwrap().document, None)
            .unwrap();
        assert!(app.complete_save(job.run()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"theirs\n");
        let _ = document;
    }

    #[test]
    fn a_prepared_reload_is_dropped_when_anything_moved() {
        let dir = Dir::new();
        let path = dir.file("a.txt", "one\n");
        let mut app = App::default();
        let (_, view) = open(&mut app, &path);
        let prepared = |app: &App, dir: &Dir, bytes: &str| {
            dir.replace("a.txt", bytes);
            match inspect(app, view, &path) {
                ExternalFinding::Reload(reload) => reload,
                _ => panic!("a reload was expected"),
            }
        };
        // Edited meanwhile.
        let late = prepared(&app, &dir, "two\n");
        insert(&mut app, view, "x");
        assert!(app.external_reload_commit(*late).is_err());
        assert_eq!(text(&app, view), "xone\n");
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        // The caret moved meanwhile (a new document without redo steps).
        let other = dir.file("b.txt", "one\n");
        let (_, second) = open(&mut app, &other);
        dir.replace("b.txt", "two\n");
        let ExternalFinding::Reload(late) = inspect(&app, second, &other) else {
            panic!("a reload was expected")
        };
        select(&mut app, second, 1, 1);
        assert!(app.external_reload_commit(*late).is_err());
        assert_eq!(text(&app, second), "one\n");
        // A newer reload was applied meanwhile: the older one no longer fits.
        let ExternalFinding::Reload(older) = inspect(&app, second, &other) else {
            panic!("a reload was expected")
        };
        dir.replace("b.txt", "three\n");
        reload(&mut app, second, &other);
        assert!(app.external_reload_commit(*older).is_err());
        assert_eq!(text(&app, second), "three\n");
        // The document was saved under another name meanwhile.
        dir.replace("b.txt", "four\n");
        let ExternalFinding::Reload(late) = inspect(&app, second, &other) else {
            panic!("a reload was expected")
        };
        let job = app
            .prepare_save(
                app.view(second).unwrap().document,
                Some(dir.0.join("c.txt")),
            )
            .unwrap();
        app.complete_save(job.run()).unwrap();
        assert!(app.external_reload_commit(*late).is_err());
        assert_eq!(text(&app, second), "three\n");
    }

    #[test]
    fn composition_blocks_a_reload() {
        let dir = Dir::new();
        let path = dir.file("a.txt", "one\n");
        let mut app = App::default();
        let (_, view) = open(&mut app, &path);
        dir.replace("a.txt", "two\n");
        let ExternalFinding::Reload(reload) = inspect(&app, view, &path) else {
            panic!("a reload was expected")
        };
        app.ime_set_marked(view, None, "にほ", None).unwrap();
        assert!(matches!(
            app.external_reload_commit(*reload),
            Err(AppError::CompositionInProgress)
        ));
        assert_eq!(text(&app, view), "one\n");
    }

    #[cfg(unix)]
    #[test]
    fn same_content_rebinds_and_attributes_are_reported() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new();
        let path = dir.file("a.txt", "one\n");
        let mut app = App::default();
        let (_, view) = open(&mut app, &path);
        insert(&mut app, view, "mine ");
        // Replaced by the same bytes (Git, a formatter): nothing to decide, even when dirty.
        dir.replace("a.txt", "one\n");
        let ExternalFinding::SameContent(rebind) = inspect(&app, view, &path) else {
            panic!("the same content was expected")
        };
        app.external_rebind_commit(*rebind).unwrap();
        assert_eq!(text(&app, view), "mine one\n");
        assert!(app.view_state(view).unwrap().dirty);
        // The save goes through now.
        let job = app
            .prepare_save(app.view(view).unwrap().document, None)
            .unwrap();
        app.complete_save(job.run()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"mine one\n");
        // Another mode is not taken over silently.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            inspect(&app, view, &path),
            ExternalFinding::Attention {
                kind: ExternalChangeKind::PermissionsOrAttributesChanged,
                ..
            }
        ));
    }

    #[test]
    fn same_size_and_time_changes_are_seen() {
        let dir = Dir::new();
        let path = dir.file("a.txt", "one\n");
        let mut app = App::default();
        let (_, view) = open(&mut app, &path);
        let times = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, "two\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(times)
            .unwrap();
        let target = app.external_targets([view]).remove(0);
        assert_ne!(DiskLook::at(&path), target.baseline);
        reload(&mut app, view, &path);
        assert_eq!(text(&app, view), "two\n");
    }

    #[test]
    fn missing_file_makes_the_document_unsaved_until_it_is_back() {
        let dir = Dir::new();
        let path = dir.file("a.txt", "one\n");
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        fs::rename(&path, dir.0.join("away")).unwrap();
        assert!(matches!(
            inspect(&app, view, &path),
            ExternalFinding::Attention {
                kind: ExternalChangeKind::Deleted,
                fingerprint: None
            }
        ));
        assert!(app.external_mark_missing(document).unwrap());
        assert!(!app.external_mark_missing(document).unwrap());
        assert!(app.view_state(view).unwrap().dirty);
        // Saving does not bring the file back.
        let job = app
            .prepare_save(app.view(view).unwrap().document, None)
            .unwrap();
        assert!(app.complete_save(job.run()).is_err());
        assert!(!path.exists());
        fs::rename(dir.0.join("away"), &path).unwrap();
        // Until a result is applied the document stays unsaved.
        let ExternalFinding::SameContent(rebind) = inspect(&app, view, &path) else {
            panic!("the same content was expected")
        };
        assert!(app.view_state(view).unwrap().dirty);
        app.external_rebind_commit(*rebind).unwrap();
        assert!(!app.view_state(view).unwrap().dirty);
        // Gone, and back with another text: brought in as one undo step.
        fs::remove_file(&path).unwrap();
        assert!(app.external_mark_missing(document).unwrap());
        dir.file("a.txt", "two\n");
        reload(&mut app, view, &path);
        assert_eq!(text(&app, view), "two\n");
        assert!(!app.view_state(view).unwrap().dirty);
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert_eq!(text(&app, view), "one\n");
        assert!(app.view_state(view).unwrap().dirty);
        app.dispatch(view, CommandId::Redo, CommandArgs::None)
            .unwrap();
        // Edited while the file is gone: never replaced.
        fs::remove_file(&path).unwrap();
        assert!(app.external_mark_missing(document).unwrap());
        insert(&mut app, view, "x");
        dir.file("a.txt", "three\n");
        assert!(matches!(
            inspect(&app, view, &path),
            ExternalFinding::Attention { .. }
        ));
        // A large one too: the text that may exist only here comes back with Undo.
        let old = "line\n".repeat(2 * 1024 * 1024);
        let big = dir.file("big.txt", &old);
        let (document, large) = open(&mut app, &big);
        fs::remove_file(&big).unwrap();
        assert!(app.external_mark_missing(document).unwrap());
        dir.file("big.txt", old.clone() + "more\n");
        reload(&mut app, large, &big);
        assert!(!app.view_state(large).unwrap().dirty);
        app.dispatch(large, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert!(text(&app, large) == old);
        // Links are never read.
        #[cfg(unix)]
        {
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(dir.file("b.txt", "secret\n"), &path).unwrap();
            assert!(matches!(
                inspect(&app, view, &path),
                ExternalFinding::Attention {
                    kind: ExternalChangeKind::SymlinkOrUnsafeChanged,
                    ..
                }
            ));
        }
    }

    #[test]
    fn a_document_waiting_for_an_encoding_choice_is_left_to_the_user() {
        let dir = Dir::new();
        let path = dir.file("a.txt", "作業中\n");
        let mut app = App::default();
        let (_, view) = open(&mut app, &path);
        assert!(app.view_state(view).unwrap().read_only);
        // Read-only: no undo step could be kept, so nothing is brought in, whatever it is.
        for new in ["作業中作業中\n", "中作業\n", "作業済\n", "plain\n"] {
            dir.replace("a.txt", new);
            assert!(matches!(
                inspect(&app, view, &path),
                ExternalFinding::Attention { .. }
            ));
            assert_eq!(text(&app, view), "作業中\n");
        }
    }

    #[test]
    fn encodings_line_endings_and_bytes_are_kept() {
        let dir = Dir::new();
        // Shift_JIS with CRLF; the new version has another line and stays Shift_JIS.
        let sjis = |text: &str| {
            let mut bytes = Vec::new();
            for c in text.chars() {
                match c {
                    '日' => bytes.extend([0x93, 0xfa]),
                    '本' => bytes.extend([0x96, 0x7b]),
                    '語' => bytes.extend([0x8c, 0xea]),
                    c => bytes.push(c as u8),
                }
            }
            bytes
        };
        let path = dir.file("s.txt", sjis("日本語\r\nabc\r\n日本語\r\n"));
        let mut app = App::default();
        let (_, view) = open(&mut app, &path);
        let encoding = app.file_info(view).unwrap().encoding;
        let new = sjis("日本語\r\n日本\r\nabc\r\n日本語\r\n");
        dir.replace("s.txt", &new);
        reload(&mut app, view, &path);
        assert_eq!(text(&app, view), "日本語\r\n日本\r\nabc\r\n日本語\r\n");
        assert_eq!(app.file_info(view).unwrap().encoding, encoding);
        // ASCII only: the encoding stays, so text typed later is saved as before.
        dir.replace("s.txt", "abc\r\n");
        reload(&mut app, view, &path);
        assert_eq!(app.file_info(view).unwrap().encoding, encoding);
        insert(&mut app, view, "日");
        let job = app
            .prepare_save(app.view(view).unwrap().document, None)
            .unwrap();
        app.complete_save(job.run()).unwrap();
        assert!(
            fs::read(&path)
                .unwrap()
                .windows(2)
                .any(|w| w == [0x93, 0xfa])
        );
        // Another encoding or a BOM: the document has undo steps, so the user decides.
        dir.replace("s.txt", "\u{feff}日本語です\r\n");
        assert!(matches!(
            inspect(&app, view, &path),
            ExternalFinding::Attention { .. }
        ));
        // Also without undo steps: the new text could not be undone as one step.
        for (old, new) in [
            ("日本語\n", "\u{feff}日本語\nabc\n"),
            ("\u{feff}日本語\n", "日本語\nabc\n"),
        ] {
            let path = dir.file("u.txt", old);
            let (_, view) = open(&mut app, &path);
            dir.replace("u.txt", new);
            assert!(matches!(
                inspect(&app, view, &path),
                ExternalFinding::Attention { .. }
            ));
            assert_eq!(text(&app, view), "日本語\n");
        }
    }

    #[test]
    fn large_document_is_edited_and_too_large_is_left() {
        let dir = Dir::new();
        let line = "0123456789abcde\n";
        let old = line.repeat(8 * 1024 * 1024 / line.len() + 10);
        let path = dir.file("big.txt", &old);
        let mut app = App::default();
        let (_, view) = open(&mut app, &path);
        select(&mut app, view, 1_000, 1_000);
        dir.replace("big.txt", format!("new line\n{old}"));
        reload(&mut app, view, &path);
        let state = app.view_state(view).unwrap();
        assert_eq!(state.selections[0].head, BytePos(1_009));
        assert_eq!((state.undo_depth, state.dirty), (1, false));
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert!(text(&app, view) == old);
        app.dispatch(view, CommandId::Redo, CommandArgs::None)
            .unwrap();
        // Every line changed: more than the undo history keeps, so the user decides.
        let limit = HistoryLimits::default().max_bytes;
        let all = "0123456789abcde\n".repeat(limit / 2 / line.len() + 1);
        let (wide, narrow) = (dir.file("wide.txt", &all), all.replace('0', "9"));
        let (_, other) = open(&mut app, &wide);
        dir.replace("wide.txt", &narrow);
        assert!(matches!(
            inspect(&app, other, &wide),
            ExternalFinding::Attention { .. }
        ));
        assert!(text(&app, other) == all);
        let huge = fs::File::options().write(true).open(&path).unwrap();
        huge.set_len(AUTO_RELOAD_MAX_BYTES + 1).unwrap();
        assert!(matches!(
            inspect(&app, view, &path),
            ExternalFinding::Attention { .. }
        ));
    }

    fn retained(app: &App, document: DocumentId) -> usize {
        let entry = app.document(document).unwrap();
        entry.storage.retained_bytes(&entry.editor)
    }

    #[test]
    fn what_following_documents_keep_is_bounded_for_all_of_them_together() {
        let dir = Dir::new();
        let size = 22 * 1024 * 1024;
        let old = "0123456789abcde\n".repeat(size / 16);
        let mut app = App::default();
        let open: Vec<_> = (0..3)
            .map(|n| {
                let path = dir.file(&format!("{n}.txt"), &old);
                (open(&mut app, &path), path)
            })
            .collect();
        let mut followed = 0;
        for ((_, view), path) in &open {
            dir.replace(
                path.file_name().unwrap().to_str().unwrap(),
                format!("{old}more\n"),
            );
            match inspect(&app, *view, path) {
                ExternalFinding::Reload(reload) => {
                    app.external_reload_commit(*reload).unwrap();
                    followed += 1;
                }
                ExternalFinding::Attention { .. } => assert!(text(&app, *view) == old),
                _ => panic!("a reload or a question was expected"),
            }
        }
        assert_eq!(followed, FOLLOW_RETAINED_MAX_BYTES / size);
        // One that was closed makes room again.
        close(&mut app, open[0].0);
        let ((_, view), path) = &open[2];
        reload(&mut app, *view, path);
    }

    #[test]
    fn older_changes_from_the_file_make_room_and_the_users_steps_never_do() {
        let dir = Dir::new();
        // Every line changes each time: a step keeps about three times the text.
        let version = |n: usize| format!("{:04} {}\n", n, "x".repeat(1_000)).repeat(4 * 1024);
        let path = dir.file("a.txt", version(0));
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        for n in 1..=8 {
            dir.replace("a.txt", version(n));
            reload(&mut app, view, &path);
            assert!(retained(&app, document) <= FOLLOW_DOCUMENT_MAX_BYTES, "{n}");
        }
        let depth = app.view_state(view).unwrap().undo_depth;
        assert!((1..8).contains(&depth), "{depth}");
        // What is still there comes back exactly, the last change always.
        for n in (8 - depth..8).rev() {
            app.dispatch(view, CommandId::Undo, CommandArgs::None)
                .unwrap();
            assert!(text(&app, view) == version(n), "{n}");
        }
        // The user's own step is the oldest one: it stays, and the change is reported.
        let path = dir.file("b.txt", version(0));
        let (document, view) = open(&mut app, &path);
        insert(&mut app, view, "mine ");
        let job = app.prepare_save(document, None).unwrap();
        app.complete_save(job.run()).unwrap();
        let mut taken = 0;
        loop {
            dir.replace("b.txt", format!("mine {}", version(taken + 1)));
            match inspect(&app, view, &path) {
                ExternalFinding::Reload(reload) => {
                    app.external_reload_commit(*reload).unwrap();
                    taken += 1;
                }
                ExternalFinding::Attention { .. } => break,
                _ => panic!("a reload or a question was expected"),
            }
            assert!(taken < 8);
        }
        assert_eq!(app.view_state(view).unwrap().undo_depth, taken + 1);
        for _ in 0..=taken {
            app.dispatch(view, CommandId::Undo, CommandArgs::None)
                .unwrap();
        }
        assert!(text(&app, view) == version(0));
    }

    #[test]
    fn a_large_file_is_still_followed_after_the_user_saved_it() {
        let dir = Dir::new();
        let old = "0123456789abcde\n".repeat(24 * 1024 * 1024 / 16);
        let path = dir.file("a.txt", &old);
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        insert(&mut app, view, "mine ");
        let job = app.prepare_save(document, None).unwrap();
        app.complete_save(job.run()).unwrap();
        for n in 1..=3 {
            let now = format!("mine {old}{}", "more\n".repeat(n));
            dir.replace("a.txt", &now);
            reload(&mut app, view, &path);
            assert!(text(&app, view) == now);
            assert!(retained(&app, document) <= FOLLOW_DOCUMENT_MAX_BYTES, "{n}");
        }
    }

    #[test]
    fn a_rewritten_file_never_keeps_more_than_its_room() {
        let dir = Dir::new();
        // Near the limit: old source, the step, and the text the state before it had added.
        let version = |n: usize| format!("{:04} {}\n", n, "x".repeat(1_000)).repeat(9_600);
        let path = dir.file("a.txt", version(0));
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        let mut shown = 0;
        for n in 1..=4 {
            dir.replace("a.txt", version(n));
            match inspect(&app, view, &path) {
                ExternalFinding::Reload(reload) => {
                    app.external_reload_commit(*reload).unwrap();
                    shown = n;
                }
                ExternalFinding::Attention { .. } => {}
                _ => panic!("a reload or a question was expected"),
            }
            assert!(text(&app, view) == version(shown));
            let kept = retained(&app, document);
            assert!(kept <= FOLLOW_DOCUMENT_MAX_BYTES, "{n}: {kept}");
        }
        assert!(shown >= 1);
    }

    #[test]
    fn many_small_steps_give_way_to_a_large_one() {
        let dir = Dir::new();
        let head = "line\n".repeat(2_000_000);
        let version = |n: usize, size: usize| {
            format!(
                "{head}{}\n",
                ((b'a' + n as u8) as char).to_string().repeat(size)
            )
        };
        let path = dir.file("a.txt", version(0, 2 << 20));
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        // Steps of 4 MiB (the end is rewritten each time), as many as fit beside the old file.
        for n in 1..=5 {
            dir.replace("a.txt", version(n, 2 << 20));
            reload(&mut app, view, &path);
        }
        let before = app.view_state(view).unwrap().undo_depth;
        assert!(before >= 3, "{before}");
        // One of 11 MiB: older ones go, this one stays and can be undone.
        dir.replace("a.txt", version(6, 9 << 20));
        reload(&mut app, view, &path);
        let depth = app.view_state(view).unwrap().undo_depth;
        assert!((1..before).contains(&depth), "{before} {depth}");
        assert!(retained(&app, document) <= FOLLOW_DOCUMENT_MAX_BYTES);
        app.dispatch(view, CommandId::Undo, CommandArgs::None)
            .unwrap();
        assert!(text(&app, view) == version(5, 2 << 20));
    }

    #[test]
    fn the_piece_lists_of_many_small_changes_count() {
        let dir = Dir::new();
        // Many places changed once, then one line each time: every step keeps a long list.
        // (Small enough for the line comparison to end within its 200 ms also on a busy machine.)
        let mut lines: Vec<String> = (0..1_200).map(|n| format!("line {n}\n")).collect();
        let path = dir.file("a.txt", lines.concat());
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        for line in lines.iter_mut().step_by(4) {
            line.insert(0, 'c');
        }
        dir.replace("a.txt", lines.concat());
        reload(&mut app, view, &path);
        for n in 0..20 {
            lines[n * 4 + 1].insert(0, 'd');
            dir.replace("a.txt", lines.concat());
            reload(&mut app, view, &path);
        }
        let entry = app.document(document).unwrap();
        let lists = retained(&app, document) - entry.editor.history_bytes();
        assert!(lists > 20 * 300 * 16, "{lists}");
    }

    #[test]
    fn what_was_found_holds_only_for_the_file_version_it_was_found_for() {
        let dir = Dir::new();
        let path = dir.file("a.txt", "one\n");
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        let origin = app.external_origin(document).unwrap();
        assert!(app.external_origin_holds(&origin));
        // The user goes on typing: what is true of the file stays true.
        insert(&mut app, view, "x");
        assert!(app.external_origin_holds(&origin));
        // A save is running, and done, here or under another name.
        let job = app.prepare_save(document, None).unwrap();
        assert!(!app.external_origin_holds(&origin));
        app.complete_save(job.run()).unwrap();
        assert!(!app.external_origin_holds(&origin));
        let origin = app.external_origin(document).unwrap();
        let job = app
            .prepare_save(document, Some(dir.0.join("b.txt")))
            .unwrap();
        app.complete_save(job.run()).unwrap();
        assert!(!app.external_origin_holds(&origin));
        // Closed, and the same file opened again.
        let origin = app.external_origin(document).unwrap();
        close(&mut app, (document, view));
        assert!(!app.external_origin_holds(&origin));
        open(&mut app, &dir.0.join("b.txt"));
        assert!(!app.external_origin_holds(&origin));
    }

    #[test]
    fn repeated_reloads_keep_one_source_generation() {
        let dir = Dir::new();
        let path = dir.file("a.txt", "0\nend\n");
        let mut app = App::default();
        let (document, view) = open(&mut app, &path);
        for n in 1..200 {
            dir.replace("a.txt", format!("{n}\nend\n"));
            reload(&mut app, view, &path);
        }
        assert_eq!(text(&app, view), "199\nend\n");
        let entry = app.document(document).unwrap();
        assert_eq!(entry.editor.undo_depth(), 199);
        // Every kept state shares the first generation's bytes; only the file's own is new.
        assert!(entry.editor.history_bytes() < 200 * 1024);
        for _ in 0..199 {
            app.dispatch(view, CommandId::Undo, CommandArgs::None)
                .unwrap();
        }
        assert_eq!(text(&app, view), "0\nend\n");
    }
}
