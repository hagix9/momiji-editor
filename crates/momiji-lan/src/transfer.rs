// SPDX-License-Identifier: Apache-2.0

//! One file over one connection: request, header (size), data, end (SHA-256), receipt.
//! Memory per transfer does not depend on the size of the file.

use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::OwnedSemaphorePermit;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use crate::limits::{DISK_CHUNK, DISK_TIMEOUT, FINISH_TIMEOUT, RECEIPT_TIMEOUT, STALL_TIMEOUT};
use crate::local::{Offered, OpenSource};
use crate::proto::{Kind, refusal_byte, refusal_error};
use crate::secure::{MAX_FRAGMENT, Receiver, SecureError, Sender};
use crate::state::{Commit, Counted, RemoteFile, Shared, TransferError, TransferId, TransferState};

/// Disk operations that have not returned. A cancelled one counts until it really ends.
pub(crate) static DISK_WORK: AtomicUsize = AtomicUsize::new(0);

/// Where the bytes of one received file go. Dropping it before `publish` must leave nothing.
pub trait Incoming: Send {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Makes the complete file visible under (or near) `name`; never replaces a file. Must ask
    /// `may_appear` once, right before the file becomes visible, and leave nothing on `false`.
    fn publish(self: Box<Self>, name: &str, may_appear: &dyn Fn() -> bool) -> io::Result<PathBuf>;
}

/// Creates the [`Incoming`] for a size. Called on a disk thread after the sender agreed.
pub type Destination = Arc<dyn Fn(u64) -> io::Result<Box<dyn Incoming>> + Send + Sync>;

/// The place of one transfer. Disk work holds it too, so a transfer that was given up while its
/// disk does not answer keeps its place until the disk does.
#[derive(Clone)]
pub(crate) struct Place {
    _permit: Arc<OwnedSemaphorePermit>,
    commit: Arc<Commit>,
}

impl Place {
    pub fn new(permit: OwnedSemaphorePermit, commit: Arc<Commit>) -> Self {
        Self {
            _permit: Arc::new(permit),
            commit,
        }
    }
}

/// The result comes before what was held: a result nobody waits for any more (it can hold a file
/// to remove) is dropped first, and only then does the work count as ended.
fn disk_job<T: Send + 'static>(
    place: &Place,
    work: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<(T, (Counted, Place))> {
    let held = (Counted::new(&DISK_WORK), place.clone());
    tokio::task::spawn_blocking(move || (work(), held))
}

async fn disk<T: Send + 'static>(
    place: &Place,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, TransferError> {
    match timeout(DISK_TIMEOUT, disk_job(place, work)).await {
        Ok(Ok((value, _held))) => Ok(value),
        Ok(Err(_)) => Err(TransferError::CannotWrite),
        Err(_) => Err(TransferError::Timeout),
    }
}

fn write_error(error: &io::Error) -> TransferError {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ENOTSUP) {
        return TransferError::UnsafeFolder;
    }
    // The answer of `momiji_storage::received` for such a folder.
    #[cfg(windows)]
    if error.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_NOT_SUPPORTED as i32) {
        return TransferError::UnsafeFolder;
    }
    match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => TransferError::NoSpace,
        io::ErrorKind::AlreadyExists => TransferError::NameExists,
        io::ErrorKind::NotFound => TransferError::FolderChanged,
        io::ErrorKind::Unsupported => TransferError::NetworkVolume,
        _ => TransferError::CannotWrite,
    }
}

impl From<SecureError> for TransferError {
    fn from(error: SecureError) -> Self {
        match error {
            SecureError::Io => Self::Disconnected,
            SecureError::WrongKey | SecureError::Protocol => Self::Damaged,
        }
    }
}

/// Asks for `file` and writes it. The destination is created only after the sender agreed.
pub(crate) async fn receive<R, W>(
    rx: &mut Receiver<R>,
    tx: &mut Sender<W>,
    shared: &Arc<Shared>,
    id: TransferId,
    file: &RemoteFile,
    destination: Destination,
    place: &Place,
) -> Result<PathBuf, TransferError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    tx.send(Kind::Request, &file.id.to_be_bytes(), STALL_TIMEOUT)
        .await?;
    let size = match rx.receive(DISK_TIMEOUT + STALL_TIMEOUT).await? {
        (Kind::Header, body) => {
            u64::from_be_bytes(body.try_into().map_err(|_| TransferError::Damaged)?)
        }
        (Kind::Refused, body) => return Err(refusal_error(body.first().copied().unwrap_or(0))),
        _ => return Err(TransferError::Damaged),
    };
    if size != file.size {
        return Err(TransferError::SourceChanged);
    }
    let mut incoming = disk(place, move || destination(size))
        .await?
        .map_err(|e| write_error(&e))?;
    let mut hash = Sha256::new();
    let mut buffer = Vec::with_capacity(DISK_CHUNK + MAX_FRAGMENT);
    let mut done = 0u64;
    // The sender may wait for its disk as long as DISK_TIMEOUT. The limit is for a whole chunk,
    // so a sender that sends single bytes does not keep the place for ever.
    let patience = DISK_TIMEOUT + STALL_TIMEOUT;
    let mut until = Instant::now() + patience;
    let expected = loop {
        let (kind, body) = timeout_at(until, rx.receive(patience))
            .await
            .map_err(|_| TransferError::Timeout)??;
        match kind {
            Kind::Data => {
                done += body.len() as u64;
                if body.is_empty() || done > size {
                    return Err(TransferError::Damaged);
                }
                buffer.extend_from_slice(&body);
            }
            Kind::End => break body,
            Kind::Refused => return Err(refusal_error(body.first().copied().unwrap_or(0))),
            _ => return Err(TransferError::Damaged),
        }
        if buffer.len() >= DISK_CHUNK || done == size {
            (incoming, hash, buffer) = disk(place, move || {
                hash.update(&buffer);
                incoming.write(&buffer)?;
                buffer.clear();
                Ok::<_, io::Error>((incoming, hash, buffer))
            })
            .await?
            .map_err(|e| write_error(&e))?;
            shared.progress(id, done);
            until = Instant::now() + patience;
        }
    };
    if done != size || hash.finalize()[..] != expected[..] {
        return Err(TransferError::Damaged);
    }
    let name = file.name.clone();
    let (commit, record) = (place.commit.clone(), shared.clone());
    let mut job = disk_job(place, move || {
        let end = incoming
            .publish(&name, &|| commit.commit())
            .map_err(|e| write_error(&e));
        // Once the file could appear, what really happened is recorded here, also if nobody
        // waits for this thread any more.
        if commit.committed() {
            record.set_transfer(
                id,
                match &end {
                    Ok(at) => TransferState::Done(Some(at.clone())),
                    Err(error) => TransferState::Failed(*error),
                },
            );
        }
        end
    });
    let end = match timeout(FINISH_TIMEOUT, &mut job).await {
        Ok(end) => end,
        Err(_) if place.commit.withdraw() => return Err(TransferError::Timeout),
        Err(_) => job.await,
    };
    let at = end.map_err(|_| TransferError::CannotWrite)?.0?;
    // The file is complete even if the receipt does not arrive.
    let _ = tx.send(Kind::Received, &[], RECEIPT_TIMEOUT).await;
    Ok(at)
}

/// Sends an offered file. `still_offered` is asked for every piece.
pub(crate) async fn send<R, W>(
    rx: &mut Receiver<R>,
    tx: &mut Sender<W>,
    shared: &Shared,
    id: TransferId,
    file: Offered,
    still_offered: impl Fn() -> bool,
    place: &Place,
) -> Result<(), TransferError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let result = send_inner(rx, tx, shared, id, file, still_offered, place).await;
    if let Err(error) = &result
        && !matches!(error, TransferError::Disconnected | TransferError::Damaged)
    {
        refuse(tx, *error).await;
    }
    result
}

pub(crate) async fn refuse<W: AsyncWrite + Unpin>(tx: &mut Sender<W>, error: TransferError) {
    let _ = tx
        .send(
            Kind::Refused,
            &[refusal_byte(error)],
            Duration::from_secs(2),
        )
        .await;
}

async fn send_inner<R, W>(
    rx: &mut Receiver<R>,
    tx: &mut Sender<W>,
    shared: &Shared,
    id: TransferId,
    file: Offered,
    still_offered: impl Fn() -> bool,
    place: &Place,
) -> Result<(), TransferError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let size = file.size();
    let mut source = disk(place, move || file.open()).await??;
    tx.send(Kind::Header, &size.to_be_bytes(), STALL_TIMEOUT)
        .await?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; DISK_CHUNK];
    let mut done = 0u64;
    while done < size {
        if !still_offered() {
            return Err(TransferError::NotShared);
        }
        let want = usize::try_from(size - done)
            .unwrap_or(usize::MAX)
            .min(DISK_CHUNK);
        (source, hash, buffer) = disk(place, move || {
            read_piece(&mut source, &mut buffer[..want])?;
            hash.update(&buffer[..want]);
            Ok::<_, TransferError>((source, hash, buffer))
        })
        .await??;
        for piece in buffer[..want].chunks(MAX_FRAGMENT) {
            tx.send(Kind::Data, piece, STALL_TIMEOUT).await?;
        }
        done += want as u64;
        shared.progress(id, done);
    }
    if !disk(place, move || source.unchanged()).await? {
        return Err(TransferError::SourceChanged);
    }
    tx.send(Kind::End, &hash.finalize(), STALL_TIMEOUT).await?;
    match rx.receive(FINISH_TIMEOUT + STALL_TIMEOUT).await? {
        (Kind::Received, _) => Ok(()),
        _ => Err(TransferError::Damaged),
    }
}

/// A file that became shorter ends early: that is a change, never a short copy.
fn read_piece(source: &mut OpenSource, buffer: &mut [u8]) -> Result<(), TransferError> {
    source.file.read_exact(buffer).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => TransferError::SourceChanged,
        _ => TransferError::SourceUnreadable,
    })
}
