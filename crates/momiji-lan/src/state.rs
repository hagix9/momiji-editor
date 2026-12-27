// SPDX-License-Identifier: Apache-2.0

//! What the interface shows. The sharing thread writes it; the interface reads [`View`]s.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::guard::AttemptGuard;
use crate::limits::MAX_TRANSFER_ROWS;
use crate::local::Offered;

/// A random identity, new for every start of sharing. It says nothing about the machine.
#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PeerId(pub(crate) [u8; 16]);

pub type FileId = u64;
pub type TransferId = u64;

impl PeerId {
    pub(crate) fn random() -> Result<Self, getrandom::Error> {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id)?;
        Ok(Self(id))
    }

    pub(crate) fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub(crate) fn from_hex(hex: &str) -> Option<Self> {
        if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut id = [0u8; 16];
        for (i, byte) in id.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(Self(id))
    }

    /// Four characters to tell machines apart on the screen.
    pub fn label(&self) -> String {
        self.hex()[..4].to_uppercase()
    }
}

impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    User,
    TooManyFailures,
    Internal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Starting,
    /// No usable local network now; tried again by itself.
    NoNetwork,
    /// Announced and listening.
    Active,
    Stopped(StopReason),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalFile {
    pub id: FileId,
    pub name: String,
    pub size: u64,
    /// See [`RemoteFile::order`].
    pub order: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteFile {
    pub id: FileId,
    /// Already made safe ([`crate::name::safe_file_name`]).
    pub name: String,
    pub size: u64,
    /// Files shared later have a larger number on every machine. Equal numbers are possible
    /// (shared at the same time); the owner and the ID decide then.
    pub order: u64,
}

/// Which of two texts is the newer one, the same for everybody: the number of the edit, and for
/// edits at the same time the ID of who made them. Clocks play no part.
///
/// The number is [`Self::BROUGHT`] for a text somebody had before joining, [`Self::MET`] for the
/// same text as soon as two machines have it, and larger for everything that was edited. So a
/// machine that joins never replaces what others already share.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct TextVersion {
    pub(crate) edit: u64,
    pub(crate) author: [u8; 16],
}

impl TextVersion {
    pub(crate) const BROUGHT: u64 = 0;
    pub(crate) const MET: u64 = 1;

    pub(crate) fn edited(self, author: PeerId) -> Self {
        Self {
            edit: self.edit.max(Self::MET).saturating_add(1),
            author: author.0,
        }
    }

    /// The version of a text that two machines have.
    pub(crate) fn met(self) -> Self {
        Self {
            edit: self.edit.max(Self::MET),
            ..self
        }
    }
}

#[derive(Clone, Debug)]
pub struct PeerView {
    pub id: PeerId,
    pub files: Arc<Vec<RemoteFile>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferError {
    Cancelled,
    Stopped,
    Disconnected,
    Timeout,
    /// The file is no longer offered.
    NotShared,
    /// The sender's file changed after it was offered.
    SourceChanged,
    SourceUnreadable,
    /// Size or checksum do not match.
    Damaged,
    NoSpace,
    NameExists,
    CannotWrite,
    /// The folder is not the one the user chose any more.
    FolderChanged,
    NetworkVolume,
    /// A file cannot get its name there without a risk for others, or others could read it.
    UnsafeFolder,
    Busy,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransferState {
    Queued,
    Running,
    /// For a received file: where it is.
    Done(Option<PathBuf>),
    Failed(TransferError),
}

impl TransferState {
    pub fn finished(&self) -> bool {
        matches!(self, Self::Done(_) | Self::Failed(_))
    }
}

#[derive(Clone, Debug)]
pub struct TransferView {
    pub id: TransferId,
    pub receiving: bool,
    pub peer: PeerId,
    pub file: FileId,
    pub name: String,
    pub size: u64,
    pub done: u64,
    pub state: TransferState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RejectReason {
    Folder,
    Link,
    Hidden,
    Special,
    /// Its content is only in the cloud; reading it would start a download.
    OnlineOnly,
    TooLarge,
    TooMany,
    Unreadable,
}

/// What became of files that were dropped or chosen.
#[derive(Clone, Debug, Default)]
pub struct AddReport {
    pub serial: u64,
    pub added: usize,
    pub rejected: Vec<RejectReason>,
}

#[derive(Clone, Debug)]
pub struct View {
    pub revision: u64,
    pub status: Status,
    pub me: PeerId,
    /// Wrong codes were tried too often; no new connections until then.
    pub paused_for: Option<Duration>,
    pub peers: Vec<PeerView>,
    pub files: Vec<LocalFile>,
    pub transfers: Vec<TransferView>,
    pub add_report: AddReport,
    /// The one text of the shared space.
    pub text: Arc<str>,
    /// Grows with every change of `text`, made here or elsewhere; 0 for the text of the start.
    pub text_serial: u64,
}

/// Decides exactly once whether a received file may still get its name: either the disk thread
/// commits right before the rename, or a cancel, stop, lost connection or timeout withdraws it.
#[derive(Default)]
pub(crate) struct Commit(AtomicU8);

impl Commit {
    const COMMITTED: u8 = 1;
    const WITHDRAWN: u8 = 2;

    fn decide(&self, to: u8) -> bool {
        let old = self
            .0
            .compare_exchange(0, to, Ordering::SeqCst, Ordering::SeqCst);
        old.is_ok() || old == Err(to)
    }

    /// `true`: the file may appear now, and the result of that is what counts.
    pub fn commit(&self) -> bool {
        self.decide(Self::COMMITTED)
    }

    /// `true`: the file will never appear.
    pub fn withdraw(&self) -> bool {
        self.decide(Self::WITHDRAWN)
    }

    pub fn committed(&self) -> bool {
        self.0.load(Ordering::SeqCst) == Self::COMMITTED
    }
}

pub(crate) struct TransferRow {
    pub view: TransferView,
    pub cancel: watch::Sender<bool>,
    pub commit: Arc<Commit>,
}

pub(crate) struct Inner {
    pub revision: u64,
    pub status: Status,
    pub me: PeerId,
    pub paused_until: Option<Instant>,
    pub peers: BTreeMap<PeerId, PeerView>,
    pub files: Vec<Offered>,
    pub next_file: FileId,
    pub text: Arc<str>,
    pub text_version: TextVersion,
    pub text_serial: u64,
    pub transfers: BTreeMap<TransferId, TransferRow>,
    pub next_transfer: TransferId,
    pub add_report: AddReport,
}

impl Inner {
    /// Takes over a text if it is newer than the present one.
    pub fn take_text(&mut self, version: TextVersion, text: Arc<str>) -> bool {
        let newer = version > self.text_version;
        if newer {
            if self.text != text {
                self.text = text;
                self.text_serial += 1;
            }
            self.text_version = version;
        }
        newer
    }

    /// The place after everything that is in the common list now.
    pub fn next_order(&self) -> u64 {
        let own = self.files.iter().map(|f| f.order);
        let others = self.peers.values().flat_map(|p| p.files.iter());
        let last = own.chain(others.map(|f| f.order)).max();
        last.map_or(1, |n| n.saturating_add(1))
    }
}

/// The state of one share. A later share has its own, so a late result never reaches it.
pub(crate) struct Shared {
    inner: Mutex<Inner>,
    changed: Condvar,
    /// Wakes the connections when the text or the offered files changed.
    pub outgoing: watch::Sender<u64>,
    pub stop: watch::Sender<bool>,
    /// For the whole share: a change of the network does not give new attempts.
    pub guard: Mutex<AttemptGuard>,
    /// Tests: nobody reaches this side. 1: refused at once, 2: no answer.
    #[cfg(test)]
    pub firewall: std::sync::atomic::AtomicUsize,
}

impl Shared {
    pub fn new(me: PeerId) -> Self {
        Self {
            inner: Mutex::new(Inner {
                revision: 1,
                status: Status::Starting,
                me,
                paused_until: None,
                peers: BTreeMap::new(),
                files: Vec::new(),
                next_file: 1,
                text: Arc::from(""),
                text_version: TextVersion::default(),
                text_serial: 0,
                transfers: BTreeMap::new(),
                next_transfer: 1,
                add_report: AddReport::default(),
            }),
            changed: Condvar::new(),
            outgoing: watch::Sender::new(0),
            stop: watch::Sender::new(false),
            guard: Mutex::default(),
            #[cfg(test)]
            firewall: Default::default(),
        }
    }

    pub fn read<R>(&self, f: impl FnOnce(&Inner) -> R) -> R {
        f(&self.lock())
    }

    /// Changes the state and tells whoever waits. Short work only: the GUI thread reads it.
    pub fn update<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let mut inner = self.lock();
        let result = f(&mut inner);
        inner.revision += 1;
        drop(inner);
        self.changed.notify_all();
        result
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn wake_connections(&self) {
        self.outgoing.send_modify(|n| *n += 1);
    }

    pub fn view(&self) -> View {
        let now = Instant::now();
        self.read(|s| View {
            revision: s.revision,
            status: s.status,
            me: s.me,
            paused_for: s
                .paused_until
                .and_then(|u| u.checked_duration_since(now))
                .filter(|d| !d.is_zero()),
            peers: s.peers.values().cloned().collect(),
            files: s.files.iter().map(Offered::view).collect(),
            transfers: s.transfers.values().map(|t| t.view.clone()).collect(),
            add_report: s.add_report.clone(),
            text: s.text.clone(),
            text_serial: s.text_serial,
        })
    }

    /// Blocks until the transfer ended. For a thread that is not the GUI's.
    pub fn wait_transfer(&self, id: TransferId) -> TransferState {
        let mut inner = self.lock();
        loop {
            match inner.transfers.get(&id) {
                None => return TransferState::Failed(TransferError::Stopped),
                Some(row) if row.view.state.finished() => return row.view.state.clone(),
                Some(_) => {}
            }
            inner = self
                .changed
                .wait(inner)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub fn add_transfer(
        &self,
        receiving: bool,
        peer: PeerId,
        file: FileId,
        name: String,
        size: u64,
    ) -> (TransferId, watch::Receiver<bool>, Arc<Commit>) {
        let (cancel, cancelled) = watch::channel(false);
        let commit = Arc::new(Commit::default());
        let row_commit = commit.clone();
        let id = self.update(|s| {
            let id = s.next_transfer;
            s.next_transfer += 1;
            let view = TransferView {
                id,
                receiving,
                peer,
                file,
                name,
                size,
                done: 0,
                state: TransferState::Queued,
            };
            s.transfers.insert(
                id,
                TransferRow {
                    view,
                    cancel,
                    commit: row_commit,
                },
            );
            let finished: Vec<_> = s
                .transfers
                .iter()
                .filter(|(_, t)| t.view.state.finished())
                .map(|(id, _)| *id)
                .collect();
            for old in finished
                .iter()
                .take(finished.len().saturating_sub(MAX_TRANSFER_ROWS))
            {
                s.transfers.remove(old);
            }
            id
        });
        (id, cancelled, commit)
    }

    pub fn set_transfer(&self, id: TransferId, state: TransferState) {
        self.update(|s| {
            if let Some(row) = s.transfers.get_mut(&id)
                && !row.view.state.finished()
            {
                row.view.state = state;
            }
        });
    }

    pub fn progress(&self, id: TransferId, done: u64) {
        self.update(|s| {
            if let Some(row) = s.transfers.get_mut(&id) {
                row.view.done = done;
            }
        });
    }

    /// All connections are gone: forget peers and what they offered.
    pub fn clear_connections(&self, status: Status) {
        self.update(|s| {
            s.status = status;
            s.peers.clear();
            let error = match status {
                Status::Stopped(_) => TransferError::Stopped,
                _ => TransferError::Disconnected,
            };
            for row in s.transfers.values_mut() {
                // A file that is getting its name at this moment reports its own end.
                if !row.view.state.finished() && row.commit.withdraw() {
                    row.view.state = TransferState::Failed(error);
                }
            }
        });
    }
}

/// Counts something that must be over before it is forgotten.
pub(crate) struct Counted(&'static std::sync::atomic::AtomicUsize);

impl Counted {
    pub fn new(counter: &'static std::sync::atomic::AtomicUsize) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Peers that may not be dialled again in this share. Bounded. The ID of a failed connection is
/// not proved, so it counts only together with the address it came from or was found at.
#[derive(Default)]
pub(crate) struct Refused(HashSet<(PeerId, IpAddr)>);

impl Refused {
    pub fn insert(&mut self, id: PeerId, at: IpAddr) {
        if self.0.len() < crate::limits::MAX_REFUSED {
            self.0.insert((id, at));
        }
    }

    pub fn contains(&self, id: PeerId, at: IpAddr) -> bool {
        self.0.contains(&(id, at)) || self.0.len() >= crate::limits::MAX_REFUSED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stranger can claim the ID of a partner. That must not keep the partner out, which is
    /// at another address.
    #[test]
    fn a_refusal_counts_for_one_address_and_the_list_is_bounded() {
        let mut refused = Refused::default();
        let (id, other) = (PeerId([1; 16]), PeerId([2; 16]));
        let (stranger, partner) = (IpAddr::from([10, 0, 0, 1]), IpAddr::from([10, 0, 0, 2]));
        refused.insert(id, stranger);
        assert!(refused.contains(id, stranger));
        assert!(!refused.contains(id, partner) && !refused.contains(other, stranger));
        for i in 0..crate::limits::MAX_REFUSED {
            refused.insert(PeerId((i as u128 + 10).to_be_bytes()), stranger);
        }
        assert!(
            refused.contains(id, partner),
            "a full list refuses everybody"
        );
    }

    #[test]
    fn only_one_side_decides_about_a_file() {
        let commit = Commit::default();
        assert!(commit.commit() && !commit.withdraw() && commit.committed());
        let commit = Commit::default();
        assert!(commit.withdraw() && !commit.commit() && commit.withdraw());
        assert!(!commit.committed());
    }
}
