//! The Code Mode REPL's saved state (`codemode_repl`, 2.4.6 `codemode/repl.ts` and `codemode/sql.ts`): one row per
//! session in `codemode_repl_session` (its latest idle root snapshot, compressed, and the newest message it has seen),
//! content-addressed blobs of unloaded bindings in `codemode_repl_blob`, and which session's snapshot refers to which
//! blob in `codemode_repl_blob_ref` (forks share blobs). The statements here run inside the caller's transaction, as
//! upstream's do inside the projector's.
//!
//! ocd writes its own snapshot format (see `oc_codemode::snapshot`); `metadata.build` names it, so a row another build
//! wrote (upstream's among them) reads as empty.

use std::collections::HashSet;

use rusqlite::{params, params_from_iter, Connection, OptionalExtension};

/// A session's saved root snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub visible_seq: i64,
    /// zstd-compressed snapshot bytes.
    pub root_blob: Vec<u8>,
    /// The uncompressed snapshot's size.
    pub bytes: i64,
    /// `{ mode?, build? }`, as JSON text.
    pub metadata: Option<String>,
    pub time_updated: i64,
}

impl Row {
    /// `metadata.mode` and `metadata.build`.
    pub fn mode_and_build(&self) -> (Option<String>, Option<String>) {
        metadata_fields(self.metadata.as_deref())
    }
}

/// `{ mode, build }` of a stored metadata column.
pub fn metadata_fields(metadata: Option<&str>) -> (Option<String>, Option<String>) {
    let parsed: Option<serde_json::Value> = metadata.and_then(|text| serde_json::from_str(text).ok());
    let field = |key: &str| parsed.as_ref().and_then(|m| m.get(key)).and_then(|v| v.as_str()).map(str::to_string);
    (field("mode"), field("build"))
}

/// The metadata column upstream writes: `{"mode":…,"build":…}`.
pub fn metadata_json(mode: &str, build: &str) -> String {
    serde_json::json!({ "mode": mode, "build": build }).to_string()
}

pub fn row(c: &Connection, session: &str) -> rusqlite::Result<Option<Row>> {
    c.query_row(
        "SELECT visible_seq, root_blob, bytes, metadata, time_updated FROM codemode_repl_session WHERE session_id = ?",
        [session],
        |r| Ok(Row { visible_seq: r.get(0)?, root_blob: r.get(1)?, bytes: r.get(2)?, metadata: r.get(3)?, time_updated: r.get(4)? }),
    )
    .optional()
}

/// The metadata column of a session's row: `None` without a row.
pub fn metadata(c: &Connection, session: &str) -> rusqlite::Result<Option<Option<String>>> {
    c.query_row("SELECT metadata FROM codemode_repl_session WHERE session_id = ?", [session], |r| r.get(0)).optional()
}

pub fn visible_seq(c: &Connection, session: &str) -> rusqlite::Result<Option<i64>> {
    c.query_row("SELECT visible_seq FROM codemode_repl_session WHERE session_id = ?", [session], |r| r.get(0)).optional()
}

/// A blob's compressed bytes.
pub fn blob(c: &Connection, hash: &str) -> rusqlite::Result<Option<Vec<u8>>> {
    c.query_row("SELECT data FROM codemode_repl_blob WHERE hash = ?", [hash], |r| r.get(0)).optional()
}

/// The blobs a session's snapshot refers to.
pub fn refs(c: &Connection, session: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = c.prepare("SELECT hash FROM codemode_repl_blob_ref WHERE session_id = ?")?;
    let rows = statement.query_map([session], |r| r.get(0))?;
    rows.collect()
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// `deleteOrphanBlobs`: of `candidates`, the blobs no session refers to any more.
pub fn delete_orphan_blobs(c: &Connection, candidates: &[String]) -> rusqlite::Result<()> {
    let unique: Vec<&String> = {
        let mut seen = HashSet::new();
        candidates.iter().filter(|hash| seen.insert(hash.as_str())).collect()
    };
    for chunk in unique.chunks(500) {
        c.execute(
            &format!(
                "DELETE FROM codemode_repl_blob WHERE hash IN ({}) AND NOT EXISTS (SELECT 1 FROM codemode_repl_blob_ref WHERE codemode_repl_blob_ref.hash = codemode_repl_blob.hash)",
                placeholders(chunk.len())
            ),
            params_from_iter(chunk.iter()),
        )?;
    }
    Ok(())
}

/// `deletePersistedInTx` (`releaseSession`'s SQL): the session's row and refs, and the blobs only it referred to.
pub fn release_session(c: &Connection, session: &str) -> rusqlite::Result<()> {
    c.execute("DELETE FROM codemode_repl_session WHERE session_id = ?", [session])?;
    let released = refs(c, session)?;
    c.execute("DELETE FROM codemode_repl_blob_ref WHERE session_id = ?", [session])?;
    if !released.is_empty() {
        delete_orphan_blobs(c, &released)?;
    }
    Ok(())
}

/// `releaseFrom`'s SQL: a revert to `seq` drops the saved state when its latest cell came at or after `seq`.
pub fn release_from(c: &Connection, session: &str, seq: i64) -> rusqlite::Result<()> {
    match visible_seq(c, session)? {
        Some(visible) if visible >= seq => release_session(c, session),
        _ => Ok(()),
    }
}

/// `fork`'s SQL: a fork through `through_seq` shares the parent's snapshot and blobs when the parent's latest cell
/// is among the copied messages; otherwise (or with nothing copied) the fork starts empty. The target's own state is
/// dropped first, so none of its old refs stay behind, and a session forked onto itself is left alone (2.5.1, #69186).
pub fn fork(c: &Connection, source: &str, target: &str, through_seq: Option<i64>) -> rusqlite::Result<()> {
    let Some(through) = through_seq else { return Ok(()) };
    let Some(row) = row(c, source)? else { return Ok(()) };
    if row.visible_seq > through || source == target {
        return Ok(());
    }
    release_session(c, target)?;
    c.execute(
        "INSERT INTO codemode_repl_session (session_id, visible_seq, root_blob, bytes, metadata, time_updated) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(session_id) DO UPDATE SET visible_seq = excluded.visible_seq, root_blob = excluded.root_blob, bytes = excluded.bytes, metadata = excluded.metadata, time_updated = excluded.time_updated",
        params![target, row.visible_seq, row.root_blob, row.bytes, row.metadata, row.time_updated],
    )?;
    c.execute(
        "INSERT INTO codemode_repl_blob_ref (session_id, hash) SELECT ?, hash FROM codemode_repl_blob_ref WHERE session_id = ? ON CONFLICT DO NOTHING",
        params![target, source],
    )?;
    Ok(())
}

/// A blob staged by the session's store, compressed.
#[derive(Clone, Debug)]
pub struct Staged {
    pub hash: String,
    pub bytes: i64,
    pub data: Vec<u8>,
}

/// What `saveRow` writes after a cell.
pub struct Save<'a> {
    pub session: &'a str,
    pub visible_seq: i64,
    pub root_blob: &'a [u8],
    pub bytes: i64,
    pub metadata: &'a str,
    pub now: i64,
    /// The staged blobs the snapshot refers to.
    pub staged: &'a [Staged],
    /// Every blob the snapshot refers to.
    pub next: &'a HashSet<String>,
    /// The refs already committed, when known; read from the table otherwise.
    pub previous: Option<&'a HashSet<String>>,
}

/// `saveRow`: the staged blobs, the row (its `visible_seq` never moves back), and the refs, with blobs no session
/// refers to any more deleted. Runs inside the caller's transaction.
pub fn save(c: &Connection, save: &Save<'_>) -> rusqlite::Result<()> {
    for blob in save.staged {
        c.execute(
            "INSERT INTO codemode_repl_blob (hash, bytes, data) VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
            params![blob.hash, blob.bytes, blob.data],
        )?;
    }
    c.execute(
        "INSERT INTO codemode_repl_session (session_id, visible_seq, root_blob, bytes, metadata, time_updated) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(session_id) DO UPDATE SET visible_seq = MAX(codemode_repl_session.visible_seq, excluded.visible_seq), root_blob = excluded.root_blob, bytes = excluded.bytes, metadata = excluded.metadata, time_updated = excluded.time_updated",
        params![save.session, save.visible_seq, save.root_blob, save.bytes, save.metadata, save.now],
    )?;
    let read;
    let previous = match save.previous {
        Some(previous) => previous,
        None => {
            read = refs(c, save.session)?.into_iter().collect::<HashSet<String>>();
            &read
        }
    };
    let mut added: Vec<&String> = save.next.iter().filter(|hash| !previous.contains(*hash)).collect();
    added.sort();
    let mut removed: Vec<String> = previous.iter().filter(|hash| !save.next.contains(*hash)).cloned().collect();
    removed.sort();
    for hash in added {
        c.execute(
            "INSERT INTO codemode_repl_blob_ref (session_id, hash) VALUES (?, ?) ON CONFLICT DO NOTHING",
            params![save.session, hash],
        )?;
    }
    for hash in &removed {
        c.execute("DELETE FROM codemode_repl_blob_ref WHERE session_id = ? AND hash = ?", params![save.session, hash])?;
    }
    if !removed.is_empty() {
        delete_orphan_blobs(c, &removed)?;
    }
    Ok(())
}
