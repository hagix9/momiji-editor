// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-6-R1: one gate for every large edit prepared off the GUI thread.
//!
//! A background bulk edit (`Editor::start_bulk_edit`), the search panel's Replace All and a
//! large undo or redo each hold a [`BulkPermit`] from the moment they start until their
//! background work has returned and its result (the prepared text and undo entry, which can be
//! as large as the document) has been committed or dropped. Only one permit exists at a time in
//! the process, so the large preparations of all windows, tabs and panels never run side by
//! side (their memory would add up), a cancelled job keeps the permit until its thread has
//! really stopped, and nothing waits in a queue: a second start is refused at once
//! (`AppError::BulkEditBusy`) and the running job is never cancelled by it.

use std::sync::{Arc, Mutex, PoisonError};

/// What holds the gate (for the busy notice).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkKind {
    /// A bulk command (indent, transform, paste to many carets, ...).
    Edit,
    /// The search panel's Replace All.
    ReplaceAll,
    /// A large undo.
    Undo,
    /// A large redo.
    Redo,
}

#[derive(Debug)]
struct Holder {
    id: u64,
    kind: BulkKind,
}

#[derive(Debug, Default)]
struct Slot {
    next_id: u64,
    holder: Option<Holder>,
}

/// The gate. [`BulkGate::global`] is the one the application uses; tests make their own.
#[derive(Debug, Clone, Default)]
pub struct BulkGate {
    slot: Arc<Mutex<Slot>>,
}

/// The right to run one large background edit. Dropping it opens the gate again.
#[derive(Debug)]
#[must_use = "the gate stays closed only while the permit is held"]
pub struct BulkPermit {
    slot: Arc<Mutex<Slot>>,
    id: u64,
    kind: BulkKind,
}

impl BulkGate {
    /// The application-wide gate (all windows of the process).
    pub fn global() -> &'static BulkGate {
        static GLOBAL: std::sync::OnceLock<BulkGate> = std::sync::OnceLock::new();
        GLOBAL.get_or_init(BulkGate::default)
    }

    /// Takes the gate for `kind`, or says which kind holds it.
    pub fn try_acquire(&self, kind: BulkKind) -> Result<BulkPermit, BulkKind> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(holder) = &slot.holder {
            return Err(holder.kind);
        }
        slot.next_id = slot.next_id.wrapping_add(1);
        let id = slot.next_id;
        slot.holder = Some(Holder { id, kind });
        Ok(BulkPermit {
            slot: Arc::clone(&self.slot),
            id,
            kind,
        })
    }

    /// The kind that holds the gate, if any.
    pub fn holder(&self) -> Option<BulkKind> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .holder
            .as_ref()
            .map(|holder| holder.kind)
    }
}

impl BulkPermit {
    pub fn kind(&self) -> BulkKind {
        self.kind
    }
}

impl Drop for BulkPermit {
    fn drop(&mut self) {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot
            .holder
            .as_ref()
            .is_some_and(|holder| holder.id == self.id)
        {
            slot.holder = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_permit_at_a_time_and_drop_reopens() {
        let gate = BulkGate::default();
        let first = gate.try_acquire(BulkKind::Edit).unwrap();
        assert_eq!(
            gate.try_acquire(BulkKind::ReplaceAll).unwrap_err(),
            BulkKind::Edit
        );
        assert_eq!(
            gate.try_acquire(BulkKind::Undo).unwrap_err(),
            BulkKind::Edit
        );
        assert_eq!(gate.holder(), Some(BulkKind::Edit));
        drop(first);
        assert_eq!(gate.holder(), None);
        let second = gate.try_acquire(BulkKind::Redo).unwrap();
        assert_eq!(second.kind(), BulkKind::Redo);
    }

    #[test]
    fn permit_moved_to_another_thread_releases_when_the_thread_ends() {
        let gate = BulkGate::default();
        let permit = gate.try_acquire(BulkKind::ReplaceAll).unwrap();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let _permit = permit;
            wait.recv().unwrap();
        });
        // Still held while the worker runs (a cancel does not release it).
        assert!(gate.try_acquire(BulkKind::Edit).is_err());
        go.send(()).unwrap();
        worker.join().unwrap();
        assert!(gate.try_acquire(BulkKind::Edit).is_ok());
    }
}
