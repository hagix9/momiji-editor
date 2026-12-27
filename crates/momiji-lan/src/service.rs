// SPDX-License-Identifier: Apache-2.0

//! The thread that owns every connection of one share.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::code::ShareCode;
use crate::discovery::{self, Discovery, Found};
use crate::limits::*;
use crate::local::Offered;
use crate::net::{Network, local_networks};
use crate::proto::{self, Kind};
use crate::secure::{self, Connection, Key, SecureError};
use crate::state::{
    Commit, Counted, FileId, PeerId, PeerView, Refused, RejectReason, RemoteFile, Shared, Status,
    StopReason, TextVersion, TransferError, TransferId, TransferState, View,
};
use crate::transfer::{self, DISK_WORK, Destination, Place};

static SHARES: AtomicUsize = AtomicUsize::new(0);
/// A stopped share may still be ending while the next one starts; a third one waits.
const MAX_SHARES: usize = 2;
/// Tests put several machines into one process.
#[cfg(any(test, feature = "test-support"))]
static MORE_SHARES: AtomicUsize = AtomicUsize::new(0);

fn max_shares() -> usize {
    #[cfg(any(test, feature = "test-support"))]
    return MAX_SHARES + MORE_SHARES.load(Ordering::SeqCst);
    #[cfg(not(any(test, feature = "test-support")))]
    MAX_SHARES
}

type Networks = Arc<dyn Fn() -> Vec<Network> + Send + Sync>;

/// How a share finds its network. A product build has exactly one way.
#[derive(Clone)]
pub struct Config {
    networks: Networks,
    discovery: Discovery,
}

impl Config {
    /// The physical local network, found with mDNS.
    pub fn local_network() -> Self {
        Self {
            networks: Arc::new(local_networks),
            discovery: Discovery::Mdns,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartError {
    /// Work of an earlier share (for example on a disk that does not answer) has not ended.
    StillEnding,
    System,
}

/// Shares whose thread has not ended.
pub fn active_shares() -> usize {
    SHARES.load(Ordering::SeqCst)
}

enum Command {
    Add(Vec<PathBuf>),
    Receive {
        id: TransferId,
        peer: PeerId,
        file: RemoteFile,
        destination: Destination,
        cancelled: watch::Receiver<bool>,
        commit: Arc<Commit>,
    },
}

/// The text a machine has when it starts sharing.
#[derive(Debug)]
pub enum Brought {
    /// Not from a share with this code. Everything two others share is newer.
    New(String),
    /// What the share with this code had when it ended here, with its [`LanShare::text_version`].
    Same(String, TextVersion),
    /// The same, edited since.
    Edited(String, TextVersion),
}

/// A running share. Dropping it stops it.
pub struct LanShare {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedSender<Command>,
    ended: Arc<AtomicBool>,
}

impl LanShare {
    pub fn start(code: ShareCode, config: Config) -> Result<Self, StartError> {
        Self::start_with(code, config, Brought::New(String::new()))
    }

    /// `text` must not be larger than a shared text may be.
    pub fn start_with(code: ShareCode, config: Config, text: Brought) -> Result<Self, StartError> {
        if active_shares() >= max_shares() || DISK_WORK.load(Ordering::SeqCst) >= MAX_DISK_THREADS {
            return Err(StartError::StillEnding);
        }
        let me = PeerId::random().map_err(|_| StartError::System)?;
        let (text, version) = match text {
            Brought::New(text) if text.is_empty() => (text, TextVersion::default()),
            Brought::New(text) => (
                text,
                TextVersion {
                    edit: TextVersion::BROUGHT,
                    author: me.0,
                },
            ),
            Brought::Same(text, version) => (text, version),
            Brought::Edited(text, version) => (text, version.edited(me)),
        };
        if text.len() > MAX_TEXT_BYTES {
            return Err(StartError::System);
        }
        let shared = Arc::new(Shared::new(me));
        // Before anybody can be connected.
        shared.update(|s| (s.text, s.text_version) = (text.into(), version));
        // Not a queue that can grow without limit: `add_files` and `receive` check the numbers.
        let (commands, inbox) = mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let counted = Counted::new(&SHARES);
        let (state, done) = (shared.clone(), ended.clone());
        std::thread::Builder::new()
            .name("momiji-lan".into())
            .spawn(move || {
                let _counted = counted;
                let reason = thread_main(&state, code, &config, inbox);
                state.clear_connections(Status::Stopped(reason));
                done.store(true, Ordering::SeqCst);
            })
            .map_err(|_| StartError::System)?;
        Ok(Self {
            shared,
            commands,
            ended,
        })
    }

    pub fn view(&self) -> View {
        self.shared.view()
    }

    pub fn revision(&self) -> u64 {
        self.shared.read(|s| s.revision)
    }

    /// Asks the share to end. Returns at once; [`Self::ended`] tells when it did.
    pub fn stop(&self) {
        self.shared.stop.send_replace(true);
        self.shared
            .clear_connections(Status::Stopped(StopReason::User));
    }

    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// The share ended and no thread works on a disk any more: every received file that was not
    /// complete had its removal tried.
    pub fn settled(&self) -> bool {
        self.ended() && DISK_WORK.load(Ordering::SeqCst) == 0
    }

    /// Replaces the shared text for everybody; the last edit wins. Returns the new
    /// [`View::text_serial`], or `None` if the text is too large (then nothing changes).
    pub fn set_text(&self, text: &str) -> Option<u64> {
        if text.len() > MAX_TEXT_BYTES {
            return None;
        }
        let serial = self.shared.update(|s| {
            s.take_text(s.text_version.edited(s.me), Arc::from(text));
            s.text_serial
        });
        self.shared.wake_connections();
        Some(serial)
    }

    /// To go on from the present text in a later share with the same code.
    pub fn text_version(&self) -> TextVersion {
        self.shared.read(|s| s.text_version)
    }

    /// Offers files; the result arrives in [`View::add_report`].
    pub fn add_files(&self, mut paths: Vec<PathBuf>) {
        // One more than allowed is enough to report that there were too many.
        paths.truncate(MAX_FILES + 1);
        let _ = self.commands.send(Command::Add(paths));
    }

    /// Stops offering a file, also to a transfer that is running.
    pub fn remove_file(&self, id: FileId) {
        self.shared.update(|s| s.files.retain(|f| f.id != id));
        self.shared.wake_connections();
    }

    /// Fetches a file a peer offers. A file that is already on its way is not fetched twice.
    pub fn receive(
        &self,
        peer: PeerId,
        file: FileId,
        destination: Destination,
    ) -> Option<TransferId> {
        receive(&self.shared, &self.commands, peer, file, destination, false)
    }

    /// Fetches for a thread that may wait: a file dragged to another program.
    pub fn fetcher(&self) -> Fetcher {
        Fetcher {
            shared: self.shared.clone(),
            commands: self.commands.clone(),
        }
    }

    pub fn cancel(&self, id: TransferId) {
        self.shared.read(|s| {
            if let Some(row) = s.transfers.get(&id) {
                row.cancel.send_replace(true);
            }
        });
    }
}

/// See [`LanShare::fetcher`]. It does not keep the share alive.
#[derive(Clone)]
pub struct Fetcher {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedSender<Command>,
}

impl Fetcher {
    /// Fetches the file and returns when that ended. Never call it on the GUI thread.
    pub fn fetch(&self, peer: PeerId, file: FileId, destination: Destination) -> TransferState {
        match receive(&self.shared, &self.commands, peer, file, destination, true) {
            Some(id) => self.shared.wait_transfer(id),
            None => TransferState::Failed(TransferError::NotShared),
        }
    }
}

/// `again`: also if the same file is already on its way (a drag has its own destination).
fn receive(
    shared: &Shared,
    commands: &mpsc::UnboundedSender<Command>,
    peer: PeerId,
    file: FileId,
    destination: Destination,
    again: bool,
) -> Option<TransferId> {
    let file = shared.read(|s| {
        let running = s.transfers.values().filter(|t| !t.view.state.finished());
        let (mut all, mut same) = (0, false);
        for t in running.filter(|t| t.view.receiving) {
            all += 1;
            same |= t.view.peer == peer && t.view.file == file;
        }
        if all >= MAX_PEERS * MAX_FILES || (same && !again) {
            return None;
        }
        let files = &s.peers.get(&peer)?.files;
        files.iter().find(|f| f.id == file).cloned()
    })?;
    let (id, cancelled, commit) =
        shared.add_transfer(true, peer, file.id, file.name.clone(), file.size);
    let command = Command::Receive {
        id,
        peer,
        file,
        destination,
        cancelled,
        commit,
    };
    if commands.send(command).is_err() {
        shared.set_transfer(id, TransferState::Failed(TransferError::Stopped));
    }
    Some(id)
}

#[cfg(test)]
impl LanShare {
    pub(crate) fn failures_for_test(&self) -> u32 {
        lock(&self.shared.guard).total()
    }

    pub(crate) fn firewall_for_test(&self, how: usize) {
        self.shared.firewall.store(how, Ordering::SeqCst);
    }

    pub(crate) fn fail_for_test(&self, times: u32) {
        for _ in 0..times {
            lock(&self.shared.guard).fail(Instant::now());
        }
    }
}

impl Drop for LanShare {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn thread_main(
    shared: &Arc<Shared>,
    code: ShareCode,
    config: &Config,
    inbox: mpsc::UnboundedReceiver<Command>,
) -> StopReason {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .max_blocking_threads(MAX_DISK_THREADS)
        .thread_keep_alive(Duration::from_secs(1))
        .build();
    let Ok(runtime) = runtime else {
        return StopReason::Internal;
    };
    let mut stop = shared.stop.subscribe();
    let reason = runtime.block_on(async {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stop| *stop) => StopReason::User,
            reason = supervise(shared, code, config, inbox) => reason,
        }
    });
    // Tasks end here; a disk operation that does not return keeps only its own thread.
    runtime.shutdown_timeout(STOP_TIMEOUT);
    reason
}

/// Builds the network side, and builds it again when the interfaces change.
async fn supervise(
    shared: &Arc<Shared>,
    code: ShareCode,
    config: &Config,
    mut inbox: mpsc::UnboundedReceiver<Command>,
) -> StopReason {
    let receiving = Arc::new(Semaphore::new(MAX_RECEIVING));
    let sending = Arc::new(Semaphore::new(MAX_SENDING));
    let mut me = shared.read(|s| s.me);
    loop {
        let networks = (config.networks)();
        if networks.is_empty() {
            shared.clear_connections(Status::NoNetwork);
            if let Err(reason) = without_network(shared, config, &mut inbox).await {
                return reason;
            }
            continue;
        }
        match bind(&networks).await {
            Ok((listeners, port)) => {
                let (calls, called) = mpsc::channel(MAX_SENDING);
                let layer = Arc::new(Layer {
                    shared: shared.clone(),
                    code: code.clone(),
                    me,
                    port,
                    sessions: Mutex::default(),
                    refused: Mutex::default(),
                    receiving: receiving.clone(),
                    sending: sending.clone(),
                    calls,
                });
                shared.clear_connections(Status::Active);
                let end = layer
                    .run(&networks, listeners, config, &mut inbox, called)
                    .await;
                if let Some(reason) = end {
                    return reason;
                }
                shared.clear_connections(Status::Starting);
            }
            Err(_) => {
                shared.clear_connections(Status::NoNetwork);
                if let Err(reason) = without_network(shared, config, &mut inbox).await {
                    return reason;
                }
            }
        }
        // A new identity, so nothing of the old network side can be mistaken for the new one.
        match PeerId::random() {
            Ok(id) => me = id,
            Err(_) => return StopReason::Internal,
        }
        shared.update(|s| s.me = me);
    }
}

/// Waits a moment, still taking files.
async fn without_network(
    shared: &Arc<Shared>,
    config: &Config,
    inbox: &mut mpsc::UnboundedReceiver<Command>,
) -> Result<(), StopReason> {
    let until = tokio::time::Instant::now() + NETWORK_CHECK_EVERY;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(until) => return Ok(()),
            command = inbox.recv() => match command {
                None => return Err(StopReason::User),
                Some(Command::Add(paths)) => add_files(shared.clone(), paths).await,
                Some(Command::Receive { id, .. }) => {
                    shared.set_transfer(id, TransferState::Failed(TransferError::Disconnected));
                }
            }
        }
        if !(config.networks)().is_empty() && tokio::time::Instant::now() >= until {
            return Ok(());
        }
    }
}

/// Listens on every network address with one port, never on all addresses of the machine.
async fn bind(networks: &[Network]) -> std::io::Result<(Vec<(TcpListener, Network)>, u16)> {
    let mut last = std::io::Error::from(std::io::ErrorKind::AddrInUse);
    'again: for _ in 0..10 {
        let mut port = 0;
        let mut listeners = Vec::new();
        for network in networks {
            match TcpListener::bind((network.address, port)).await {
                Ok(listener) => {
                    port = listener.local_addr()?.port();
                    listeners.push((listener, network.clone()));
                }
                Err(error) => {
                    last = error;
                    continue 'again;
                }
            }
        }
        return Ok((listeners, port));
    }
    Err(last)
}

async fn add_files(shared: Arc<Shared>, paths: Vec<PathBuf>) {
    let counted = Counted::new(&DISK_WORK);
    let examine = tokio::task::spawn_blocking(move || {
        let _counted = counted;
        paths
            .iter()
            .map(|p| Offered::examine(p))
            .collect::<Vec<_>>()
    });
    let results = match timeout(DISK_TIMEOUT, examine).await {
        Ok(Ok(results)) => results,
        _ => vec![Err(RejectReason::Unreadable)],
    };
    shared.update(|s| {
        let mut report = crate::state::AddReport {
            serial: s.add_report.serial + 1,
            ..Default::default()
        };
        for result in results {
            match result {
                Ok(mut file) => {
                    if s.files.iter().any(|f| f.same_file(&file)) {
                        continue;
                    }
                    // The same path with new content replaces the old offer.
                    s.files.retain(|f| !f.same_path(&file));
                    if s.files.len() >= MAX_FILES {
                        report.rejected.push(RejectReason::TooMany);
                        continue;
                    }
                    file.id = s.next_file;
                    file.order = s.next_order();
                    s.next_file += 1;
                    s.files.push(file);
                    report.added += 1;
                }
                Err(reason) => report.rejected.push(reason),
            }
        }
        s.add_report = report;
    });
    shared.wake_connections();
}

/// The two directions of a proved file connection.
type FileChannel = (
    secure::Receiver<tokio::net::tcp::OwnedReadHalf>,
    secure::Sender<tokio::net::tcp::OwnedWriteHalf>,
);

/// A proved control connection.
struct Session {
    file_key: Key,
    /// Where the peer listens, for file connections.
    address: IpAddr,
    port: Option<u16>,
    /// The peer knows [`Kind::CallBack`].
    calls_back: bool,
    /// It could not be reached for a file before, but it reached us.
    unreachable: bool,
    /// How many [`Kind::CallBack`] are to be sent to it.
    asks: usize,
    /// Receives that wait for a connection from it.
    waiting: VecDeque<oneshot::Sender<FileChannel>>,
    /// Closed when the session ends; its file connections end with it.
    alive: watch::Sender<bool>,
}

/// Everything that depends on the current interfaces.
struct Layer {
    shared: Arc<Shared>,
    code: ShareCode,
    me: PeerId,
    port: u16,
    sessions: Mutex<HashMap<PeerId, Session>>,
    refused: Mutex<Refused>,
    receiving: Arc<Semaphore>,
    sending: Arc<Semaphore>,
    /// Peers that asked for a file connection from here.
    calls: mpsc::Sender<PeerId>,
}

/// Gives a reserved attempt back unless it was counted as a wrong guess.
struct Attempt<'a> {
    layer: &'a Layer,
    open: bool,
}

impl Attempt<'_> {
    fn proved(mut self) {
        self.open = false;
        lock(&self.layer.shared.guard).release();
    }
}

/// Every attempt that did not end with a proof is a guess the other side could make, also when
/// the task is given up in between.
impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let now = Instant::now();
        let mut guard = lock(&self.layer.shared.guard);
        guard.fail(now);
        let until = guard.paused_for(now).map(|left| now + left);
        drop(guard);
        self.layer.shared.update(|s| s.paused_until = until);
    }
}

/// Forgets the session and what the peer offered when the control connection ends.
struct Registered<'a> {
    layer: &'a Layer,
    peer: PeerId,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        lock(&self.layer.sessions).remove(&self.peer);
        self.layer.shared.update(|s| s.peers.remove(&self.peer));
    }
}

#[derive(Debug, Eq, PartialEq)]
enum DialEnd {
    /// The session was open and ended.
    Ended,
    /// The code is different, or the other side is not what it says.
    Refused,
    Unreachable,
}

struct Candidate {
    address: SocketAddr,
    /// When the side with the smaller ID may dial; the other one waits longer.
    next: Instant,
    backoff: Duration,
    dialling: bool,
}

impl Layer {
    /// `None`: the interfaces changed.
    async fn run(
        self: &Arc<Self>,
        networks: &[Network],
        listeners: Vec<(TcpListener, Network)>,
        config: &Config,
        inbox: &mut mpsc::UnboundedReceiver<Command>,
        calls: mpsc::Receiver<PeerId>,
    ) -> Option<StopReason> {
        // Dropping the set aborts every task, and with them all connections.
        let mut tasks: JoinSet<()> = JoinSet::new();
        let pending = Arc::new(Semaphore::new(MAX_PENDING));
        for (listener, network) in listeners {
            let (layer, pending) = (self.clone(), pending.clone());
            tasks.spawn(async move { layer.listen(listener, network, pending).await });
        }
        let (found, peers) = mpsc::channel(MAX_CANDIDATES);
        let layer = self.clone();
        tasks.spawn(async move { layer.dial_loop(peers).await });
        let layer = self.clone();
        tasks.spawn(async move { layer.call_loop(calls).await });
        // Discovery that ended starts again, not at once. Open connections do not need it.
        let discovery = async {
            loop {
                let _ = discovery::run(
                    config.discovery.clone(),
                    self.me,
                    self.port,
                    networks.to_vec(),
                    found.clone(),
                )
                .await;
                let _ = found.send(Found::Restarted).await;
                sleep(NETWORK_CHECK_EVERY).await;
            }
        };
        tokio::pin!(discovery);
        let mut check = tokio::time::interval(NETWORK_CHECK_EVERY);
        check.tick().await;
        loop {
            tokio::select! {
                _ = check.tick() => {
                    if (config.networks)() != networks {
                        return None;
                    }
                    if lock(&self.shared.guard).exhausted() {
                        return Some(StopReason::TooManyFailures);
                    }
                }
                () = &mut discovery => {}
                command = inbox.recv() => match command {
                    None => return Some(StopReason::User),
                    Some(Command::Add(paths)) => {
                        let shared = self.shared.clone();
                        tasks.spawn(add_files(shared, paths));
                    }
                    Some(Command::Receive { id, peer, file, destination, cancelled, commit }) => {
                        let layer = self.clone();
                        tasks.spawn(async move {
                            let end = layer.receive(id, peer, &file, destination, cancelled, commit).await;
                            layer.shared.set_transfer(id, match end {
                                Ok(at) => TransferState::Done(Some(at)),
                                Err(error) => TransferState::Failed(error),
                            });
                        });
                    }
                },
                Some(_) = tasks.join_next() => {}
            }
        }
    }

    fn begin(&self) -> Option<Attempt<'_>> {
        // The lock is released first: dropping an `Attempt` takes it again.
        let allowed = lock(&self.shared.guard).begin(Instant::now());
        allowed.then(|| Attempt {
            layer: self,
            open: true,
        })
    }

    async fn listen(
        self: Arc<Self>,
        listener: TcpListener,
        network: Network,
        pending: Arc<Semaphore>,
    ) {
        let mut tasks: JoinSet<()> = JoinSet::new();
        let waiting: Arc<Mutex<HashMap<IpAddr, usize>>> = Arc::default();
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                Some(_) = tasks.join_next() => continue,
            };
            let Ok((stream, from)) = accepted else {
                sleep(Duration::from_millis(200)).await;
                continue;
            };
            if !network.contains(from.ip()) {
                continue;
            }
            #[cfg(test)]
            match self.shared.firewall.load(Ordering::SeqCst) {
                0 => {}
                1 => continue,
                _ => {
                    // Silence, as a firewall that drops everything.
                    std::mem::forget(stream);
                    continue;
                }
            }
            let Ok(permit) = pending.clone().try_acquire_owned() else {
                continue;
            };
            // A machine that proved the code may receive and send files at the same time.
            let proved = lock(&self.sessions)
                .values()
                .any(|s| s.address == from.ip());
            let most = MAX_PENDING_PER_ADDRESS + if proved { 2 * MAX_RECEIVING } else { 0 };
            {
                let mut waiting = lock(&waiting);
                let count = waiting.entry(from.ip()).or_default();
                if *count >= most {
                    continue;
                }
                *count += 1;
            }
            let place = Unproved {
                _permit: permit,
                waiting: waiting.clone(),
                address: from.ip(),
            };
            let layer = self.clone();
            tasks.spawn(async move { layer.answer(stream, from.ip(), place).await });
        }
    }

    async fn answer(&self, mut stream: TcpStream, from: IpAddr, place: Unproved) {
        let _ = stream.set_nodelay(true);
        let until = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
        let Ok(Ok((kind, peer))) =
            tokio::time::timeout_at(until, secure::read_preface(&mut stream)).await
        else {
            return;
        };
        match kind {
            Connection::Control => {
                if peer == self.me || !self.has_room_for(peer) {
                    return;
                }
                // A side that leaves or stays silent before its proof has learned nothing, and
                // it does not take the place of an attempt from others.
                let exchange = tokio::time::timeout_at(until, async {
                    let ready = || lock(&self.shared.guard).open(Instant::now());
                    let exchange =
                        secure::accept_exchange(&mut stream, &self.code, self.me, peer, ready)
                            .await?;
                    let proof = secure::read_proof(&mut stream).await?;
                    Ok::<_, SecureError>((exchange, proof))
                });
                let Ok(Ok((exchange, proof))) = exchange.await else {
                    return;
                };
                let noise = {
                    // Many friends at once may take all places for a moment. The proof was not
                    // looked at yet, so waiting for a place gives nothing away.
                    let attempt = loop {
                        if let Some(attempt) = self.begin() {
                            break attempt;
                        }
                        let open = lock(&self.shared.guard).open(Instant::now());
                        if !open || tokio::time::Instant::now() >= until {
                            return;
                        }
                        sleep(Duration::from_millis(50)).await;
                    };
                    match secure::check_proof(&exchange, &proof) {
                        Ok(noise) => {
                            attempt.proved();
                            noise
                        }
                        Err(_) => {
                            drop(attempt);
                            lock(&self.refused).insert(peer, from);
                            return;
                        }
                    }
                };
                let finish = secure::accept_finish(&mut stream, noise, exchange);
                if let Ok(Ok((noise, key))) = tokio::time::timeout_at(until, finish).await {
                    drop(place);
                    self.session(stream, noise, key, peer, from).await;
                }
            }
            Connection::File => {
                let session = {
                    let sessions = lock(&self.sessions);
                    sessions
                        .get(&peer)
                        .map(|s| (s.file_key.clone(), s.alive.subscribe()))
                };
                let Some((key, alive)) = session else { return };
                let proved = tokio::time::timeout_at(
                    until,
                    secure::accept_file(&mut stream, kind, &key, self.me, peer),
                )
                .await;
                let Ok(Ok(noise)) = proved else { return };
                let (read, write) = stream.into_split();
                let (mut rx, mut tx) = secure::channel(noise, read, write);
                self.serve(&mut rx, &mut tx, peer, alive, Some(place)).await;
            }
            Connection::FileBack => {
                // Only while a receive waits for it.
                let key = {
                    let sessions = lock(&self.sessions);
                    let session = sessions.get(&peer);
                    session
                        .filter(|s| s.waiting.iter().any(|w| !w.is_closed()))
                        .map(|s| s.file_key.clone())
                };
                let Some(key) = key else { return };
                let proved = tokio::time::timeout_at(
                    until,
                    secure::accept_file(&mut stream, kind, &key, self.me, peer),
                )
                .await;
                let Ok(Ok(noise)) = proved else { return };
                let (read, write) = stream.into_split();
                let mut channel = secure::channel(noise, read, write);
                let mut sessions = lock(&self.sessions);
                let Some(session) = sessions.get_mut(&peer) else {
                    return;
                };
                while let Some(waiting) = session.waiting.pop_front() {
                    match waiting.send(channel) {
                        Ok(()) => return,
                        Err(back) => channel = back,
                    }
                }
            }
        }
    }

    /// Opens the file connections that peers asked for, only at the address the proved control
    /// connection has. A peer gets no more at once than it may receive. As many more wait: the
    /// peer may ask for the next file while the last one is still being finished here.
    async fn call_loop(self: Arc<Self>, mut calls: mpsc::Receiver<PeerId>) {
        /// Open connections and waiting requests of a peer.
        type Calls = HashMap<PeerId, (usize, usize)>;
        let mut peers = Calls::new();
        let mut tasks: JoinSet<PeerId> = JoinSet::new();
        loop {
            let peer = tokio::select! {
                peer = calls.recv() => {
                    let Some(peer) = peer else { return };
                    let (_, waiting) = peers.entry(peer).or_default();
                    *waiting = (*waiting + 1).min(MAX_RECEIVING);
                    peer
                }
                Some(ended) = tasks.join_next() => {
                    let Ok(peer) = ended else {
                        // Whose it was is not known; nobody is refused for ever because of it.
                        peers.clear();
                        continue;
                    };
                    if let Some((open, _)) = peers.get_mut(&peer) {
                        *open = open.saturating_sub(1);
                    }
                    peer
                }
            };
            let Some((open, waiting)) = peers.get_mut(&peer) else {
                continue;
            };
            while *waiting > 0 && *open < MAX_RECEIVING {
                *waiting -= 1;
                *open += 1;
                let layer = self.clone();
                tasks.spawn(async move {
                    layer.call_back(peer).await;
                    peer
                });
            }
            if *open == 0 {
                peers.remove(&peer);
            }
        }
    }

    async fn call_back(&self, peer: PeerId) {
        let session = {
            let sessions = lock(&self.sessions);
            sessions.get(&peer).and_then(|s| {
                let address = SocketAddr::new(s.address, s.port?);
                Some((s.file_key.clone(), address, s.alive.subscribe()))
            })
        };
        let Some((key, address, alive)) = session else {
            return;
        };
        let kind = Connection::FileBack;
        if let Ok((mut rx, mut tx)) = self.open_file(kind, &key, address, peer).await {
            self.serve(&mut rx, &mut tx, peer, alive, None).await;
        }
    }

    /// Opens and proves a file connection to `address`.
    async fn open_file(
        &self,
        kind: Connection,
        key: &Key,
        address: SocketAddr,
        peer: PeerId,
    ) -> Result<FileChannel, TransferError> {
        let mut stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
            .await
            .map_err(|_| TransferError::Timeout)?
            .map_err(|_| TransferError::Disconnected)?;
        let _ = stream.set_nodelay(true);
        let proof = secure::dial_file(&mut stream, kind, key, self.me, peer);
        let noise = timeout(HANDSHAKE_TIMEOUT, proof)
            .await
            .map_err(|_| TransferError::Timeout)??;
        let (read, write) = stream.into_split();
        Ok(secure::channel(noise, read, write))
    }

    /// A file connection to a peer that has the file. If the peer cannot be reached (a firewall
    /// that lets nobody in is the normal state of Windows), it is asked to open the connection.
    async fn reach(&self, peer: PeerId) -> Result<FileChannel, TransferError> {
        let (key, address, calls_back, unreachable) = {
            let sessions = lock(&self.sessions);
            let session = sessions.get(&peer).ok_or(TransferError::Disconnected)?;
            let port = session.port.ok_or(TransferError::Disconnected)?;
            (
                session.file_key.clone(),
                SocketAddr::new(session.address, port),
                session.calls_back,
                session.unreachable,
            )
        };
        let direct = self.open_file(Connection::File, &key, address, peer);
        if !calls_back {
            return direct.await;
        }
        tokio::pin!(direct);
        let mut direct_failed = None;
        if !unreachable {
            tokio::select! {
                result = &mut direct => match result {
                    Ok(opened) => return Ok(opened),
                    Err(error) => direct_failed = Some(error),
                },
                () = sleep(CALL_BACK_AFTER) => {}
            }
        }
        let (waiting, mut opened) = oneshot::channel();
        {
            let mut sessions = lock(&self.sessions);
            let session = sessions.get_mut(&peer).ok_or(TransferError::Disconnected)?;
            session.waiting.retain(|w| !w.is_closed());
            session.waiting.push_back(waiting);
            session.asks += 1;
        }
        self.shared.wake_connections();
        let end = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
        loop {
            tokio::select! {
                result = &mut direct, if direct_failed.is_none() => match result {
                    Ok(opened) => return Ok(opened),
                    Err(error) => direct_failed = Some(error),
                },
                back = &mut opened => {
                    let back = back.map_err(|_| TransferError::Disconnected)?;
                    if let Some(session) = lock(&self.sessions).get_mut(&peer) {
                        session.unreachable = true;
                    }
                    return Ok(back);
                }
                () = tokio::time::sleep_until(end) => {
                    return Err(direct_failed.unwrap_or(TransferError::Timeout));
                }
            }
        }
    }

    async fn dial_loop(self: Arc<Self>, mut found: mpsc::Receiver<Found>) {
        let mut candidates: HashMap<PeerId, Candidate> = HashMap::new();
        let mut dials: JoinSet<(PeerId, DialEnd)> = JoinSet::new();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick(), if !candidates.is_empty() => {}
                event = found.recv() => match event {
                    None => return std::future::pending().await,
                    Some(Found::Gone(id)) => {
                        candidates.remove(&id);
                    }
                    // Nobody will withdraw what was found before; who is there is found again.
                    Some(Found::Restarted) => candidates.retain(|_, c| c.dialling),
                    Some(Found::Here(id, address)) => {
                        let now = Instant::now();
                        if id == self.me {
                            continue;
                        }
                        if let Some(known) = candidates.get_mut(&id) {
                            known.address = address;
                        } else if candidates.len() < MAX_CANDIDATES {
                            candidates.insert(id, Candidate {
                                address,
                                next: now,
                                backoff: REDIAL_MIN,
                                dialling: false,
                            });
                        }
                    }
                },
                Some(ended) = dials.join_next() => {
                    let Ok((id, end)) = ended else { continue };
                    if let Some(known) = candidates.get_mut(&id) {
                        known.dialling = false;
                        if end == DialEnd::Ended {
                            known.backoff = REDIAL_MIN;
                        }
                        known.next = Instant::now() + known.backoff;
                        known.backoff = (known.backoff * 2).min(REDIAL_MAX);
                    }
                }
            }
            let now = Instant::now();
            for (id, candidate) in &mut candidates {
                let later = if self.me < *id {
                    Duration::ZERO
                } else {
                    SECOND_DIAL_AFTER
                };
                if candidate.dialling || now < candidate.next + later {
                    continue;
                }
                if !self.has_room_for(*id)
                    || lock(&self.refused).contains(*id, candidate.address.ip())
                {
                    continue;
                }
                candidate.dialling = true;
                let (layer, id, address) = (self.clone(), *id, candidate.address);
                dials.spawn(async move { (id, layer.dial(id, address).await) });
            }
        }
    }

    async fn dial(&self, peer: PeerId, address: SocketAddr) -> DialEnd {
        let Ok(Ok(mut stream)) = timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await else {
            return DialEnd::Unreachable;
        };
        let _ = stream.set_nodelay(true);
        let until = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
        let exchange = secure::dial_exchange(&mut stream, &self.code, self.me, peer);
        let Ok(Ok(exchange)) = tokio::time::timeout_at(until, exchange).await else {
            return DialEnd::Unreachable;
        };
        // Our proof gives the other side one guess, so it is an attempt whatever happens next.
        let Some(attempt) = self.begin() else {
            return DialEnd::Unreachable;
        };
        let proved = secure::dial_prove(&mut stream, exchange);
        match tokio::time::timeout_at(until, proved).await {
            Ok(Ok((noise, key))) => {
                attempt.proved();
                self.session(stream, noise, key, peer, address.ip()).await;
                DialEnd::Ended
            }
            _ => {
                drop(attempt);
                lock(&self.refused).insert(peer, address.ip());
                DialEnd::Refused
            }
        }
    }

    fn has_room_for(&self, peer: PeerId) -> bool {
        let sessions = lock(&self.sessions);
        !sessions.contains_key(&peer) && sessions.len() < MAX_PEERS
    }

    /// Runs a proved control connection until it ends.
    async fn session(
        &self,
        stream: TcpStream,
        noise: snow::StatelessTransportState,
        file_key: Key,
        peer: PeerId,
        address: IpAddr,
    ) {
        let (alive, _) = watch::channel(true);
        {
            let mut sessions = lock(&self.sessions);
            if sessions.contains_key(&peer) || sessions.len() >= MAX_PEERS {
                return;
            }
            sessions.insert(
                peer,
                Session {
                    file_key,
                    address,
                    port: None,
                    calls_back: false,
                    unreachable: false,
                    asks: 0,
                    waiting: VecDeque::new(),
                    alive,
                },
            );
        }
        let _registered = Registered { layer: self, peer };
        self.shared.update(|s| {
            s.peers.insert(
                peer,
                PeerView {
                    id: peer,
                    files: Arc::default(),
                },
            )
        });
        let (read, write) = stream.into_split();
        let (mut rx, mut tx) = secure::channel(noise, read, write);
        // The newest text the peer is known to have.
        let known = Mutex::new(TextVersion::default());
        // Both ends run to the end; neither is cut in the middle of a message and used again.
        tokio::select! {
            _ = self.read_control(&mut rx, peer, &known) => {}
            _ = self.write_control(&mut tx, peer, &known) => {}
        }
    }

    async fn read_control<R: tokio::io::AsyncRead + Unpin>(
        &self,
        rx: &mut secure::Receiver<R>,
        peer: PeerId,
        known: &Mutex<TextVersion>,
    ) -> Result<(), SecureError> {
        loop {
            let (kind, body) = rx.receive(CONTROL_IDLE).await?;
            match kind {
                Kind::Ping => {}
                Kind::Hello => {
                    let port = body.try_into().map_err(|_| SecureError::Protocol)?;
                    if let Some(session) = lock(&self.sessions).get_mut(&peer) {
                        session.port = Some(u16::from_be_bytes(port));
                    }
                }
                Kind::Text => {
                    let (version, text) = proto::decode_text(body).ok_or(SecureError::Protocol)?;
                    let present = self.shared.read(|s| s.text_version);
                    let most = if present.edit <= TextVersion::MET {
                        MAX_FIRST_EDIT
                    } else {
                        present.edit.saturating_add(MAX_EDIT_STEP)
                    };
                    if version.edit > most {
                        return Err(SecureError::Protocol);
                    }
                    {
                        let mut known = lock(known);
                        *known = version.max(*known);
                    }
                    // An older text changes nothing, whenever it arrives. After a stop the peer
                    // is not in the list any more, and neither is a late text taken.
                    let text: Arc<str> = text.into();
                    let newer = version > present
                        && self.shared.update(|s| {
                            s.peers.contains_key(&peer)
                                && version > s.text_version
                                && s.take_text(version.met(), text)
                        });
                    if newer {
                        self.shared.wake_connections();
                    }
                }
                Kind::HaveText => {
                    let version = proto::decode_version(&body).ok_or(SecureError::Protocol)?;
                    if version == proto::CALLS_BACK {
                        if let Some(session) = lock(&self.sessions).get_mut(&peer) {
                            session.calls_back = true;
                        }
                        continue;
                    }
                    {
                        let mut known = lock(known);
                        *known = version.max(*known);
                    }
                    // The text this machine brought is the one of two machines now.
                    let mine = self.shared.read(|s| s.text_version);
                    if mine != version && mine.met() == version {
                        self.shared.update(|s| {
                            if s.text_version == mine {
                                s.text_version = version;
                            }
                        });
                        self.shared.wake_connections();
                    }
                }
                // More than the queue holds are more than a peer may receive at once.
                Kind::CallBack => drop(self.calls.try_send(peer)),
                Kind::Catalog => {
                    let files = proto::decode_catalog(&body).ok_or(SecureError::Protocol)?;
                    self.shared.update(|s| {
                        if let Some(view) = s.peers.get_mut(&peer) {
                            view.files = Arc::new(files);
                        }
                    });
                }
                _ => return Err(SecureError::Protocol),
            }
        }
    }

    /// Sends the newest text and catalogue. Nothing is queued: values in between are skipped.
    ///
    /// Normally everybody is connected to everybody, and who edits the text sends it to all. A
    /// text from elsewhere is only named; it is passed on to a peer that still does not have it
    /// after a moment (it joined later, or has no connection to the author). A peer never gets a
    /// text it has, so nothing goes round in circles.
    async fn write_control<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        tx: &mut secure::Sender<W>,
        peer: PeerId,
        known: &Mutex<TextVersion>,
    ) -> Result<(), SecureError> {
        let mut changes = self.shared.outgoing.subscribe();
        tx.send(Kind::Hello, &self.port.to_be_bytes(), STALL_TIMEOUT)
            .await?;
        let calls_back = proto::encode_version(proto::CALLS_BACK);
        tx.send(Kind::HaveText, &calls_back, STALL_TIMEOUT).await?;
        let mut named = TextVersion::default();
        // What is to be passed on, when, and since when something is.
        let mut relay: Option<(TextVersion, tokio::time::Instant, tokio::time::Instant)> = None;
        let mut catalog_sent: Option<Vec<u8>> = None;
        loop {
            changes.borrow_and_update();
            let asks = lock(&self.sessions)
                .get_mut(&peer)
                .map_or(0, |s| std::mem::take(&mut s.asks));
            for _ in 0..asks {
                tx.send(Kind::CallBack, &[], STALL_TIMEOUT).await?;
            }
            let (version, text, catalog) = self.shared.read(|s| {
                let files = s.files.iter();
                let files = files.map(|f| (f.id, f.name.as_str(), f.size(), f.order));
                let catalog = proto::encode_catalog(files);
                (s.text_version, s.text.clone(), catalog)
            });
            if catalog_sent.as_ref() != Some(&catalog) {
                tx.send(Kind::Catalog, &catalog, STALL_TIMEOUT).await?;
                catalog_sent = Some(catalog);
            }
            let now = tokio::time::Instant::now();
            if version <= *lock(known) {
                relay = None;
            } else if version.author == self.me.0 || relay.is_some_and(|(_, at, _)| at <= now) {
                let body = proto::encode_text(version, &text);
                tx.send(Kind::Text, &body, STALL_TIMEOUT).await?;
                let mut known = lock(known);
                *known = version.max(*known);
                named = version;
                relay = None;
            } else if relay.is_none_or(|(of, ..)| of != version) {
                let since = relay.map_or(now, |(.., since)| since);
                let pieces = 1 + (text.len() / RELAY_SLOWER_EVERY) as u32;
                let at = (now + RELAY_AFTER * pieces).min(since + RELAY_AT_LATEST);
                relay = Some((version, at, since));
            }
            if version > named {
                let body = proto::encode_version(version);
                tx.send(Kind::HaveText, &body, STALL_TIMEOUT).await?;
                named = version;
            }
            drop(text);
            let ping_at = tokio::time::Instant::now() + PING_EVERY;
            let next = relay.map_or(ping_at, |(_, at, _)| at);
            let idle = tokio::time::timeout_at(next, changes.changed()).await;
            if idle.is_err() && relay.is_none() {
                tx.send(Kind::Ping, &[], STALL_TIMEOUT).await?;
            }
        }
    }

    /// The file a peer asks for, if it is offered.
    async fn serve<R, W>(
        &self,
        rx: &mut secure::Receiver<R>,
        tx: &mut secure::Sender<W>,
        peer: PeerId,
        mut alive: watch::Receiver<bool>,
        pending: Option<Unproved>,
    ) where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let Ok((Kind::Request, body)) = rx.receive(HANDSHAKE_TIMEOUT).await else {
            return;
        };
        let Ok(body) = <[u8; 8]>::try_from(body) else {
            return;
        };
        // Only a request that could be decrypted shows that the other side is really there.
        drop(pending);
        let wanted = u64::from_be_bytes(body);
        let offered = self
            .shared
            .read(|s| s.files.iter().find(|f| f.id == wanted).cloned());
        let Some(file) = offered else {
            return transfer::refuse(tx, TransferError::NotShared).await;
        };
        let Ok(place) = self.sending.clone().try_acquire_owned() else {
            return transfer::refuse(tx, TransferError::Busy).await;
        };
        let (id, mut cancelled, commit) =
            self.shared
                .add_transfer(false, peer, file.id, file.name.clone(), file.size());
        let place = Place::new(place, commit);
        let mut row = Row {
            shared: &self.shared,
            id,
            end: TransferState::Failed(TransferError::Disconnected),
        };
        self.shared.set_transfer(id, TransferState::Running);
        let still_offered = || self.shared.read(|s| s.files.iter().any(|f| f.id == wanted));
        let end = tokio::select! {
            end = transfer::send(rx, tx, &self.shared, id, file, still_offered, &place) => end,
            _ = cancelled.wait_for(|c| *c) => Err(TransferError::Cancelled),
            _ = alive.wait_for(|alive| !*alive) => Err(TransferError::Disconnected),
        };
        row.end = match end {
            Ok(()) => TransferState::Done(None),
            Err(error) => TransferState::Failed(error),
        };
    }

    async fn receive(
        &self,
        id: TransferId,
        peer: PeerId,
        file: &RemoteFile,
        destination: Destination,
        mut cancelled: watch::Receiver<bool>,
        commit: Arc<Commit>,
    ) -> Result<PathBuf, TransferError> {
        let mut alive = lock(&self.sessions)
            .get(&peer)
            .map(|s| s.alive.subscribe())
            .ok_or(TransferError::Disconnected)?;
        let fetch = self.fetch(id, peer, file, destination, commit.clone());
        tokio::pin!(fetch);
        let error = tokio::select! {
            biased;
            _ = cancelled.wait_for(|c| *c) => TransferError::Cancelled,
            _ = alive.wait_for(|alive| !*alive) => TransferError::Disconnected,
            end = &mut fetch => return end,
        };
        if commit.withdraw() {
            return Err(error);
        }
        // Too late: the file is getting its name at this moment.
        fetch.await
    }

    async fn fetch(
        &self,
        id: TransferId,
        peer: PeerId,
        file: &RemoteFile,
        destination: Destination,
        commit: Arc<Commit>,
    ) -> Result<PathBuf, TransferError> {
        let place = self.receiving.clone().acquire_owned().await;
        let place = Place::new(place.map_err(|_| TransferError::Stopped)?, commit);
        self.shared.set_transfer(id, TransferState::Running);
        let (mut rx, mut tx) = self.reach(peer).await?;
        transfer::receive(
            &mut rx,
            &mut tx,
            &self.shared,
            id,
            file,
            destination,
            &place,
        )
        .await
    }
}

/// A connection that has not proved anything yet.
struct Unproved {
    _permit: OwnedSemaphorePermit,
    waiting: Arc<Mutex<HashMap<IpAddr, usize>>>,
    address: IpAddr,
}

impl Drop for Unproved {
    fn drop(&mut self) {
        let mut waiting = lock(&self.waiting);
        if let Some(count) = waiting.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                waiting.remove(&self.address);
            }
        }
    }
}

/// Ends the row of a sent file, also when the task is aborted.
struct Row<'a> {
    shared: &'a Shared,
    id: TransferId,
    end: TransferState,
}

impl Drop for Row<'_> {
    fn drop(&mut self) {
        self.shared.set_transfer(self.id, self.end.clone());
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    //! Shares that meet on the loopback interface through a directory.

    use super::*;

    #[cfg(windows)]
    pub use crate::net::adapter_kinds;

    pub fn loopback(directory: PathBuf) -> Config {
        loopback_with(directory, || true)
    }

    /// Allows `count` shares more than the product does, until the result is dropped.
    pub fn allow_more_shares(count: usize) -> impl Drop {
        struct Back;
        impl Drop for Back {
            fn drop(&mut self) {
                super::MORE_SHARES.store(0, super::Ordering::SeqCst);
            }
        }
        super::MORE_SHARES.store(count, super::Ordering::SeqCst);
        Back
    }

    /// `connected` says whether there is a network now.
    pub fn loopback_with(
        directory: PathBuf,
        connected: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Config {
        Config {
            networks: Arc::new(move || {
                let network = Network {
                    name: "loopback".into(),
                    address: std::net::Ipv4Addr::LOCALHOST,
                    mask: std::net::Ipv4Addr::new(255, 0, 0, 0),
                };
                if connected() { vec![network] } else { vec![] }
            }),
            discovery: Discovery::Directory(directory),
        }
    }

    /// Disk operations that have not returned.
    pub fn disk_work() -> usize {
        DISK_WORK.load(Ordering::SeqCst)
    }
}
