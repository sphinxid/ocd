//! What a server keeps through a dropped connection or a restart (`packages/core/src/mcp/resilience.ts`,
//! `McpResilience`): the tools, instructions and skills it last listed, the reconnect backoff, and the saved listings
//! (KV rows `mcp/tools/<sha256>`, pruned after 30 days).

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::ServerConfig;
use crate::link::Listed;

/// The tools, instructions and skills a server last listed (`Retained`). Skills are the raw entries a server listed
/// through MCP Skills (none while `mcp_skills` is off).
#[derive(Debug, Clone, PartialEq)]
pub struct Retained {
    pub tools: Listed,
    pub instructions: Option<String>,
    pub skills: Listed,
}

/// The reconnect schedule of a server that dropped or never connected (`Retry`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    pub failures: u32,
    pub retry_at: tokio::time::Instant,
}

impl Retry {
    /// Due at once (`{failures: 0, retryAt: 0}`): a dropped connection reconnects on the next request.
    pub fn now() -> Retry {
        Retry { failures: 0, retry_at: tokio::time::Instant::now() }
    }
}

const BACKOFF: Duration = Duration::from_millis(1_000);
const MAX_BACKOFF: Duration = Duration::from_millis(10_000);

/// `nextRetry`: 1 s, 2 s, 4 s, 8 s, then 10 s for every later failure, without a limit on attempts.
pub fn next_retry(previous: Option<Retry>, now: tokio::time::Instant) -> Retry {
    let failures = previous.map_or(0, |p| p.failures) + 1;
    let delay = BACKOFF.saturating_mul(1u32 << (failures - 1).min(16)).min(MAX_BACKOFF);
    Retry { failures, retry_at: now + delay }
}

const COLD_START_BACKOFF: Duration = Duration::from_millis(2_000);
const COLD_START_RETRIES: u32 = 6;

/// `nextColdStartRetry`: a server that never connected retries after 2 s, 8 s, 32 s, 128 s, 512 s and 2048 s, then no
/// more.
pub fn next_cold_start_retry(previous: Option<Retry>, now: tokio::time::Instant) -> Option<Retry> {
    let failures = previous.map_or(0, |p| p.failures) + 1;
    if failures > COLD_START_RETRIES {
        return None;
    }
    Some(Retry { failures, retry_at: now + COLD_START_BACKOFF.saturating_mul(4u32.pow(failures - 1)) })
}

pub const SAVED_PREFIX: &str = "mcp/tools/";
pub const SAVED_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

fn non_empty(map: Option<&indexmap::IndexMap<String, String>>) -> Value {
    match map {
        Some(map) if !map.is_empty() => Value::Object(map.iter().map(|(k, v)| (k.clone(), json!(v))).collect()),
        _ => Value::Null,
    }
}

/// `savedKey`: the KV key of a server's saved listing. It hashes only what can change which tools or instructions a
/// server lists, leaving out the app version, timeouts, protocol and OAuth transport settings. `cwd` is a local
/// server's resolved working directory, or `None` for the key every directory shares.
pub fn saved_key(workspace_id: Option<&str>, config: &ServerConfig, credential: Option<&str>, cwd: Option<&str>) -> String {
    let text = |value: Option<&str>| value.map(|v| json!(v)).unwrap_or(Value::Null);
    let fields = match config {
        ServerConfig::Remote(remote) => json!({
            "workspaceID": text(workspace_id),
            "type": "remote",
            "url": remote.url,
            "credential": text(credential),
            "headers": non_empty(remote.headers.as_ref()),
            "codemode": remote.codemode != Some(false),
            // Transport and enablement settings do not change which tools a server lists.
            "timeout": null,
            "protocol": null,
            "oauth": null,
            "disabled": null,
            "pool": null,
        }),
        ServerConfig::Local(local) => json!({
            "workspaceID": text(workspace_id),
            "type": "local",
            "command": local.command,
            "cwd": text(cwd),
            "environment": non_empty(local.environment.as_ref()),
            "timeout": null,
            "protocol": null,
            "disabled": null,
            "pool": null,
            "codemode": null,
        }),
    };
    let digest = Sha256::digest(crate::manager::canonical_json(&fields).as_bytes());
    format!("{SAVED_PREFIX}{}", hex::encode(digest))
}

/// A saved listing, as read back (`Saved`).
#[derive(Debug, Clone, PartialEq)]
pub struct Saved {
    pub updated: f64,
    pub instructions: Option<String>,
    /// Checked against the MCP Skills entry shape only by whoever uses them.
    pub skills: Vec<Value>,
    pub tools: Vec<Map<String, Value>>,
}

/// `encodeSaved`.
pub fn encode_saved(updated_ms: i64, tools: &[Map<String, Value>], instructions: Option<&str>, skills: &[Map<String, Value>]) -> Value {
    let mut out = Map::new();
    out.insert("updated".into(), json!(updated_ms));
    if let Some(instructions) = instructions {
        out.insert("instructions".into(), json!(instructions));
    }
    out.insert("skills".into(), Value::Array(skills.iter().cloned().map(Value::Object).collect()));
    out.insert("tools".into(), Value::Array(tools.iter().cloned().map(Value::Object).collect()));
    Value::Object(out)
}

fn optional_record(tool: &Map<String, Value>, key: &str) -> bool {
    tool.get(key).is_none_or(Value::is_object)
}

fn optional_string(tool: &Map<String, Value>, key: &str) -> bool {
    tool.get(key).is_none_or(Value::is_string)
}

/// One saved tool, checked as `Saved`'s tool schema checks it.
fn saved_tool(value: &Value) -> Option<Map<String, Value>> {
    let tool = value.as_object()?;
    tool.get("name")?.as_str()?;
    let schema = tool.get("inputSchema")?.as_object()?;
    if schema.get("type") != Some(&json!("object")) || !optional_record(schema, "properties") {
        return None;
    }
    if let Some(required) = schema.get("required")
        && !required.as_array().is_some_and(|items| items.iter().all(Value::is_string))
    {
        return None;
    }
    let fine = optional_string(tool, "title")
        && optional_string(tool, "description")
        && ["outputSchema", "annotations", "execution", "_meta"].iter().all(|key| optional_record(tool, key));
    if !fine {
        return None;
    }
    // Decoded as `Saved` decodes it: the tool's fields and its input schema's (`type`, `properties`, `required`, then
    // the rest) in the schema's order, which live listings follow too (2.6.4 #69692).
    let mut out = Map::new();
    for key in ["name", "title", "description"] {
        if let Some(value) = tool.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    out.insert("inputSchema".into(), Value::Object(crate::tool_check::ordered_schema(schema)));
    for key in ["outputSchema", "annotations", "execution", "_meta"] {
        if let Some(value) = tool.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    Some(out)
}

/// `decodeSaved`: `None` for anything that is not a whole, well-formed listing.
pub fn decode_saved(value: &Value) -> Option<Saved> {
    let saved = value.as_object()?;
    let updated = saved.get("updated")?.as_f64()?;
    let instructions = match saved.get("instructions") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return None,
    };
    let skills = match saved.get("skills") {
        None => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return None,
    };
    let tools = saved.get("tools")?.as_array()?.iter().map(saved_tool).collect::<Option<Vec<_>>>()?;
    Some(Saved { updated, instructions, skills, tools })
}

/// Where saved listings live: core keeps them in the `kv` table.
pub trait SavedStore: Send + Sync {
    fn get(&self, key: &str) -> Option<Value>;
    fn set(&self, key: &str, value: &Value);
    fn remove(&self, key: &str);
    /// `prune`: deletes every saved listing (keys under [`SAVED_PREFIX`]) last written before `before_ms` or
    /// without an `updated` field, but never one written after `scanned_at_ms`, which a save landing after the scan
    /// would be.
    fn prune(&self, scanned_at_ms: i64, before_ms: i64);
}

/// The wall clock in epoch milliseconds (`Clock.currentTimeMillis`).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Prunes expired saved listings once, now.
pub fn prune(store: &dyn SavedStore) {
    let scanned_at = now_ms();
    store.prune(scanned_at, scanned_at - SAVED_TTL_MS);
}

/// Prunes expired saved listings in the background (`pool.maintenance`, forked by the MCP service).
pub fn prune_in_background(store: Arc<dyn SavedStore>) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn_blocking(move || prune(store.as_ref()));
    } else {
        prune(store.as_ref());
    }
}

/// An in-memory [`SavedStore`] (tests), with each row's last write time.
#[derive(Default, Clone)]
pub struct MemorySavedStore {
    rows: Arc<Mutex<indexmap::IndexMap<String, (Value, i64)>>>,
}

impl MemorySavedStore {
    pub fn new() -> MemorySavedStore {
        MemorySavedStore::default()
    }

    /// Every row as `(key, value)`, in write order.
    pub fn rows(&self) -> Vec<(String, Value)> {
        self.rows.lock().iter().map(|(k, (v, _))| (k.clone(), v.clone())).collect()
    }

    /// Writes a row as if it was last written at `time_ms`.
    pub fn insert_at(&self, key: &str, value: Value, time_ms: i64) {
        self.rows.lock().insert(key.to_string(), (value, time_ms));
    }
}

impl SavedStore for MemorySavedStore {
    fn get(&self, key: &str) -> Option<Value> {
        self.rows.lock().get(key).map(|(v, _)| v.clone())
    }

    fn set(&self, key: &str, value: &Value) {
        self.rows.lock().insert(key.to_string(), (value.clone(), now_ms()));
    }

    fn remove(&self, key: &str) {
        self.rows.lock().shift_remove(key);
    }

    fn prune(&self, scanned_at_ms: i64, before_ms: i64) {
        self.rows.lock().retain(|key, (value, time)| {
            let expired = *time < before_ms || value.get("updated").is_none_or(Value::is_null);
            !(key.starts_with(SAVED_PREFIX) && *time <= scanned_at_ms && expired)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `caps reconnect backoff at ten seconds without limiting attempts` (resilience.test.ts).
    #[test]
    fn caps_reconnect_backoff_at_ten_seconds_without_limiting_attempts() {
        let base = tokio::time::Instant::now();
        let mut retry = None;
        for (index, expected) in [1_000, 2_000, 4_000, 8_000, 10_000, 10_000, 10_000, 10_000].into_iter().enumerate() {
            let now = base + Duration::from_secs(100 * index as u64);
            let current = next_retry(retry, now);
            assert_eq!(current.retry_at - now, Duration::from_millis(expected));
            retry = Some(current);
        }
        assert_eq!(retry.unwrap().failures, 8);
    }

    /// `bounds cold-start retries to six growing delays`.
    #[test]
    fn bounds_cold_start_retries_to_six_growing_delays() {
        let now = tokio::time::Instant::now();
        let mut delays = Vec::new();
        let mut retry = next_cold_start_retry(None, now);
        while let Some(current) = retry {
            delays.push((current.retry_at - now).as_millis());
            retry = next_cold_start_retry(Some(current), now);
        }
        assert_eq!(delays, [2_000, 8_000, 32_000, 128_000, 512_000, 2_048_000]);
    }

    #[test]
    fn saved_keys_hash_only_what_changes_the_listing() {
        let config = |value: Value| -> ServerConfig { serde_json::from_value(value).unwrap() };
        let local = config(json!({"type": "local", "command": ["srv"], "environment": {"TOKEN": "a"}}));
        let key = saved_key(None, &local, None, Some("/p"));
        assert!(key.starts_with("mcp/tools/") && key.len() == "mcp/tools/".len() + 64);
        let timed = config(json!({"type": "local", "command": ["srv"], "environment": {"TOKEN": "a"}, "timeout": {"startup": 45000}, "protocol": "legacy"}));
        assert_eq!(saved_key(None, &timed, None, Some("/p")), key);
        let other = config(json!({"type": "local", "command": ["srv"], "environment": {"TOKEN": "b"}}));
        assert_ne!(saved_key(None, &other, None, Some("/p")), key);
        assert_ne!(saved_key(None, &local, None, Some("/q")), key);
        assert_ne!(saved_key(None, &local, None, None), key);
        let empty = config(json!({"type": "local", "command": ["srv"], "environment": {}}));
        let none = config(json!({"type": "local", "command": ["srv"]}));
        assert_eq!(saved_key(None, &empty, None, None), saved_key(None, &none, None, None));
        let remote = config(json!({"type": "remote", "url": "https://x/mcp"}));
        assert_ne!(saved_key(None, &remote, Some("a"), None), saved_key(None, &remote, Some("b"), None));
        let raw = config(json!({"type": "remote", "url": "https://x/mcp", "codemode": false}));
        assert_ne!(saved_key(None, &raw, None, None), saved_key(None, &remote, None, None));
        let oauth = config(json!({"type": "remote", "url": "https://x/mcp", "oauth": false, "pool": true}));
        assert_eq!(saved_key(None, &oauth, None, None), saved_key(None, &remote, None, None));
    }

    #[test]
    fn saved_listings_round_trip_and_reject_malformed_ones() {
        let tool: Map<String, Value> =
            serde_json::from_value(json!({"name": "echo", "inputSchema": {"type": "object", "properties": {}}})).unwrap();
        let value = encode_saved(5, std::slice::from_ref(&tool), Some("Use it."), &[]);
        assert_eq!(value, json!({"updated": 5, "instructions": "Use it.", "skills": [], "tools": [tool]}));
        let saved = decode_saved(&value).unwrap();
        assert_eq!((saved.tools, saved.instructions.as_deref()), (vec![tool], Some("Use it.")));
        assert!(decode_saved(&json!({"nope": true})).is_none());
        assert!(decode_saved(&json!({"updated": 1, "tools": [{"name": "x", "inputSchema": {"type": "string"}}]})).is_none());
        assert_eq!(decode_saved(&json!({"updated": 1, "tools": []})).unwrap().skills, Vec::<Value>::new());
        // A listing saved by an older build reads back in the schema's key order, as live tools now list (#69692).
        let old = json!({"updated": 1, "tools": [{"description": "d", "inputSchema": {"title": "t", "properties": {}, "type": "object"}, "name": "echo"}]});
        let saved = decode_saved(&old).unwrap();
        assert_eq!(
            serde_json::to_string(&saved.tools[0]).unwrap(),
            r#"{"name":"echo","description":"d","inputSchema":{"type":"object","properties":{},"title":"t"}}"#
        );
    }

    /// `prunes expired and malformed saved entries`, `does not delete a fresh save that landed between a prune scan
    /// and delete`.
    #[test]
    fn prunes_expired_and_malformed_rows_but_not_later_saves() {
        let store = MemorySavedStore::new();
        let now = now_ms();
        let saved = |updated: i64| encode_saved(updated, &[], Some("saved"), &[]);
        store.insert_at("mcp/tools/expired", saved(now - SAVED_TTL_MS - 1), now - SAVED_TTL_MS - 1);
        store.insert_at("mcp/tools/recent", saved(now), now);
        store.insert_at("mcp/tools/malformed", json!({"nope": true}), now);
        store.insert_at("unrelated", json!({"keep": true}), now - SAVED_TTL_MS - 1);
        store.insert_at("mcp/tools/later", json!({"nope": true}), now + 10_000);
        store.prune(now, now - SAVED_TTL_MS);
        let keys: Vec<String> = store.rows().into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["mcp/tools/recent", "unrelated", "mcp/tools/later"]);
    }
}
