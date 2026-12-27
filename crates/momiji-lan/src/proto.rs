// SPDX-License-Identifier: Apache-2.0

//! The messages inside the encrypted channel.

use serde::{Deserialize, Serialize};

use crate::limits::{MAX_CATALOG_BYTES, MAX_FILE_BYTES, MAX_FILES, MAX_TEXT_BYTES};
use crate::name::safe_file_name;
use crate::state::{RemoteFile, TextVersion, TransferError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Kind {
    // Control connection.
    Hello = 1,
    Ping = 2,
    Text = 3,
    Catalog = 4,
    /// "I have the text of this version", so that nobody passes it on to us.
    HaveText = 5,
    /// "I cannot reach you for a file: open the connection yourself." Only to a peer that said
    /// it knows this message ([`CALLS_BACK`]).
    CallBack = 6,
    // File connection.
    Request = 16,
    Header = 17,
    Data = 18,
    End = 19,
    Refused = 20,
    Received = 21,
}

impl Kind {
    pub fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            1 => Self::Hello,
            2 => Self::Ping,
            3 => Self::Text,
            4 => Self::Catalog,
            5 => Self::HaveText,
            6 => Self::CallBack,
            16 => Self::Request,
            17 => Self::Header,
            18 => Self::Data,
            19 => Self::End,
            20 => Self::Refused,
            21 => Self::Received,
            _ => return None,
        })
    }

    /// The largest body this side accepts. Checked while the message arrives.
    pub fn max_bytes(self) -> usize {
        match self {
            Self::Hello => 2,
            Self::Ping | Self::Received | Self::CallBack => 0,
            Self::Text => VERSION_BYTES + MAX_TEXT_BYTES,
            Self::HaveText => VERSION_BYTES,
            Self::Catalog => MAX_CATALOG_BYTES,
            Self::Request | Self::Header => 8,
            Self::Data => crate::secure::MAX_FRAGMENT,
            Self::End => 32,
            Self::Refused => 1,
        }
    }
}

/// A text message starts with the version of the text.
const VERSION_BYTES: usize = 24;

/// "I know [`Kind::CallBack`]", as a [`Kind::HaveText`] of a text that does not exist. Versions
/// of Momiji without that message take it for the oldest text of all and do nothing; every other
/// new message would make them end the connection.
pub(crate) const CALLS_BACK: TextVersion = {
    let mut author = [0; 16];
    author[15] = 1;
    TextVersion { edit: 0, author }
};

pub(crate) fn encode_version(version: TextVersion) -> [u8; VERSION_BYTES] {
    let mut bytes = [0; VERSION_BYTES];
    bytes[..8].copy_from_slice(&version.edit.to_be_bytes());
    bytes[8..].copy_from_slice(&version.author);
    bytes
}

pub(crate) fn decode_version(bytes: &[u8]) -> Option<TextVersion> {
    let (edit, author) = bytes.split_first_chunk()?;
    Some(TextVersion {
        edit: u64::from_be_bytes(*edit),
        author: author.try_into().ok()?,
    })
}

pub(crate) fn encode_text(version: TextVersion, text: &str) -> Vec<u8> {
    [&encode_version(version), text.as_bytes()].concat()
}

pub(crate) fn decode_text(mut bytes: Vec<u8>) -> Option<(TextVersion, String)> {
    let version = decode_version(bytes.get(..VERSION_BYTES)?)?;
    bytes.drain(..VERSION_BYTES);
    Some((version, String::from_utf8(bytes).ok()?))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: u64,
    name: String,
    size: u64,
    /// Its place in the common list.
    order: u64,
}

pub(crate) fn encode_catalog<'a>(files: impl Iterator<Item = (u64, &'a str, u64, u64)>) -> Vec<u8> {
    let entries: Vec<Entry> = files
        .map(|(id, name, size, order)| Entry {
            id,
            order,
            name: name.to_owned(),
            size,
        })
        .collect();
    serde_json::to_vec(&entries).expect("plain data is always serialisable")
}

/// `None` if the message breaks the protocol.
pub(crate) fn decode_catalog(bytes: &[u8]) -> Option<Vec<RemoteFile>> {
    let entries: Vec<Entry> = serde_json::from_slice(bytes).ok()?;
    let mut ids = std::collections::HashSet::new();
    if entries.len() > MAX_FILES
        || !entries
            .iter()
            .all(|e| e.size <= MAX_FILE_BYTES && ids.insert(e.id))
    {
        return None;
    }
    Some(
        entries
            .into_iter()
            .map(|e| RemoteFile {
                id: e.id,
                name: safe_file_name(&e.name),
                size: e.size,
                order: e.order,
            })
            .collect(),
    )
}

pub(crate) fn refusal_byte(error: TransferError) -> u8 {
    match error {
        TransferError::NotShared => 1,
        TransferError::SourceChanged => 2,
        TransferError::SourceUnreadable => 3,
        TransferError::Busy => 4,
        TransferError::Cancelled => 5,
        _ => 0,
    }
}

pub(crate) fn refusal_error(byte: u8) -> TransferError {
    match byte {
        1 => TransferError::NotShared,
        2 => TransferError::SourceChanged,
        3 => TransferError::SourceUnreadable,
        4 => TransferError::Busy,
        _ => TransferError::Disconnected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_catalog_is_checked_and_its_names_are_made_safe() {
        let good = encode_catalog([(7, "../a/報告.txt", 3, 2)].into_iter());
        assert_eq!(
            decode_catalog(&good).unwrap(),
            [RemoteFile {
                id: 7,
                name: "_.._a_報告.txt".into(),
                size: 3,
                order: 2
            }]
        );
        let twice = encode_catalog([(7, "a", 3, 1), (7, "b", 3, 2)].into_iter());
        assert!(decode_catalog(&twice).is_none());
        let huge = encode_catalog([(7, "a", MAX_FILE_BYTES + 1, 1)].into_iter());
        assert!(decode_catalog(&huge).is_none());
        let many = encode_catalog((0..=MAX_FILES as u64).map(|i| (i, "a", 0, i)));
        assert!(decode_catalog(&many).is_none());
        for bad in [
            &b"{}"[..],
            b"[1]",
            b"",
            b"\xff",
            br#"[{"id":1,"name":"a","size":-1,"order":1}]"#,
            br#"[{"id":1,"name":"a","size":1,"order":1,"path":"/a"}]"#,
        ] {
            assert!(decode_catalog(bad).is_none());
        }
    }

    #[test]
    fn the_largest_catalog_we_send_is_accepted() {
        let name = "\u{1}".repeat(crate::limits::MAX_NAME_BYTES);
        let full = encode_catalog(
            (0..MAX_FILES as u64).map(|i| (i, name.as_str(), MAX_FILE_BYTES, u64::MAX - i)),
        );
        assert!(full.len() <= MAX_CATALOG_BYTES);
        assert!(decode_catalog(&full).is_some());
    }
}
