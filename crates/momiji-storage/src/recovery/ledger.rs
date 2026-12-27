// SPDX-License-Identifier: Apache-2.0
//! Phase 10-1: which recovery records are no longer needed.
//!
//! A saved document must not come back as a recovery candidate, and a record that may still be
//! needed must never go. So nothing is removed because of a time, a file name, a dirty flag or
//! a revision number found on the disk. A record goes only when
//!
//! * this process wrote it (or the user restored it) and then saw its text saved or given up:
//!   [`Ledger`] holds the exact generations; or
//! * at the start, its text is proved to be in the file: [`RecoveryStore::settle_saved_records`].
//!
//! Everything else stays and is offered as before.

use super::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Ledger(Mutex<LedgerState>, Mutex<()>);

#[derive(Default)]
struct LedgerState {
    next_ticket: u64,
    /// The highest generation known, by document id: found on the disk once, or handed out.
    generations: HashMap<String, u64>,
    disk_seen: bool,
    records: Vec<Record>,
}

struct Record {
    ticket: u64,
    doc_id: String,
    generation: u64,
    revision: u64,
    kind: Kind,
    phase: Phase,
    /// Nobody needs it any more. Never taken back.
    obsolete: bool,
}

#[derive(PartialEq)]
enum Kind {
    Draft,
    /// The journal of a save. `failed`: the save ended and certainly did not change the file.
    Journal {
        destination: PathBuf,
        failed: bool,
    },
    /// A record of an earlier start whose text the user restored into a document.
    Restored {
        sha256: String,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Waiting,
    Writing,
    Written,
}

/// The right to write one draft, taken when the text of the draft is taken.
#[derive(Debug)]
pub struct DraftTicket {
    ticket: u64,
    doc_id: String,
    generation: u64,
    revision: u64,
    covers: Vec<(u64, String)>,
}

/// Where a draft comes from; the fields of [`AutosaveMeta`].
pub struct DraftSource<'a> {
    pub path: Option<&'a Path>,
    pub sha256: Option<&'a str>,
    pub encoding: Encoding,
    pub has_bom: bool,
    pub line_ending: LineEnding,
}

impl Ledger {
    fn lock(&self) -> MutexGuard<'_, LedgerState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A record was written under a generation the caller chose.
    pub(super) fn saw(&self, doc_id: &str, generation: u64) {
        let mut state = self.lock();
        let last = state.generations.entry(doc_id.to_owned()).or_default();
        *last = generation.max(*last);
    }

    /// The records the user restored into the document that are still there.
    pub(super) fn restored(&self, doc_id: &str) -> Vec<(u64, String)> {
        self.lock()
            .records
            .iter()
            .filter(|r| r.doc_id == doc_id)
            .filter_map(|r| match &r.kind {
                Kind::Restored { sha256 } => Some((r.generation, sha256.clone())),
                _ => None,
            })
            .collect()
    }

    /// Whether the draft may go on. A record that is gone was given up before it began.
    fn wanted(&self, ticket: u64) -> bool {
        self.lock()
            .records
            .iter()
            .any(|r| r.ticket == ticket && !r.obsolete)
    }

    fn forget(&self, ticket: u64) {
        self.lock().records.retain(|r| r.ticket != ticket);
    }
}

/// Takes the record out unless the writer finished, also when it panics.
struct Unfinished<'a> {
    ledger: &'a Ledger,
    ticket: u64,
    armed: bool,
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.ledger.forget(self.ticket);
        }
    }
}

/// Stops the writing of a draft that nobody needs any more.
struct WantedWriter<'a> {
    inner: &'a mut dyn io::Write,
    ledger: &'a Ledger,
    ticket: u64,
}

impl io::Write for WantedWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.ledger.wanted(self.ticket) {
            return Err(io::Error::other("the draft is no longer needed"));
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl RecoveryStore {
    /// A generation no other record of the document has or gets. Call it where the text of the
    /// record is taken, on the one thread that takes them: then a higher generation is always a
    /// newer text, however long the writers take. Only the first call of a store reads the
    /// folders (the app: [`Self::settle_saved_records`], at the start).
    pub fn reserve_generation(&self, doc_id: &str) -> Result<u64, RecoveryError> {
        validate_doc_id(doc_id)?;
        if !self.ledger.lock().disk_seen {
            self.learn_generations();
        }
        let mut state = self.ledger.lock();
        let last = state.generations.entry(doc_id.to_owned()).or_default();
        *last = last.saturating_add(1);
        Ok(*last)
    }

    /// Reads the highest generation of every document on the disk.
    fn learn_generations(&self) {
        let mut found: HashMap<String, u64> = HashMap::new();
        for dir in [&self.autosave_dir, &self.backup_dir] {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && let Some((id, generation, _)) = parse_autosave_filename(name)
                {
                    let last = found.entry(id.to_owned()).or_default();
                    *last = generation.max(*last);
                }
            }
        }
        let mut state = self.ledger.lock();
        for (id, generation) in found {
            let last = state.generations.entry(id).or_default();
            *last = generation.max(*last);
        }
        state.disk_seen = true;
    }

    /// Announces a draft of the text of `revision`. Call it where the text is taken, on the
    /// thread that also reports saves, so that a save that ends later finds the draft.
    pub fn issue_draft(&self, doc_id: &str, revision: u64) -> Result<DraftTicket, RecoveryError> {
        let generation = self.reserve_generation(doc_id)?;
        let covers = self.ledger.restored(doc_id);
        let mut state = self.ledger.lock();
        state.next_ticket += 1;
        let ticket = state.next_ticket;
        state.records.push(Record {
            ticket,
            doc_id: doc_id.to_owned(),
            generation,
            revision,
            kind: Kind::Draft,
            phase: Phase::Waiting,
            obsolete: false,
        });
        Ok(DraftTicket {
            ticket,
            doc_id: doc_id.to_owned(),
            generation,
            revision,
            covers,
        })
    }

    /// Writes the draft of `ticket`. `Ok(None)`: it was not needed any more, and nothing of it
    /// is left.
    pub fn write_draft(
        &self,
        ticket: &DraftTicket,
        source: &DraftSource<'_>,
        content: &dyn Fn(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<Option<AutosaveMeta>, RecoveryError> {
        let DraftTicket {
            ticket: id,
            ref doc_id,
            generation,
            revision,
            ref covers,
        } = *ticket;
        let mut unfinished = Unfinished {
            ledger: &self.ledger,
            ticket: id,
            armed: true,
        };
        {
            let mut state = self.ledger.lock();
            let Some(record) = state
                .records
                .iter_mut()
                .find(|r| r.ticket == id && !r.obsolete)
            else {
                return Ok(None);
            };
            record.phase = Phase::Writing;
        }
        let content_path = self.content_path(doc_id, generation);
        let mut hasher = crate::Sha256::new();
        let written =
            crate::file::write_private_durable_streaming(&content_path, true, &mut |out| {
                let mut wanted = WantedWriter {
                    inner: out,
                    ledger: &self.ledger,
                    ticket: id,
                };
                content(&mut HashingWriter {
                    inner: &mut wanted,
                    hasher: &mut hasher,
                })
            });
        if !self.ledger.wanted(id) {
            // Without its `.meta` the text is no candidate; do not leave it behind either.
            if written.is_ok() {
                self.discard_candidate(doc_id, generation)?;
            }
            return Ok(None);
        }
        written.map_err(RecoveryError::Io)?;
        let meta = AutosaveMeta {
            doc_id: doc_id.clone(),
            generation,
            source_path: source.path.map(Path::to_path_buf),
            source_sha256: source.sha256.map(str::to_owned),
            pending_new_sha256: None,
            encoding: source.encoding,
            has_bom: source.has_bom,
            line_ending: source.line_ending,
            doc_revision: revision,
            is_untitled: source.path.is_none(),
            content_sha256: crate::sha256::encode_hex(&hasher.finalize()),
            saved_unix_secs: unix_secs_now(),
            stage: RecoveryStage::Draft,
            start_id: Some(self.start_id.clone()),
            covers: covers.clone(),
        };
        write_private_durable_excl(
            &self.meta_path(doc_id, generation),
            serialize_autosave_meta(&meta).as_bytes(),
        )?;
        // One lock decides: whoever gives the draft up either sees it written (and removes it),
        // or is seen here.
        let wanted = {
            let mut state = self.ledger.lock();
            match state.records.iter_mut().find(|r| r.ticket == id) {
                Some(record) => {
                    record.phase = Phase::Written;
                    !record.obsolete
                }
                None => false,
            }
        };
        unfinished.armed = false;
        if !wanted {
            // On an error the record stays for the next sweep.
            self.discard_candidate(doc_id, generation)?;
            self.ledger.forget(id);
            return Ok(None);
        }
        self.prune_old_draft_generations(&meta);
        Ok(Some(meta))
    }

    /// Keeps the number of records of one document at the limit after `written` was written, as
    /// far as that loses nothing. Only these go, the oldest first:
    ///
    /// * a draft whose text is proved to be an earlier state of `written` (or the same text);
    /// * the journal of a save that certainly failed, of an earlier state;
    /// * the journal of an uncertain save when a later one of the same text to the same place
    ///   says the same.
    ///
    /// Everything else stays, also above the limit: an unsettled save, a record that cannot be
    /// read, a text the user has not restored, one whose order is not known. They do not grow
    /// by themselves: what this start writes is provable, so it adds at most two drafts to them.
    /// (Two exceptions grow only with what the user does while a save stays uncertain: every
    /// further uncertain save of another text, and opening again in another encoding.) The newest draft before `written` stays too, in case `written` gets damaged.
    ///
    /// A record that cannot be removed stays in the ledger as not needed and is tried again.
    pub(super) fn prune_old_draft_generations(&self, written: &AutosaveMeta) {
        let doc_id = &written.doc_id;
        let mut records: Vec<(u64, Option<AutosaveMeta>)> = Vec::new();
        for entry in fs::read_dir(&self.autosave_dir)
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Some(name) = entry.file_name().to_str()
                && let Some((id, generation, ext)) = parse_autosave_filename(name)
                && id == doc_id
                && ext == "meta"
            {
                let meta = fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|raw| parse_autosave_meta(&raw))
                    .filter(|m| m.doc_id == *doc_id && m.generation == generation);
                records.push((generation, meta));
            }
        }
        let max = self.max_recovery_gens_per_doc;
        if records.len() <= max {
            return;
        }
        records.sort_unstable_by_key(|(generation, _)| *generation);
        let failed: BTreeSet<u64> = self
            .ledger
            .lock()
            .records
            .iter()
            .filter(|r| r.doc_id == *doc_id && r.revision <= written.doc_revision)
            .filter(|r| matches!(r.kind, Kind::Journal { failed: true, .. }))
            .map(|r| r.generation)
            .collect();
        let said_again = |journal: &AutosaveMeta| {
            records.iter().filter_map(|(_, m)| m.as_ref()).any(|m| {
                m.stage == RecoveryStage::PendingCommit
                    && journal.generation < m.generation
                    && journal.start_id.as_ref() == Some(&self.start_id)
                    && m.start_id == journal.start_id
                    && m.source_path == journal.source_path
                    && m.source_sha256 == journal.source_sha256
                    && m.pending_new_sha256 == journal.pending_new_sha256
                    && m.content_sha256 == journal.content_sha256
            })
        };
        let removable: Vec<u64> = records
            .iter()
            .filter_map(|(generation, meta)| Some((*generation, meta.as_ref()?)))
            .filter(|(generation, meta)| {
                *generation < written.generation
                    && match meta.stage {
                        RecoveryStage::Draft => meta.is_covered_by_the_restored(written),
                        RecoveryStage::PendingCommit => {
                            failed.contains(generation) || said_again(meta)
                        }
                        RecoveryStage::Committed => true,
                    }
            })
            .map(|(generation, _)| generation)
            .collect();
        let spare = usize::from(max > 1);
        let count = (records.len() - max).min(removable.len().saturating_sub(spare));
        let _one = self.ledger.1.lock().unwrap_or_else(PoisonError::into_inner);
        for &generation in &removable[..count] {
            let ours = |r: &Record| r.doc_id == *doc_id && r.generation == generation;
            {
                let mut state = self.ledger.lock();
                if !state.records.iter().any(ours) {
                    // Of an earlier start: known from now on, until it is gone.
                    state.next_ticket += 1;
                    let ticket = state.next_ticket;
                    state.records.push(Record {
                        ticket,
                        doc_id: doc_id.clone(),
                        generation,
                        revision: 0,
                        kind: Kind::Draft,
                        phase: Phase::Written,
                        obsolete: true,
                    });
                }
                for record in &mut state.records {
                    record.obsolete |= ours(record);
                }
            }
            if self.discard_candidate(doc_id, generation).is_err() {
                break;
            }
            self.ledger.lock().records.retain(|r| !ours(r));
        }
    }

    /// Whether the draft written as `generation` is still the one to rely on.
    pub fn draft_is_current(&self, doc_id: &str, generation: u64) -> bool {
        self.ledger
            .lock()
            .records
            .iter()
            .any(|r| r.doc_id == doc_id && r.generation == generation && !r.obsolete)
    }

    /// The journal of a save was written; the outcome of the save is not known yet.
    pub fn note_save_begun(
        &self,
        doc_id: &str,
        generation: u64,
        revision: u64,
        destination: &Path,
    ) {
        let mut state = self.ledger.lock();
        state.next_ticket += 1;
        let ticket = state.next_ticket;
        state.records.push(Record {
            ticket,
            doc_id: doc_id.to_owned(),
            generation,
            revision,
            kind: Kind::Journal {
                destination: destination.to_path_buf(),
                failed: false,
            },
            phase: Phase::Written,
            obsolete: false,
        });
    }

    /// The save ended without changing its destination. Not for an uncertain outcome.
    pub fn note_save_failed(&self, doc_id: &str, journal: u64) {
        for record in &mut self.ledger.lock().records {
            if record.doc_id == doc_id
                && record.generation == journal
                && let Kind::Journal { failed, .. } = &mut record.kind
            {
                *failed = true;
            }
        }
    }

    /// The save of `revision` succeeded: every text of the document up to that revision is in
    /// the file. A later edit keeps its draft, and so does a save to another place whose
    /// outcome is not known (R1-B01). Quick: [`Self::sweep_obsolete`] removes the files.
    pub fn note_saved(&self, doc_id: &str, journal: u64, revision: u64) {
        let mut state = self.ledger.lock();
        let saved_to = state.records.iter().find_map(|r| match &r.kind {
            Kind::Journal { destination, .. } if r.doc_id == doc_id && r.generation == journal => {
                Some(destination.clone())
            }
            _ => None,
        });
        for r in state.records.iter_mut().filter(|r| r.doc_id == doc_id) {
            let in_the_file = match &r.kind {
                Kind::Restored { .. } => true,
                Kind::Draft => r.revision <= revision,
                Kind::Journal {
                    destination,
                    failed,
                } => {
                    r.generation == journal
                        || (r.revision <= revision
                            && (*failed || Some(destination) == saved_to.as_ref()))
                }
            };
            r.obsolete |= in_the_file;
        }
    }

    /// The document is back at its saved text, was read again from its file or was closed
    /// without saving. Nothing happens while a save of it is not settled. `restored`: the user
    /// also gave up the text restored from an earlier start.
    pub fn note_unneeded(&self, doc_id: &str, restored: bool) {
        let mut state = self.ledger.lock();
        let of_doc = |r: &&mut Record| r.doc_id == doc_id;
        if state
            .records
            .iter_mut()
            .filter(of_doc)
            .any(|r| !r.obsolete && matches!(&r.kind, Kind::Journal { failed: false, .. }))
        {
            return;
        }
        for r in state.records.iter_mut().filter(of_doc) {
            r.obsolete |= restored || !matches!(r.kind, Kind::Restored { .. });
        }
    }

    /// The user restored a text that these records of an earlier start are proved to lead to
    /// ([`AutosaveMeta::is_covered_by_the_restored`]): they stay on the disk until that text is
    /// saved or given up, and every record written from now on names them.
    pub fn note_restored(&self, doc_id: &str, records: &[AutosaveMeta]) {
        let mut state = self.ledger.lock();
        for meta in records {
            let generation = meta.generation;
            state.next_ticket += 1;
            let ticket = state.next_ticket;
            state.records.push(Record {
                ticket,
                doc_id: doc_id.to_owned(),
                generation,
                revision: 0,
                kind: Kind::Restored {
                    sha256: meta.content_sha256.clone(),
                },
                phase: Phase::Written,
                obsolete: false,
            });
        }
    }

    /// The newest text of the document was just written: a draft that is not finished is older,
    /// and must not come after it.
    pub fn note_newer_draft(&self, doc_id: &str) {
        for r in &mut self.ledger.lock().records {
            if r.doc_id == doc_id && r.kind == Kind::Draft && r.phase != Phase::Written {
                r.obsolete = true;
            }
        }
    }

    /// Documents with a draft, or the journal of a failed save, that is still kept. Not those with
    /// only a restored text: a comparison that could not open its other file can leave the text
    /// shown nowhere without the user having given it up.
    pub fn documents_with_drafts(&self) -> BTreeSet<String> {
        self.ledger
            .lock()
            .records
            .iter()
            .filter(|r| !r.obsolete)
            .filter(|r| matches!(r.kind, Kind::Draft | Kind::Journal { failed: true, .. }))
            .map(|r| r.doc_id.clone())
            .collect()
    }

    pub fn has_obsolete(&self) -> bool {
        self.ledger.lock().records.iter().any(|r| r.obsolete)
    }

    /// Waits until no draft that is not needed is being written, at most `limit`. Its writer
    /// stops at the next piece of text.
    pub fn wait_for_obsolete_writers(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        loop {
            let busy = self
                .ledger
                .lock()
                .records
                .iter()
                .any(|r| r.obsolete && r.phase == Phase::Writing);
            if !busy {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Removes the files of the records nobody needs. A record that cannot be removed is kept
    /// for the next call, and the first error is returned. Of one document the oldest text goes
    /// first and the journals, the proof that a save was complete, go last: a crash in between
    /// never leaves an older text as the newest candidate.
    pub fn sweep_obsolete(&self) -> Result<(), RecoveryError> {
        // One at a time: two removals of one file can disturb each other on Windows.
        let _one = self.ledger.1.lock().unwrap_or_else(PoisonError::into_inner);
        let mut by_doc: BTreeMap<String, Vec<(bool, u64, u64)>> = BTreeMap::new();
        {
            let mut state = self.ledger.lock();
            state
                .records
                .retain(|r| !(r.obsolete && r.phase == Phase::Waiting));
            for r in &state.records {
                if r.obsolete && r.phase == Phase::Written {
                    by_doc.entry(r.doc_id.clone()).or_default().push((
                        matches!(r.kind, Kind::Journal { .. }),
                        r.generation,
                        r.ticket,
                    ));
                }
            }
        }
        let mut first_error = None;
        for (doc_id, mut records) in by_doc {
            records.sort_unstable();
            for (_, generation, ticket) in records {
                match self.discard_candidate(&doc_id, generation) {
                    Ok(()) => self.ledger.forget(ticket),
                    Err(error) => {
                        first_error.get_or_insert(error);
                        break;
                    }
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// At the start, before [`Self::scan_recovery_candidates`] and with the instance lock held:
    /// removes the records whose text is proved to be in the file already (the process ended
    /// after the save and before the removal; also left by an earlier version). Returns their
    /// number.
    ///
    /// The records of one document are looked at from the oldest. At the first one without
    /// proof it stops, so what stays is never older than what went. Proof is one of:
    ///
    /// * the journal of a save whose file has exactly the bytes the save was to write;
    /// * a record older than such a journal, written in the same start of the program from the
    ///   same or an earlier revision (for another journal: of the same file), a draft with the
    ///   same text, or a record that the journal names as restored into the document;
    /// * a draft that, written in its encoding, gives exactly the bytes of its file.
    pub fn settle_saved_records(&self) -> usize {
        self.learn_generations();
        let Ok(entries) = fs::read_dir(&self.autosave_dir) else {
            return 0;
        };
        let mut docs: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && let Some((id, generation, ext)) = parse_autosave_filename(name)
                && ext == "meta"
            {
                docs.entry(id.to_owned()).or_default().push(generation);
            }
        }
        let mut files = FileHashes::default();
        let mut removed = 0;
        for (doc_id, mut generations) in docs {
            if validate_doc_id(&doc_id).is_err() {
                continue;
            }
            generations.sort_unstable();
            removed += self.settle_document(&doc_id, &generations, &mut files);
        }
        removed
    }

    fn settle_document(&self, doc_id: &str, generations: &[u64], files: &mut FileHashes) -> usize {
        let records: Vec<(u64, Option<AutosaveMeta>)> = generations
            .iter()
            .map(|&g| (g, self.intact_record(doc_id, g)))
            .collect();
        // The newest save that is proved complete.
        let journal = records
            .iter()
            .rev()
            .filter_map(|(_, meta)| meta.as_ref())
            .find(|meta| files.holds_the_save(meta));
        let mut proved: Vec<(bool, u64)> = Vec::new();
        for (generation, meta) in &records {
            let Some(meta) = meta else { break };
            let saved_later = journal.is_some_and(|j| meta.is_no_newer_in_the_same_start(j));
            let named = journal.is_some_and(|j| meta.is_named_by(j));
            let in_the_file = match meta.stage {
                // Never offered; it neither proves nor prevents anything.
                RecoveryStage::Committed => continue,
                RecoveryStage::PendingCommit => {
                    files.holds_the_save(meta)
                        || named
                        || (saved_later
                            && journal.is_some_and(|j| j.source_path == meta.source_path))
                }
                RecoveryStage::Draft => {
                    saved_later
                        || named
                        || journal.is_some_and(|j| j.content_sha256 == meta.content_sha256)
                        || self.draft_equals_its_file(meta, files)
                }
            };
            if !in_the_file {
                break;
            }
            proved.push((meta.stage == RecoveryStage::PendingCommit, *generation));
        }
        // The journals go last: until then they prove the rest.
        proved.sort_unstable();
        let mut removed = 0;
        for (_, generation) in proved {
            if self.discard_candidate(doc_id, generation).is_err() {
                break;
            }
            removed += 1;
        }
        removed
    }

    /// The metadata of a record whose text is complete; `None` for a damaged one.
    fn intact_record(&self, doc_id: &str, generation: u64) -> Option<AutosaveMeta> {
        let raw = fs::read_to_string(self.meta_path(doc_id, generation)).ok()?;
        let meta = parse_autosave_meta(&raw)?;
        let digest = sha256_file_streaming(&self.content_path(doc_id, generation)).ok()?;
        (meta.doc_id == doc_id
            && meta.generation == generation
            && crate::sha256::encode_hex(&digest) == meta.content_sha256)
            .then_some(meta)
    }

    /// Whether the draft, saved in its own encoding, would give exactly the bytes of its file.
    fn draft_equals_its_file(&self, meta: &AutosaveMeta, files: &mut FileHashes) -> bool {
        let Some(path) = meta.source_path.as_deref() else {
            return false;
        };
        let content = self.content_path(&meta.doc_id, meta.generation);
        // Cheap first: UTF-8 is written as it is, after a mark of 3 bytes if there is one.
        if matches!(meta.encoding, Encoding::Utf8 | Encoding::Utf8Bom) {
            let mark = if meta.has_bom || meta.encoding == Encoding::Utf8Bom {
                3
            } else {
                0
            };
            let size = |p: &Path| fs::metadata(p).map(|m| m.len()).ok();
            if size(&content).map(|n| n + mark) != size(path) {
                return false;
            }
        }
        let Ok(text) = fs::read_to_string(&content) else {
            return false;
        };
        // Strict: a text the encoding cannot give back unchanged proves nothing.
        if crate::check_encodable([text.as_str()], meta.encoding, meta.has_bom).is_err() {
            return false;
        }
        crate::encode(&text, meta.encoding, meta.has_bom, None)
            .is_ok_and(|bytes| files.hash_of(path) == Some(sha256_hex(&bytes)))
    }
}

/// The hashes of the files the records name; each file is read once.
#[derive(Default)]
struct FileHashes(HashMap<PathBuf, Option<String>>);

impl FileHashes {
    fn hash_of(&mut self, path: &Path) -> Option<String> {
        self.0
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                sha256_file_streaming(path)
                    .ok()
                    .map(|digest| crate::sha256::encode_hex(&digest))
            })
            .clone()
    }

    /// Whether the file has exactly the bytes the save of this journal was to write.
    fn holds_the_save(&mut self, meta: &AutosaveMeta) -> bool {
        let (Some(path), Some(new)) = (&meta.source_path, &meta.pending_new_sha256) else {
            return false;
        };
        meta.stage == RecoveryStage::PendingCommit
            && !new.is_empty()
            && self.hash_of(path).as_ref() == Some(new)
    }
}
