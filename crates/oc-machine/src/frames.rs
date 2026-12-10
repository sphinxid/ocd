//! What the link carries once its handshake is done (2.4.5 `machine/frames.ts`). Each carrier message is one Noise
//! transport message whose plaintext is one frame: a tag byte, then a piece of one UTF-8 JSON message.
//!
//! ```text
//!   0x00  final   the last or only piece of a message, of any length, empty included
//!   0x01  more    a piece the next frame continues, always exactly PIECE (65,518) bytes
//! ```
//!
//! Every failure to decrypt, reassemble, decode or validate ends the link: nothing is skipped and nothing answered.

use std::collections::VecDeque;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::noise::{CipherState, Failure, Transport};

const FINAL: u8 = 0;
const MORE: u8 = 1;
/// Noise's authentication tag, which every frame ends with, so nothing shorter is ever a frame.
pub const MIN_FRAME: usize = 16;
/// Noise's largest message, so nothing longer is ever a frame.
pub const MAX_FRAME: usize = 65_535;
/// Noise's largest message, less its 16-byte tag and the frame's tag byte.
pub const PIECE: usize = MAX_FRAME - MIN_FRAME - 1;
/// The largest message either side sends or accepts, in bytes of JSON.
pub const MAX_MESSAGE: usize = 160 * 1024 * 1024;
/// Each direction rekeys after this many transport messages.
pub const REKEY_INTERVAL: u64 = 1 << 20;

/// The carrier ended: the connection under it closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the carrier closed")]
pub struct Closed;

/// Carries one binary message at a time, in order: a WebSocket. `send` returns once the socket has taken the message.
#[async_trait]
pub trait Carrier: Send + Sync {
    async fn send(&self, message: Vec<u8>);
    /// The next message, failing once the carrier has ended.
    async fn receive(&self) -> Result<Vec<u8>, Closed>;
    /// How the machine is connected, for the machine list: `{"type":"websocket"}`.
    fn describe(&self) -> Option<serde_json::Value> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("bad frame")]
    BadFrame,
    #[error("message too long")]
    TooLong,
    #[error("cipher: {0}")]
    Cipher(Failure),
    #[error("closed")]
    Closed,
}

/// One direction's cipher, rekeying itself after every `interval`th message it carries, the welcome included.
pub struct SendCipher {
    state: CipherState,
    sent: u64,
    interval: u64,
}

pub struct ReceiveCipher {
    state: CipherState,
    received: u64,
    interval: u64,
}

impl SendCipher {
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, Failure> {
        let ciphertext = self.state.encrypt(plaintext)?;
        self.sent += 1;
        if self.sent.is_multiple_of(self.interval) {
            self.state.rekey();
        }
        Ok(ciphertext)
    }
}

impl ReceiveCipher {
    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, Failure> {
        let plaintext = self.state.decrypt(ciphertext)?;
        self.received += 1;
        if self.received.is_multiple_of(self.interval) {
            self.state.rekey();
        }
        Ok(plaintext)
    }
}

/// Both directions of a split transport, counting from its nonces.
pub fn rekeying(transport: Transport, interval: u64) -> (SendCipher, ReceiveCipher) {
    let sent = transport.send.nonce() % interval;
    let received = transport.receive.nonce() % interval;
    (SendCipher { state: transport.send, sent, interval }, ReceiveCipher { state: transport.receive, received, interval })
}

/// Whether a frame's plaintext is a piece the next frame continues.
pub fn continues(frame: &[u8]) -> bool {
    frame.first() == Some(&MORE)
}

/// The next message's bytes, reassembled from its frames.
pub async fn read(carrier: &dyn Carrier, cipher: &mut ReceiveCipher) -> Result<Vec<u8>, FrameError> {
    let mut message = Vec::new();
    loop {
        let sealed = carrier.receive().await.map_err(|_| FrameError::Closed)?;
        let frame = cipher.decrypt(&sealed).map_err(FrameError::Cipher)?;
        let tag = *frame.first().ok_or(FrameError::BadFrame)?;
        // A full `more` bounds the pieces held for one message by MAX_MESSAGE / PIECE.
        if tag != FINAL && (tag != MORE || frame.len() != PIECE + 1) {
            return Err(FrameError::BadFrame);
        }
        if message.len() + frame.len() - 1 > MAX_MESSAGE {
            return Err(FrameError::TooLong);
        }
        message.extend_from_slice(&frame[1..]);
        if tag == FINAL {
            return Ok(message);
        }
    }
}

/// Sends one message as frames, in order, refusing one over `MAX_MESSAGE` before anything is sent.
pub async fn write(carrier: &dyn Carrier, cipher: &mut SendCipher, message: &[u8]) -> Result<(), FrameError> {
    if message.len() > MAX_MESSAGE {
        return Err(FrameError::TooLong);
    }
    let count = message.len().div_ceil(PIECE).max(1);
    for index in 0..count {
        let offset = index * PIECE;
        let end = (offset + PIECE).min(message.len());
        let mut frame = Vec::with_capacity(end - offset + 1);
        frame.push(if offset + PIECE >= message.len() { FINAL } else { MORE });
        frame.extend_from_slice(&message[offset..end]);
        carrier.send(cipher.encrypt(&frame).map_err(FrameError::Cipher)?).await;
    }
    Ok(())
}

/// A link past its handshake: one writer task encrypts and writes what `send` queues; `next` reads as it is pulled.
/// The link ends on a bad frame, a closed carrier, a message too long, or `end`.
pub struct Opened {
    pub outbox: Outbox,
    pub inbox: Inbox,
}

/// Queues a message for the link's writer. A message queued after the link ended is dropped. Two lanes (2.4.6
/// `OpenOptions.prioritize`): `send` goes ahead of everything `send_bulk` queued, and each lane keeps its own order.
/// Pieces of two messages never interleave: a message is written whole before the next one is taken.
#[derive(Clone)]
pub struct Outbox {
    sink: Sink,
    ended: CancellationToken,
}

#[derive(Clone)]
enum Sink {
    Lanes(Arc<Lanes>),
    Channel(mpsc::UnboundedSender<Vec<u8>>),
}

#[derive(Default)]
struct Lanes {
    queues: Mutex<Queues>,
    wake: Notify,
}

#[derive(Default)]
struct Queues {
    prioritized: VecDeque<Vec<u8>>,
    normal: VecDeque<Vec<u8>>,
}

impl Lanes {
    fn take(&self) -> Option<Vec<u8>> {
        let mut queues = self.queues.lock();
        queues.prioritized.pop_front().or_else(|| queues.normal.pop_front())
    }

    fn clear(&self) {
        let mut queues = self.queues.lock();
        queues.prioritized.clear();
        queues.normal.clear();
    }
}

impl Outbox {
    /// Queues `message` in the prioritized lane: control and small messages.
    pub fn send(&self, message: Vec<u8>) {
        self.queue(message, true);
    }

    /// Queues `message` behind every prioritized one: a large file write.
    pub fn send_bulk(&self, message: Vec<u8>) {
        self.queue(message, false);
    }

    fn queue(&self, message: Vec<u8>, prioritized: bool) {
        if self.ended.is_cancelled() {
            return;
        }
        match &self.sink {
            Sink::Lanes(lanes) => {
                {
                    let mut queues = lanes.queues.lock();
                    if prioritized { queues.prioritized.push_back(message) } else { queues.normal.push_back(message) }
                }
                lanes.wake.notify_one();
            }
            Sink::Channel(sender) => {
                let _ = sender.send(message);
            }
        }
    }

    pub fn ended(&self) -> CancellationToken {
        self.ended.clone()
    }

    /// An outbox whose messages land in `sender`, for driving a machine in tests without a link.
    pub fn channel(sender: mpsc::UnboundedSender<Vec<u8>>, ended: CancellationToken) -> Self {
        Self { sink: Sink::Channel(sender), ended }
    }
}

pub struct Inbox {
    carrier: Arc<dyn Carrier>,
    cipher: ReceiveCipher,
    ended: CancellationToken,
}

impl Inbox {
    /// The next message's bytes, or `None` once the link ended.
    pub async fn next(&mut self) -> Option<Vec<u8>> {
        if self.ended.is_cancelled() {
            return None;
        }
        let result = tokio::select! {
            biased;
            _ = self.ended.cancelled() => return None,
            result = read(self.carrier.as_ref(), &mut self.cipher) => result,
        };
        match result {
            Ok(message) => Some(message),
            Err(error) => {
                // A closed carrier is how a link ends; anything else is a broken frame worth a line (#68810).
                if error != FrameError::Closed {
                    tracing::warn!("Link frame read failed: {error:?}");
                }
                self.ended.cancel();
                None
            }
        }
    }

    pub fn end(&self) {
        self.ended.cancel();
    }
}

pub fn open(carrier: Arc<dyn Carrier>, send: SendCipher, receive: ReceiveCipher) -> Opened {
    let lanes = Arc::new(Lanes::default());
    let ended = CancellationToken::new();
    let writer_carrier = carrier.clone();
    let writer_ended = ended.clone();
    let writer_lanes = lanes.clone();
    tokio::spawn(async move {
        let mut cipher = send;
        'writing: loop {
            let message = loop {
                if writer_ended.is_cancelled() {
                    break 'writing;
                }
                if let Some(message) = writer_lanes.take() {
                    break message;
                }
                tokio::select! {
                    _ = writer_ended.cancelled() => break 'writing,
                    _ = writer_lanes.wake.notified() => {}
                }
            };
            if write(writer_carrier.as_ref(), &mut cipher, &message).await.is_err() {
                break;
            }
        }
        writer_ended.cancel();
        // What was still queued is dropped with the link.
        writer_lanes.clear();
    });
    Opened { outbox: Outbox { sink: Sink::Lanes(lanes), ended: ended.clone() }, inbox: Inbox { carrier, cipher: receive, ended } }
}
