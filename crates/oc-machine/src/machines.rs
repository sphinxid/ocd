//! The machines this server works on (2.4.5 `machine/machines.ts`): known names in the `machine` table, a paired
//! worker's key beside its name, printed join strings in KV (only the secret's hash), and one live [`Machine`] per
//! name for the life of the process. Peer links between two machines (copy/move, forwards) need iroh and are not
//! ported.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use oc_storage::Database;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::driver::{Connection, Machine, MachineError, Offline, Status, UpdateError, UpdateResult};
use crate::identity::{Identity, InvalidKey};
use crate::join::{self, InviteReach, Join};
use crate::link::{Authenticate, Refusal, Refused};
use crate::wire;

/// How long a printed join string stays good, in milliseconds.
pub const INVITE_TTL: i64 = 5 * 60 * 1000;
const INVITE_PREFIX: &str = "machine.invite:";
const SECRET_BYTES: usize = 32;
const KEY_BYTES: usize = 32;

fn invite_key(id: &str) -> String {
    format!("{INVITE_PREFIX}{id}")
}

fn digest(secret: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(secret))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{} is not a machine name. Use lowercase letters, digits and hyphens, starting with a letter, 2 to 63 characters, and not \"local\".", quote(.0))]
    InvalidName(String),
    #[error("{} is already a machine.", quote(.0))]
    AlreadyExists(String),
    #[error("{} is already paired. Use replace to pair it again.", quote(.0))]
    AlreadyPaired(String),
    #[error("Join string is {0} characters, exceeding the {max}-character limit.", max = join::MAX_LENGTH)]
    JoinTooLong(usize),
    #[error("That join string is not valid.")]
    InvalidJoin,
    #[error("No machine has that key.")]
    UnknownKey,
    /// `Machines.NotFound`.
    #[error("No machine named {}.", quote(.0))]
    NotFound(String),
    #[error("{0}")]
    InvalidKey(String),
    #[error("{0}")]
    Machine(MachineError),
}

impl From<InvalidKey> for Error {
    fn from(e: InvalidKey) -> Self {
        Error::InvalidKey(e.to_string())
    }
}

struct Inner {
    instances: BTreeMap<String, Arc<Machine>>,
    keys: HashMap<String, String>,
}

pub struct Machines {
    db: Database,
    identity: Arc<Identity>,
    inner: Mutex<Inner>,
    /// Serializes adding, removing, inviting and pairing, so each is one step against the database and memory.
    lock: tokio::sync::Mutex<()>,
}

impl Machines {
    /// Known names are read once per process.
    pub fn new(db: Database, identity: Arc<Identity>) -> anyhow::Result<Arc<Machines>> {
        let rows: Vec<(String, Option<String>)> =
            db.with(|c| c.prepare("SELECT id, key FROM machine")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())?;
        let instances = rows.iter().map(|(id, _)| (id.clone(), Machine::new(id.clone()))).collect();
        let keys = rows.into_iter().filter_map(|(id, key)| key.map(|k| (id, k))).collect();
        Ok(Arc::new(Machines { db, identity, inner: Mutex::new(Inner { instances, keys }), lock: tokio::sync::Mutex::new(()) }))
    }

    pub fn identity(&self) -> &Arc<Identity> {
        &self.identity
    }

    /// Makes the machine known for good, returning its id.
    pub async fn add(&self, name: &str) -> Result<String, Error> {
        if !wire::is_name(name) {
            return Err(Error::InvalidName(name.into()));
        }
        let _guard = self.lock.lock().await;
        if self.inner.lock().instances.contains_key(name) {
            return Err(Error::AlreadyExists(name.into()));
        }
        let inserted = self
            .db
            .with(|c| c.execute("INSERT INTO machine (id, time_created) VALUES (?, ?) ON CONFLICT DO NOTHING", rusqlite_params(name, now_ms())))
            .map_err(|e| Error::InvalidKey(e.to_string()))?;
        // A row another process wrote is still a known machine, so it is taken into memory either way.
        self.inner.lock().instances.insert(name.into(), Machine::new(name));
        if inserted == 0 {
            return Err(Error::AlreadyExists(name.into()));
        }
        Ok(name.into())
    }

    /// Forgets the machine and ends it, failing what waits on it. False when there was no such machine.
    pub async fn remove(&self, id: &str) -> bool {
        let _guard = self.lock.lock().await;
        let Some(machine) = self.inner.lock().instances.get(id).cloned() else { return false };
        let _ = self.db.with(|c| c.execute("DELETE FROM machine WHERE id = ?", [id]));
        {
            let mut inner = self.inner.lock();
            inner.keys.remove(id);
            inner.instances.remove(id);
        }
        machine.close(MachineError::NotFound { machine: id.into() });
        let _ = self.db.kv_remove(&invite_key(id));
        true
    }

    fn status(&self, id: &str, machine: &Machine) -> Value {
        match machine.status() {
            Status::Connected { hello, connection } => {
                let mut online = json!({ "type": "online", "os": hello.os, "arch": hello.arch });
                if let Some(version) = hello.version {
                    online["version"] = json!(version);
                }
                if let Some(connection) = connection {
                    online["connection"] = connection;
                }
                online
            }
            Status::Offline(Offline::Refused(reason)) => json!({ "type": "incompatible", "reason": reason.to_json() }),
            Status::Offline(Offline::Disconnected) => {
                if self.inner.lock().keys.contains_key(id) {
                    json!({ "type": "offline" })
                } else {
                    json!({ "type": "unpaired" })
                }
            }
        }
    }

    /// Every machine with its status, by name.
    pub fn list(&self) -> Vec<Value> {
        // Names are lowercase ASCII letters, digits and hyphens, where `localeCompare` is byte order.
        let machines: Vec<(String, Arc<Machine>)> = self.inner.lock().instances.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        machines.iter().map(|(id, machine)| json!({ "id": id, "status": self.status(id, machine) })).collect()
    }

    /// The machine, connected or not.
    pub fn get(&self, id: &str) -> Option<Arc<Machine>> {
        self.inner.lock().instances.get(id).cloned()
    }

    pub fn names(&self) -> Vec<String> {
        self.inner.lock().instances.keys().cloned().collect()
    }

    pub fn case_insensitive(&self, id: &str) -> Option<bool> {
        self.get(id)?.case_insensitive()
    }

    /// Serves one worker's connection as the machine `id` until it is lost or replaced. `id` is the one the link's
    /// handshake proved, and a connection that proved a key the machine no longer wears is refused.
    pub async fn connect(&self, id: &str, connection: Connection) -> Result<(), Error> {
        let machine = self.get(id).ok_or_else(|| Error::NotFound(id.into()))?;
        // A key replaced since the handshake proves a worker that is no longer this machine, even one that got past the
        // handshake before the replacement.
        if let Some(key) = &connection.key
            && self.inner.lock().keys.get(id) != Some(key)
        {
            return Err(Error::UnknownKey);
        }
        machine.connect(connection).await;
        Ok(())
    }

    /// Succeeds while the machine's worker is connected, otherwise says why it is not.
    pub fn ready(&self, id: &str) -> Result<Arc<Machine>, Error> {
        let machine = self.get(id).ok_or_else(|| Error::NotFound(id.into()))?;
        machine.connected().map_err(Error::Machine)?;
        Ok(machine)
    }

    /// Prints one join string for this machine, good once and for five minutes. A second invite replaces the first.
    pub async fn invite(&self, id: &str, reach: &[InviteReach], replace: bool) -> Result<String, Error> {
        let home = self.identity.public_key()?;
        let mut secret = [0u8; SECRET_BYTES];
        rand::Rng::fill(&mut rand::rng(), &mut secret[..]);
        let expires = now_ms() + INVITE_TTL;
        let text = join::encode(&Join { home, secret, expires, reach: reach.to_vec() });
        let _guard = self.lock.lock().await;
        {
            let inner = self.inner.lock();
            if !inner.instances.contains_key(id) {
                return Err(Error::NotFound(id.into()));
            }
            if inner.keys.contains_key(id) && !replace {
                return Err(Error::AlreadyPaired(id.into()));
            }
        }
        if text.len() > join::MAX_LENGTH {
            return Err(Error::JoinTooLong(text.len()));
        }
        self.db
            .kv_set(&invite_key(id), &json!({ "hash": digest(&secret), "expires": expires, "replace": replace }))
            .map_err(|e| Error::InvalidKey(e.to_string()))?;
        Ok(text)
    }

    /// The machine whose pending join string has this hash; expired entries are forgotten on the way.
    fn find_invitation(&self, hash: &str) -> Option<String> {
        let now = now_ms();
        let mut after: Option<String> = None;
        loop {
            let (entries, next) = self.db.kv_scan(INVITE_PREFIX, after.as_deref(), Some(1000)).ok()?;
            for (key, value) in entries {
                let Some((stored, expires, _)) = invitation(&value) else { continue };
                let id = key[INVITE_PREFIX.len()..].to_string();
                if expires <= now as f64 {
                    let _ = self.db.kv_remove(&key);
                    continue;
                }
                if stored == hash {
                    return Some(id);
                }
            }
            after = Some(next?);
        }
    }

    /// Pairs the machine holding the secret's join string with `key`. The secret is spent either way.
    pub async fn join(&self, secret: &[u8], key: &[u8]) -> Result<String, Error> {
        if key.len() != KEY_BYTES {
            return Err(Error::InvalidJoin);
        }
        let _guard = self.lock.lock().await;
        let hash = digest(secret);
        let id = self.find_invitation(&hash).ok_or(Error::InvalidJoin)?;
        let stored = self.db.kv_get(&invite_key(&id)).ok().flatten().and_then(|v| invitation(&v)).ok_or(Error::InvalidJoin)?;
        if stored.0 != hash {
            return Err(Error::InvalidJoin);
        }
        // Spent on the try, not on success: one join string pairs one worker.
        let _ = self.db.kv_remove(&invite_key(&id));
        if now_ms() as f64 >= stored.1 {
            return Err(Error::InvalidJoin);
        }
        let encoded = URL_SAFE_NO_PAD.encode(key);
        {
            let inner = self.inner.lock();
            if !inner.instances.contains_key(&id) {
                return Err(Error::InvalidJoin);
            }
            if inner.keys.contains_key(&id) && !stored.2 {
                return Err(Error::InvalidJoin);
            }
            if inner.keys.iter().any(|(other, k)| *k == encoded && *other != id) {
                return Err(Error::InvalidJoin);
            }
        }
        // Two names writing one key at the same instant are refused by the unique index, as any other join is.
        let written = self.db.with(|c| c.execute("UPDATE machine SET key = ? WHERE id = ?", [encoded.as_str(), id.as_str()])).unwrap_or(0);
        if written == 0 {
            return Err(Error::InvalidJoin);
        }
        let (previous, machine) = {
            let mut inner = self.inner.lock();
            (inner.keys.insert(id.clone(), encoded.clone()), inner.instances.get(&id).cloned())
        };
        // A replaced key is another worker: the one the old key proved is disconnected, and nothing it held survives
        // into the machine the new key pairs. An unchanged key is the same worker re-pairing itself, left alone.
        if let (Some(previous), Some(machine)) = (previous, machine)
            && previous != encoded
        {
            machine.disconnect(MachineError::Unknown { machine: id.clone() });
        }
        Ok(id)
    }

    /// The machine a paired worker's key belongs to.
    pub fn identify(&self, key: &[u8]) -> Result<String, Error> {
        let encoded = URL_SAFE_NO_PAD.encode(key);
        self.inner.lock().keys.iter().find(|(_, k)| **k == encoded).map(|(id, _)| id.clone()).ok_or(Error::UnknownKey)
    }

    /// Asks the machine's worker to update itself, and returns its first answer.
    pub async fn update(&self, id: &str, version: Option<&str>, mode: Option<&str>) -> Result<UpdateResult, UpdateOutcome> {
        let machine = self.get(id).ok_or_else(|| UpdateOutcome::NotFound(id.into()))?;
        machine.update(version, mode).await.map_err(UpdateOutcome::Update)
    }
}

/// `Machines.update`'s failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    NotFound(String),
    Update(UpdateError),
}

fn invitation(value: &Value) -> Option<(String, f64, bool)> {
    let expires = value.get("expires")?.as_f64().filter(|f| f.is_finite())?;
    Some((value.get("hash")?.as_str()?.to_string(), expires, value.get("replace")?.as_bool()?))
}

fn rusqlite_params(name: &str, now: i64) -> (String, i64) {
    (name.to_string(), now)
}

#[async_trait]
impl Authenticate for Machines {
    // A key the home already knows is a reconnect whatever else the message carries; an unknown key needs a secret.
    async fn authenticate(&self, key: [u8; 32], has_secret: bool, secret: [u8; 32]) -> Result<String, Refused> {
        if let Ok(id) = self.identify(&key) {
            return Ok(id);
        }
        if !has_secret {
            return Err(Refused::default());
        }
        self.join(&secret, &key).await.map_err(|_| Refused::default())
    }

    fn refuse(&self, machine: &str, reason: Refusal) {
        if let Some(m) = self.get(machine) {
            m.refuse(reason);
        }
    }
}
