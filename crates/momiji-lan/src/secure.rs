// SPDX-License-Identifier: Apache-2.0

//! The encrypted channel: CPace turns the code into a key that a listener cannot test guesses
//! against, and Noise `NNpsk0` uses that key to authenticate and encrypt the connection.
//!
//! Before the other side has proved the key, only [`MAGIC`], a connection kind, random IDs and
//! the two key exchange messages are sent.

use std::sync::Arc;
use std::time::Duration;

use pake_cpace::{CPace, STEP1_PACKET_BYTES, STEP2_PACKET_BYTES};
use snow::{Builder, HandshakeState, StatelessTransportState};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;
use zeroize::Zeroizing;

use crate::code::ShareCode;
use crate::proto::Kind;
use crate::state::PeerId;

pub(crate) const MAGIC: &[u8; 8] = b"MMJLAN\x00\x02";
const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
const CPACE_CONTEXT: &str = "momiji-lan 1 control";
const TAG: usize = 16;
const MAX_FRAME: usize = 65535;
/// Kind and "last" flag come before the body of every fragment.
const HEAD: usize = 2;
pub(crate) const MAX_FRAGMENT: usize = MAX_FRAME - TAG - HEAD;

pub(crate) type Key = Zeroizing<[u8; 32]>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Connection {
    Control = 1,
    File = 2,
    /// For one file too, but opened by the side that has the file, because the other asked for it.
    FileBack = 3,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum SecureError {
    /// The connection ended or broke.
    Io,
    /// The other side does not have the key.
    WrongKey,
    /// A message that the protocol does not allow.
    Protocol,
}

impl From<std::io::Error> for SecureError {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}

impl From<tokio::time::error::Elapsed> for SecureError {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Self::Io
    }
}

pub(crate) struct Sender<W> {
    stream: W,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    plain: Vec<u8>,
    frame: Vec<u8>,
}

pub(crate) struct Receiver<R> {
    stream: R,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    plain: Vec<u8>,
    frame: Vec<u8>,
}

/// The first bytes of a connection, as the listening side reads them.
pub(crate) async fn read_preface<R: AsyncRead + Unpin>(
    stream: &mut R,
) -> Result<(Connection, PeerId), SecureError> {
    let mut preface = [0u8; 25];
    stream.read_exact(&mut preface).await?;
    if &preface[..8] != MAGIC {
        return Err(SecureError::Protocol);
    }
    let kind = match preface[8] {
        1 => Connection::Control,
        2 => Connection::File,
        3 => Connection::FileBack,
        _ => return Err(SecureError::Protocol),
    };
    let mut id = [0u8; 16];
    id.copy_from_slice(&preface[9..]);
    Ok((kind, PeerId(id)))
}

fn preface(kind: Connection, me: PeerId) -> Vec<u8> {
    let mut bytes = MAGIC.to_vec();
    bytes.push(kind as u8);
    bytes.extend_from_slice(&me.0);
    bytes
}

/// What both sides know after the key exchange. Nothing is proved yet.
pub(crate) struct Exchange {
    psk: Key,
    file_key: Key,
    transcript: Vec<u8>,
}

/// The dialling side of the key exchange. The other side cannot test a guess with what is sent.
pub(crate) async fn dial_exchange<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    code: &ShareCode,
    me: PeerId,
    peer: PeerId,
) -> Result<Exchange, SecureError> {
    let mut transcript = preface(Connection::Control, me);
    let (a, b) = (me.hex(), peer.hex());
    let step1 = CPace::step1(code.reveal(), &a, &b, Some(CPACE_CONTEXT))
        .map_err(|_| SecureError::Protocol)?;
    transcript.extend_from_slice(&step1.packet());
    stream.write_all(&transcript).await?;
    let mut reply = [0u8; 16 + STEP2_PACKET_BYTES];
    stream.read_exact(&mut reply).await?;
    if reply[..16] != peer.0 {
        return Err(SecureError::Protocol);
    }
    transcript.extend_from_slice(&reply);
    let mut packet = [0u8; STEP2_PACKET_BYTES];
    packet.copy_from_slice(&reply[16..]);
    let keys = step1.step3(&packet).map_err(|_| SecureError::Protocol)?;
    Ok(Exchange {
        psk: Zeroizing::new(keys.k1),
        file_key: Zeroizing::new(keys.k2),
        transcript,
    })
}

/// Proves our key and checks the other side's. From the first byte on the other side holds a
/// message made with our key, so any failure here is a guess it could make.
pub(crate) async fn dial_prove<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    exchange: Exchange,
) -> Result<(StatelessTransportState, Key), SecureError> {
    let noise = noise_dial(stream, &exchange.psk, &exchange.transcript).await?;
    Ok((noise, exchange.file_key))
}

/// Answers a control connection whose preface was read. `ready` is asked after the other side's
/// part has arrived and before anything is sent.
pub(crate) async fn accept_exchange<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    code: &ShareCode,
    me: PeerId,
    peer: PeerId,
    ready: impl FnOnce() -> bool,
) -> Result<Exchange, SecureError> {
    let mut transcript = preface(Connection::Control, peer);
    let mut packet = [0u8; STEP1_PACKET_BYTES];
    stream.read_exact(&mut packet).await?;
    if !ready() {
        return Err(SecureError::Protocol);
    }
    transcript.extend_from_slice(&packet);
    let (a, b) = (peer.hex(), me.hex());
    let step2 = CPace::step2(&packet, code.reveal(), &a, &b, Some(CPACE_CONTEXT))
        .map_err(|_| SecureError::Protocol)?;
    let keys = step2.shared_keys();
    let mut reply = me.0.to_vec();
    reply.extend_from_slice(&step2.packet());
    transcript.extend_from_slice(&reply);
    stream.write_all(&reply).await?;
    Ok(Exchange {
        psk: Zeroizing::new(keys.k1),
        file_key: Zeroizing::new(keys.k2),
        transcript,
    })
}

/// The other side's proof. Reading it is not an attempt yet; [`check_proof`] is.
pub(crate) async fn read_proof<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<[u8; HANDSHAKE_MESSAGE], SecureError> {
    let mut message = [0u8; HANDSHAKE_MESSAGE];
    stream.read_exact(&mut message).await?;
    Ok(message)
}

/// Checks the proof at once, without waiting for anything.
pub(crate) fn check_proof(
    exchange: &Exchange,
    proof: &[u8; HANDSHAKE_MESSAGE],
) -> Result<HandshakeState, SecureError> {
    let mut noise = builder(&exchange.psk, &exchange.transcript)?
        .build_responder()
        .map_err(|_| SecureError::Protocol)?;
    noise
        .read_message(proof, &mut [])
        .map_err(|_| SecureError::WrongKey)?;
    Ok(noise)
}

/// Sends our proof to a side that has proved its own.
pub(crate) async fn accept_finish<S: AsyncWrite + Unpin>(
    stream: &mut S,
    mut noise: HandshakeState,
    exchange: Exchange,
) -> Result<(StatelessTransportState, Key), SecureError> {
    write_handshake(stream, &mut noise).await?;
    let noise = noise
        .into_stateless_transport_mode()
        .map_err(|_| SecureError::Protocol)?;
    Ok((noise, exchange.file_key))
}

/// Dials for one file (`kind` says who has it), with the key of a control connection that is proved and still open.
pub(crate) async fn dial_file<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    kind: Connection,
    key: &Key,
    me: PeerId,
    peer: PeerId,
) -> Result<StatelessTransportState, SecureError> {
    let mut transcript = preface(kind, me);
    stream.write_all(&transcript).await?;
    transcript.extend_from_slice(&peer.0);
    let mut fresh = [0u8; 16];
    stream.read_exact(&mut fresh).await?;
    transcript.extend_from_slice(&fresh);
    noise_dial(stream, key, &transcript).await
}

pub(crate) async fn accept_file<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    kind: Connection,
    key: &Key,
    me: PeerId,
    peer: PeerId,
) -> Result<StatelessTransportState, SecureError> {
    let mut transcript = preface(kind, peer);
    transcript.extend_from_slice(&me.0);
    // Without this a recorded connection could be opened again (though never read or used).
    let mut fresh = [0u8; 16];
    getrandom::fill(&mut fresh).map_err(|_| SecureError::Io)?;
    stream.write_all(&fresh).await?;
    transcript.extend_from_slice(&fresh);
    noise_accept(stream, key, &transcript).await
}

fn builder<'a>(key: &'a Key, transcript: &'a [u8]) -> Result<Builder<'a>, SecureError> {
    let params = PATTERN.parse().map_err(|_| SecureError::Protocol)?;
    Builder::new(params)
        .psk(0, key)
        .and_then(|b| b.prologue(transcript))
        .map_err(|_| SecureError::Protocol)
}

async fn noise_dial<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    key: &Key,
    transcript: &[u8],
) -> Result<StatelessTransportState, SecureError> {
    let mut noise = builder(key, transcript)?
        .build_initiator()
        .map_err(|_| SecureError::Protocol)?;
    write_handshake(stream, &mut noise).await?;
    read_handshake(stream, &mut noise).await?;
    noise
        .into_stateless_transport_mode()
        .map_err(|_| SecureError::Protocol)
}

async fn noise_accept<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    key: &Key,
    transcript: &[u8],
) -> Result<StatelessTransportState, SecureError> {
    let mut noise = builder(key, transcript)?
        .build_responder()
        .map_err(|_| SecureError::Protocol)?;
    read_handshake(stream, &mut noise).await?;
    write_handshake(stream, &mut noise).await?;
    noise
        .into_stateless_transport_mode()
        .map_err(|_| SecureError::Protocol)
}

/// An NNpsk0 handshake message with an empty body: an X25519 key and a tag.
const HANDSHAKE_MESSAGE: usize = 32 + TAG;

async fn write_handshake<S: AsyncWrite + Unpin>(
    stream: &mut S,
    noise: &mut HandshakeState,
) -> Result<(), SecureError> {
    let mut message = [0u8; HANDSHAKE_MESSAGE];
    match noise.write_message(&[], &mut message) {
        Ok(HANDSHAKE_MESSAGE) => Ok(stream.write_all(&message).await?),
        _ => Err(SecureError::Protocol),
    }
}

async fn read_handshake<S: AsyncRead + Unpin>(
    stream: &mut S,
    noise: &mut HandshakeState,
) -> Result<(), SecureError> {
    let mut message = [0u8; HANDSHAKE_MESSAGE];
    stream.read_exact(&mut message).await?;
    noise
        .read_message(&message, &mut [])
        .map(|_| ())
        .map_err(|_| SecureError::WrongKey)
}

pub(crate) fn channel<R, W>(
    noise: StatelessTransportState,
    read: R,
    write: W,
) -> (Receiver<R>, Sender<W>) {
    let noise = Arc::new(noise);
    (
        Receiver {
            stream: read,
            noise: noise.clone(),
            nonce: 0,
            plain: vec![0; MAX_FRAME],
            frame: vec![0; MAX_FRAME],
        },
        Sender {
            stream: write,
            noise,
            nonce: 0,
            plain: Vec::with_capacity(MAX_FRAME),
            frame: vec![0; 2 + MAX_FRAME],
        },
    )
}

impl<W: AsyncWrite + Unpin> Sender<W> {
    /// Sends one message. A fragment that makes no progress for `stall` is an error.
    pub async fn send(
        &mut self,
        kind: Kind,
        body: &[u8],
        stall: Duration,
    ) -> Result<(), SecureError> {
        let mut rest = body;
        loop {
            let (now, later) = rest.split_at(rest.len().min(MAX_FRAGMENT));
            self.plain.clear();
            self.plain
                .extend_from_slice(&[kind as u8, u8::from(later.is_empty())]);
            self.plain.extend_from_slice(now);
            let length = self
                .noise
                .write_message(self.nonce, &self.plain, &mut self.frame[2..])
                .map_err(|_| SecureError::Protocol)?;
            self.nonce += 1;
            let head = u16::try_from(length).map_err(|_| SecureError::Protocol)?;
            self.frame[..2].copy_from_slice(&head.to_be_bytes());
            timeout(stall, self.stream.write_all(&self.frame[..2 + length])).await??;
            if later.is_empty() {
                return Ok(());
            }
            rest = later;
        }
    }
}

impl<R: AsyncRead + Unpin> Receiver<R> {
    /// Reads one fragment into `plain`; returns its kind, whether it is the last, and its size.
    async fn fragment(&mut self, stall: Duration) -> Result<(Kind, bool, usize), SecureError> {
        timeout(stall, async {
            let mut head = [0u8; 2];
            self.stream.read_exact(&mut head).await?;
            let length = usize::from(u16::from_be_bytes(head));
            if length < TAG + HEAD {
                return Err(SecureError::Protocol);
            }
            self.stream.read_exact(&mut self.frame[..length]).await?;
            // The number is counted, not sent: a repeated, missing or moved frame fails here.
            let size = self
                .noise
                .read_message(self.nonce, &self.frame[..length], &mut self.plain)
                .map_err(|_| SecureError::WrongKey)?;
            self.nonce += 1;
            let kind = Kind::from_byte(self.plain[0]).ok_or(SecureError::Protocol)?;
            let last = match self.plain[1] {
                0 => false,
                1 => true,
                _ => return Err(SecureError::Protocol),
            };
            Ok((kind, last, size - HEAD))
        })
        .await?
    }

    /// Reads one message of at most `kind.max_bytes()`.
    pub async fn receive(&mut self, stall: Duration) -> Result<(Kind, Vec<u8>), SecureError> {
        let mut body = Vec::new();
        let mut first = None;
        loop {
            let (kind, last, size) = self.fragment(stall).await?;
            if *first.get_or_insert(kind) != kind
                || body.len() + size > kind.max_bytes()
                || (size == 0 && !last)
            {
                return Err(SecureError::Protocol);
            }
            body.extend_from_slice(&self.plain[HEAD..HEAD + size]);
            if last {
                return Ok((kind, body));
            }
        }
    }
}

/// For tests: the whole dialling side. `sent_proof` tells whether a failure would be a guess.
#[cfg(test)]
pub(crate) async fn dial_control<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    code: &ShareCode,
    me: PeerId,
    peer: PeerId,
    sent_proof: &mut bool,
) -> Result<(StatelessTransportState, Key), SecureError> {
    let exchange = dial_exchange(stream, code, me, peer).await?;
    *sent_proof = true;
    dial_prove(stream, exchange).await
}

/// For tests: the whole answering side.
#[cfg(test)]
pub(crate) async fn accept_control<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    code: &ShareCode,
    me: PeerId,
    peer: PeerId,
) -> Result<(StatelessTransportState, Key), SecureError> {
    let exchange = accept_exchange(stream, code, me, peer, || true).await?;
    let proof = read_proof(stream).await?;
    let noise = check_proof(&exchange, &proof)?;
    accept_finish(stream, noise, exchange).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, duplex};

    const SOON: Duration = Duration::from_millis(500);

    fn run<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn ids() -> (PeerId, PeerId) {
        (PeerId([1; 16]), PeerId([2; 16]))
    }

    async fn accept(
        stream: &mut DuplexStream,
        code: &str,
    ) -> Result<(StatelessTransportState, Key), SecureError> {
        let (kind, peer) = read_preface(stream).await?;
        assert_eq!(kind, Connection::Control);
        accept_control(stream, &ShareCode::parse(code).unwrap(), ids().1, peer).await
    }

    #[test]
    fn the_same_code_gives_a_channel_and_a_common_file_key() {
        run(async {
            let (mut a, mut b) = duplex(1 << 20);
            let mut proof = false;
            let code = ShareCode::parse("a1b2").unwrap();
            let (x, y) = tokio::join!(
                dial_control(&mut a, &code, ids().0, ids().1, &mut proof),
                accept(&mut b, "A1B2")
            );
            let ((nx, kx), (ny, ky)) = (x.unwrap(), y.unwrap());
            assert!(proof && kx == ky);
            let (ar, aw) = tokio::io::split(a);
            let (br, bw) = tokio::io::split(b);
            let (mut ar, mut aw) = channel(nx, ar, aw);
            let (mut br, mut bw) = channel(ny, br, bw);
            let text = "日本語\r\n\t🍁".repeat(20_000);
            aw.send(Kind::Text, text.as_bytes(), SOON).await.unwrap();
            bw.send(Kind::Ping, &[], SOON).await.unwrap();
            assert_eq!(
                br.receive(SOON).await.unwrap(),
                (Kind::Text, text.into_bytes())
            );
            assert_eq!(ar.receive(SOON).await.unwrap(), (Kind::Ping, vec![]));
        });
    }

    #[test]
    fn another_code_is_refused_on_both_sides() {
        run(async {
            let (mut a, mut b) = duplex(4096);
            let mut proof = false;
            let code = ShareCode::parse("a1b2").unwrap();
            let dial = dial_control(&mut a, &code, ids().0, ids().1, &mut proof);
            let answer = async {
                let r = accept(&mut b, "a1b3").await;
                drop(b);
                r
            };
            let (x, y) = tokio::join!(dial, answer);
            assert_eq!(y.err(), Some(SecureError::WrongKey));
            assert!(x.is_err());
            assert!(proof, "a failure after the proof counts as a guess");
        });
    }

    #[test]
    fn nothing_before_the_proof_depends_on_the_code_in_a_testable_way() {
        // Two dials with one code: no message repeats, and the code is in none of them.
        let first = |code: &'static str| {
            run(async move {
                let (mut a, mut b) = duplex(4096);
                let code = ShareCode::parse(code).unwrap();
                let mut proof = false;
                let dial = dial_control(&mut a, &code, ids().0, ids().1, &mut proof);
                let read = async {
                    let mut sent = vec![0; 25 + STEP1_PACKET_BYTES];
                    b.read_exact(&mut sent).await.unwrap();
                    drop(b);
                    sent
                };
                let (failed, sent) = tokio::join!(dial, read);
                assert!(failed.is_err() && !proof);
                sent
            })
        };
        let (x, y) = (first("a1b2"), first("a1b2"));
        assert_ne!(x[25..41], y[25..41]);
        assert_ne!(x[41..], y[41..]);
        for sent in [x, y] {
            assert!(!sent.windows(4).any(|w| w.eq_ignore_ascii_case(b"a1b2")));
        }
    }

    async fn file_pair(
        key_a: Key,
        key_b: Key,
    ) -> (
        Result<StatelessTransportState, SecureError>,
        Result<StatelessTransportState, SecureError>,
        DuplexStream,
        DuplexStream,
    ) {
        let (mut a, mut b) = duplex(1 << 20);
        let (me, peer) = ids();
        let dial = async {
            let r = timeout(SOON, dial_file(&mut a, Connection::File, &key_a, me, peer)).await;
            r.unwrap_or(Err(SecureError::Io))
        };
        let answer = async {
            let (kind, from) = read_preface(&mut b).await?;
            assert_eq!((kind, from), (Connection::File, me));
            accept_file(&mut b, Connection::File, &key_b, peer, from).await
        };
        let (x, y) = tokio::join!(dial, answer);
        (x, y, a, b)
    }

    #[test]
    fn a_file_connection_needs_the_key_of_the_session() {
        run(async {
            let (x, y, ..) = file_pair(Zeroizing::new([7; 32]), Zeroizing::new([8; 32])).await;
            assert!(x.is_err());
            assert_eq!(y.err(), Some(SecureError::WrongKey));
        });
    }

    #[test]
    fn changed_repeated_and_cut_frames_are_refused() {
        run(async {
            for attack in ["none", "flip", "repeat", "swap", "cut"] {
                let key = || Zeroizing::new([7; 32]);
                let (x, y, a, mut b) = file_pair(key(), key()).await;
                let (nx, ny) = (x.unwrap(), y.unwrap());
                // Let the sender write into a buffer, change it, and give it to the receiver.
                let (recorder, mut recorded) = duplex(1 << 20);
                let (_, mut tx) = channel(nx, tokio::io::empty(), recorder);
                tx.send(Kind::Request, &[1; 8], SOON).await.unwrap();
                tx.send(Kind::Request, &[2; 8], SOON).await.unwrap();
                drop(tx);
                let mut bytes = Vec::new();
                recorded.read_to_end(&mut bytes).await.unwrap();
                let (one, two) = bytes.split_at(bytes.len() / 2);
                let wire = match attack {
                    "flip" => {
                        let mut w = bytes.clone();
                        w[10] ^= 1;
                        w
                    }
                    "repeat" => [one, one].concat(),
                    "swap" => [two, one].concat(),
                    "cut" => bytes[..bytes.len() - 1].to_vec(),
                    _ => bytes.clone(),
                };
                let mut a = a;
                a.write_all(&wire).await.unwrap();
                drop(a);
                let (mut rx, _) = channel(ny, &mut b, tokio::io::sink());
                // The first error ends a connection, so nothing after it is read.
                let mut accepted = 0;
                while rx.receive(SOON).await.is_ok() {
                    accepted += 1;
                }
                let expected = match attack {
                    "none" => 2,
                    "repeat" | "cut" => 1,
                    _ => 0,
                };
                assert_eq!(accepted, expected, "{attack}");
            }
        });
    }

    #[test]
    fn a_message_over_its_limit_is_refused_while_it_arrives() {
        run(async {
            let key = || Zeroizing::new([7; 32]);
            let (x, y, a, b) = file_pair(key(), key()).await;
            let (_, mut tx) = channel(x.unwrap(), tokio::io::empty(), a);
            let (mut rx, _) = channel(y.unwrap(), b, tokio::io::sink());
            let body = vec![b'a'; Kind::Text.max_bytes() + 1];
            let send = tx.send(Kind::Text, &body, SOON);
            let (_, got) = tokio::join!(send, rx.receive(SOON));
            assert_eq!(got.err(), Some(SecureError::Protocol));
        });
    }
}
