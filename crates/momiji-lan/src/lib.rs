// SPDX-License-Identifier: Apache-2.0
#![deny(unsafe_code)]

//! Phase 8-10-2: text and file sharing between Momiji editors on one local network.
//!
//! This crate knows nothing about the user interface or the operating system's drag and drop.
//! Nothing runs until [`LanShare::start`]; everything ends with [`LanShare::stop`].
//!
//! - [`code`]: the four-character code; [`guard`]: how often a code may be tried.
//! - `secure`: CPace (a password-authenticated key exchange) and Noise; no cipher of our own.
//! - [`net`]: which interfaces are used; `discovery`: mDNS.
//! - `service`: the one thread that owns all connections; [`state`]: what the interface shows.
//! - `local`: files offered by this machine; `transfer`: one file over one connection.

pub mod code;
mod discovery;
pub mod guard;
pub mod limits;
mod local;
pub mod name;
pub mod net;
mod proto;
mod secure;
mod service;
pub mod state;
mod transfer;

#[cfg(test)]
mod tests;

pub use code::ShareCode;
#[cfg(any(test, feature = "test-support"))]
pub use service::test_support;
pub use service::{Brought, Config, Fetcher, LanShare, StartError, active_shares};
pub use state::{
    AddReport, FileId, LocalFile, PeerId, PeerView, RejectReason, RemoteFile, Status, StopReason,
    TextVersion, TransferError, TransferId, TransferState, TransferView, View,
};
pub use transfer::{Destination, Incoming};
