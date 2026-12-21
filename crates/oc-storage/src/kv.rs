//! Key-value store (`core/src/kv.ts`).

use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use crate::db::{now_ms, Database};

impl Database {
    pub fn kv_get(&self, key: &str) -> anyhow::Result<Option<Value>> {
        let raw: Option<String> =
            self.with(|c| c.query_row("SELECT value FROM kv WHERE key = ?", [key], |r| r.get(0)).optional())?;
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    }

    /// `KV.get(key, { onInvalid })` (2.6.4, #70271): a row whose JSON doesn't parse reads as `on_invalid` instead of
    /// a miss, so a caller can tell a damaged row from an absent one.
    pub fn kv_get_or_invalid(&self, key: &str, on_invalid: Value) -> anyhow::Result<Option<Value>> {
        let raw: Option<String> =
            self.with(|c| c.query_row("SELECT value FROM kv WHERE key = ?", [key], |r| r.get(0)).optional())?;
        let Some(raw) = raw else { return Ok(None) };
        match serde_json::from_str(&raw) {
            Ok(value) => Ok(Some(value)),
            Err(_) => {
                tracing::warn!(key, "Invalid JSON in KV entry");
                Ok(Some(on_invalid))
            }
        }
    }

    pub fn kv_set(&self, key: &str, value: &Value) -> anyhow::Result<()> {
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "INSERT INTO kv (key, value, time_created, time_updated) VALUES (?, ?, ?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value, time_updated = ?",
                params![key, value.to_string(), now, now, now],
            )
        })?;
        Ok(())
    }

    pub fn kv_remove(&self, key: &str) -> anyhow::Result<()> {
        self.with(|c| c.execute("DELETE FROM kv WHERE key = ?", [key]))?;
        Ok(())
    }

    /// Deletes the rows under `prefix` last written before `before_ms`, or whose value has no `updated` field, but
    /// never one written after `scanned_at_ms`: a write landing after the scan keeps its row (`McpResilience.prune`).
    pub fn kv_prune(&self, prefix: &str, scanned_at_ms: i64, before_ms: i64) -> anyhow::Result<usize> {
        let end = prefix_end(prefix);
        let removed = self.with(|c| {
            c.execute(
                "DELETE FROM kv WHERE key >= ?1 AND (?2 IS NULL OR key < ?2) AND time_updated <= ?3 \
                 AND (time_updated < ?4 OR json_extract(value, '$.updated') IS NULL)",
                params![prefix, end, scanned_at_ms, before_ms],
            )
        })?;
        Ok(removed)
    }

    /// `scan({prefix, after?, limit?})` → (entries, next)
    pub fn kv_scan(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> anyhow::Result<(Vec<(String, Value)>, Option<String>)> {
        let limit = limit.unwrap_or(100).clamp(1, 1000);
        let end = prefix_end(prefix);
        let rows: Vec<(String, String)> = self.with(|c| {
            let mut s = c.prepare(
                "SELECT key, value FROM kv WHERE key >= ?1 AND (?2 IS NULL OR key < ?2) AND (?3 IS NULL OR key > ?3) ORDER BY key LIMIT ?4",
            )?;
            let r = s
                .query_map(params![prefix, end, after, (limit + 1) as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect();
            r
        })?;
        // A row whose value isn't JSON is skipped with a warning; the page still ends at the last row read, so a
        // page of invalid rows has no entries but a `next` (2.6.4).
        let next = if rows.len() > limit { Some(rows[limit - 1].0.clone()) } else { None };
        let entries: Vec<(String, Value)> = rows
            .into_iter()
            .take(limit)
            .filter_map(|(k, v)| match serde_json::from_str(&v) {
                Ok(value) => Some((k, value)),
                Err(_) => {
                    tracing::warn!(key = %k, "Invalid JSON in KV entry");
                    None
                }
            })
            .collect();
        Ok((entries, next))
    }
}

/// Increment the last code point below 0x10FFFF.
fn prefix_end(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let mut n = last as u32 + 1;
        if (0xD800..0xE000).contains(&n) {
            n = 0xE000;
        }
        if let Some(c) = char::from_u32(n).filter(|_| (last as u32) < 0x10FFFF) {
            chars.push(c);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prune_removes_only_expired_or_malformed_rows_under_the_prefix() {
        let db = Database::memory().unwrap();
        let at = |key: &str, value: Value, time: i64| {
            db.kv_set(key, &value).unwrap();
            db.with(|c| c.execute("UPDATE kv SET time_updated = ? WHERE key = ?", params![time, key])).unwrap();
        };
        at("mcp/tools/old", json!({"updated": 1, "tools": []}), 100);
        at("mcp/tools/fresh", json!({"updated": 1, "tools": []}), 900);
        at("mcp/tools/malformed", json!({"tools": []}), 900);
        at("mcp/tools/later", json!({"tools": []}), 2_000);
        at("other/old", json!({"updated": 1}), 100);
        assert_eq!(db.kv_prune("mcp/tools/", 1_000, 500).unwrap(), 2);
        assert!(db.kv_get("mcp/tools/old").unwrap().is_none());
        assert!(db.kv_get("mcp/tools/malformed").unwrap().is_none());
        assert!(db.kv_get("mcp/tools/fresh").unwrap().is_some());
        assert!(db.kv_get("mcp/tools/later").unwrap().is_some());
        assert!(db.kv_get("other/old").unwrap().is_some());
    }

    /// kv.test.ts "advances past a page of invalid JSON" (2.6.4), and an invalid row read as a miss.
    #[test]
    fn advances_past_a_page_of_invalid_json() {
        let db = Database::memory().unwrap();
        db.with(|c| c.execute("INSERT INTO kv VALUES ('bad:a', '{', 0, 0)", [])).unwrap();
        db.kv_set("bad:b", &json!(false)).unwrap();
        assert_eq!(db.kv_get("bad:a").unwrap(), None);
        let (entries, next) = db.kv_scan("bad:", None, Some(1)).unwrap();
        assert_eq!((entries, next.as_deref()), (vec![], Some("bad:a")));
        assert_eq!(db.kv_scan("bad:", Some("bad:a"), None).unwrap(), (vec![("bad:b".to_string(), json!(false))], None));
    }
}
