//! `InstructionEntry` (`session/instruction-entry.ts`): the keyed context entries a session carries
//! (`session.instructions.entry.*` for plugins, `/api/experimental/session/{id}/instructions/entries`). A removed
//! entry stays as a tombstone, so the next step tells the model it no longer applies.

use oc_storage::Database;
use serde_json::Value;

/// The session's entries by key: `(key, value, removed)`, tombstones too when `include_removed`.
pub fn list(db: &Database, session: &str, include_removed: bool) -> anyhow::Result<Vec<(String, Option<Value>, bool)>> {
    let sql = if include_removed {
        "SELECT key, value, removed FROM instruction_entry WHERE session_id = ? ORDER BY key ASC"
    } else {
        "SELECT key, value, removed FROM instruction_entry WHERE session_id = ? AND removed = 0 ORDER BY key ASC"
    };
    db.with(|c| {
        let mut s = c.prepare(sql)?;
        s.query_map([session], |r| {
            let value: Option<String> = r.get(1)?;
            Ok((r.get(0)?, value.and_then(|v| serde_json::from_str(&v).ok()), r.get::<_, bool>(2)?))
        })?
        .collect()
    })
}

/// `put`: stores `value` under `key`, touching the row only when it changes.
pub fn put(db: &Database, session: &str, key: &str, value: &Value) -> anyhow::Result<()> {
    let now = oc_schema::id::now_ms() as i64;
    let text: Option<String> = if value.is_null() { None } else { Some(value.to_string()) };
    db.with(|c| {
        c.execute(
            "INSERT INTO instruction_entry (session_id, key, value, removed, time_created, time_updated) VALUES (?1, ?2, ?3, 0, ?4, ?4)
             ON CONFLICT (session_id, key) DO UPDATE SET value = ?3, removed = 0, time_updated = ?4
             WHERE instruction_entry.removed = 1 OR (CASE WHEN ?3 IS NULL THEN instruction_entry.value IS NOT NULL ELSE (instruction_entry.value IS NULL OR instruction_entry.value <> ?3) END)",
            rusqlite::params![session, key, text, now],
        )
    })?;
    Ok(())
}

/// `remove`: leaves a tombstone of a live entry.
pub fn remove(db: &Database, session: &str, key: &str) -> anyhow::Result<()> {
    let now = oc_schema::id::now_ms() as i64;
    db.with(|c| {
        c.execute(
            "UPDATE instruction_entry SET value = NULL, removed = 1, time_updated = ? WHERE session_id = ? AND key = ? AND removed = 0",
            rusqlite::params![now, session, key],
        )
    })?;
    Ok(())
}
