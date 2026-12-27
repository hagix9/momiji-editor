// SPDX-License-Identifier: Apache-2.0

//! Every limit of the sharing feature (design §8).

use std::time::Duration;

/// Other machines in one shared space (eight with this one).
pub const MAX_PEERS: usize = 7;
/// Connections that have not proved the code yet.
pub const MAX_PENDING: usize = 8;
pub const MAX_PENDING_PER_ADDRESS: usize = 2;
pub const MAX_CANDIDATES: usize = 32;
/// Peers that failed to prove the code and are not dialled again.
pub const MAX_REFUSED: usize = 256;
pub const MAX_RECEIVING: usize = 2;
pub const MAX_SENDING: usize = MAX_PEERS * MAX_RECEIVING;
pub const MAX_TRANSFER_ROWS: usize = 50;
pub const MAX_FILES: usize = 100;
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_CATALOG_BYTES: usize = 256 * 1024;
pub const MAX_NAME_BYTES: usize = 200;
/// What is read from or written to a disk at once.
pub const DISK_CHUNK: usize = 256 * 1024;
/// Threads for disk work; they exist only while there is work.
pub const MAX_DISK_THREADS: usize = 6;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A file connection that is not open after this time is also asked for from the other side.
pub const CALL_BACK_AFTER: Duration = Duration::from_millis(700);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const PING_EVERY: Duration = Duration::from_secs(5);
pub const CONTROL_IDLE: Duration = Duration::from_secs(20);
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);
pub const DISK_TIMEOUT: Duration = Duration::from_secs(60);
pub const FINISH_TIMEOUT: Duration = Duration::from_secs(120);
/// For the last message of a received file, which is complete without it.
pub const RECEIPT_TIMEOUT: Duration = Duration::from_secs(2);
/// Records (and their timers) of the mDNS library, which has no limit of its own. Beyond this
/// the discovery starts again with nothing.
pub const MAX_MDNS_RECORDS: i64 = 4000;
/// How far the edit number of a received text may be ahead of ours. Real numbers stay far below
/// it, so nobody can use up all numbers with one message.
pub const MAX_EDIT_STEP: u64 = 1 << 32;
/// The largest edit number for a machine that has no edited text yet and takes what is there.
pub const MAX_FIRST_EDIT: u64 = 1 << 62;
/// A text written elsewhere is passed on only to a peer that has not got it after this time.
pub const RELAY_AFTER: Duration = Duration::from_millis(1000);
/// One more [`RELAY_AFTER`] for every so many bytes: the author may still be sending.
pub const RELAY_SLOWER_EVERY: usize = 256 * 1024;
/// New edits put it off, but not for longer than this.
pub const RELAY_AT_LATEST: Duration = Duration::from_secs(10);
pub const NETWORK_CHECK_EVERY: Duration = Duration::from_secs(3);
/// The mDNS library asks after 1, 2, 4 … seconds, up to an hour. Whoever starts sharing announces
/// itself only twice; when both are lost on the way, the others would find it only with their next
/// question. So the search begins anew this often.
pub const SEARCH_EVERY: Duration = Duration::from_secs(15);
pub const STOP_TIMEOUT: Duration = Duration::from_millis(1000);

/// The side with the larger ID dials this much later, every time, counted from when it found the
/// other one. A side that cannot be reached (a firewall that lets nobody in is the normal state of
/// Windows) costs no more than this. The two do not find each other at the same moment, so now and
/// then both dial at once; one connection stays or the next attempt makes it.
pub const SECOND_DIAL_AFTER: Duration = Duration::from_secs(1);
pub const REDIAL_MIN: Duration = Duration::from_secs(2);
pub const REDIAL_MAX: Duration = Duration::from_secs(30);
