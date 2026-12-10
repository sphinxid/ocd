//! The handshake that opens a link between the home (this server) and a machine's worker (2.4.5
//! `machine/link.ts`): Noise XX with the dialling side as initiator, each side proving its long-term Ed25519 key by
//! signing the Noise static key made for this connection together with the handshake hash so far.
//!
//! ```text
//!   1  worker -> home   e                                                                        32 bytes
//!   2  home -> worker   e, s, { home key || sign(home key, HOME || home static || h1) }         192 bytes
//!   3  worker -> home   s, { worker key || sign(worker key, MACHINE || worker static || h2)
//!                              || has secret || secret }                                         193 bytes
//!   then the home's first transport message, the machine's name in UTF-8, and frames from there on
//! ```

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use crate::frames::{self, Carrier, Inbox, Outbox, ReceiveCipher, SendCipher};
use crate::identity::{self, Identity};
use crate::noise::{self, Handshake, KeyPair};
use crate::wire::{self, Hello};

const PROLOGUE: &[u8] = b"opencode-link-v1";
const HOME: &[u8] = b"opencode-link-v1/home:";
const MACHINE: &[u8] = b"opencode-link-v1/machine:";
const KEY: usize = 32;
const SIGNATURE: usize = 64;
const TAG: usize = 16;
const NO_SECRET: [u8; KEY] = [0; KEY];
pub const FIRST: usize = KEY;
pub const SECOND: usize = KEY + KEY + TAG + (KEY + SIGNATURE) + TAG;
pub const THIRD: usize = KEY + TAG + (KEY + SIGNATURE + 1 + KEY) + TAG;
/// How long a handshake, and the hello after it, may take.
pub const DEADLINE: Duration = Duration::from_secs(10);
/// A file write or append carrying more than this yields the outbound lane to control, interactive and metadata
/// traffic (2.4.6 `BULK_WRITE_THRESHOLD`).
pub const BULK_WRITE_THRESHOLD: usize = 16 * 1024;

/// Whether a message to the worker goes ahead of queued bulk writes: everything but an `fs` write or append of more
/// than `BULK_WRITE_THRESHOLD` bytes (`prioritizeToWorker`).
pub fn prioritize_to_worker(message: &Value) -> bool {
    if message.get("type").and_then(Value::as_str) != Some("fs") {
        return true;
    }
    if !matches!(message.get("call").and_then(Value::as_str), Some("write" | "append")) {
        return true;
    }
    message.get("bytes").and_then(Value::as_str).is_none_or(|b| base64_len(b) <= BULK_WRITE_THRESHOLD)
}

/// The byte length of padded base64 text, without decoding it.
fn base64_len(text: &str) -> usize {
    let padding = text.bytes().rev().take_while(|b| *b == b'=').count().min(2);
    (text.len() / 4 * 3 + [0, 0, 1, 2][text.len() % 4]).saturating_sub(padding)
}

/// Queues a message for the worker in its lane: see `prioritize_to_worker`.
pub fn send_to_worker(outbox: &Outbox, message: &Value) {
    let bytes = message.to_string().into_bytes();
    if prioritize_to_worker(message) { outbox.send(bytes) } else { outbox.send_bulk(bytes) }
}

/// One failure for every refused handshake, saying nothing about which step refused it. `hello_refused` is set once
/// a `hello-refused` hint was handed to the carrier, so the endpoint closes gracefully and lets the hint reach it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, thiserror::Error)]
#[error("The link was refused.")]
pub struct Refused {
    pub hello_refused: bool,
}

/// Why the server refused a worker that proved its key (`Machine.Refusal`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    ProtocolMismatch { worker: i64, server: i64 },
    ProtocolError,
}

impl Refusal {
    pub fn to_json(&self) -> Value {
        match self {
            Refusal::ProtocolMismatch { worker, server } => json!({ "type": "protocol-mismatch", "worker": worker, "server": server }),
            Refusal::ProtocolError => json!({ "type": "protocol-error" }),
        }
    }

    /// `describeRefusal`.
    pub fn describe(&self) -> String {
        match self {
            Refusal::ProtocolMismatch { worker, server } => format!(
                "worker speaks protocol {worker}, this server needs {server}; {}",
                if worker < server { "update opencode-worker on that machine" } else { "update OpenCode on this server" }
            ),
            Refusal::ProtocolError => "worker sent a first message this server can't read; update opencode-worker on that machine".into(),
        }
    }
}

/// Only for tests: fixes the key pairs and shortens the rekey interval.
#[derive(Default, Clone)]
pub struct Fixed {
    pub static_key: Option<KeyPair>,
    pub ephemeral: Option<KeyPair>,
    pub rekey_interval: Option<u64>,
}

/// Turns a proven key into the machine it belongs to: a paired key is a reconnect, an unknown one needs a valid secret.
#[async_trait]
pub trait Authenticate: Send + Sync {
    async fn authenticate(&self, key: [u8; KEY], has_secret: bool, secret: [u8; KEY]) -> Result<String, Refused>;
    /// Records why the machine's worker was refused, until it next connects.
    fn refuse(&self, machine: &str, reason: Refusal);
}

/// `Machines.Name`'s rule, as the worker checks the welcome.
pub fn is_welcome_name(name: &str) -> bool {
    wire::is_name(name)
}

/// The welcome carries a valid machine name, whatever the id: other ids are folded to one.
pub fn to_welcome_name(machine: &str) -> String {
    if is_welcome_name(machine) {
        return machine.to_string();
    }
    let slug: String = machine.to_lowercase().chars().map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' { c } else { '-' }).collect();
    let candidate: String = if slug.starts_with(|c: char| c.is_ascii_lowercase()) { slug } else { format!("w-{slug}") };
    let candidate: String = candidate.chars().take(63).collect();
    if is_welcome_name(&candidate) { candidate } else { "workspace".into() }
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().flat_map(|p| p.iter().copied()).collect()
}

async fn receive(carrier: &dyn Carrier, length: usize) -> Result<Vec<u8>, Refused> {
    let message = carrier.receive().await.map_err(|_| Refused::default())?;
    if message.len() == length { Ok(message) } else { Err(Refused::default()) }
}

fn refused<E>(_: E) -> Refused {
    Refused::default()
}

/// The home's handshake: proves the home key, requires the peer's proof, authenticates it, sends the welcome.
pub async fn handshake(
    carrier: &dyn Carrier,
    identity: &Identity,
    authenticate: &dyn Authenticate,
    fixed: &Fixed,
) -> Result<(String, String, SendCipher, ReceiveCipher), Refused> {
    let local = fixed.static_key.clone().unwrap_or_else(noise::generate_keypair);
    let mut noise = Handshake::new(false, PROLOGUE, &local, fixed.ephemeral.as_ref());
    noise.read(&receive(carrier, FIRST).await?).map_err(refused)?;
    let h1 = noise.hash().ok_or_else(Refused::default)?;
    let signature = identity.sign(&concat(&[HOME, &local.public, &h1])).map_err(|e| {
        tracing::warn!("Link.serve refused the link: {e}");
        Refused::default()
    })?;
    let home = identity.public_key().map_err(refused)?;
    carrier.send(noise.write(&concat(&[&home, &signature])).map_err(refused)?).await;
    let h2 = noise.hash().ok_or_else(Refused::default)?;
    let payload = noise.read(&receive(carrier, THIRD).await?).map_err(refused)?;
    let key: [u8; KEY] = payload[..KEY].try_into().map_err(refused)?;
    let remote = noise.remote_static().ok_or_else(Refused::default)?;
    if !identity::verify(&key, &concat(&[MACHINE, &remote, &h2]), &payload[KEY..KEY + SIGNATURE]) {
        return Err(Refused::default());
    }
    let flag = payload[KEY + SIGNATURE];
    let secret: [u8; KEY] = payload[KEY + SIGNATURE + 1..].try_into().map_err(refused)?;
    if flag > 1 || (flag == 0 && secret != NO_SECRET) {
        return Err(Refused::default());
    }
    let machine = authenticate.authenticate(key, flag == 1, secret).await?;
    let (mut send, receive) = frames::rekeying(noise.split().map_err(refused)?, fixed.rekey_interval.unwrap_or(frames::REKEY_INTERVAL));
    carrier.send(send.encrypt(to_welcome_name(&machine).as_bytes()).map_err(refused)?).await;
    // The key the handshake proved goes with the connection, so the home can refuse it once the machine wears another.
    Ok((machine, URL_SAFE_NO_PAD.encode(key), send, receive))
}

/// A worker's first message: its hello, or why the home cannot serve it.
pub fn parse_hello(bytes: &[u8]) -> Result<Hello, Refusal> {
    let Ok(text) = std::str::from_utf8(bytes) else { return Err(Refusal::ProtocolError) };
    let Ok(message) = serde_json::from_str::<Value>(text) else { return Err(Refusal::ProtocolError) };
    let protocol = match (message.get("type").and_then(Value::as_str), message.get("protocol").and_then(Value::as_f64)) {
        (Some("hello"), Some(protocol)) => protocol,
        _ => return Err(Refusal::ProtocolError),
    };
    if protocol != wire::PROTOCOL as f64 {
        return Err(Refusal::ProtocolMismatch { worker: protocol as i64, server: wire::PROTOCOL });
    }
    Hello::decode(&message).ok_or(Refusal::ProtocolError)
}

/// A link past its hello, for the machine the handshake proved.
pub struct Served {
    pub machine: String,
    /// The worker key the handshake proved, base64url.
    pub key: Option<String>,
    pub hello: Hello,
    pub outbox: Outbox,
    pub inbox: Inbox,
    pub describe: Option<Value>,
}

/// The home's side of a connection to a worker: the handshake, then a valid hello, all inside `DEADLINE`. A paired
/// worker whose hello has another protocol is sent a best-effort `hello-refused` hint first.
pub async fn serve(
    carrier: Arc<dyn Carrier>,
    identity: &Identity,
    authenticate: &dyn Authenticate,
    fixed: &Fixed,
) -> Result<Served, Refused> {
    let accepted = tokio::time::timeout(DEADLINE, async {
        let (machine, key, send, mut receive) = handshake(carrier.as_ref(), identity, authenticate, fixed).await?;
        let first = frames::read(carrier.as_ref(), &mut receive).await.map_err(refused)?;
        Ok::<_, Refused>((machine, key, send, receive, first))
    })
    .await
    .map_err(refused)??;
    let (machine, key, mut send, receive, first) = accepted;
    let hello = match parse_hello(&first) {
        Ok(hello) => hello,
        Err(reason) => {
            tracing::warn!("Refused machine {machine}: {}", reason.describe());
            authenticate.refuse(&machine, reason.clone());
            let mut hinted = false;
            if let Refusal::ProtocolMismatch { worker, server } = reason {
                let hint = wire::to_worker::hello_refused(worker, server).to_string();
                hinted = tokio::time::timeout(DEADLINE, frames::write(carrier.as_ref(), &mut send, hint.as_bytes()))
                    .await
                    .is_ok_and(|r| r.is_ok());
            }
            return Err(Refused { hello_refused: hinted });
        }
    };
    let describe = carrier.describe();
    let opened = frames::open(carrier, send, receive);
    Ok(Served { machine, key: Some(key), hello, outbox: opened.outbox, inbox: opened.inbox, describe })
}

/// What the dialling side holds once the home welcomed it.
pub struct Dialed {
    pub machine: String,
    pub send: SendCipher,
    pub receive: ReceiveCipher,
}

/// The side that opens the connection: requires the home to prove `home` first, and only then proves its own key and
/// sends the join secret. The stand-in worker in tests, and the reference the pinned transcript checks.
pub async fn dial(
    carrier: &dyn Carrier,
    home: &[u8; KEY],
    key: &identity::Key,
    secret: Option<&[u8; KEY]>,
    fixed: &Fixed,
) -> Result<Dialed, Refused> {
    let local = fixed.static_key.clone().unwrap_or_else(noise::generate_keypair);
    let mut noise = Handshake::new(true, PROLOGUE, &local, fixed.ephemeral.as_ref());
    carrier.send(noise.write(&[]).map_err(refused)?).await;
    let h1 = noise.hash().ok_or_else(Refused::default)?;
    let payload = noise.read(&receive(carrier, SECOND).await?).map_err(refused)?;
    let remote = noise.remote_static().ok_or_else(Refused::default)?;
    if payload[..KEY] != home[..] || !identity::verify(home, &concat(&[HOME, &remote, &h1]), &payload[KEY..]) {
        return Err(Refused::default());
    }
    let h2 = noise.hash().ok_or_else(Refused::default)?;
    let signature = key.sign(&concat(&[MACHINE, &local.public, &h2]));
    let flag = [u8::from(secret.is_some())];
    let secret = secret.copied().unwrap_or(NO_SECRET);
    carrier.send(noise.write(&concat(&[&key.public, &signature, &flag, &secret])).map_err(refused)?).await;
    let (send, mut receive) = frames::rekeying(noise.split().map_err(refused)?, fixed.rekey_interval.unwrap_or(frames::REKEY_INTERVAL));
    let welcome = receive.decrypt(&carrier.receive().await.map_err(refused)?).map_err(refused)?;
    let welcome = String::from_utf8(welcome).map_err(refused)?;
    if !is_welcome_name(&welcome) {
        return Err(Refused::default());
    }
    Ok(Dialed { machine: welcome, send, receive })
}
