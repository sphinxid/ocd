//! `PushList` (2.4.3 `core/src/push/list.ts`): the registered phones, the shared session bells and the server-wide
//! pause, in the `kv` table (`push:device:<id>`, `push:session:<sessionID>`, `push:settings`). Every change publishes
//! the global ephemeral `experimental.push.updated`.

use std::sync::Arc;

use indexmap::IndexMap;
use oc_storage::Database;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::bus::Bus;

pub const UPDATED: &str = "experimental.push.updated";

const DEVICE_PREFIX: &str = "push:device:";
const SESSION_PREFIX: &str = "push:session:";
const SETTINGS_KEY: &str = "push:settings";

fn device_key(id: &str) -> String {
    format!("{DEVICE_PREFIX}{id}")
}

fn session_key(session_id: &str) -> String {
    format!("{SESSION_PREFIX}{session_id}")
}

/// Milliseconds since the Unix epoch.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| oc_schema::id::now_ms())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    All,
    Attention,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Android,
    Ios,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bell {
    pub level: Level,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSettings {
    pub default: Level,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Register {
    #[serde(rename = "callbackURL")]
    pub callback_url: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: u64,
    #[serde(rename = "publicKey")]
    pub public_key: String,
    pub platform: Platform,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<DeviceSettings>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<DeviceSettings>,
}

/// A phone as the `kv` table keeps it, with its callback URL and keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    pub id: String,
    pub name: String,
    pub platform: Platform,
    #[serde(rename = "callbackURL")]
    pub callback_url: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: u64,
    #[serde(rename = "phoneKey")]
    pub phone_key: String,
    #[serde(rename = "serverKey")]
    pub server_key: String,
    pub secret: String,
    pub settings: DeviceSettings,
    pub sessions: IndexMap<String, Bell>,
    pub paused: bool,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    #[serde(rename = "updatedAt")]
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTime {
    pub created: u64,
    pub updated: u64,
}

/// A phone as the API lists it: never its callback URL or keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub platform: Platform,
    #[serde(rename = "expiresAt")]
    pub expires_at: u64,
    pub settings: DeviceSettings,
    pub paused: bool,
    pub sessions: IndexMap<String, Bell>,
    pub time: DeviceTime,
}

impl From<&Stored> for Device {
    fn from(stored: &Stored) -> Device {
        Device {
            id: stored.id.clone(),
            name: stored.name.clone(),
            platform: stored.platform,
            expires_at: stored.expires_at,
            settings: stored.settings.clone(),
            paused: stored.paused,
            sessions: stored.sessions.clone(),
            time: DeviceTime { created: stored.created_at, updated: stored.updated_at },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub settings: Settings,
    pub devices: Vec<Device>,
    pub sessions: IndexMap<String, Bell>,
}

/// Who a notification may go to: the pause, the live phones and the shared bells.
#[derive(Debug, Clone)]
pub struct Targets {
    pub settings: Settings,
    pub devices: Vec<Stored>,
    pub sessions: IndexMap<String, Bell>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ListError {
    /// `PushList.InvalidError`: the reason is the message.
    #[error("{0}")]
    Invalid(String),
    /// `PushList.NotFoundError`.
    #[error("No phone registered with ID {0}.")]
    NotFound(String),
}

fn invalid(reason: &str) -> ListError {
    ListError::Invalid(reason.to_string())
}

/// `Push.DeviceID`: a lowercase canonical UUID.
pub fn valid_device_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
        })
}

/// A callback URL a phone may register: any https URL without a username or password, so a phone app may run its
/// own relay (2.4.5, #68153).
pub fn valid_url(callback_url: &str) -> bool {
    let Ok(url) = url::Url::parse(callback_url) else { return false };
    url.scheme() == "https" && url.username().is_empty() && url.password().is_none_or(str::is_empty)
}

fn decode_stored(value: Option<Value>) -> Option<Stored> {
    let stored: Stored = serde_json::from_value(value?).ok()?;
    valid_device_id(&stored.id).then_some(stored)
}

fn decode<T: serde::de::DeserializeOwned>(value: Option<Value>) -> Option<T> {
    serde_json::from_value(value?).ok()
}

fn live_bells(bells: &IndexMap<String, Bell>, now: u64) -> IndexMap<String, Bell> {
    bells.iter().filter(|(_, bell)| bell.until.is_none_or(|until| until > now)).map(|(k, v)| (k.clone(), v.clone())).collect()
}

pub struct PushList {
    db: Database,
    bus: Bus,
    lock: Mutex<()>,
    clock: Clock,
}

impl PushList {
    pub fn new(db: Database, bus: Bus, clock: Clock) -> PushList {
        PushList { db, bus, lock: Mutex::new(()), clock }
    }

    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    fn changed(&self) {
        self.bus.publish(UPDATED, json!({}), None);
    }

    fn set(&self, key: &str, value: &impl Serialize) -> anyhow::Result<()> {
        self.db.kv_set(key, &serde_json::to_value(value)?)
    }

    fn scan(&self, prefix: &str) -> anyhow::Result<Vec<(String, Value)>> {
        let mut entries = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let (page, next) = self.db.kv_scan(prefix, after.as_deref(), Some(1000))?;
            entries.extend(page);
            match next {
                Some(next) => after = Some(next),
                None => return Ok(entries),
            }
        }
    }

    fn read_device(&self, id: &str) -> anyhow::Result<Option<Stored>> {
        Ok(decode_stored(self.db.kv_get(&device_key(id))?))
    }

    /// The live phones: entries that do not decode or have expired are removed, and so are expired bells.
    fn read_devices(&self, now: u64) -> anyhow::Result<Vec<Stored>> {
        let mut devices = Vec::new();
        for (key, value) in self.scan(DEVICE_PREFIX)? {
            let Some(stored) = decode_stored(Some(value)).filter(|stored| stored.expires_at > now) else {
                self.db.kv_remove(&key)?;
                continue;
            };
            let sessions = live_bells(&stored.sessions, now);
            if sessions.len() == stored.sessions.len() {
                devices.push(stored);
                continue;
            }
            let cleaned = Stored { sessions, ..stored };
            self.set(&key, &cleaned)?;
            devices.push(cleaned);
        }
        Ok(devices)
    }

    fn read_settings(&self, now: u64) -> anyhow::Result<Settings> {
        let Some(settings) = decode::<Settings>(self.db.kv_get(SETTINGS_KEY)?) else { return Ok(Settings { paused: false, until: None }) };
        if settings.until.is_none_or(|until| until > now) {
            return Ok(settings);
        }
        self.db.kv_remove(SETTINGS_KEY)?;
        Ok(Settings { paused: false, until: None })
    }

    fn read_session_bells(&self, now: u64) -> anyhow::Result<IndexMap<String, Bell>> {
        let mut bells = IndexMap::new();
        for (key, value) in self.scan(SESSION_PREFIX)? {
            match decode::<Bell>(Some(value)).filter(|bell| bell.until.is_none_or(|until| until > now)) {
                Some(bell) => {
                    bells.insert(key[SESSION_PREFIX.len()..].to_string(), bell);
                }
                None => self.db.kv_remove(&key)?,
            }
        }
        Ok(bells)
    }

    /// Registers or renews a phone and answers with the server's public key for it. The same phone key keeps the
    /// server key; a new one gets a new agreement. The phone's pause and bells stay, and so does its level unless
    /// given.
    pub fn register(&self, id: &str, input: &Register) -> anyhow::Result<Result<String, ListError>> {
        let _guard = self.lock.lock();
        let now = self.now();
        if !valid_url(&input.callback_url) {
            return Ok(Err(invalid("callbackURL must be an https URL with no username or password")));
        }
        if input.expires_at <= now {
            return Ok(Err(invalid("expiresAt must be in the future")));
        }
        let existing = self.read_device(id)?.filter(|stored| stored.expires_at > now);
        let settings = input
            .settings
            .clone()
            .or_else(|| existing.as_ref().map(|stored| stored.settings.clone()))
            .unwrap_or(DeviceSettings { default: Level::All });
        if let Some(existing) = existing.as_ref().filter(|stored| stored.phone_key == input.public_key) {
            let renewed = Stored {
                name: input.name.clone(),
                platform: input.platform,
                callback_url: input.callback_url.clone(),
                expires_at: input.expires_at,
                settings,
                updated_at: now,
                ..existing.clone()
            };
            self.set(&device_key(id), &renewed)?;
            self.changed();
            return Ok(Ok(existing.server_key.clone()));
        }
        let Some(agreement) = super::crypto::agree(super::crypto::new_server_key(), &input.public_key, id) else {
            return Ok(Err(invalid("publicKey must be a base64 uncompressed P-256 public key")));
        };
        let stored = Stored {
            id: id.to_string(),
            name: input.name.clone(),
            platform: input.platform,
            callback_url: input.callback_url.clone(),
            expires_at: input.expires_at,
            phone_key: input.public_key.clone(),
            server_key: agreement.server_key,
            secret: agreement.secret,
            settings,
            sessions: existing.as_ref().map(|stored| stored.sessions.clone()).unwrap_or_default(),
            paused: existing.as_ref().is_some_and(|stored| stored.paused),
            created_at: existing.as_ref().map_or(now, |stored| stored.created_at),
            updated_at: now,
        };
        self.set(&device_key(id), &stored)?;
        self.changed();
        Ok(Ok(stored.server_key))
    }

    pub fn remove(&self, id: &str) -> anyhow::Result<()> {
        let _guard = self.lock.lock();
        if self.read_device(id)?.is_none() {
            return Ok(());
        }
        self.db.kv_remove(&device_key(id))?;
        self.changed();
        Ok(())
    }

    /// Removes the phone after its relay answered gone, unless it has registered a new callback URL since.
    pub fn remove_gone(&self, id: &str, callback_url: &str) -> anyhow::Result<()> {
        let _guard = self.lock.lock();
        if self.read_device(id)?.is_none_or(|stored| stored.callback_url != callback_url) {
            return Ok(());
        }
        self.db.kv_remove(&device_key(id))?;
        self.changed();
        Ok(())
    }

    /// Whether any phone entry exists, live or not (the watcher's cheap check before it builds a notification).
    pub fn has_devices(&self) -> anyhow::Result<bool> {
        // A page whose one row is invalid JSON still says more rows follow (2.6.4).
        let (entries, next) = self.db.kv_scan(DEVICE_PREFIX, None, Some(1))?;
        Ok(!entries.is_empty() || next.is_some())
    }

    fn require_device(&self, id: &str) -> anyhow::Result<Result<Stored, ListError>> {
        let now = self.now();
        Ok(self.read_device(id)?.filter(|stored| stored.expires_at > now).ok_or_else(|| ListError::NotFound(id.to_string())))
    }

    fn check_bell(&self, bell: &Bell) -> Result<Bell, ListError> {
        if bell.until.is_some_and(|until| until <= self.now()) {
            return Err(invalid("until must be in the future"));
        }
        Ok(bell.clone())
    }

    pub fn update(&self, id: &str, patch: &DevicePatch) -> anyhow::Result<Result<Device, ListError>> {
        let _guard = self.lock.lock();
        let stored = match self.require_device(id)? {
            Ok(stored) => stored,
            Err(error) => return Ok(Err(error)),
        };
        let now = self.now();
        let updated = Stored {
            paused: patch.paused.unwrap_or(stored.paused),
            settings: patch.settings.clone().unwrap_or_else(|| stored.settings.clone()),
            sessions: live_bells(&stored.sessions, now),
            updated_at: now,
            ..stored
        };
        self.set(&device_key(id), &updated)?;
        self.changed();
        Ok(Ok(Device::from(&updated)))
    }

    pub fn set_device_bell(&self, id: &str, session_id: &str, bell: &Bell) -> anyhow::Result<Result<Bell, ListError>> {
        let _guard = self.lock.lock();
        let mut stored = match self.require_device(id)? {
            Ok(stored) => stored,
            Err(error) => return Ok(Err(error)),
        };
        let saved = match self.check_bell(bell) {
            Ok(saved) => saved,
            Err(error) => return Ok(Err(error)),
        };
        stored.sessions.insert(session_id.to_string(), saved.clone());
        stored.updated_at = self.now();
        self.set(&device_key(id), &stored)?;
        self.changed();
        Ok(Ok(saved))
    }

    pub fn remove_device_bell(&self, id: &str, session_id: &str) -> anyhow::Result<Result<(), ListError>> {
        let _guard = self.lock.lock();
        let mut stored = match self.require_device(id)? {
            Ok(stored) => stored,
            Err(error) => return Ok(Err(error)),
        };
        if stored.sessions.shift_remove(session_id).is_none() {
            return Ok(Ok(()));
        }
        stored.updated_at = self.now();
        self.set(&device_key(id), &stored)?;
        self.changed();
        Ok(Ok(()))
    }

    pub fn set_session_bell(&self, session_id: &str, bell: &Bell) -> anyhow::Result<Result<Bell, ListError>> {
        let _guard = self.lock.lock();
        let saved = match self.check_bell(bell) {
            Ok(saved) => saved,
            Err(error) => return Ok(Err(error)),
        };
        self.set(&session_key(session_id), &saved)?;
        self.changed();
        Ok(Ok(saved))
    }

    pub fn remove_session_bell(&self, session_id: &str) -> anyhow::Result<()> {
        let _guard = self.lock.lock();
        if self.db.kv_get(&session_key(session_id))?.is_none() {
            return Ok(());
        }
        self.db.kv_remove(&session_key(session_id))?;
        self.changed();
        Ok(())
    }

    /// Pauses every phone, until a time or not; resuming drops the time.
    pub fn set_settings(&self, input: &Settings) -> anyhow::Result<Result<Settings, ListError>> {
        let _guard = self.lock.lock();
        if input.paused && input.until.is_some_and(|until| until <= self.now()) {
            return Ok(Err(invalid("until must be in the future")));
        }
        let saved = if input.paused { input.clone() } else { Settings { paused: false, until: None } };
        self.set(SETTINGS_KEY, &saved)?;
        self.changed();
        Ok(Ok(saved))
    }

    /// Drops a deleted session's shared bell and every phone's bell for it.
    pub fn forget_session(&self, session_id: &str) -> anyhow::Result<()> {
        let _guard = self.lock.lock();
        let mut found = self.db.kv_get(&session_key(session_id))?.is_some();
        self.db.kv_remove(&session_key(session_id))?;
        for mut stored in self.read_devices(self.now())? {
            if stored.sessions.shift_remove(session_id).is_none() {
                continue;
            }
            self.set(&device_key(&stored.id), &stored)?;
            found = true;
        }
        if found {
            self.changed();
        }
        Ok(())
    }

    pub fn targets(&self) -> anyhow::Result<Targets> {
        let _guard = self.lock.lock();
        let now = self.now();
        Ok(Targets { settings: self.read_settings(now)?, devices: self.read_devices(now)?, sessions: self.read_session_bells(now)? })
    }

    pub fn info(&self) -> anyhow::Result<Info> {
        let _guard = self.lock.lock();
        let now = self.now();
        Ok(Info {
            settings: self.read_settings(now)?,
            devices: self.read_devices(now)?.iter().map(Device::from).collect(),
            sessions: self.read_session_bells(now)?,
        })
    }
}
