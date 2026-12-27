// SPDX-License-Identifier: Apache-2.0

//! A headless other side for tests between two processes or two machines. Not part of the
//! product. Commands come on standard input, one per line, so that the code is never in a
//! command line:
//!
//! `code XXXX` (starts) · `text …` · `expect …` (waits for the shared text) · `add <path>` · `folder <path>` · `get <name>` ·
//! `wait` (for the last `get`, with its speed) · `cancel` · `state` · `sleep <ms>` · `stop` ·
//! `quit`. For the files of a test: `dir <path>` (made empty) · `make <bytes> <seed> <path>` ·
//! `sum <path>` · `list <folder>` · `unlink <path>` · `withdraw <name>` ·
//! `pid` (to measure this process from outside)

use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use momiji_lan::{Config, Destination, Incoming, LanShare, ShareCode, TransferId, TransferState};
use momiji_storage::received::ReceivedFile;

struct Saved(ReceivedFile);

impl Incoming for Saved {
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

fn into_folder(folder: PathBuf) -> Destination {
    Arc::new(move |size| {
        let file = ReceivedFile::create(&folder, size)?;
        Ok(Box::new(Saved(file)) as Box<dyn Incoming>)
    })
}

fn config() -> Config {
    #[cfg(feature = "test-support")]
    if let Some(folder) = std::env::args_os().nth(1) {
        return momiji_lan::test_support::loopback(folder.into());
    }
    Config::local_network()
}

fn start_get(share: &LanShare, folder: &std::path::Path, name: &str) -> Option<TransferId> {
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        for peer in share.view().peers {
            if let Some(file) = peer.files.iter().find(|f| f.name == name) {
                return share.receive(peer.id, file.id, into_folder(folder.to_path_buf()));
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

/// Synthetic content that differs in every block, written without holding it in memory.
fn make(path: &str, bytes: u64, seed: u64) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut block = vec![0u8; 1 << 20];
    let mut state = seed | 1;
    let mut left = bytes;
    while left > 0 {
        for unit in block.as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *unit = state.to_le_bytes();
        }
        let part = left.min(block.len() as u64);
        file.write_all(&block[..part as usize])?;
        left -= part;
    }
    file.into_inner()?.sync_all()
}

/// Length and FNV-1a over 8-byte units: enough to compare the synthetic files of one test.
fn sum(path: &str) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut block = vec![0u8; 1 << 20];
    let (mut hash, mut length) = (0xcbf2_9ce4_8422_2325_u64, 0);
    loop {
        let mut n = 0;
        while n < block.len() {
            match file.read(&mut block[n..])? {
                0 => break,
                more => n += more,
            }
        }
        for unit in block[..n].chunks(8) {
            let mut value = [0; 8];
            value[..unit.len()].copy_from_slice(unit);
            hash = (hash ^ u64::from_le_bytes(value)).wrapping_mul(0x100_0000_01b3);
        }
        length += n;
        if n < block.len() {
            return Ok(format!("{length}:{hash:016x}"));
        }
    }
}

fn names(folder: &str) -> String {
    let mut names: Vec<_> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.join("|")
}

fn main() {
    let mut share: Option<LanShare> = None;
    let mut folder = std::env::temp_dir();
    let mut last = None;
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let (command, rest) = line.split_once(' ').unwrap_or((&line, ""));
        match (command, &share) {
            ("code", _) => {
                drop(share.take());
                share = ShareCode::parse(rest)
                    .ok()
                    .and_then(|code| LanShare::start(code, config()).ok());
                println!("started={}", share.is_some());
            }
            ("text", Some(s)) => {
                println!("set={}", s.set_text(&rest.replace("\\n", "\n")).is_some())
            }
            ("expect", Some(s)) => {
                let (text, began) = (rest.replace("\\n", "\n"), Instant::now());
                while *s.view().text != *text && began.elapsed() < Duration::from_secs(30) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                println!(
                    "shown={} after_ms={}",
                    *s.view().text == *text,
                    began.elapsed().as_millis()
                );
            }
            ("add", Some(s)) => s.add_files(vec![rest.into()]),
            ("folder", _) => folder = rest.into(),
            ("get", Some(s)) => {
                last = start_get(s, &folder, rest);
                println!("get_started={}", last.is_some());
            }
            ("wait", Some(s)) => {
                let began = Instant::now();
                let row = loop {
                    let view = s.view();
                    match view.transfers.into_iter().find(|t| Some(t.id) == last) {
                        Some(t) if !t.state.finished() => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        row => break row,
                    }
                };
                let seconds = began.elapsed().as_secs_f64();
                match row.map(|t| (t.size, t.state)) {
                    Some((size, TransferState::Done(_))) => println!(
                        "done seconds={seconds:.2} mib_per_s={:.1}",
                        size as f64 / 1048576. / seconds
                    ),
                    Some((_, TransferState::Failed(error))) => println!("failed={error:?}"),
                    _ => println!("no transfer"),
                }
            }
            ("cancel", Some(s)) => {
                if let Some(id) = last {
                    s.cancel(id);
                }
            }
            ("state", Some(s)) => {
                let view = s.view();
                println!(
                    "status={:?} peers={} files={} remote_files={} transfers={} text_bytes={} text={:?} paused={}",
                    view.status,
                    view.peers.len(),
                    view.files.len(),
                    view.peers.iter().map(|p| p.files.len()).sum::<usize>(),
                    view.transfers.len(),
                    view.text.len(),
                    view.text.chars().take(40).collect::<String>(),
                    view.paused_for.is_some(),
                );
            }
            #[cfg(all(windows, feature = "test-support"))]
            ("adapters", _) => println!("{}", momiji_lan::test_support::adapter_kinds().join("\n")),
            ("dir", _) => {
                let _ = std::fs::remove_dir_all(rest);
                println!("dir={}", std::fs::create_dir_all(rest).is_ok());
            }
            ("make", _) => {
                let mut parts = rest.splitn(3, ' ');
                let mut number = || parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
                let (bytes, seed) = (number(), number());
                let path = parts.next().unwrap_or("");
                println!("made={}", make(path, bytes, seed).is_ok());
            }
            ("sum", _) => println!("sum={}", sum(rest).unwrap_or_else(|e| e.kind().to_string())),
            ("list", _) => println!("list={}", names(rest)),
            ("unlink", _) => println!("unlinked={}", std::fs::remove_file(rest).is_ok()),
            ("withdraw", Some(s)) => {
                let file = s.view().files.into_iter().find(|f| f.name == rest);
                println!("withdrawn={}", file.map(|f| s.remove_file(f.id)).is_some());
            }
            ("stop", _) => {
                if let Some(s) = share.take() {
                    s.stop();
                    while !s.ended() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    println!("stopped");
                }
            }
            ("sleep", _) => {
                std::thread::sleep(Duration::from_millis(rest.parse().unwrap_or(1000)));
            }
            ("pid", _) => println!("pid={}", std::process::id()),
            ("quit", _) => break,
            _ => println!("?"),
        }
    }
}
