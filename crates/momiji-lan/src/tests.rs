// SPDX-License-Identifier: Apache-2.0

//! Whole shares over real sockets on the loopback interface, and hostile peers against them.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::limits::*;
use crate::proto::{self, Kind};
use crate::secure::{self, Connection, Key};
use crate::state::TextVersion;
use crate::test_support::{allow_more_shares, disk_work, loopback, loopback_with};
use crate::*;

/// The number of shares and of disk operations is counted per process.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    let guard = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    until("earlier shares ended", || {
        active_shares() == 0 && disk_work() == 0
    });
    guard
}

#[track_caller]
fn until(what: &str, mut ready: impl FnMut() -> bool) {
    // Only how long a failure takes to show. The ciphers are slow without optimisation: 9 MiB took
    // 15 s on a busy machine.
    let end = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < end, "not in time: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Place {
    root: PathBuf,
    peers: PathBuf,
    out: PathBuf,
}

impl Place {
    fn new(label: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("momiji-lan-test-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (peers, out) = (root.join("peers"), root.join("out"));
        std::fs::create_dir_all(&peers).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        Self { root, peers, out }
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn start(&self, code: &str) -> LanShare {
        LanShare::start(
            ShareCode::parse(code).unwrap(),
            loopback(self.peers.clone()),
        )
        .unwrap()
    }

    fn start_with(&self, code: &str, text: Brought) -> LanShare {
        let config = loopback(self.peers.clone());
        LanShare::start_with(ShareCode::parse(code).unwrap(), config, text).unwrap()
    }

    fn to_out(&self) -> Destination {
        folder(self.out.clone())
    }

    fn received(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&self.out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            // macOS keeps extended attributes there on volumes without them (exFAT).
            .filter(|name| !name.starts_with("._"))
            .collect();
        names.sort();
        names
    }

    /// Where a share listens, as it announced it.
    fn address(&self, share: &LanShare) -> SocketAddr {
        let path = self.peers.join(share.view().me.hex());
        let mut at = None;
        until("announced", || {
            at = std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| t.parse().ok());
            at.is_some()
        });
        at.unwrap()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Real(momiji_storage::received::ReceivedFile);

impl Incoming for Real {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.0.write(bytes)
    }
    fn publish(
        self: Box<Self>,
        name: &str,
        may_appear: &dyn Fn() -> bool,
    ) -> std::io::Result<PathBuf> {
        self.0.publish_when(name, true, may_appear)
    }
}

fn folder(path: PathBuf) -> Destination {
    Arc::new(move |size| {
        let file = momiji_storage::received::ReceivedFile::create(&path, size)?;
        Ok(Box::new(Real(file)) as Box<dyn Incoming>)
    })
}

fn connect(a: &LanShare, b: &LanShare) {
    until("connected", || {
        a.view().peers.len() == 1 && b.view().peers.len() == 1
    });
}

fn offer(from: &LanShare, to: &LanShare, paths: &[PathBuf]) -> Vec<RemoteFile> {
    let before = from.view().files.len();
    from.add_files(paths.to_vec());
    let count = before + paths.len();
    until("offered", || {
        to.view()
            .peers
            .first()
            .is_some_and(|p| p.files.len() == count)
    });
    to.view().peers[0].files.to_vec()
}

fn fetch(to: &LanShare, file: &RemoteFile, destination: Destination) -> TransferId {
    let peer = to.view().peers[0].id;
    to.receive(peer, file.id, destination).unwrap()
}

fn row(share: &LanShare, id: TransferId) -> TransferView {
    let view = share.view();
    view.transfers.into_iter().find(|t| t.id == id).unwrap()
}

#[track_caller]
fn finished(share: &LanShare, id: TransferId) -> TransferState {
    until("the transfer ended", || row(share, id).state.finished());
    row(share, id).state
}

/// Wrong codes counted since the share started.
fn failures(share: &LanShare) -> u32 {
    share.failures_for_test()
}

fn stopped(shares: Vec<LanShare>) {
    for share in &shares {
        share.stop();
    }
    for share in &shares {
        until("the share ended", || share.ended());
    }
}

/// Bytes that are not all the same, so a lost or repeated piece changes the checksum.
fn bytes(size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[3])
        .collect()
}

/// Until every share shows `text`.
#[track_caller]
fn all_show(shares: &[&LanShare], text: &str) {
    until("the same text everywhere", || {
        shares.iter().all(|s| &*s.view().text == text)
    });
}

/// Until every share is connected to every other one.
#[track_caller]
fn all_connected(shares: &[&LanShare]) {
    until("everybody connected", || {
        let others = shares.len() - 1;
        shares.iter().all(|s| s.view().peers.len() == others)
    });
}

#[test]
fn one_text_for_two_and_the_last_edit_wins() {
    let _one = alone();
    let place = Place::new("text");
    let (a, b) = (place.start("a1b2"), place.start("A1B2"));
    connect(&a, &b);
    let first = "一行目\r\n\tタブ\n🍁👨‍👩‍👧 end\n";
    assert!(a.set_text(first).is_some());
    all_show(&[&a, &b], first);
    assert!(b.set_text("back").is_some());
    all_show(&[&a, &b], "back");
    let serial = b.view().text_serial;
    for i in 0..500 {
        a.set_text(&format!("{i}"));
    }
    all_show(&[&a, &b], "499");
    assert!(b.view().text_serial > serial);
    let largest = "x".repeat(MAX_TEXT_BYTES);
    assert!(a.set_text(&largest).is_some());
    all_show(&[&a, &b], &largest);
    assert!(a.set_text(&format!("{largest}x")).is_none());
    all_show(&[&a, &b], &largest);
    b.set_text("");
    all_show(&[&a, &b], "");
    stopped(vec![a, b]);
}

#[test]
fn three_share_one_text_and_one_list() {
    let _one = alone();
    let _more = allow_more_shares(2);
    let place = Place::new("three");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    let stranger = place.start("z9z9");
    connect(&a, &b);
    a.set_text("before C came");
    all_show(&[&a, &b], "before C came");
    // C comes later and gets the text and the list that are there.
    a.add_files(vec![place.file("a.txt", b"from a")]);
    until("offered", || b.view().peers[0].files.len() == 1);
    let c = place.start("a1b2");
    all_connected(&[&a, &b, &c]);
    all_show(&[&a, &b, &c], "before C came");
    let all = [&a, &b, &c];
    for (i, writer) in all.iter().enumerate() {
        writer.set_text(&format!("text {i}\n"));
        all_show(&all, &format!("text {i}\n"));
    }
    b.set_text("");
    all_show(&all, "");
    // The same list everywhere, whoever shared a file, in the same order.
    c.add_files(vec![place.file("c.txt", b"from c")]);
    until("c listed", || {
        b.view().peers.iter().map(|p| p.files.len()).sum::<usize>() == 2
    });
    std::fs::create_dir(place.root.join("two")).unwrap();
    b.add_files(vec![place.file("two/a.txt", b"from b, the same name")]);
    let list = |s: &LanShare| {
        let view = s.view();
        let mut rows: Vec<_> = view
            .files
            .iter()
            .map(|f| (f.order, view.me, f.id, f.name.clone(), f.size))
            .collect();
        for p in &view.peers {
            rows.extend(
                p.files
                    .iter()
                    .map(|f| (f.order, p.id, f.id, f.name.clone(), f.size)),
            );
        }
        rows.sort();
        rows
    };
    until("one list", || {
        list(&a).len() == 3 && list(&a) == list(&b) && list(&b) == list(&c)
    });
    let names: Vec<_> = list(&a).into_iter().map(|r| r.3).collect();
    assert_eq!(names, ["a.txt", "c.txt", "a.txt"]);
    // The list alone moved no content.
    for s in all {
        assert!(s.view().transfers.is_empty());
    }
    // Files with the same name come from the right place.
    for (from, body) in [(&a, &b"from a"[..]), (&b, b"from b, the same name")] {
        let from = from.view().me;
        let id = list(&c).iter().find(|r| r.1 == from).unwrap().2;
        let id = c.receive(from, id, place.to_out()).unwrap();
        let TransferState::Done(Some(at)) = finished(&c, id) else {
            panic!("not received");
        };
        assert_eq!(std::fs::read(at).unwrap(), body);
    }
    // Somebody leaves: their files go, the rest goes on.
    a.stop();
    until("gone", || list(&b).len() == 2 && list(&c).len() == 2);
    c.set_text("two are left");
    all_show(&[&b, &c], "two are left");
    // Another code saw nothing of all this.
    let view = stranger.view();
    assert!(view.peers.is_empty() && view.text.is_empty() && view.text_serial == 0);
    stopped(vec![a, b, c, stranger]);
}

#[test]
fn edits_at_the_same_time_end_with_one_text() {
    let _one = alone();
    let _more = allow_more_shares(1);
    let place = Place::new("same-time");
    let all = [
        place.start("a1b2"),
        place.start("a1b2"),
        place.start("a1b2"),
    ];
    all_connected(&[&all[0], &all[1], &all[2]]);
    for round in 0..20 {
        std::thread::scope(|s| {
            for (i, share) in all.iter().enumerate() {
                s.spawn(move || {
                    for n in 0..10 {
                        share.set_text(&format!("{round} {i} {n}"));
                    }
                });
            }
        });
        let version = |s: &LanShare| s.text_version();
        until("one version", || {
            version(&all[0]) == version(&all[1]) && version(&all[1]) == version(&all[2])
        });
        let text = all[0].view().text;
        assert!(all.iter().all(|s| s.view().text == text));
        assert!(text.ends_with(" 9"), "the last edit of somebody: {text}");
    }
    // Without an edit the text does not change any more.
    let serials = all.each_ref().map(|s| s.view().text_serial);
    std::thread::sleep(RELAY_AFTER * 2);
    assert_eq!(serials, all.each_ref().map(|s| s.view().text_serial));
    stopped(all.into());
}

fn new_text(text: &str) -> Brought {
    Brought::New(text.into())
}

#[test]
fn a_text_from_before_joining_never_replaces_what_two_share() {
    let _one = alone();
    let _more = allow_more_shares(1);
    let place = Place::new("bring");
    // Both IDs are random: without the rule every second round would fail.
    for round in 0..6 {
        let a = place.start_with("a1b2", new_text("nobody edited this"));
        let b = place.start("a1b2");
        connect(&a, &b);
        all_show(&[&a, &b], "nobody edited this");
        until("two have it", || a.text_version() == b.text_version());
        let c = place.start_with("a1b2", new_text("left over"));
        all_connected(&[&a, &b, &c]);
        all_show(&[&a, &b, &c], "nobody edited this");
        // Cleared on purpose: the old text of who joins later does not bring it back.
        a.set_text("");
        all_show(&[&a, &b, &c], "");
        c.stop();
        until("gone", || a.view().peers.len() == 1 && c.ended());
        until("one less", || active_shares() == 2);
        let c = place.start_with("a1b2", new_text("left over"));
        all_connected(&[&a, &b, &c]);
        all_show(&[&a, &b, &c], "");
        assert_eq!(a.view().text_serial, 1, "round {round}");
        stopped(vec![a, b, c]);
        until("all gone", || active_shares() == 0);
    }
    let config = loopback(place.peers.clone());
    let large = new_text(&"x".repeat(MAX_TEXT_BYTES + 1));
    let refused = LanShare::start_with(ShareCode::parse("a1b2").unwrap(), config, large);
    assert!(refused.is_err());
}

#[test]
fn two_texts_from_before_joining_become_one() {
    let _one = alone();
    let place = Place::new("both-bring");
    let a = place.start_with("a1b2", new_text("from a"));
    let b = place.start_with("a1b2", new_text("from b"));
    connect(&a, &b);
    until("one text", || {
        a.text_version() == b.text_version() && a.text_version().edit == TextVersion::MET
    });
    assert_eq!(a.view().text, b.view().text);
    stopped(vec![a, b]);
}

#[test]
fn a_stopped_share_goes_on_where_it_was() {
    let _one = alone();
    let place = Place::new("go-on");
    for newest in ["two", ""] {
        let (a, b) = (place.start("a1b2"), place.start("a1b2"));
        connect(&a, &b);
        a.set_text("one");
        all_show(&[&a, &b], "one");
        // B leaves with the old text, A edits or clears, then both start again.
        b.stop();
        until("gone", || a.view().peers.is_empty() && b.ended());
        a.set_text(newest);
        a.stop();
        until("both ended", || active_shares() == 0);
        let old = Brought::Same("one".into(), b.text_version());
        let b = place.start_with("a1b2", old);
        let a = place.start_with("a1b2", Brought::Same(newest.into(), a.text_version()));
        connect(&a, &b);
        all_show(&[&a, &b], newest);
        // An edit made while it was off counts.
        a.stop();
        until("gone", || b.view().peers.is_empty() && a.ended());
        until("one less", || active_shares() == 1);
        let edited = Brought::Edited("edited while off".into(), a.text_version());
        let a = place.start_with("a1b2", edited);
        connect(&a, &b);
        all_show(&[&a, &b], "edited while off");
        stopped(vec![a, b]);
        until("all gone", || active_shares() == 0);
    }
}

/// Eight machines find each other at the same time, and all get the same.
#[test]
fn eight_share_one_space_and_a_ninth_finds_no_place() {
    let _one = alone();
    let _more = allow_more_shares(7);
    let place = Place::new("eight");
    let all: Vec<_> = (0..=MAX_PEERS).map(|_| place.start("a1b2")).collect();
    let refs: Vec<_> = all.iter().collect();
    all_connected(&refs);
    for (i, share) in all.iter().enumerate() {
        share.set_text(&format!("text {i}"));
        all_show(&refs, &format!("text {i}"));
        share.add_files(vec![place.file(&format!("{i}.txt"), b"x")]);
    }
    until("one list", || {
        all.iter().all(|s| {
            let view = s.view();
            let others: usize = view.peers.iter().map(|p| p.files.len()).sum();
            view.files.len() + others == all.len()
        })
    });
    assert!(
        all.iter().all(|s| failures(s) == 0),
        "no right code counted as wrong"
    );
    let ninth = place.start("a1b2");
    std::thread::sleep(Duration::from_secs(7));
    assert!(ninth.view().peers.is_empty() && ninth.view().text.is_empty());
    assert!(refs.iter().all(|s| s.view().peers.len() == MAX_PEERS));
    stopped(all);
    stopped(vec![ninth]);
}

#[test]
fn files_of_every_kind_arrive_unchanged() {
    let _one = alone();
    let place = Place::new("files");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let contents = [
        ("空.txt", vec![]),
        ("日本語 の 名前🍁.bin", bytes(3)),
        ("chunk.bin", bytes(DISK_CHUNK)),
        ("chunk+1.bin", bytes(DISK_CHUNK + 1)),
        ("big.bin", bytes(9 * 1024 * 1024 + 7)),
    ];
    let paths: Vec<_> = contents.iter().map(|(n, c)| place.file(n, c)).collect();
    let files = offer(&a, &b, &paths);
    let ids: Vec<_> = files.iter().map(|f| fetch(&b, f, place.to_out())).collect();
    for (id, (name, content)) in ids.into_iter().zip(&contents) {
        let out = momiji_storage::mount::plain_path(place.out.canonicalize().unwrap());
        let at = out.join(name);
        assert_eq!(finished(&b, id), TransferState::Done(Some(at.clone())));
        assert_eq!(&std::fs::read(at).unwrap(), content, "{name}");
        assert_eq!(row(&b, id).done, content.len() as u64);
    }
    until("the sender knows", || {
        let sent = a.view().transfers;
        sent.len() == 5 && sent.iter().all(|t| t.state == TransferState::Done(None))
    });
    // The sources are untouched, and the other direction works too.
    for (path, (_, content)) in paths.iter().zip(&contents) {
        assert_eq!(&std::fs::read(path).unwrap(), content);
    }
    let back = offer(&b, &a, &[place.file("back.txt", b"back")]);
    let id = fetch(&a, &back[0], place.to_out());
    assert!(matches!(finished(&a, id), TransferState::Done(_)));
    // A second copy gets another name.
    let again = fetch(&b, &files[1], place.to_out());
    let name = "日本語 の 名前🍁 (2).bin";
    assert!(matches!(finished(&b, again), TransferState::Done(Some(p)) if p.ends_with(name)));
    assert_eq!(place.received().len(), 7);
    stopped(vec![a, b]);
}

#[test]
fn another_code_never_connects_and_shows_nothing() {
    let _one = alone();
    let place = Place::new("wrong");
    let (a, b) = (place.start("a1b2"), place.start("a1b3"));
    a.set_text("secret");
    a.add_files(vec![place.file("secret.txt", b"secret")]);
    until("offered", || a.view().files.len() == 1);
    // They found each other and tried: one wrong code on each side, and never again.
    until("tried", || failures(&a) == 1 && failures(&b) == 1);
    std::thread::sleep(Duration::from_secs(7)); // longer than the second dial
    assert_eq!((failures(&a), failures(&b)), (1, 1));
    for share in [&a, &b] {
        let view = share.view();
        assert!(view.peers.is_empty() && view.transfers.is_empty());
        assert_eq!(view.status, Status::Active);
    }
    assert!(b.view().text.is_empty());
    stopped(vec![a, b]);
}

#[test]
fn stopping_ends_the_connection_on_both_sides_and_forgets_everything() {
    let _one = alone();
    let place = Place::new("stop");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let address = place.address(&a);
    a.set_text("text");
    all_show(&[&a, &b], "text");
    let began = Instant::now();
    a.stop();
    assert!(
        began.elapsed() < Duration::from_millis(50),
        "stop does not wait"
    );
    assert_eq!(a.view().status, Status::Stopped(StopReason::User));
    until("ended", || a.ended());
    assert!(began.elapsed() < STOP_TIMEOUT + Duration::from_millis(500));
    until("the other side noticed", || b.view().peers.is_empty());
    assert!(std::net::TcpStream::connect(address).is_err());
    assert!(!place.peers.join(a.view().me.hex()).exists());
    // A new code: the old partner, with the old code, does not come back.
    let c = place.start("z9z9");
    std::thread::sleep(Duration::from_secs(6));
    assert!(b.view().peers.is_empty() && c.view().peers.is_empty());
    stopped(vec![b, c]);
}

#[test]
fn a_lost_network_ends_connections_and_a_new_one_starts_again() {
    let _one = alone();
    let place = Place::new("network");
    let connected = Arc::new(AtomicBool::new(true));
    let now = connected.clone();
    let config = loopback_with(place.peers.clone(), move || now.load(Ordering::SeqCst));
    let a = LanShare::start(ShareCode::parse("a1b2").unwrap(), config).unwrap();
    let b = place.start("a1b2");
    connect(&a, &b);
    let old = a.view().me;
    connected.store(false, Ordering::SeqCst);
    until("no network", || a.view().status == Status::NoNetwork);
    until("both sides forgot", || {
        a.view().peers.is_empty() && b.view().peers.is_empty()
    });
    connected.store(true, Ordering::SeqCst);
    connect(&a, &b);
    assert_ne!(a.view().me, old);
    stopped(vec![a, b]);
}

#[test]
fn only_regular_visible_files_are_offered() {
    let _one = alone();
    let place = Place::new("offer");
    let a = place.start("a1b2");
    let good = place.file("good.txt", b"1");
    let hidden = place.file(".hidden", b"1");
    let link = place.root.join("link");
    make_link(&good, &link);
    let special = make_special(&place, &good);
    let missing = place.root.join("missing");
    a.add_files(vec![
        good.clone(),
        hidden,
        link,
        place.out.clone(),
        special,
        missing,
    ]);
    until("examined", || a.view().add_report.serial == 1);
    let report = a.view().add_report;
    assert_eq!(report.added, 1);
    assert_eq!(
        report.rejected,
        [
            RejectReason::Hidden,
            RejectReason::Link,
            RejectReason::Folder,
            RejectReason::Special,
            RejectReason::Unreadable
        ]
    );
    // The same file again is not offered twice; changed content is a new offer.
    let id = a.view().files[0].id;
    a.add_files(vec![good.clone()]);
    until("examined", || a.view().add_report.serial == 2);
    assert_eq!(a.view().files.len(), 1);
    assert_eq!(a.view().files[0].id, id);
    std::fs::write(&good, b"22").unwrap();
    a.add_files(vec![good]);
    until("examined", || a.view().add_report.serial == 3);
    assert_eq!((a.view().files.len(), a.view().files[0].size), (1, 2));
    assert_ne!(a.view().files[0].id, id);
    // The number is limited.
    let many: Vec<_> = (0..=MAX_FILES)
        .map(|i| place.file(&format!("{i}.txt"), b""))
        .collect();
    a.add_files(many);
    until("examined", || a.view().add_report.serial == 4);
    assert_eq!(a.view().files.len(), MAX_FILES);
    assert!(
        a.view()
            .add_report
            .rejected
            .contains(&RejectReason::TooMany)
    );
    stopped(vec![a]);
}

/// A link in the place of a file. On Windows a junction: a symbolic link needs a right that
/// ordinary users do not have.
fn make_link(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let folder = target.with_extension("linked");
        std::fs::create_dir_all(&folder).unwrap();
        let done = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, &folder])
            .output()
            .unwrap();
        assert!(done.status.success());
    }
}

/// Something with a name that is no file of its own: a pipe, or a named stream of a file.
#[cfg_attr(unix, allow(unsafe_code))]
fn make_special(place: &Place, good: &std::path::Path) -> PathBuf {
    #[cfg(unix)]
    {
        let _ = good;
        let pipe = place.root.join("pipe");
        let c = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: a valid path in the test's own directory.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        pipe
    }
    #[cfg(windows)]
    {
        let _ = place;
        let mut stream = good.as_os_str().to_owned();
        stream.push(":part");
        std::fs::write(&stream, b"1").unwrap();
        stream.into()
    }
}

#[test]
fn a_source_that_changed_is_not_sent() {
    let _one = alone();
    let place = Place::new("changed");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let paths: Vec<_> = ["content", "replaced", "link", "gone", "removed"]
        .iter()
        .map(|n| place.file(n, b"original"))
        .collect();
    let files = offer(&a, &b, &paths);
    let other = place.file("other", b"0riginal");
    std::thread::sleep(Duration::from_millis(5));
    std::fs::write(&paths[0], b"changed!").unwrap();
    std::fs::rename(&other, &paths[1]).unwrap();
    std::fs::remove_file(&paths[2]).unwrap();
    make_link(&place.file("target", b"original"), &paths[2]);
    std::fs::remove_file(&paths[3]).unwrap();
    for file in &files[..4] {
        let id = fetch(&b, file, place.to_out());
        assert_eq!(
            finished(&b, id),
            TransferState::Failed(TransferError::SourceChanged),
            "{}",
            file.name
        );
    }
    let removed = files[4].clone();
    let peer = b.view().peers[0].id;
    a.remove_file(removed.id);
    until("withdrawn", || b.view().peers[0].files.len() == 4);
    assert!(b.receive(peer, removed.id, place.to_out()).is_none());
    assert!(place.received().is_empty());
    stopped(vec![a, b]);
}

/// A destination whose writes wait until they may go on.
struct Gate {
    open: AtomicBool,
    writing: AtomicUsize,
    /// Publishing waits too: 1 before the question whether the file may appear, 2 after it.
    hold_publish: AtomicUsize,
    publishing: AtomicUsize,
    dropped: AtomicUsize,
}

impl Gate {
    fn hold(&self, stage: usize) {
        if self.hold_publish.load(Ordering::SeqCst) == stage {
            self.publishing.fetch_add(1, Ordering::SeqCst);
            while self.hold_publish.load(Ordering::SeqCst) == stage {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

struct Gated {
    gate: Arc<Gate>,
    inner: Option<Box<dyn Incoming>>,
}

impl Incoming for Gated {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.gate.writing.fetch_add(1, Ordering::SeqCst);
        while !self.gate.open.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.inner.as_mut().unwrap().write(bytes)
    }
    fn publish(
        mut self: Box<Self>,
        name: &str,
        may_appear: &dyn Fn() -> bool,
    ) -> std::io::Result<PathBuf> {
        self.gate.hold(1);
        let gate = self.gate.clone();
        self.inner.take().unwrap().publish(name, &|| {
            let may = may_appear();
            gate.hold(2);
            may
        })
    }
}

impl Drop for Gated {
    fn drop(&mut self) {
        self.gate.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

fn gated(inner: Destination) -> (Arc<Gate>, Destination) {
    let gate = Arc::new(Gate {
        open: AtomicBool::new(false),
        writing: AtomicUsize::new(0),
        hold_publish: AtomicUsize::new(0),
        publishing: AtomicUsize::new(0),
        dropped: AtomicUsize::new(0),
    });
    let g = gate.clone();
    let destination: Destination = Arc::new(move |size| {
        Ok(Box::new(Gated {
            gate: g.clone(),
            inner: Some(inner(size)?),
        }) as Box<dyn Incoming>)
    });
    (gate, destination)
}

#[test]
fn a_source_changed_while_it_is_sent_is_not_published() {
    let _one = alone();
    let place = Place::new("during");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let path = place.file("big.bin", &bytes(8 * 1024 * 1024));
    let files = offer(&a, &b, std::slice::from_ref(&path));
    let (gate, destination) = gated(place.to_out());
    let id = fetch(&b, &files[0], destination);
    until("writing", || gate.writing.load(Ordering::SeqCst) > 0);
    let writer = std::fs::OpenOptions::new().write(true).open(&path);
    // On Windows nobody can write into the file while it is read, so it cannot change.
    if cfg!(windows) {
        assert!(writer.is_err());
        gate.open.store(true, Ordering::SeqCst);
        assert!(matches!(finished(&b, id), TransferState::Done(_)));
        stopped(vec![a, b]);
        return;
    }
    let mut f = writer.unwrap();
    f.write_all(b"changed").unwrap();
    drop(f);
    gate.open.store(true, Ordering::SeqCst);
    assert_eq!(
        finished(&b, id),
        TransferState::Failed(TransferError::SourceChanged)
    );
    until("removed", || place.received().is_empty());
    stopped(vec![a, b]);
}

#[test]
fn cancel_withdraw_and_stop_leave_no_partial_file() {
    let _one = alone();
    let place = Place::new("cancel");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let files = offer(
        &a,
        &b,
        &[
            place.file("1.bin", &bytes(8 * 1024 * 1024)),
            place.file("2.bin", &bytes(8 * 1024 * 1024)),
            place.file("3.bin", &bytes(8 * 1024 * 1024)),
        ],
    );
    for (n, expected) in [
        TransferError::Cancelled,
        TransferError::NotShared,
        TransferError::Stopped,
    ]
    .into_iter()
    .enumerate()
    {
        let (gate, destination) = gated(place.to_out());
        let id = fetch(&b, &files[n], destination);
        until("writing", || gate.writing.load(Ordering::SeqCst) > 0);
        assert_eq!(place.received().len(), 1, "one temporary file");
        assert_eq!(row(&b, id).state, TransferState::Running);
        let began = Instant::now();
        match expected {
            TransferError::Cancelled => b.cancel(id),
            TransferError::NotShared => {
                a.remove_file(files[n].id);
                gate.open.store(true, Ordering::SeqCst);
            }
            _ => b.stop(),
        }
        assert_eq!(finished(&b, id), TransferState::Failed(expected));
        if expected == TransferError::Cancelled {
            // The disk operation still runs and is still counted; nothing was published.
            assert!(began.elapsed() < Duration::from_millis(500));
            assert!(disk_work() > 0);
        }
        gate.open.store(true, Ordering::SeqCst);
        until("dropped", || gate.dropped.load(Ordering::SeqCst) == 1);
        until("removed", || place.received().is_empty());
        // Nothing late changes the result.
        assert_eq!(finished(&b, id), TransferState::Failed(expected));
    }
    until("the sender knows", || {
        a.view().transfers.iter().all(|t| t.state.finished())
    });
    assert!(
        a.view()
            .transfers
            .iter()
            .all(|t| matches!(t.state, TransferState::Failed(_)))
    );
    stopped(vec![a, b]);
    until("no disk work", || disk_work() == 0);
}

/// The file is complete and the disk is slow. Until the moment it gets its name, a cancel or a
/// stop wins and it never appears; after that moment the result is "done", whatever comes later.
#[test]
fn the_end_shown_and_the_file_on_the_disk_always_agree() {
    let _one = alone();
    for stage in [1, 2] {
        for stop in [false, true] {
            let place = Place::new("agree");
            let (a, b) = (place.start("a1b2"), place.start("a1b2"));
            connect(&a, &b);
            let files = offer(&a, &b, &[place.file("1.bin", &bytes(1024))]);
            let (gate, destination) = gated(place.to_out());
            gate.open.store(true, Ordering::SeqCst);
            gate.hold_publish.store(stage, Ordering::SeqCst);
            let id = fetch(&b, &files[0], destination);
            until("publishing", || gate.publishing.load(Ordering::SeqCst) == 1);
            let expected = if stop {
                b.stop();
                TransferError::Stopped
            } else {
                b.cancel(id);
                TransferError::Cancelled
            };
            if stage == 1 {
                assert_eq!(finished(&b, id), TransferState::Failed(expected));
            } else {
                std::thread::sleep(Duration::from_millis(100));
                assert_eq!(row(&b, id).state, TransferState::Running);
            }
            gate.hold_publish.store(0, Ordering::SeqCst);
            until("the disk thread ended", || disk_work() == 0);
            let end = finished(&b, id);
            if stage == 1 {
                assert_eq!(end, TransferState::Failed(expected));
                assert!(place.received().is_empty());
            } else {
                assert!(matches!(end, TransferState::Done(Some(_))), "{end:?}");
                assert_eq!(place.received(), ["1.bin"]);
            }
            stopped(vec![a, b]);
        }
    }
}

#[test]
fn a_cancelled_transfer_keeps_its_place_until_its_disk_answers() {
    let _one = alone();
    let place = Place::new("keeps");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let paths: Vec<_> = (0..=MAX_RECEIVING)
        .map(|i| place.file(&format!("{i}.bin"), &bytes(1024 + i)))
        .collect();
    let files = offer(&a, &b, &paths);
    let (gate, destination) = gated(place.to_out());
    for file in &files[..MAX_RECEIVING] {
        let id = fetch(&b, file, destination.clone());
        until("running", || row(&b, id).state == TransferState::Running);
        until("writing", || {
            gate.writing.load(Ordering::SeqCst) as u64 == id
        });
        b.cancel(id);
        finished(&b, id);
    }
    let last = fetch(&b, &files[MAX_RECEIVING], place.to_out());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(row(&b, last).state, TransferState::Queued);
    assert_eq!(disk_work(), MAX_RECEIVING);
    gate.open.store(true, Ordering::SeqCst);
    assert!(matches!(finished(&b, last), TransferState::Done(_)));
    stopped(vec![a, b]);
}

#[test]
fn a_disk_that_hangs_neither_blocks_the_stop_nor_goes_unnoticed() {
    let _one = alone();
    let place = Place::new("hang");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let files = offer(&a, &b, &[place.file("1.bin", &bytes(1024))]);
    let (gate, destination) = gated(place.to_out());
    fetch(&b, &files[0], destination);
    until("writing", || gate.writing.load(Ordering::SeqCst) > 0);
    let began = Instant::now();
    b.stop();
    until("ended", || b.ended());
    assert!(!b.settled(), "its file is not dealt with");
    stopped(vec![a]);
    assert!(began.elapsed() < Duration::from_secs(3));
    assert_eq!(disk_work(), 1, "the hanging write is still counted");
    gate.open.store(true, Ordering::SeqCst);
    until("the write ended", || disk_work() == 0);
    assert!(b.settled());
    assert!(place.received().is_empty(), "removed before the work ended");
    drop(b);
}

#[test]
fn receives_wait_for_their_turn() {
    let _one = alone();
    let place = Place::new("queue");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let paths: Vec<_> = (0..6)
        .map(|i| place.file(&format!("{i}.bin"), &bytes(1024 * 1024 + i)))
        .collect();
    let files = offer(&a, &b, &paths);
    let (gate, destination) = gated(place.to_out());
    let peer = b.view().peers[0].id;
    let ids: Vec<_> = files
        .iter()
        .map(|f| b.receive(peer, f.id, destination.clone()).unwrap())
        .collect();
    until("writing", || {
        gate.writing.load(Ordering::SeqCst) == MAX_RECEIVING
    });
    std::thread::sleep(Duration::from_millis(200));
    let running = b
        .view()
        .transfers
        .iter()
        .filter(|t| t.state == TransferState::Running)
        .count();
    assert_eq!(running, MAX_RECEIVING);
    assert_eq!(place.received().len(), MAX_RECEIVING);
    // Not twice, unless asked for.
    assert!(b.receive(peer, files[5].id, destination).is_none());
    gate.open.store(true, Ordering::SeqCst);
    for id in ids {
        assert!(matches!(finished(&b, id), TransferState::Done(_)));
    }
    assert_eq!(place.received().len(), 6);
    stopped(vec![a, b]);
}

#[test]
fn a_waiting_thread_gets_the_result_and_is_released_by_a_stop() {
    let _one = alone();
    let place = Place::new("fetcher");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let files = offer(&a, &b, &[place.file("1.bin", &bytes(1024))]);
    let (peer, fetcher) = (b.view().peers[0].id, b.fetcher());
    let state = fetcher.fetch(peer, files[0].id, place.to_out());
    assert!(matches!(state, TransferState::Done(_)));
    let state = fetcher.fetch(peer, 999, place.to_out());
    assert_eq!(state, TransferState::Failed(TransferError::NotShared));
    let (gate, destination) = gated(place.to_out());
    let (id, waiting) = (files[0].id, fetcher.clone());
    let thread = std::thread::spawn(move || waiting.fetch(peer, id, destination));
    until("writing", || gate.writing.load(Ordering::SeqCst) > 0);
    b.stop();
    let state = thread.join().unwrap();
    assert_eq!(state, TransferState::Failed(TransferError::Stopped));
    gate.open.store(true, Ordering::SeqCst);
    until("ended", || b.ended());
    // After the end nothing starts any more.
    assert!(matches!(
        fetcher.fetch(peer, files[0].id, place.to_out()),
        TransferState::Failed(_)
    ));
    stopped(vec![a, b]);
}

#[test]
fn a_full_disk_and_an_unwritable_folder_are_reported() {
    let _one = alone();
    let place = Place::new("disk");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let files = offer(&a, &b, &[place.file("1.bin", &bytes(1024))]);
    let full: Destination = Arc::new(|_| Err(std::io::ErrorKind::StorageFull.into()));
    let id = fetch(&b, &files[0], full);
    assert_eq!(
        finished(&b, id),
        TransferState::Failed(TransferError::NoSpace)
    );
    // A folder that is gone is asked for again; one that refuses the file is an error of its own.
    let id = fetch(&b, &files[0], folder(place.root.join("missing")));
    assert_eq!(
        finished(&b, id),
        TransferState::Failed(TransferError::FolderChanged)
    );
    let closed = place.root.join("closed");
    std::fs::create_dir(&closed).unwrap();
    allow_writing(&closed, false);
    let id = fetch(&b, &files[0], folder(closed.clone()));
    assert_eq!(
        finished(&b, id),
        TransferState::Failed(TransferError::CannotWrite)
    );
    allow_writing(&closed, true);
    stopped(vec![a, b]);
}

/// Whether new files may be made in `folder`.
fn allow_writing(folder: &std::path::Path, may: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if may { 0o755 } else { 0o555 };
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(windows)]
    {
        // S-1-1-0 is everybody; WD is "create files".
        let args: &[&str] = if may {
            &["/remove:d", "*S-1-1-0"]
        } else {
            &["/deny", "*S-1-1-0:(WD)"]
        };
        let done = std::process::Command::new("icacls")
            .arg(folder)
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success());
    }
}

/// What a folder answers where a file cannot get its name safely.
fn unsafe_folder_error() -> std::io::Error {
    #[cfg(unix)]
    return std::io::Error::from_raw_os_error(libc::ENOTSUP);
    #[cfg(windows)]
    std::io::Error::from_raw_os_error(windows_sys::Win32::Foundation::ERROR_NOT_SUPPORTED as i32)
}

/// The folder is refused before any content is written, and once more when the file gets its name.
#[test]
fn a_folder_where_nothing_can_be_published_safely_is_refused() {
    struct NoRename(Box<dyn Incoming>);
    impl Incoming for NoRename {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            self.0.write(bytes)
        }
        fn publish(
            self: Box<Self>,
            _: &str,
            may_appear: &dyn Fn() -> bool,
        ) -> std::io::Result<PathBuf> {
            assert!(may_appear());
            Err(unsafe_folder_error())
        }
    }
    let _one = alone();
    let place = Place::new("unsafe");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let files = offer(&a, &b, &[place.file("1.bin", &bytes(3 << 20))]);
    let refused = TransferState::Failed(TransferError::UnsafeFolder);
    let early: Destination = Arc::new(|_| Err(unsafe_folder_error()));
    let id = fetch(&b, &files[0], early);
    assert_eq!(finished(&b, id), refused);
    assert_eq!(row(&b, id).done, 0);
    let out = place.to_out();
    let late: Destination = Arc::new(move |size| Ok(Box::new(NoRename(out(size)?))));
    let id = fetch(&b, &files[0], late);
    assert_eq!(finished(&b, id), refused);
    until("nothing is left", || place.received().is_empty());
    stopped(vec![a, b]);
}

#[test]
fn after_a_reconnect_the_newer_text_wins_and_the_same_is_not_new() {
    let _one = alone();
    let place = Place::new("again");
    let connected = Arc::new(AtomicBool::new(true));
    let now = connected.clone();
    let config = loopback_with(place.peers.clone(), move || now.load(Ordering::SeqCst));
    let a = LanShare::start(ShareCode::parse("a1b2").unwrap(), config).unwrap();
    let b = place.start("a1b2");
    connect(&a, &b);
    a.set_text("same");
    all_show(&[&a, &b], "same");
    let again = || {
        connected.store(false, Ordering::SeqCst);
        until("forgot", || b.view().peers.is_empty());
    };
    again();
    connected.store(true, Ordering::SeqCst);
    connect(&a, &b);
    std::thread::sleep(RELAY_AFTER * 2);
    assert_eq!((a.view().text_serial, b.view().text_serial), (1, 1));
    // One edit here and two there while they were apart: the one with more edits stays, on both
    // sides. Without a common clock nobody can tell which one was later.
    again();
    a.set_text("one edit");
    b.set_text("first of two");
    b.set_text("second of two");
    connected.store(true, Ordering::SeqCst);
    connect(&a, &b);
    all_show(&[&a, &b], "second of two");
    stopped(vec![a, b]);
}

#[test]
fn at_most_the_allowed_number_of_peers_is_connected() {
    let _one = alone();
    let place = Place::new("many");
    let a = place.start("a1b2");
    let (address, target) = (place.address(&a), a.view().me);
    runtime().block_on(async {
        let mut open = Vec::new();
        for i in 0..=MAX_PEERS {
            let me = PeerId::random().unwrap();
            let connection = try_code(address, target, me, "a1b2").await;
            assert_eq!(connection.is_some(), i < MAX_PEERS, "peer {i}");
            open.extend(connection);
            for _ in 0..400 {
                if a.view().peers.len() == open.len() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        assert_eq!(a.view().peers.len(), MAX_PEERS);
    });
    assert_eq!(failures(&a), 0);
    stopped(vec![a]);
}

// ---- Hostile peers -------------------------------------------------------------------------

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

const SOON: Duration = Duration::from_secs(5);

/// One attempt to prove `code` to a share.
async fn try_code(
    address: SocketAddr,
    target: PeerId,
    me: PeerId,
    code: &str,
) -> Option<(TcpStream, snow::StatelessTransportState, Key)> {
    let mut stream = TcpStream::connect(address).await.ok()?;
    let code = ShareCode::parse(code).unwrap();
    let mut proof = false;
    let (noise, key) = secure::dial_control(&mut stream, &code, me, target, &mut proof)
        .await
        .ok()?;
    Some((stream, noise, key))
}

#[test]
fn guessing_is_paused_even_for_the_right_code() {
    let _one = alone();
    let place = Place::new("guess");
    let a = place.start("a1b2");
    let (address, target) = (place.address(&a), a.view().me);
    runtime().block_on(async {
        for i in 0..guard::FAILURES_BEFORE_PAUSE {
            let me = PeerId::random().unwrap();
            assert!(try_code(address, target, me, "zzzz").await.is_none());
            let mut seen = false;
            for _ in 0..200 {
                seen = a.view().paused_for.is_some();
                if seen || i + 1 < guard::FAILURES_BEFORE_PAUSE {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(seen, i + 1 == guard::FAILURES_BEFORE_PAUSE, "attempt {i}");
        }
        let me = PeerId::random().unwrap();
        assert!(try_code(address, target, me, "a1b2").await.is_none());
    });
    assert!(a.view().peers.is_empty());
    stopped(vec![a]);
}

#[test]
fn false_announcements_do_not_get_unlimited_guesses() {
    let _one = alone();
    let place = Place::new("announce");
    // Listeners that answer every dial with another code, announced under many identities. Each
    // proof they get from the share is one guess for them.
    let proofs = Arc::new(AtomicUsize::new(0));
    let runtime = runtime();
    let a = runtime.block_on(async {
        for i in 0..30u8 {
            let me = PeerId([0xf0, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let at = listener.local_addr().unwrap();
            std::fs::write(place.peers.join(me.hex()), at.to_string()).unwrap();
            let seen = proofs.clone();
            tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let Ok((_, peer)) = secure::read_preface(&mut stream).await else {
                        continue;
                    };
                    let code = ShareCode::parse("zzzz").unwrap();
                    let exchange =
                        secure::accept_exchange(&mut stream, &code, me, peer, || true).await;
                    if exchange.is_ok() && secure::read_proof(&mut stream).await.is_ok() {
                        seen.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
        let a = place.start("a1b2");
        tokio::time::sleep(Duration::from_secs(9)).await;
        a
    });
    assert_eq!(
        proofs.load(Ordering::SeqCst),
        guard::FAILURES_BEFORE_PAUSE as usize
    );
    assert!(a.view().paused_for.is_some());
    assert!(a.view().peers.is_empty());
    stopped(vec![a]);
}

/// Many guesses at once do not pass the limit either.
#[test]
fn guesses_at_the_same_time_are_counted_one_by_one() {
    let _one = alone();
    let place = Place::new("parallel");
    let a = place.start("a1b2");
    let (address, target) = (place.address(&a), a.view().me);
    runtime().block_on(async {
        for _ in 0..10 {
            let one = || try_code(address, target, PeerId::random().unwrap(), "zzzz");
            let (x, y) = tokio::join!(one(), one());
            assert!(x.is_none() && y.is_none());
        }
    });
    until("counted", || a.view().paused_for.is_some());
    assert_eq!(failures(&a), guard::FAILURES_BEFORE_PAUSE);
    stopped(vec![a]);
}

#[test]
fn silent_key_exchanges_do_not_take_the_attempts_of_others() {
    let _one = alone();
    let place = Place::new("silent");
    let a = place.start("a1b2");
    let (address, target) = (place.address(&a), a.view().me);
    let runtime = runtime();
    let held = runtime.block_on(async {
        // Three wrong guesses, and then two exchanges that stop before the proof.
        for _ in 0..3 {
            let me = PeerId::random().unwrap();
            assert!(try_code(address, target, me, "zzzz").await.is_none());
        }
        let mut held = Vec::new();
        for _ in 0..2 {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let me = PeerId::random().unwrap();
            let code = ShareCode::parse("zzzz").unwrap();
            let exchange = secure::dial_exchange(&mut stream, &code, me, target).await;
            assert!(exchange.is_ok());
            held.push(stream);
        }
        held
    });
    until("counted", || failures(&a) == 3);
    // `a` dials or is dialled by a real partner on another address place: still possible. The
    // two silent connections fill the places of this address, so the partner must be dialled.
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
        .unwrap();
    let me = PeerId([0xff; 16]);
    let at = listener.local_addr().unwrap().to_string();
    std::fs::write(place.peers.join(me.hex()), at).unwrap();
    runtime.block_on(async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (_, peer) = secure::read_preface(&mut stream).await.unwrap();
        let code = ShareCode::parse("a1b2").unwrap();
        let proved = secure::accept_control(&mut stream, &code, me, peer).await;
        assert!(proved.is_ok());
    });
    drop(held);
    stopped(vec![a]);
}

/// All places for attempts are taken for a moment, as when many friends start together: a right
/// proof waits for its turn and is not turned away.
#[test]
fn a_right_proof_waits_for_a_free_attempt() {
    let _one = alone();
    let place = Place::new("wait-for-place");
    let a = place.start("a1b2");
    let (address, target) = (place.address(&a), a.view().me);
    // One place is left, and a connection that `a` makes itself takes it.
    a.fail_for_test(guard::FAILURES_BEFORE_PAUSE - 1);
    let me = PeerId([0xff; 16]);
    runtime().block_on(async {
        let code = ShareCode::parse("a1b2").unwrap();
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let at = listener.local_addr().unwrap().to_string();
        std::fs::write(place.peers.join(me.hex()), at).unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let (_, peer) = secure::read_preface(&mut stream).await.unwrap();
        let exchange = secure::accept_exchange(&mut stream, &code, me, peer, || true)
            .await
            .unwrap();
        let proof = secure::read_proof(&mut stream).await.unwrap();
        let friend = tokio::spawn(async move {
            let friend = PeerId::random().unwrap();
            try_code(address, target, friend, "a1b2").await.is_some()
        });
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!friend.is_finished(), "waits while the place is taken");
        let noise = secure::check_proof(&exchange, &proof).unwrap();
        let held = secure::accept_finish(&mut stream, noise, exchange).await;
        assert!(held.is_ok());
        assert!(friend.await.unwrap(), "then it is accepted");
    });
    assert_eq!(failures(&a), guard::FAILURES_BEFORE_PAUSE - 1);
    stopped(vec![a]);
}

/// The other side keeps our proof and stays silent; then the network changes. It could use the
/// proof for one guess, so it counts although the connection was only given up.
#[test]
fn a_proof_given_to_a_silent_listener_counts_when_the_network_changes() {
    let _one = alone();
    let place = Place::new("given-up");
    let runtime = runtime();
    let me = PeerId([0xff; 16]);
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
        .unwrap();
    let at = listener.local_addr().unwrap().to_string();
    std::fs::write(place.peers.join(me.hex()), at).unwrap();
    let connected = Arc::new(AtomicBool::new(true));
    let now = connected.clone();
    let config = loopback_with(place.peers.clone(), move || now.load(Ordering::SeqCst));
    let a = LanShare::start(ShareCode::parse("a1b2").unwrap(), config).unwrap();
    let held = runtime.block_on(async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (_, peer) = secure::read_preface(&mut stream).await.unwrap();
        let code = ShareCode::parse("zzzz").unwrap();
        secure::accept_exchange(&mut stream, &code, me, peer, || true)
            .await
            .unwrap();
        secure::read_proof(&mut stream).await.unwrap();
        stream
    });
    assert_eq!(failures(&a), 0);
    let began = Instant::now();
    connected.store(false, Ordering::SeqCst);
    until("counted", || failures(&a) == 1);
    assert!(began.elapsed() < HANDSHAKE_TIMEOUT - Duration::from_secs(2));
    drop(held);
    stopped(vec![a]);
}

#[test]
fn twenty_wrong_codes_stop_the_share() {
    let _one = alone();
    let place = Place::new("twenty");
    let a = place.start("a1b2");
    a.fail_for_test(guard::FAILURES_BEFORE_STOP);
    until("stopped", || {
        a.view().status == Status::Stopped(StopReason::TooManyFailures)
    });
    until("ended", || a.ended());
    assert!(!place.peers.join(a.view().me.hex()).exists());
}

/// A recorded file connection cannot be opened again, and its own side cannot be turned back on
/// itself.
#[test]
fn recorded_and_reflected_connections_open_nothing() {
    let _one = alone();
    let place = Place::new("replay");
    let a = place.start("a1b2");
    let (address, target) = (place.address(&a), a.view().me);
    runtime().block_on(async {
        let me = PeerId::random().unwrap();
        let (_session, _noise, key) = try_code(address, target, me, "a1b2").await.unwrap();
        // Record what a real file connection sends, with a relay in between.
        let relay = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let at = relay.local_addr().unwrap();
        let record = async {
            let (mut client, _) = relay.accept().await.unwrap();
            let mut server = TcpStream::connect(address).await.unwrap();
            let mut sent = vec![0u8; 25];
            client.read_exact(&mut sent).await.unwrap();
            server.write_all(&sent).await.unwrap();
            let mut fresh = [0u8; 16];
            server.read_exact(&mut fresh).await.unwrap();
            client.write_all(&fresh).await.unwrap();
            let mut proof = vec![0u8; 48];
            client.read_exact(&mut proof).await.unwrap();
            server.write_all(&proof).await.unwrap();
            let mut answer = [0u8; 48];
            server.read_exact(&mut answer).await.unwrap();
            client.write_all(&answer).await.unwrap();
            (sent, proof)
        };
        let dial = async {
            let mut stream = TcpStream::connect(at).await.unwrap();
            secure::dial_file(&mut stream, Connection::File, &key, me, target).await
        };
        let ((preface, proof), dialled) = tokio::join!(record, dial);
        assert!(dialled.is_ok(), "the recorded connection was a good one");
        let mut again = TcpStream::connect(address).await.unwrap();
        again.write_all(&preface).await.unwrap();
        again.write_all(&proof).await.unwrap();
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(SOON, again.read_to_end(&mut rest))
            .await
            .expect("closed");
        assert_eq!(rest.len(), 16, "only the fresh number, no answer");
        // Its own identity.
        assert!(try_code(address, target, target, "a1b2").await.is_none());
    });
    assert_eq!(failures(&a), 0);
    stopped(vec![a]);
}

#[test]
fn a_file_connection_without_a_session_gets_no_answer() {
    let _one = alone();
    let place = Place::new("nosession");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    a.add_files(vec![place.file("secret.txt", b"secret")]);
    until("offered", || a.view().files.len() == 1);
    let (address, target, known) = (place.address(&a), a.view().me, b.view().me);
    runtime().block_on(async {
        // An unknown identity, and the identity of the connected peer with a key of our own.
        for me in [PeerId::random().unwrap(), known] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let key = zeroize::Zeroizing::new([9u8; 32]);
            let result = tokio::time::timeout(
                SOON,
                secure::dial_file(&mut stream, Connection::File, &key, me, target),
            )
            .await
            .expect("refused, not left open");
            assert!(result.is_err());
        }
    });
    assert!(a.view().transfers.is_empty());
    assert_eq!(b.view().peers.len(), 1, "the real session goes on");
    stopped(vec![a, b]);
}

#[test]
fn a_key_of_an_ended_session_opens_nothing() {
    let _one = alone();
    let place = Place::new("oldkey");
    let a = place.start("a1b2");
    a.add_files(vec![place.file("secret.txt", b"secret")]);
    until("offered", || a.view().files.len() == 1);
    let (address, target) = (place.address(&a), a.view().me);
    runtime().block_on(async {
        let me = PeerId::random().unwrap();
        let (stream, _noise, key) = try_code(address, target, me, "a1b2").await.unwrap();
        // With the session: works.
        let mut file = TcpStream::connect(address).await.unwrap();
        assert!(
            secure::dial_file(&mut file, Connection::File, &key, me, target)
                .await
                .is_ok()
        );
        drop((stream, file));
        for _ in 0..400 {
            if a.view().peers.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(a.view().peers.is_empty());
        let mut file = TcpStream::connect(address).await.unwrap();
        let again = secure::dial_file(&mut file, Connection::File, &key, me, target);
        assert!(tokio::time::timeout(SOON, again).await.unwrap().is_err());
    });
    stopped(vec![a]);
}

#[test]
fn rubbish_and_silence_are_dropped_and_do_not_lock_others_out() {
    let _one = alone();
    let place = Place::new("rubbish");
    let a = place.start("a1b2");
    let address = place.address(&a);
    for message in [
        &b"GET / HTTP/1.1\r\nHost: a\r\n\r\n                  "[..],
        &[0u8; 4096],
        &[0xff; 25],
    ] {
        let mut s = std::net::TcpStream::connect(address).unwrap();
        s.set_read_timeout(Some(SOON)).unwrap();
        let _ = s.write_all(message);
        let mut answer = Vec::new();
        let _ = s.read_to_end(&mut answer);
        assert!(answer.is_empty(), "nothing is said to a stranger");
    }
    // More silent connections than allowed: the extra ones are closed at once.
    let silent: Vec<_> = (0..6)
        .map(|_| std::net::TcpStream::connect(address).unwrap())
        .collect();
    let mut closed = 0;
    for mut s in silent {
        s.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        closed += usize::from(matches!(s.read(&mut [0; 1]), Ok(0)));
    }
    assert_eq!(closed, 6 - MAX_PENDING_PER_ADDRESS);
    assert_eq!(a.view().paused_for, None, "no guess was made");
    let b = place.start("a1b2");
    connect(&a, &b);
    stopped(vec![a, b]);
}

/// A peer that knows the code and misbehaves.
struct Hostile {
    runtime: tokio::runtime::Runtime,
    rx: secure::Receiver<tokio::net::tcp::OwnedReadHalf>,
    tx: secure::Sender<tokio::net::tcp::OwnedWriteHalf>,
    key: Key,
    me: PeerId,
    listener: tokio::net::TcpListener,
}

impl Hostile {
    fn new(place: &Place, share: &LanShare) -> Self {
        let runtime = runtime();
        let (address, target) = (place.address(share), share.view().me);
        let me = PeerId::random().unwrap();
        let (rx, tx, key, listener) = runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let (stream, noise, key) = try_code(address, target, me, "a1b2").await.unwrap();
            let (read, write) = stream.into_split();
            let (rx, mut tx) = secure::channel(noise, read, write);
            let port = listener.local_addr().unwrap().port();
            tx.send(Kind::Hello, &port.to_be_bytes(), SOON)
                .await
                .unwrap();
            (rx, tx, key, listener)
        });
        until("connected", || {
            share.view().peers.iter().any(|p| p.id == me)
        });
        Self {
            runtime,
            rx,
            tx,
            key,
            me,
            listener,
        }
    }

    fn send(&mut self, kind: Kind, body: &[u8]) {
        let sent = self.tx.send(kind, body, SOON);
        let _ = self.runtime.block_on(sent);
    }

    /// Answers one file connection with the given messages.
    fn serve(&mut self, target: PeerId, answers: &[(Kind, Vec<u8>)]) {
        self.runtime.block_on(async {
            let (mut stream, _) = self.listener.accept().await.unwrap();
            let (kind, peer) = secure::read_preface(&mut stream).await.unwrap();
            assert_eq!((kind, peer), (Connection::File, target));
            let noise =
                secure::accept_file(&mut stream, Connection::File, &self.key, self.me, peer)
                    .await
                    .unwrap();
            let (read, write) = stream.into_split();
            let (mut rx, mut tx) = secure::channel(noise, read, write);
            assert_eq!(rx.receive(SOON).await.unwrap().0, Kind::Request);
            for (kind, body) in answers {
                if tx.send(*kind, body, SOON).await.is_err() {
                    return;
                }
            }
            // Keep the connection until the receiver has decided.
            let _ = rx.receive(Duration::from_secs(2)).await;
        });
    }
}

fn version(edit: u64, author: u8) -> TextVersion {
    TextVersion {
        edit,
        author: [author; 16],
    }
}

/// The side with the smaller ID dials first. If it dials somebody whom nobody can reach, the other
/// one follows soon, at the start and when it joins again; also if both can be reached, there is
/// one connection that stays.
#[test]
fn a_side_that_nobody_can_reach_is_connected_soon() {
    let _one = alone();
    let mut waited = 0;
    for round in 0..12 {
        let place = Place::new("soon");
        let a = place.start("a1b2");
        // Silence, as behind a firewall.
        a.firewall_for_test(2);
        for _ in 0..2 {
            let began = Instant::now();
            let b = place.start("a1b2");
            connect(&a, &b);
            // Far below the five seconds it once took, with room for a busy machine.
            assert!(began.elapsed() < Duration::from_millis(3500), "{round}");
            waited += u32::from(b.view().me < a.view().me);
            stopped(vec![b]);
            until("gone", || a.view().peers.is_empty());
        }
        a.firewall_for_test(0);
        let b = place.start("a1b2");
        connect(&a, &b);
        std::thread::sleep(SECOND_DIAL_AFTER + Duration::from_millis(200));
        assert_eq!((a.view().peers.len(), b.view().peers.len()), (1, 1));
        stopped(vec![a, b]);
    }
    assert!(waited > 0, "no round had the order that has to wait");
}

/// Windows lets nobody in before the user allows it. The side that has the file opens the
/// connection then.
#[test]
fn a_file_comes_from_a_side_that_nobody_can_reach() {
    let _one = alone();
    for (how, limit) in [(1, 3), (2, 4)] {
        let place = Place::new("behind");
        let (a, b) = (place.start("a1b2"), place.start("a1b2"));
        connect(&a, &b);
        a.firewall_for_test(how);
        let paths = ["1.bin", "2.bin", "3.bin", "4.bin"];
        let paths: Vec<_> = paths
            .iter()
            .enumerate()
            .map(|(i, n)| place.file(n, &bytes(DISK_CHUNK + i)))
            .collect();
        let files = offer(&a, &b, &paths);
        let began = Instant::now();
        let ids: Vec<_> = files.iter().map(|f| fetch(&b, f, place.to_out())).collect();
        for (id, path) in ids.into_iter().zip(&paths) {
            let TransferState::Done(Some(at)) = finished(&b, id) else {
                panic!("{:?}", row(&b, id).state)
            };
            assert_eq!(std::fs::read(at).unwrap(), std::fs::read(path).unwrap());
        }
        // Once known, nobody waits again.
        assert!(
            began.elapsed() < Duration::from_secs(limit),
            "{:?}",
            began.elapsed()
        );
        // Cancelling and the other direction work as always, also when both are closed.
        let big = offer(&a, &b, &[place.file("big.bin", &bytes(8 << 20))])
            .pop()
            .unwrap();
        let (gate, destination) = gated(place.to_out());
        let id = fetch(&b, &big, destination);
        until("writing", || gate.writing.load(Ordering::SeqCst) > 0);
        b.cancel(id);
        gate.open.store(true, Ordering::SeqCst);
        assert_eq!(
            finished(&b, id),
            TransferState::Failed(TransferError::Cancelled)
        );
        until("removed", || place.received().len() == 4);
        let back = offer(&b, &a, &[place.file("back.txt", b"back")]);
        let id = fetch(&a, &back[0], place.to_out());
        assert!(matches!(finished(&a, id), TransferState::Done(Some(_))));
        // Nobody can open anything: an error in a limited time, not a wait for ever.
        b.firewall_for_test(how);
        let began = Instant::now();
        let id = fetch(&b, &files[0], place.to_out());
        assert!(matches!(
            finished(&b, id),
            TransferState::Failed(TransferError::Timeout | TransferError::Disconnected)
        ));
        assert!(began.elapsed() < HANDSHAKE_TIMEOUT + CONNECT_TIMEOUT);
        stopped(vec![a, b]);
    }
}

/// Both sides fetch many small files at once while one of them cannot be reached: every
/// connection comes from the same address, and none may be turned away.
#[test]
fn both_directions_at_once_with_one_side_closed() {
    let _one = alone();
    let place = Place::new("both-ways");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    a.firewall_for_test(1);
    let some = |from: &str| -> Vec<_> {
        (0..12)
            .map(|i| place.file(&format!("{from}{i}.txt"), from.as_bytes()))
            .collect()
    };
    let (of_a, of_b) = (offer(&a, &b, &some("a")), offer(&b, &a, &some("b")));
    let began = Instant::now();
    let ids: Vec<_> = of_a
        .iter()
        .zip(&of_b)
        .flat_map(|(x, y)| {
            [
                (&b, fetch(&b, x, place.to_out())),
                (&a, fetch(&a, y, place.to_out())),
            ]
        })
        .collect();
    for (at, id) in ids {
        let end = finished(at, id);
        assert!(matches!(end, TransferState::Done(Some(_))), "{end:?}");
    }
    assert!(began.elapsed() < HANDSHAKE_TIMEOUT, "{:?}", began.elapsed());
    assert_eq!(place.received().len(), 24);
    stopped(vec![a, b]);
}

/// While a receive waits for a connection from the other side, only that side can open it, and
/// only one made for this purpose.
#[test]
fn a_waiting_receive_takes_only_the_right_connection() {
    let _one = alone();
    let place = Place::new("waiting");
    let a = place.start("a1b2");
    let (address, target) = (place.address(&a), a.view().me);
    let mut h = Hostile::new(&place, &a);
    h.send(Kind::HaveText, &proto::encode_version(proto::CALLS_BACK));
    h.send(
        Kind::Catalog,
        &proto::encode_catalog([(1, "x", 1, 1)].into_iter()),
    );
    until("offered", || a.view().peers[0].files.len() == 1);
    // The connection `a` opens itself is never answered, so it asks.
    let id = a.receive(h.me, 1, place.to_out()).unwrap();
    while h.runtime.block_on(h.rx.receive(SOON)).unwrap().0 != Kind::CallBack {}
    let (key, me) = (h.key.clone(), h.me);
    h.runtime.block_on(async {
        let back = Connection::FileBack;
        // Another key; the right key as somebody else, also as `a` itself.
        let wrong: Key = [7; 32].into();
        for (key, me) in [(&wrong, me), (&key, PeerId([9; 16])), (&key, target)] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let end = secure::dial_file(&mut stream, back, key, me, target).await;
            assert!(end.is_err());
        }
        // A connection for the other purpose, with only its label changed on the way.
        let relay = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let at = relay.local_addr().unwrap();
        let change = async {
            let (mut client, _) = relay.accept().await.unwrap();
            let mut server = TcpStream::connect(address).await.unwrap();
            let mut preface = [0u8; 25];
            client.read_exact(&mut preface).await.unwrap();
            assert_eq!(preface[8], Connection::File as u8);
            preface[8] = back as u8;
            server.write_all(&preface).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
        };
        let dial = async {
            let mut stream = TcpStream::connect(at).await.unwrap();
            secure::dial_file(&mut stream, Connection::File, &key, me, target).await
        };
        let ((), end) = tokio::join!(change, dial);
        assert!(end.is_err());
        // None of them took the place of the right one.
        let mut stream = TcpStream::connect(address).await.unwrap();
        let noise = secure::dial_file(&mut stream, back, &key, me, target)
            .await
            .unwrap();
        let (read, write) = stream.into_split();
        let (mut rx, _tx) = secure::channel(noise, read, write);
        assert_eq!(rx.receive(SOON).await.unwrap().0, Kind::Request);
    });
    assert!(matches!(finished(&a, id), TransferState::Failed(_)));
    assert!(place.received().is_empty());
    stopped(vec![a]);
}

/// "Free up space" in OneDrive keeps size, time and number of a file.
#[cfg(windows)]
#[test]
fn a_file_that_went_to_the_cloud_is_neither_offered_nor_sent() {
    let _one = alone();
    let place = Place::new("cloud");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    connect(&a, &b);
    let path = place.file("a.txt", b"content");
    let file = offer(&a, &b, std::slice::from_ref(&path)).pop().unwrap();
    // `attrib +o`: the content is not here.
    let done = std::process::Command::new("attrib")
        .arg("+o")
        .arg(&path)
        .status();
    assert!(done.unwrap().success());
    let id = fetch(&b, &file, place.to_out());
    assert_eq!(
        finished(&b, id),
        TransferState::Failed(TransferError::SourceUnreadable)
    );
    assert_eq!(
        crate::local::Offered::examine(&path).err(),
        Some(RejectReason::OnlineOnly)
    );
    stopped(vec![a, b]);
}

/// A version of Momiji without the new message is never sent it and keeps its connection.
#[test]
fn an_older_version_is_not_asked_to_call_back() {
    let _one = alone();
    let place = Place::new("older");
    let a = place.start("a1b2");
    let mut h = Hostile::new(&place, &a);
    h.send(
        Kind::Catalog,
        &proto::encode_catalog([(1, "x", 1, 1)].into_iter()),
    );
    until("offered", || a.view().peers[0].files.len() == 1);
    drop(std::mem::replace(
        &mut h.listener,
        h.runtime
            .block_on(tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .unwrap(),
    ));
    let id = a.receive(h.me, 1, place.to_out()).unwrap();
    assert!(matches!(finished(&a, id), TransferState::Failed(_)));
    // What it got: only messages it knows, and a "text" older than every real one, so it
    // still sends its own.
    let mut told = None;
    while let Ok((kind, body)) = h.runtime.block_on(h.rx.receive(Duration::from_millis(300))) {
        assert_ne!(kind, Kind::CallBack);
        if kind == Kind::HaveText {
            told = proto::decode_version(&body);
        }
    }
    assert_eq!(told, Some(proto::CALLS_BACK));
    for _ in 0..100 {
        let brought = TextVersion {
            edit: TextVersion::BROUGHT,
            author: PeerId::random().unwrap().0,
        };
        assert!(proto::CALLS_BACK < brought && proto::CALLS_BACK > TextVersion::default());
    }
    assert_eq!(a.view().peers.len(), 1);
    stopped(vec![a]);
}

/// Who asks again and again gets no more connections than it may receive files.
#[test]
fn asking_for_connections_is_limited_and_opens_nothing_unasked() {
    let _one = alone();
    let place = Place::new("asking");
    let a = place.start("a1b2");
    let (address, target) = (place.address(&a), a.view().me);
    let mut h = Hostile::new(&place, &a);
    for _ in 0..50 {
        h.send(Kind::CallBack, &[]);
    }
    let mut open = Vec::new();
    h.runtime.block_on(async {
        while let Ok(Ok((mut stream, _))) =
            tokio::time::timeout(Duration::from_secs(1), h.listener.accept()).await
        {
            let (kind, peer) = secure::read_preface(&mut stream).await.unwrap();
            assert_eq!((kind, peer), (Connection::FileBack, target));
            open.push(stream);
        }
    });
    assert_eq!(open.len(), MAX_RECEIVING);
    drop(open);
    // Nobody waits for a file here, so such a connection is closed without a word.
    h.runtime.block_on(async {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let end = secure::dial_file(&mut stream, Connection::FileBack, &h.key, h.me, target).await;
        assert!(end.is_err());
    });
    assert_eq!(a.view().peers.len(), 1);
    assert!(a.view().transfers.is_empty());
    stopped(vec![a]);
}

#[test]
fn an_old_or_late_text_changes_nothing() {
    let _one = alone();
    let place = Place::new("old-text");
    let a = place.start("a1b2");
    let mut h = Hostile::new(&place, &a);
    let text = |edit, author, text: &str| proto::encode_text(version(edit, author), text);
    h.send(Kind::Text, &text(5, 7, "five"));
    all_show(&[&a], "five");
    // Older, the same number by a smaller author, and the same version with another text.
    for old in [
        text(4, 9, "four"),
        text(5, 6, "five b"),
        text(5, 7, "other"),
    ] {
        h.send(Kind::Text, &old);
    }
    h.send(Kind::Text, &text(5, 8, "five c"));
    all_show(&[&a], "five c");
    assert_eq!(a.view().text_serial, 2);
    // An edit here is newer than all that was seen.
    a.set_text("mine");
    h.send(Kind::Text, &text(5, 9, "late"));
    h.send(
        Kind::Catalog,
        &proto::encode_catalog([(1, "mark", 1, 1)].into_iter()),
    );
    until("read", || a.view().peers[0].files.len() == 1);
    assert_eq!(&*a.view().text, "mine");
    // After the stop nothing is taken any more.
    a.stop();
    h.send(Kind::Text, &text(99, 9, "after the stop"));
    until("ended", || a.ended());
    assert_eq!(&*a.view().text, "mine");
    stopped(vec![a]);
}

/// Somebody who cannot reach the author gets the text from a third one, but nobody gets a text
/// they have.
#[test]
fn a_text_is_passed_on_only_to_who_does_not_have_it() {
    let _one = alone();
    let place = Place::new("pass-on");
    let a = place.start("a1b2");
    let (mut writer, mut has, mut lacks) = (
        Hostile::new(&place, &a),
        Hostile::new(&place, &a),
        Hostile::new(&place, &a),
    );
    writer.send(Kind::Text, &proto::encode_text(version(3, 200), "three"));
    all_show(&[&a], "three");
    has.send(Kind::HaveText, &proto::encode_version(version(3, 200)));
    let texts = |h: &mut Hostile| {
        let mut texts = Vec::new();
        h.runtime.block_on(async {
            let end = tokio::time::sleep(RELAY_AFTER + Duration::from_millis(1500));
            tokio::pin!(end);
            loop {
                tokio::select! {
                    biased;
                    () = &mut end => break,
                    got = h.rx.receive(SOON) => match got {
                        Ok((Kind::Text, body)) => texts.push(proto::decode_text(body).unwrap().1),
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
        });
        texts
    };
    assert_eq!(texts(&mut lacks), ["three"]);
    assert!(texts(&mut has).is_empty());
    assert!(texts(&mut writer).is_empty());
    stopped(vec![a]);
}

#[test]
fn messages_that_break_the_protocol_end_the_connection() {
    let _one = alone();
    let place = Place::new("protocol");
    let a = place.start("a1b2");
    // A machine that has an edited text. One without takes any usual number (below).
    a.set_text("edited");
    let far = proto::encode_text(version(MAX_EDIT_STEP + 3, 1), "x");
    let cases: Vec<(Kind, Vec<u8>)> = vec![
        (Kind::Text, vec![0; MAX_TEXT_BYTES + 25]),
        (Kind::Text, [&[0; 24][..], &[0xff; 4]].concat()),
        (Kind::Text, vec![0; 23]),
        // A number that leaves no room for later edits.
        (Kind::Text, vec![0xff; 24]),
        (Kind::Text, far.clone()),
        (Kind::HaveText, vec![0; 23]),
        (Kind::HaveText, vec![0; 25]),
        (Kind::Catalog, b"{}".to_vec()),
        (Kind::Catalog, vec![b' '; MAX_CATALOG_BYTES + 1]),
        (Kind::Hello, vec![1]),
        (Kind::Ping, vec![1]),
        (Kind::Data, vec![1]),
    ];
    for (kind, body) in cases {
        let mut h = Hostile::new(&place, &a);
        h.send(kind, &body);
        until("closed", || a.view().peers.is_empty());
        assert_eq!(a.view().status, Status::Active);
    }
    assert_eq!(&*a.view().text, "edited");
    stopped(vec![a]);
    until("ended", || active_shares() == 0);
    let a = place.start("a1b2");
    let mut h = Hostile::new(&place, &a);
    h.send(Kind::Text, &far);
    all_show(&[&a], "x");
    stopped(vec![a]);
}

#[test]
fn a_hostile_sender_cannot_choose_the_path_or_pass_a_wrong_file() {
    use sha2::Digest;
    let _one = alone();
    let place = Place::new("hostile");
    let a = place.start("a1b2");
    let target = a.view().me;
    let mut h = Hostile::new(&place, &a);
    let names = [
        "../../escape.txt",
        "/etc/hosts",
        ".profile",
        "a\u{202e}txt.exe",
    ];
    let entries = names
        .iter()
        .enumerate()
        .map(|(i, n)| (i as u64, *n, 4u64, 1));
    h.send(Kind::Catalog, &proto::encode_catalog(entries));
    until("listed", || a.view().peers[0].files.len() == names.len());
    let files = a.view().peers[0].files.to_vec();
    let sum = |b: &[u8]| sha2::Sha256::digest(b).to_vec();
    let header = |n: u64| (Kind::Header, n.to_be_bytes().to_vec());
    for file in &files {
        let id = fetch(&a, file, place.to_out());
        h.serve(
            target,
            &[
                header(4),
                (Kind::Data, b"evil".to_vec()),
                (Kind::End, sum(b"evil")),
            ],
        );
        assert!(matches!(finished(&a, id), TransferState::Done(_)));
    }
    assert_eq!(
        place.received(),
        ["_.._.._escape.txt", "_.profile", "_etc_hosts", "atxt.exe"]
    );
    assert!(!place.root.join("escape.txt").exists());

    let data = |b: &[u8]| (Kind::Data, b.to_vec());
    for (what, answers, expected) in [
        (
            "another size",
            vec![header(5)],
            TransferError::SourceChanged,
        ),
        (
            "too much",
            vec![header(4), data(b"12345"), (Kind::End, sum(b"12345"))],
            TransferError::Damaged,
        ),
        (
            "too little",
            vec![header(4), data(b"123"), (Kind::End, sum(b"123"))],
            TransferError::Damaged,
        ),
        (
            "another content",
            vec![header(4), data(b"1234"), (Kind::End, sum(b"4321"))],
            TransferError::Damaged,
        ),
        (
            "a short checksum",
            vec![header(4), data(b"1234"), (Kind::End, vec![])],
            TransferError::Damaged,
        ),
        (
            "empty pieces",
            vec![header(4), data(b"")],
            TransferError::Damaged,
        ),
        ("no header", vec![data(b"1234")], TransferError::Damaged),
        (
            "refused half way",
            vec![header(4), data(b"12"), (Kind::Refused, vec![2])],
            TransferError::SourceChanged,
        ),
    ] {
        let id = fetch(&a, &files[0], place.to_out());
        h.serve(target, &answers);
        assert_eq!(finished(&a, id), TransferState::Failed(expected), "{what}");
        until("removed", || place.received().len() == 4);
    }
    // The connection breaks in the middle.
    let id = fetch(&a, &files[0], place.to_out());
    let answers = [header(4), data(b"12")];
    h.serve(target, &answers);
    assert_eq!(
        finished(&a, id),
        TransferState::Failed(TransferError::Disconnected)
    );
    until("removed", || place.received().len() == 4);
    stopped(vec![a]);
}

#[test]
fn what_a_peer_may_ask_for_is_only_what_is_offered() {
    let _one = alone();
    let place = Place::new("ask");
    let a = place.start("a1b2");
    let h = Hostile::new(&place, &a);
    let (address, target) = (place.address(&a), a.view().me);
    h.runtime.block_on(async {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let noise = secure::dial_file(&mut stream, Connection::File, &h.key, h.me, target)
            .await
            .unwrap();
        let (read, write) = stream.into_split();
        let (mut rx, mut tx) = secure::channel(noise, read, write);
        tx.send(Kind::Request, &77u64.to_be_bytes(), SOON)
            .await
            .unwrap();
        let (kind, body) = rx.receive(SOON).await.unwrap();
        assert_eq!(kind, Kind::Refused);
        assert_eq!(proto::refusal_error(body[0]), TransferError::NotShared);
    });
    assert!(a.view().transfers.is_empty());
    drop(h.rx);
    stopped(vec![a]);
}

#[test]
fn nothing_on_the_wire_shows_the_code_the_text_or_a_name() {
    let _one = alone();
    let place = Place::new("wire");
    let a = place.start("a1b2");
    a.set_text("SECRET-TEXT");
    a.add_files(vec![place.file("SECRET-NAME.txt", b"SECRET-BODY")]);
    until("offered", || a.view().files.len() == 1);
    // A relay that records both directions; `b` reaches `a` only through it.
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let relay = listener.local_addr().unwrap();
    let real = place.address(&a);
    let wire: Arc<Mutex<Vec<u8>>> = Arc::default();
    let record = wire.clone();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let server = std::net::TcpStream::connect(real).unwrap();
            for (mut from, mut to) in [
                (client.try_clone().unwrap(), server.try_clone().unwrap()),
                (server, client),
            ] {
                let record = record.clone();
                std::thread::spawn(move || {
                    let mut buffer = [0u8; 4096];
                    while let Ok(n @ 1..) = from.read(&mut buffer) {
                        record.lock().unwrap().extend_from_slice(&buffer[..n]);
                        if to.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = to.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    let other = place.root.join("peers-b");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join(a.view().me.hex()), relay.to_string()).unwrap();
    let b = LanShare::start(ShareCode::parse("a1b2").unwrap(), loopback(other)).unwrap();
    until("received", || {
        b.view().peers.first().is_some_and(|p| p.files.len() == 1) && !b.view().text.is_empty()
    });
    // The contents too. A file connection goes to the port the other side names, so a client
    // of this test opens it through the relay; what `a` sends there is the product's.
    let before = wire.lock().unwrap().len();
    let wanted = b.view().peers[0].files[0].id;
    let (address, target) = (place.address(&a), a.view().me);
    runtime().block_on(async {
        let me = PeerId::random().unwrap();
        let (_session, _noise, key) = try_code(address, target, me, "a1b2").await.unwrap();
        let mut stream = TcpStream::connect(relay).await.unwrap();
        let noise = secure::dial_file(&mut stream, Connection::File, &key, me, target)
            .await
            .unwrap();
        let (read, write) = stream.into_split();
        let (mut rx, mut tx) = secure::channel(noise, read, write);
        tx.send(Kind::Request, &wanted.to_be_bytes(), SOON)
            .await
            .unwrap();
        assert_eq!(rx.receive(SOON).await.unwrap().0, Kind::Header);
        let data = rx.receive(SOON).await.unwrap();
        assert_eq!(data, (Kind::Data, b"SECRET-BODY".to_vec()));
    });
    let mut wire = wire.lock().unwrap().clone();
    assert!(
        before > 200 && wire.len() > before + 200,
        "both connections: {before} and then {}",
        wire.len()
    );
    let visible =
        |wire: &[u8], secret: &str| wire.windows(secret.len()).any(|w| w == secret.as_bytes());
    for secret in ["SECRET", "A1B2", "a1b2"] {
        assert!(!visible(&wire, secret), "{secret} is visible");
        // The search itself finds what is there.
        wire.extend_from_slice(secret.as_bytes());
        assert!(visible(&wire, secret));
    }
    stopped(vec![a, b]);
}

#[test]
fn a_third_share_waits_for_the_first_to_end() {
    let _one = alone();
    let place = Place::new("third");
    let (a, b) = (place.start("a1b2"), place.start("a1b2"));
    let config = loopback(place.peers.clone());
    let third = LanShare::start(ShareCode::parse("a1b2").unwrap(), config);
    assert_eq!(third.err(), Some(StartError::StillEnding));
    stopped(vec![a, b]);
    until("counted down", || active_shares() == 0);
    stopped(vec![place.start("a1b2")]);
}
