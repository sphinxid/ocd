//! Stored message rows as v2.2 writes them: assistant parts that a newer release moved to
//! `session_part` (`core/src/session/history.ts` `withParts`, `projector.ts` `writeParts`) and media
//! kept in `blob` behind `media:<sha256>` refs (`core/src/session/blob.ts`).
//!
//! With `experimental.part_rows` off (the default), ocd writes part rows only for an assistant message inserted with
//! content and for the parts a fork copies, and keeps a message's existing part rows up to date; with it on, the
//! projector writes every assistant part as its own row (`projector.rs` `partRowWrites`). Reads fold them back either
//! way. Blobs are written where the session's location sets `experimental.media_blob` (the projector's
//! `Committing::media`, imports), read back inline or kept as refs for clients that opt in, and released.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Map, Value, json};

/// `PartQueryBatchSize` / blob batches: ids per `IN (...)` query.
pub const BATCH: usize = 500;

/// A `session_message` row being read: `(id, type, data)` with `data` replaceable in place.
pub trait MessageRow {
    fn row(&mut self) -> (&str, &str, &mut String);
}

impl MessageRow for (String, String, String) {
    fn row(&mut self) -> (&str, &str, &mut String) {
        (&self.0, &self.1, &mut self.2)
    }
}

impl MessageRow for (i64, String, String, String) {
    fn row(&mut self) -> (&str, &str, &mut String) {
        (&self.1, &self.2, &mut self.3)
    }
}

impl MessageRow for (i64, String, String, String, String) {
    fn row(&mut self) -> (&str, &str, &mut String) {
        (&self.1, &self.2, &mut self.3)
    }
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

fn any_rows(c: &Connection, table: &str) -> rusqlite::Result<bool> {
    Ok(c.query_row(&format!("SELECT 1 FROM {table} LIMIT 1"), [], |_| Ok(())).optional()?.is_some())
}

// ---- session_part ---------------------------------------------------------------------------

/// `SessionHistory.withParts`: each assistant row whose message has `session_part` rows reads
/// them (in ordinal order) as its `data.content`, followed by any inline content the row still has.
/// Rows without parts keep their inline content.
pub fn with_parts<R: MessageRow>(c: &Connection, rows: &mut [R]) -> rusqlite::Result<()> {
    let ids: Vec<String> = rows
        .iter_mut()
        .filter_map(|r| {
            let (id, kind, _) = r.row();
            (kind == "assistant").then(|| id.to_string())
        })
        .collect();
    if ids.is_empty() || !any_rows(c, "session_part")? {
        return Ok(());
    }
    let mut by_message: HashMap<String, Vec<Value>> = HashMap::new();
    for chunk in ids.chunks(BATCH) {
        let mut s = c.prepare(&format!(
            "SELECT message_id, data FROM session_part WHERE message_id IN ({}) ORDER BY message_id ASC, ordinal ASC",
            placeholders(chunk.len())
        ))?;
        let found = s.query_map(params_from_iter(chunk.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in found {
            let (message, data) = row?;
            by_message.entry(message).or_default().push(serde_json::from_str(&data).unwrap_or(Value::Null));
        }
    }
    if by_message.is_empty() {
        return Ok(());
    }
    for r in rows.iter_mut() {
        let (id, _, data) = r.row();
        let Some(parts) = by_message.get(id) else { continue };
        let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(data) else { continue };
        // 2.2.7: inline content written after the parts were split reads after them.
        let content = match obj.get("content") {
            Some(Value::Array(inline)) => parts.iter().chain(inline).cloned().collect(),
            _ => parts.clone(),
        };
        obj.insert("content".into(), Value::Array(content));
        *data = Value::Object(obj).to_string();
    }
    Ok(())
}

/// `insertParts`: a new message's assistant parts as `session_part` rows, ordinals from 0, created at the
/// message's creation and updated at the event's time.
pub fn insert_parts(
    c: &Connection,
    session: &str,
    message: &str,
    created: i64,
    updated: i64,
    parts: &[Value],
) -> rusqlite::Result<()> {
    for (ordinal, part) in parts.iter().enumerate() {
        let kind = part.get("type").and_then(Value::as_str).unwrap_or_default();
        let call_id = if kind == "tool" { part.get("id").and_then(Value::as_str) } else { None };
        c.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![message, session, ordinal as i64, kind, call_id, created, updated, part.to_string()],
        )?;
    }
    Ok(())
}

/// A message's `session_part` rows `(ordinal, data)` in ordinal order.
pub fn part_rows(c: &Connection, message: &str) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut s = c.prepare("SELECT ordinal, data FROM session_part WHERE message_id = ? ORDER BY ordinal ASC")?;
    let rows = s.query_map([message], |r| Ok((r.get(0)?, r.get(1)?)))?.collect();
    rows
}

/// `writeParts`: writes `content` over a message's existing part rows, touching only the rows that
/// changed: changed ordinals are updated, new parts appended after the last ordinal, stale ones deleted.
pub fn write_parts(
    c: &Connection,
    session: &str,
    message: &str,
    created: i64,
    existing: &[(i64, String)],
    content: &[Value],
) -> rusqlite::Result<()> {
    let mut next = existing.last().map(|p| p.0).unwrap_or(-1) + 1;
    for (index, part) in content.iter().enumerate() {
        let kind = part.get("type").and_then(Value::as_str).unwrap_or_default();
        let call_id = if kind == "tool" { part.get("id").and_then(Value::as_str) } else { None };
        let encoded = part.to_string();
        match existing.get(index) {
            None => {
                c.execute(
                    "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    params![message, session, next, kind, call_id, created, created, encoded],
                )?;
                next += 1;
            }
            Some((ordinal, current)) => {
                let same = serde_json::from_str::<Value>(current).map(|v| v.to_string() == encoded).unwrap_or(false);
                if !same {
                    c.execute(
                        "UPDATE session_part SET type = ?, call_id = ?, data = ?, time_updated = ? WHERE message_id = ? AND ordinal = ?",
                        params![kind, call_id, encoded, created, message, ordinal],
                    )?;
                }
            }
        }
    }
    let stale: Vec<i64> = existing.iter().skip(content.len()).map(|p| p.0).collect();
    if !stale.is_empty() {
        let mut args: Vec<rusqlite::types::Value> = vec![message.to_string().into()];
        args.extend(stale.iter().map(|o| rusqlite::types::Value::Integer(*o)));
        c.execute(
            &format!("DELETE FROM session_part WHERE message_id = ? AND ordinal IN ({})", placeholders(stale.len())),
            params_from_iter(args),
        )?;
    }
    Ok(())
}

// ---- media blobs ----------------------------------------------------------------------------

/// `Prompt.MediaRef`: `media:` and 64 lowercase hex digits.
pub fn is_media_ref(uri: &str) -> bool {
    uri.strip_prefix("media:").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn ref_hash(uri: &str) -> &str {
    &uri["media:".len()..]
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// `SessionStored.FileRef`: a user file whose bytes live in `blob`.
fn is_file_ref(file: &Value) -> bool {
    str_field(file, "uri").is_some_and(is_media_ref) && str_field(file, "mime").is_some()
}

/// `SessionStored.ToolFileRef`: a tool result file whose bytes live in `blob`.
fn is_tool_file_ref(item: &Value) -> bool {
    str_field(item, "type") == Some("file") && str_field(item, "uri").is_some_and(is_media_ref) && str_field(item, "mime").is_some()
}

/// Content items of a settled tool part (`completed` / `error`).
fn tool_items(part: &Value) -> Option<&Vec<Value>> {
    if str_field(part, "type") != Some("tool") {
        return None;
    }
    let state = part.get("state")?;
    match str_field(state, "status") {
        Some("completed") | Some("error") => state.get("content").and_then(Value::as_array),
        _ => None,
    }
}

fn tool_items_mut(part: &mut Value) -> Option<&mut Vec<Value>> {
    if str_field(part, "type") != Some("tool") {
        return None;
    }
    let state = part.get_mut("state")?;
    match str_field(state, "status") {
        Some("completed") | Some("error") => state.get_mut("content").and_then(Value::as_array_mut),
        _ => None,
    }
}

/// `collect`: every blob hash a stored message row or inbox payload names.
pub fn hashes_of(data: &Value) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Some(files) = data.get("files").and_then(Value::as_array) {
        for f in files.iter().filter(|f| is_file_ref(f)) {
            out.insert(ref_hash(str_field(f, "uri").unwrap_or_default()).to_string());
        }
    }
    if let Some(content) = data.get("content").and_then(Value::as_array) {
        for part in content {
            for item in tool_items(part).into_iter().flatten().filter(|i| is_tool_file_ref(i)) {
                out.insert(ref_hash(str_field(item, "uri").unwrap_or_default()).to_string());
            }
        }
    }
    out
}

/// `refsOf`: what each ref a stored row names says about its file, by hash, in the order first named (a later ref
/// to the same bytes wins), used when a session needs its own `blob_v2` row for them.
pub fn refs_of(data: &Value) -> Vec<(String, RefInfo)> {
    let mut out: Vec<(String, RefInfo)> = Vec::new();
    let mut add = |item: &Value| {
        let hash = ref_hash(str_field(item, "uri").unwrap_or_default()).to_string();
        let info = RefInfo {
            mime: str_field(item, "mime").unwrap_or_default().to_string(),
            name: str_field(item, "name").map(str::to_string),
        };
        match out.iter_mut().find(|(h, _)| *h == hash) {
            Some(entry) => entry.1 = info,
            None => out.push((hash, info)),
        }
    };
    if let Some(files) = data.get("files").and_then(Value::as_array) {
        for f in files.iter().filter(|f| is_file_ref(f)) {
            add(f);
        }
    }
    if let Some(content) = data.get("content").and_then(Value::as_array) {
        for part in content {
            for item in tool_items(part).into_iter().flatten().filter(|i| is_tool_file_ref(i)) {
                add(item);
            }
        }
    }
    out
}

/// `RefInfo`: what a stored ref says about its file.
#[derive(Debug, Clone, PartialEq)]
pub struct RefInfo {
    pub mime: String,
    pub name: Option<String>,
}

/// A ref whose blob is gone reads as this text, so clients and the model never see a bare ref.
fn unavailable(mime: &str, name: Option<&str>) -> String {
    match name {
        None => format!("[media unavailable: {mime}]"),
        Some(name) => format!("[media unavailable: {name} ({mime})]"),
    }
}

fn inline_file(file: &mut Value, blobs: &Blobs) {
    if !is_file_ref(file) {
        return;
    }
    let Some(obj) = file.as_object_mut() else { return };
    let uri = obj.shift_remove("uri").and_then(|u| u.as_str().map(str::to_string)).unwrap_or_default();
    match blobs.get(ref_hash(&uri)) {
        Some(data) => {
            obj.insert("data".into(), Value::String(data.to_string()));
        }
        None => {
            let mime = obj.get("mime").and_then(Value::as_str).unwrap_or_default().to_string();
            let name = obj.get("name").and_then(Value::as_str).map(str::to_string);
            obj.insert("data".into(), Value::String(STANDARD.encode(unavailable(&mime, name.as_deref()))));
            obj.insert("mime".into(), Value::String("text/plain".into()));
        }
    }
}

fn inline_tool_item(item: &mut Value, blobs: &Blobs) {
    if !is_tool_file_ref(item) {
        return;
    }
    let uri = str_field(item, "uri").unwrap_or_default().to_string();
    let mime = str_field(item, "mime").unwrap_or_default().to_string();
    match blobs.get(ref_hash(&uri)) {
        Some(data) => item["uri"] = Value::String(format!("data:{mime};base64,{data}")),
        None => *item = json!({ "type": "text", "text": unavailable(&mime, str_field(item, "name")) }),
    }
}

/// Base64 bytes by blob hash.
type Blobs = HashMap<String, Arc<str>>;

/// `load`: the bytes of each hash some `blob_v2` row still names and whose file is there, from the cache when they
/// were read before; media stored before the blob store stay readable in the legacy `blob` table without migrating
/// them at startup. Others read as unavailable.
fn load_blobs(c: &Connection, hashes: &HashSet<String>) -> rusqlite::Result<Blobs> {
    let mut out = Blobs::new();
    if let Some(files) = crate::blob_files::current() {
        let all: Vec<&String> = hashes.iter().collect();
        let mut named = Vec::new();
        for chunk in all.chunks(BATCH) {
            let mut s = c.prepare(&format!("SELECT DISTINCT hash FROM blob_v2 WHERE hash IN ({})", placeholders(chunk.len())))?;
            let rows = s.query_map(params_from_iter(chunk.iter()), |r| r.get::<_, String>(0))?;
            for row in rows {
                named.push(row?);
            }
        }
        for hash in named {
            if let Some(hit) = crate::blob_files::cached(&hash) {
                out.insert(hash, hit);
                continue;
            }
            let Ok(bytes) = std::fs::read(files.path(&hash)) else { continue };
            let data: Arc<str> = STANDARD.encode(bytes).into();
            crate::blob_files::remember(&hash, data.clone());
            out.insert(hash, data);
        }
    }
    if out.len() < hashes.len() {
        let missing: Vec<&String> = hashes.iter().filter(|h| !out.contains_key(*h)).collect();
        for chunk in missing.chunks(BATCH) {
            let mut s = c.prepare(&format!("SELECT hash, data FROM blob WHERE hash IN ({})", placeholders(chunk.len())))?;
            let rows = s.query_map(params_from_iter(chunk.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
            for row in rows {
                let (hash, data) = row?;
                out.insert(hash, STANDARD.encode(data).into());
            }
        }
    }
    Ok(out)
}

/// `rewriteMessage` with `inlineFile` / `inlineToolItem`.
fn inline_message(data: &mut Value, blobs: &Blobs) {
    if let Some(files) = data.get_mut("files").and_then(Value::as_array_mut)
        && files.iter().any(is_file_ref)
    {
        for f in files.iter_mut() {
            inline_file(f, blobs);
        }
        return;
    }
    if let Some(content) = data.get_mut("content").and_then(Value::as_array_mut) {
        for part in content.iter_mut() {
            if let Some(items) = tool_items_mut(part) {
                for item in items.iter_mut() {
                    inline_tool_item(item, blobs);
                }
            }
        }
    }
}

/// `SessionBlob.hydrate`: restores inline media for the refs in `session_message` rows. Rows
/// without refs are left untouched.
pub fn hydrate<R: MessageRow>(c: &Connection, rows: &mut [R]) -> rusqlite::Result<()> {
    let mut parsed: Vec<Option<Value>> = Vec::with_capacity(rows.len());
    let mut hashes = HashSet::new();
    for r in rows.iter_mut() {
        let (_, _, data) = r.row();
        // Cheap pre-check: a row naming no ref is never parsed.
        if !data.contains("\"media:") {
            parsed.push(None);
            continue;
        }
        let value: Option<Value> = serde_json::from_str(data).ok();
        let found = value.as_ref().map(hashes_of).unwrap_or_default();
        if found.is_empty() {
            parsed.push(None);
            continue;
        }
        hashes.extend(found);
        parsed.push(value);
    }
    if hashes.is_empty() {
        return Ok(());
    }
    let blobs = load_blobs(c, &hashes)?;
    for (r, value) in rows.iter_mut().zip(parsed) {
        let Some(mut value) = value else { continue };
        let (id, kind, _) = r.row();
        if kind == "user" {
            note_stored(id, &value);
        }
        inline_message(&mut value, &blobs);
        let (_, _, data) = r.row();
        *data = value.to_string();
    }
    Ok(())
}

/// `withParts` then `hydrate`: what every read that returns messages sees.
pub fn restore<R: MessageRow>(c: &Connection, rows: &mut [R]) -> rusqlite::Result<()> {
    with_parts(c, rows)?;
    hydrate(c, rows)
}

/// `SessionBlob.hydrateInbox`: restores inline media for the refs in `session_inbox` payloads.
pub fn hydrate_inbox(c: &Connection, payloads: &mut [&mut Value]) -> rusqlite::Result<()> {
    let mut hashes = HashSet::new();
    for p in payloads.iter() {
        if let Some(files) = p.get("files").and_then(Value::as_array) {
            for f in files.iter().filter(|f| is_file_ref(f)) {
                hashes.insert(ref_hash(str_field(f, "uri").unwrap_or_default()).to_string());
            }
        }
    }
    if hashes.is_empty() {
        return Ok(());
    }
    let blobs = load_blobs(c, &hashes)?;
    for p in payloads.iter_mut() {
        if let Some(files) = p.get_mut("files").and_then(Value::as_array_mut)
            && files.iter().any(is_file_ref)
        {
            for f in files.iter_mut() {
                inline_file(f, &blobs);
            }
        }
    }
    Ok(())
}

/// `SessionBlob.read`: a blob's mime and bytes, for the media route and `media:` prompt attachments. Only a blob some
/// message or inbox item still references is readable; an unreferenced one awaiting release reads as missing.
pub fn read_blob(c: &Connection, hash: &str) -> rusqlite::Result<Option<(String, Vec<u8>)>> {
    if let Some(files) = crate::blob_files::current() {
        let mime: Option<String> = c
            .query_row(&format!("SELECT mime FROM blob_v2 WHERE hash = ? AND {REFERENCED} LIMIT 1"), [hash], |r| r.get(0))
            .optional()?;
        if let Some(mime) = mime
            && let Ok(data) = std::fs::read(files.path(hash))
        {
            return Ok(Some((mime, data)));
        }
    }
    c.query_row(
        "SELECT mime, data FROM blob WHERE hash = ? AND EXISTS (SELECT 1 FROM blob_ref WHERE blob_ref.hash = blob.hash)",
        [hash],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// `referenced`: a `blob_v2` row some message or inbox row links to.
const REFERENCED: &str = "EXISTS (SELECT 1 FROM blob_ref_v2 WHERE blob_ref_v2.blob_id = blob_v2.id)";

/// `Owner`: the row a ref keeps its blob alive for: a message at its `seq`, or a pending inbox row at its
/// `enqueued_seq`.
pub struct Owner<'a> {
    pub session: &'a str,
    pub message: &'a str,
    pub seq: i64,
}

/// `recordRefs`: records that a message (or pending inbox row) at `seq` references each blob its stored data names,
/// so release keeps them until it lets go. A ref whose bytes are gone keeps nothing alive.
pub fn record_refs(c: &Connection, session: &str, message: &str, seq: i64, data: &Value) -> rusqlite::Result<()> {
    link(c, &Owner { session, message, seq }, &refs_of(data))
}

/// `link`: links the owner to each ref's blob. Each session links to a `blob_v2` row of its own for those bytes, which a
/// fork or a delivered prompt creates without writing them again; bytes only the legacy `blob` table holds link there.
fn link(c: &Connection, owner: &Owner<'_>, refs: &[(String, RefInfo)]) -> rusqlite::Result<()> {
    if refs.is_empty() {
        return Ok(());
    }
    let mut unlinked = Vec::new();
    for (hash, info) in refs {
        match blob_for(c, owner.session, hash, info)? {
            Some(id) => {
                c.execute(
                    "INSERT INTO blob_ref_v2 (session_id, message_id, blob_id, seq) VALUES (?, ?, ?, ?)
                     ON CONFLICT (session_id, message_id, blob_id) DO UPDATE SET seq = ?",
                    params![owner.session, owner.message, id, owner.seq, owner.seq],
                )?;
            }
            None => unlinked.push(hash),
        }
    }
    for chunk in unlinked.chunks(BATCH) {
        let found: Vec<String> = {
            let mut s = c.prepare(&format!("SELECT hash FROM blob WHERE hash IN ({})", placeholders(chunk.len())))?;
            let rows = s.query_map(params_from_iter(chunk.iter()), |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            rows
        };
        for hash in found {
            c.execute(
                "INSERT INTO blob_ref (session_id, message_id, hash, seq) VALUES (?, ?, ?, ?) ON CONFLICT (session_id, message_id, hash) DO UPDATE SET seq = ?",
                params![owner.session, owner.message, hash, owner.seq, owner.seq],
            )?;
        }
    }
    Ok(())
}

/// `blobFor`: the session's own `blob_v2` row for these bytes: one a message of the session already links to, or a new
/// one. A row no ref links to, such as a generated video with the same bytes, is never reused, so releasing refs can't
/// remove it. Bytes whose file is gone get no row, and their refs read as unavailable.
fn blob_for(c: &Connection, session: &str, hash: &str, info: &RefInfo) -> rusqlite::Result<Option<String>> {
    let own: Option<String> = c
        .query_row(
            &format!("SELECT id FROM blob_v2 WHERE session_id = ? AND hash = ? AND {REFERENCED} LIMIT 1"),
            params![session, hash],
            |r| r.get(0),
        )
        .optional()?;
    if own.is_some() {
        return Ok(own);
    }
    let known: Option<(i64, Option<i64>, Option<i64>)> = c
        .query_row("SELECT bytes, width, height FROM blob_v2 WHERE hash = ? LIMIT 1", [hash], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some(files) = crate::blob_files::current() else { return Ok(None) };
    let size = match known {
        Some((bytes, _, _)) => Some(bytes),
        None => std::fs::metadata(files.path(hash)).ok().map(|m| m.len() as i64),
    };
    let Some(size) = size else { return Ok(None) };
    let now = crate::db::now_ms();
    let id = oc_schema::id::descending("blob");
    let (width, height) = known.map(|(_, w, h)| (w, h)).unwrap_or((None, None));
    c.execute(
        "INSERT INTO blob_v2 (id, session_id, hash, mime, bytes, name, width, height, duration_ms, metadata, time_created, time_updated)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, ?, ?)",
        params![id, session, hash, info.mime, size, info.name, width, height, now, now],
    )?;
    Ok(Some(id))
}

/// `syncRefs`: records the refs a rewritten message names and releases the ones it no longer does.
pub fn sync_refs(c: &Connection, session: &str, message: &str, seq: i64, data: &Value) -> rusqlite::Result<()> {
    let present = refs_of(data);
    link(c, &Owner { session, message, seq }, &present)?;
    if present.is_empty() {
        return release_message(c, session, message);
    }
    let present: HashSet<String> = present.into_iter().map(|(hash, _)| hash).collect();
    let stale: Vec<String> = {
        let mut s = c.prepare(
            "SELECT blob_ref_v2.blob_id, blob_v2.hash FROM blob_ref_v2 JOIN blob_v2 ON blob_v2.id = blob_ref_v2.blob_id
             WHERE blob_ref_v2.session_id = ? AND blob_ref_v2.message_id = ?",
        )?;
        let rows = s
            .query_map(params![session, message], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().filter(|(_, hash)| !present.contains(hash)).map(|(id, _)| id).collect()
    };
    for chunk in stale.chunks(BATCH) {
        let mut args: Vec<rusqlite::types::Value> = vec![session.to_string().into(), message.to_string().into()];
        args.extend(chunk.iter().cloned().map(rusqlite::types::Value::Text));
        release(c, &format!("session_id = ? AND message_id = ? AND blob_id IN ({})", placeholders(chunk.len())), args)?;
    }
    let mut args: Vec<rusqlite::types::Value> = vec![session.to_string().into(), message.to_string().into()];
    let mut sql = "session_id = ? AND message_id = ?".to_string();
    if !present.is_empty() {
        sql.push_str(&format!(" AND hash NOT IN ({})", placeholders(present.len())));
        args.extend(present.into_iter().map(rusqlite::types::Value::Text));
    }
    release_legacy(c, &sql, args)
}

/// `release`: deletes the matching `blob_ref_v2` refs, then every `blob_v2` row among theirs that no ref names
/// anymore. Their files are left to the blob store to remove after this transaction, which may still roll back.
fn release(c: &Connection, filter: &str, args: Vec<rusqlite::types::Value>) -> rusqlite::Result<()> {
    let released: Vec<String> = {
        let mut s = c.prepare(&format!("DELETE FROM blob_ref_v2 WHERE {filter} RETURNING blob_id"))?;
        let rows = s.query_map(params_from_iter(args), |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        rows
    };
    let mut seen = HashSet::new();
    let ids: Vec<String> = released.into_iter().filter(|h| seen.insert(h.clone())).collect();
    let files = crate::blob_files::current();
    for chunk in ids.chunks(BATCH) {
        let removed: Vec<String> = {
            let mut s = c.prepare(&format!(
                "DELETE FROM blob_v2 WHERE id IN ({}) AND NOT {REFERENCED} RETURNING hash",
                placeholders(chunk.len())
            ))?;
            let rows = s.query_map(params_from_iter(chunk.iter()), |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
            rows
        };
        if let Some(files) = &files {
            files.release(removed);
        }
    }
    Ok(())
}

/// `releaseLegacy`: the same cleanup for pre-blob-store rows left in the legacy `blob` and `blob_ref` tables.
fn release_legacy(c: &Connection, filter: &str, args: Vec<rusqlite::types::Value>) -> rusqlite::Result<()> {
    if !any_rows(c, "blob_ref")? {
        return Ok(());
    }
    let released: Vec<String> = {
        let mut s = c.prepare(&format!("DELETE FROM blob_ref WHERE {filter} RETURNING hash"))?;
        let rows = s.query_map(params_from_iter(args), |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        rows
    };
    let mut seen = HashSet::new();
    let hashes: Vec<String> = released.into_iter().filter(|h| seen.insert(h.clone())).collect();
    for chunk in hashes.chunks(BATCH) {
        c.execute(
            &format!(
                "DELETE FROM blob WHERE hash IN ({}) AND NOT EXISTS (SELECT 1 FROM blob_ref WHERE blob_ref.hash = blob.hash)",
                placeholders(chunk.len())
            ),
            params_from_iter(chunk.iter()),
        )?;
    }
    Ok(())
}

/// `releaseMessage`: the blobs a removed message or cancelled inbox row referenced.
pub fn release_message(c: &Connection, session: &str, message: &str) -> rusqlite::Result<()> {
    let args = || vec![session.to_string().into(), message.to_string().into()];
    release(c, "session_id = ? AND message_id = ?", args())?;
    release_legacy(c, "session_id = ? AND message_id = ?", args())
}

/// `releaseFrom`: the blobs referenced at or after `seq`, for a revert.
pub fn release_from(c: &Connection, session: &str, seq: i64) -> rusqlite::Result<()> {
    let args = || vec![session.to_string().into(), seq.into()];
    release(c, "session_id = ? AND seq >= ?", args())?;
    release_legacy(c, "session_id = ? AND seq >= ?", args())
}

/// `releaseSession`: every blob a deleted session referenced.
pub fn release_session(c: &Connection, session: &str) -> rusqlite::Result<()> {
    release(c, "session_id = ?", vec![session.to_string().into()])?;
    release_legacy(c, "session_id = ?", vec![session.to_string().into()])
}

/// Whether this runtime can store session media (`supported`): the database call in scope has a blob folder.
/// Without one, media stay inline.
pub fn supported() -> bool {
    crate::blob_files::current().is_some()
}

// ---- media blobs: writes (`experimental.media_blob`) ----------------------------------------

/// Node `Buffer.from(s, "base64")`: both alphabets, whitespace and other characters skipped, stops at `=`.
fn node_base64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// A blob taken out of a row, not yet saved.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub hash: String,
    pub mime: String,
    pub data: Vec<u8>,
}

/// Blobs taken out of one row, by hash, in the order they were first named.
#[derive(Debug, Default)]
pub struct Taken(Vec<Pending>);

impl Taken {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn hashes(&self) -> HashSet<String> {
        self.0.iter().map(|p| p.hash.clone()).collect()
    }

    pub fn blobs(&self) -> &[Pending] {
        &self.0
    }

    /// `take`: the ref of `raw`, recording its blob the first time.
    fn take(&mut self, raw: Vec<u8>, mime: &str) -> String {
        let hash = oc_util::hash::sha256(&raw);
        if !self.0.iter().any(|p| p.hash == hash) {
            self.0.push(Pending { hash: hash.clone(), mime: mime.to_string(), data: raw });
        }
        format!("media:{hash}")
    }
}

/// `keptInline`: text and folder listings are read inline anyway, and @-mentions add many of them, so they stay in the
/// row (2.6.4).
pub fn kept_inline(mime: &str) -> bool {
    matches!(mime, "text/plain" | "application/x-directory")
}

/// `storedHashes` (`noteStored`): which file of each stored user message came from which ref, by message ID, so the
/// request builder can name the stored file without hashing its bytes again. Bounded: an entry dropped early is only
/// a path the request doesn't name.
static STORED: std::sync::LazyLock<parking_lot::Mutex<HashMap<String, Vec<(usize, String)>>>> = std::sync::LazyLock::new(Default::default);
const STORED_LIMIT: usize = 20_000;

/// `noteStored`: remembers which of a stored user message's files are refs, by index.
fn note_stored(message: &str, data: &Value) {
    let Some(files) = data.get("files").and_then(Value::as_array) else { return };
    let refs: Vec<(usize, String)> = files
        .iter()
        .enumerate()
        .filter(|(_, f)| is_file_ref(f))
        .map(|(i, f)| (i, ref_hash(str_field(f, "uri").unwrap_or_default()).to_string()))
        .collect();
    if refs.is_empty() {
        return;
    }
    let mut stored = STORED.lock();
    if stored.len() >= STORED_LIMIT && !stored.contains_key(message) {
        stored.clear();
    }
    stored.insert(message.to_string(), refs);
}

/// The hash of the ref a user message's file at `index` was decoded from, when it was stored as one.
pub fn stored_hash(message: &str, index: usize) -> Option<String> {
    STORED.lock().get(message)?.iter().find(|(i, _)| *i == index).map(|(_, hash)| hash.clone())
}

/// `DATA_URI` (`^data:[^,]*;base64,(.*)$`, dot-all): the payload of a base64 `data:` URI.
fn data_uri_payload(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix("data:")?;
    let comma = rest.find(',')?;
    rest[..comma].ends_with(";base64").then(|| &rest[comma + 1..])
}

/// `fileRef`: an inline user file becomes a ref (`data` dropped, `uri` appended); refs pass through.
fn file_ref(taken: &mut Taken, file: &mut Value) {
    if is_file_ref(file) || str_field(file, "mime").is_some_and(kept_inline) {
        return;
    }
    let Some(obj) = file.as_object_mut() else { return };
    let data = obj.shift_remove("data").and_then(|d| d.as_str().map(str::to_string)).unwrap_or_default();
    let mime = obj.get("mime").and_then(Value::as_str).unwrap_or_default().to_string();
    let uri = taken.take(node_base64_decode(&data), &mime);
    obj.insert("uri".into(), Value::String(uri));
}

/// `toolRef`: a tool result file with a base64 `data:` URI becomes a ref.
fn tool_ref(taken: &mut Taken, item: &mut Value) {
    if str_field(item, "type") != Some("file") {
        return;
    }
    let Some(payload) = str_field(item, "uri").and_then(data_uri_payload).map(str::to_string) else { return };
    let mime = str_field(item, "mime").unwrap_or_default().to_string();
    let uri = taken.take(node_base64_decode(&payload), &mime);
    item["uri"] = Value::String(uri);
}

/// `externalizePayload` / `externalize` with the flag on: a user message's (or inbox user payload's)
/// inline files, or an assistant message's tool `data:` files, become refs. `kind` is the row type.
pub fn externalize(kind: &str, data: &mut Value) -> Taken {
    let mut taken = Taken::default();
    match kind {
        "user" => {
            if let Some(files) = data.get_mut("files").and_then(Value::as_array_mut) {
                for f in files.iter_mut() {
                    file_ref(&mut taken, f);
                }
            }
        }
        "assistant" => {
            if let Some(content) = data.get_mut("content").and_then(Value::as_array_mut) {
                for part in content.iter_mut() {
                    if let Some(items) = tool_items_mut(part) {
                        for item in items.iter_mut() {
                            tool_ref(&mut taken, item);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    taken
}

/// `split`: moves a stored row's inline media into blobs whatever the flag says (forks and imports):
/// files when some file is inline, else tool `data:` files.
pub fn split(data: &mut Value) -> Taken {
    let mut taken = Taken::default();
    let inline_files = data.get("files").and_then(Value::as_array).is_some_and(|f| f.iter().any(|f| !is_file_ref(f)));
    if inline_files {
        for f in data.get_mut("files").and_then(Value::as_array_mut).into_iter().flatten() {
            file_ref(&mut taken, f);
        }
    } else if let Some(content) = data.get_mut("content").and_then(Value::as_array_mut) {
        for part in content.iter_mut() {
            if let Some(items) = tool_items_mut(part) {
                for item in items.iter_mut() {
                    tool_ref(&mut taken, item);
                }
            }
        }
    }
    taken
}

/// `save`: makes sure each blob's bytes are on disk. Rows come later, when [`record_refs`] links the owning message, so
/// bytes no message keeps never get a row. Usually already staged before the transaction, which makes this a check.
pub fn save(_c: &Connection, taken: &Taken) -> rusqlite::Result<()> {
    if taken.is_empty() {
        return Ok(());
    }
    let Some(files) = crate::blob_files::current() else {
        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other("Session media need a blob store"))));
    };
    for blob in taken.blobs() {
        files.stage(&blob.hash, &blob.data).map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(format!("Could not store blob bytes {}: {e}", blob.hash))))
        })?;
    }
    Ok(())
}

/// `recordRefs` with `only`: refs for the given hashes only, such as the blobs an import took out of its own inline
/// data, so refs it carried in can't keep or expose blobs it never held.
pub fn record_taken(c: &Connection, session: &str, message: &str, seq: i64, data: &Value, only: &HashSet<String>) -> rusqlite::Result<()> {
    let refs: Vec<(String, RefInfo)> = refs_of(data).into_iter().filter(|(hash, _)| only.contains(hash)).collect();
    link(c, &Owner { session, message, seq }, &refs)
}

/// What a client that fetches bytes itself learns about a blob (`SessionBlob.Meta`).
#[derive(Debug, Clone, PartialEq)]
pub struct Meta {
    pub mime: String,
    pub bytes: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

/// `loadMeta`: type, size and dimensions of the blobs among `hashes`, from `blob_v2` and then the legacy `blob` table;
/// with `referenced_only`, only of blobs some message or inbox row still references.
pub fn load_meta(c: &Connection, hashes: &HashSet<String>, referenced_only: bool) -> rusqlite::Result<HashMap<String, Meta>> {
    let mut out = HashMap::new();
    let query = |sql: &str, chunk: &[&String], out: &mut HashMap<String, Meta>| -> rusqlite::Result<()> {
        let mut s = c.prepare(sql)?;
        let rows = s.query_map(params_from_iter(chunk.iter()), |r| {
            Ok((r.get::<_, String>(0)?, Meta { mime: r.get(1)?, bytes: r.get(2)?, width: r.get(3)?, height: r.get(4)? }))
        })?;
        for row in rows {
            let (hash, meta) = row?;
            out.insert(hash, meta);
        }
        Ok(())
    };
    let all: Vec<&String> = hashes.iter().collect();
    for chunk in all.chunks(BATCH) {
        let filter = if referenced_only { format!(" AND {REFERENCED}") } else { String::new() };
        let sql = format!("SELECT hash, mime, bytes, width, height FROM blob_v2 WHERE hash IN ({}){filter}", placeholders(chunk.len()));
        query(&sql, chunk, &mut out)?;
    }
    if out.len() < hashes.len() {
        let missing: Vec<&String> = hashes.iter().filter(|h| !out.contains_key(*h)).collect();
        for chunk in missing.chunks(BATCH) {
            let filter = if referenced_only { " AND EXISTS (SELECT 1 FROM blob_ref WHERE blob_ref.hash = blob.hash)" } else { "" };
            let sql = format!("SELECT hash, mime, bytes, width, height FROM blob WHERE hash IN ({}){filter}", placeholders(chunk.len()));
            query(&sql, chunk, &mut out)?;
        }
    }
    Ok(out)
}

/// `keepFile`: a ref whose blob is gone or no longer referenced reads as the unavailable placeholder.
fn keep_file(file: &mut Value, meta: &HashMap<String, Meta>) {
    if is_file_ref(file) && !meta.contains_key(ref_hash(str_field(file, "uri").unwrap_or_default())) {
        inline_file(file, &HashMap::new());
    }
}

fn keep_tool_item(item: &mut Value, meta: &HashMap<String, Meta>) {
    if is_tool_file_ref(item) && !meta.contains_key(ref_hash(str_field(item, "uri").unwrap_or_default())) {
        inline_tool_item(item, &HashMap::new());
    }
}

/// `describe`: a kept user file ref as `Prompt.MediaFileAttachment` encodes it (`data` removed; then
/// `uri`, `bytes`, `width`, `height` after the attachment fields).
fn describe_file(file: &mut Value, meta: &HashMap<String, Meta>) {
    let Some(obj) = file.as_object_mut() else { return };
    let Some(uri) = obj.get("uri").and_then(Value::as_str).map(str::to_string) else { return };
    obj.shift_remove("data");
    obj.shift_remove("uri");
    obj.insert("uri".into(), Value::String(uri.clone()));
    if let Some(m) = meta.get(ref_hash(&uri)) {
        obj.insert("bytes".into(), json!(m.bytes));
        if let Some(w) = m.width {
            obj.insert("width".into(), json!(w));
        }
        if let Some(h) = m.height {
            obj.insert("height".into(), json!(h));
        }
    }
}

/// `keepRefs` on stored message rows: refs stay, except those whose blob is gone or unreferenced. Returns the
/// metadata of every blob still named.
pub fn keep_refs<R: MessageRow>(c: &Connection, rows: &mut [R]) -> rusqlite::Result<HashMap<String, Meta>> {
    with_parts(c, rows)?;
    let mut parsed: Vec<Option<Value>> = Vec::with_capacity(rows.len());
    let mut hashes = HashSet::new();
    for r in rows.iter_mut() {
        let (_, _, data) = r.row();
        if !data.contains("\"media:") {
            parsed.push(None);
            continue;
        }
        let value: Option<Value> = serde_json::from_str(data).ok();
        let found = value.as_ref().map(hashes_of).unwrap_or_default();
        if found.is_empty() {
            parsed.push(None);
            continue;
        }
        hashes.extend(found);
        parsed.push(value);
    }
    let meta = load_meta(c, &hashes, true)?;
    for (r, value) in rows.iter_mut().zip(parsed) {
        let Some(mut value) = value else { continue };
        if let Some(files) = value.get_mut("files").and_then(Value::as_array_mut)
            && files.iter().any(is_file_ref)
        {
            for f in files.iter_mut() {
                keep_file(f, &meta);
            }
        } else if let Some(content) = value.get_mut("content").and_then(Value::as_array_mut) {
            for part in content.iter_mut() {
                if let Some(items) = tool_items_mut(part) {
                    for item in items.iter_mut() {
                        keep_tool_item(item, &meta);
                    }
                }
            }
        }
        let (_, _, data) = r.row();
        *data = value.to_string();
    }
    Ok(meta)
}

/// `keepInboxRefs` on inbox payloads.
pub fn keep_inbox_refs(c: &Connection, payloads: &mut [&mut Value]) -> rusqlite::Result<HashMap<String, Meta>> {
    let mut hashes = HashSet::new();
    for p in payloads.iter() {
        hashes.extend(hashes_of(p));
    }
    let meta = load_meta(c, &hashes, true)?;
    for p in payloads.iter_mut() {
        if let Some(files) = p.get_mut("files").and_then(Value::as_array_mut)
            && files.iter().any(is_file_ref)
        {
            for f in files.iter_mut() {
                keep_file(f, &meta);
            }
        }
    }
    Ok(meta)
}

/// `describe` on a decoded message or payload's `files`: each file that is a ref is encoded as a media
/// attachment with its blob's size and dimensions.
pub fn describe(files: &mut [Value], meta: &HashMap<String, Meta>) {
    for f in files.iter_mut() {
        if f.get("uri").is_some() {
            describe_file(f, meta);
        }
    }
}

/// A user message (or payload) whose `files` keep refs, made decodable by the typed schema: each ref file gets
/// an empty `data` in place of its `uri`. Returns the value and `(index, uri)` of each such file.
pub fn without_refs(mut value: Value) -> (Value, Vec<(usize, String)>) {
    let mut refs = Vec::new();
    if let Some(files) = value.get_mut("files").and_then(Value::as_array_mut) {
        for (i, f) in files.iter_mut().enumerate() {
            if !is_file_ref(f) {
                continue;
            }
            let Some(obj) = f.as_object_mut() else { continue };
            let uri = obj.shift_remove("uri").and_then(|u| u.as_str().map(str::to_string)).unwrap_or_default();
            obj.insert("data".into(), Value::String(String::new()));
            refs.push((i, uri));
        }
    }
    (value, refs)
}

/// Undoes [`without_refs`] on the encoded value: `data` dropped and `uri` appended, as `fileRef` stores them.
pub fn restore_refs(value: &mut Value, refs: &[(usize, String)]) {
    if refs.is_empty() {
        return;
    }
    let Some(files) = value.get_mut("files").and_then(Value::as_array_mut) else { return };
    for (i, uri) in refs {
        if let Some(obj) = files.get_mut(*i).and_then(Value::as_object_mut) {
            obj.shift_remove("data");
            obj.insert("uri".into(), Value::String(uri.clone()));
        }
    }
}

/// Parse a stored JSON object, `{}` when it is not one.
pub fn parse_object(data: &str) -> Map<String, Value> {
    match serde_json::from_str(data) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}
