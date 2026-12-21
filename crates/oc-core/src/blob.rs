//! Blob store (`core/src/blob-store.ts`, 2.4.5): every blob is a `blob_v2` row, and its bytes are the file
//! `<data>/blobs/<sha256>`, named by the SHA-256 of the bytes and shared by blobs with the same bytes. The row holds
//! what is known about the blob: the session it was made in (a label only), its sniffed type, size, the client's name
//! and metadata. Blobs stay until they are deleted; 2.4.5 has no retention sweep. Width, height and duration are for
//! facts read from the bytes in a follow-up and stay empty for now, as upstream's.

use std::path::{Path, PathBuf};

use base64::Engine;
use futures::{Stream, StreamExt};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// `BlobStore.DIRECTORY`, under the data folder.
pub const DIRECTORY: &str = oc_storage::blob_migration::DIRECTORY;
/// The default page size of [`Store::list`].
pub const LIST_LIMIT: i64 = 50;
/// `BlobStore.METADATA_LIMIT`: the most bytes of metadata, as JSON, a client may store.
pub const METADATA_LIMIT: usize = 100 * 1024;

/// `Blob.Info`: one row, whose facts depend on its type.
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub id: String,
    pub session_id: Option<String>,
    pub hash: String,
    pub mime: String,
    pub bytes: u64,
    pub name: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_ms: Option<i64>,
    pub metadata: Option<Value>,
    pub time_created: i64,
    pub time_updated: i64,
}

impl Info {
    /// `image`, `video`, `audio` or `file`, from the type.
    pub fn kind(&self) -> &'static str {
        if self.mime.starts_with("image/") {
            "image"
        } else if self.mime.starts_with("video/") {
            "video"
        } else if self.mime.starts_with("audio/") {
            "audio"
        } else {
            "file"
        }
    }

    /// `toInfo`: the API shape (`Blob.Image | Blob.Video | Blob.Audio | Blob.File`).
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        let kind = self.kind();
        out.insert("type".into(), json!(kind));
        out.insert("id".into(), json!(self.id));
        if let Some(s) = &self.session_id {
            out.insert("sessionID".into(), json!(s));
        }
        out.insert("mime".into(), json!(self.mime));
        out.insert("bytes".into(), json!(self.bytes));
        if let Some(n) = &self.name {
            out.insert("name".into(), json!(n));
        }
        if let Some(m) = &self.metadata {
            out.insert("metadata".into(), m.clone());
        }
        out.insert("time".into(), json!({ "created": self.time_created, "updated": self.time_updated }));
        if matches!(kind, "image" | "video")
            && let (Some(width), Some(height)) = (self.width, self.height)
        {
            out.insert("size".into(), json!({ "width": width, "height": height }));
        }
        if matches!(kind, "video" | "audio")
            && let Some(d) = self.duration_ms
        {
            out.insert("durationMs".into(), json!(d));
        }
        Value::Object(out)
    }
}

/// `BlobStore.NotFoundError`.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("Blob not found: {id}")]
pub struct NotFound {
    pub id: String,
}

/// Why [`Store::remove`] removed nothing: no such blob (`BlobStore.NotFoundError`), or a session message or pending
/// prompt still references it (`BlobStore.InUseError`, 2.6.4), so it cannot be deleted directly.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RemoveError {
    #[error(transparent)]
    NotFound(#[from] NotFound),
    #[error("Blob {id} is still referenced by a session")]
    InUse { id: String },
}

/// `BlobStore.InvalidCursorError`.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("Invalid cursor")]
pub struct InvalidCursor;

/// A failed blob write: the stream's own error, or the store's (`BlobStore.UnavailableError`).
#[derive(Debug, Clone, PartialEq)]
pub enum WriteError<E> {
    Stream(E),
    Unavailable(String),
}

/// `BlobStore.WriteOptions`.
#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    pub session_id: Option<String>,
    pub name: Option<String>,
    /// The type the writer claims. The type read from the first bytes wins over it.
    pub mime: Option<String>,
}

/// What [`Store::list`] filters by. A cursor carries its filter, so one given with it is ignored.
#[derive(Debug, Clone, Default)]
pub struct ListInput {
    pub session_id: Option<String>,
    pub mime: Option<String>,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
}

/// One page, newest first, with the cursors before its first and after its last blob.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub data: Vec<Info>,
    pub previous: Option<String>,
    pub next: Option<String>,
}

impl Page {
    /// `Blob.ListResponse`.
    pub fn to_value(&self) -> Value {
        // An empty page has `null` cursors, as upstream encodes them.
        json!({
            "data": self.data.iter().map(Info::to_value).collect::<Vec<_>>(),
            "cursor": { "previous": self.previous, "next": self.next },
        })
    }
}

/// `Blob.ID`: strict, because the server names files after it.
pub fn valid_id(id: &str) -> bool {
    oc_storage::blob_migration::is_id(id)
}

/// `BlobID.create()`.
pub fn create_id() -> String {
    oc_schema::id::descending("blob")
}

pub fn directory(data: &Path) -> PathBuf {
    data.join(DIRECTORY)
}

/// The list cursor's anchor (`ListAnchor`), JSON in base64url without padding.
#[derive(Debug, Clone, PartialEq)]
struct Anchor {
    session_id: Option<String>,
    mime: Option<String>,
    time: f64,
    id: String,
    previous: bool,
}

impl Anchor {
    fn encode(&self) -> String {
        let mut o = Map::new();
        if let Some(s) = &self.session_id {
            o.insert("sessionID".into(), json!(s));
        }
        if let Some(m) = &self.mime {
            o.insert("mime".into(), json!(m));
        }
        o.insert("time".into(), json!(self.time as i64));
        o.insert("id".into(), json!(self.id));
        o.insert("direction".into(), json!(if self.previous { "previous" } else { "next" }));
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Value::Object(o).to_string())
    }

    /// `ListCursor.parse`: base64url (padded or not) of the anchor's JSON, checked like its schema.
    fn parse(input: &str) -> Option<Self> {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(input.trim_end_matches('=')).ok()?;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        let o = value.as_object()?;
        let session_id = match o.get("sessionID") {
            None => None,
            Some(v) => Some(v.as_str().filter(|s| s.starts_with("ses"))?.to_string()),
        };
        let mime = match o.get("mime") {
            None => None,
            Some(v) => Some(v.as_str()?.to_string()),
        };
        let time = o.get("time")?.as_f64().filter(|t| t.is_finite())?;
        let id = o.get("id")?.as_str().filter(|id| valid_id(id))?.to_string();
        let previous = match o.get("direction")?.as_str()? {
            "previous" => true,
            "next" => false,
            _ => return None,
        };
        Some(Self { session_id, mime, time, id, previous })
    }
}

const COLUMNS: &str =
    "id, session_id, hash, mime, bytes, name, width, height, duration_ms, metadata, time_created, time_updated";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Info> {
    let metadata: Option<String> = r.get(9)?;
    Ok(Info {
        id: r.get(0)?,
        session_id: r.get(1)?,
        hash: r.get(2)?,
        mime: r.get(3)?,
        bytes: r.get::<_, i64>(4)?.max(0) as u64,
        name: r.get(5)?,
        width: r.get(6)?,
        height: r.get(7)?,
        duration_ms: r.get(8)?,
        metadata: metadata.and_then(|m| serde_json::from_str(&m).ok()),
        time_created: r.get(10)?,
        time_updated: r.get(11)?,
    })
}

/// `BlobStore.Service`: the catalog in the database and the files under `<data>/blobs/`.
#[derive(Clone)]
pub struct Store {
    db: oc_storage::Database,
    data: PathBuf,
}

impl Store {
    pub fn new(db: oc_storage::Database, data: impl Into<PathBuf>) -> Self {
        Self { db, data: data.into() }
    }

    fn find(&self, id: &str) -> Option<Info> {
        if !valid_id(id) {
            return None;
        }
        self.db
            .with(|c| c.query_row(&format!("SELECT {COLUMNS} FROM blob_v2 WHERE id = ?"), [id], row).optional())
            .ok()
            .flatten()
    }

    /// `get`.
    pub fn get(&self, id: &str) -> Result<Info, NotFound> {
        self.find(id).ok_or_else(|| NotFound { id: id.to_string() })
    }

    /// `list`: newest first, one session's blobs or every blob, optionally only those whose type starts with a
    /// literal, case-sensitive prefix, a page at a time.
    pub fn list(&self, input: ListInput) -> Result<Page, InvalidCursor> {
        let anchor = match &input.cursor {
            None => None,
            Some(c) => Some(Anchor::parse(c).ok_or(InvalidCursor)?),
        };
        let session_id = match &anchor {
            Some(a) => a.session_id.clone(),
            None => input.session_id.clone(),
        };
        let mime = match &anchor {
            Some(a) => a.mime.clone(),
            None => input.mime.clone(),
        };
        let previous = anchor.as_ref().is_some_and(|a| a.previous);
        let mut clauses: Vec<&str> = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(s) = &session_id {
            clauses.push("session_id = ?");
            args.push(s.clone().into());
        }
        if let Some(m) = &mime {
            // A literal, case-sensitive prefix: LIKE ignores case, and LIKE and GLOB both read wildcards in the value.
            clauses.push("substr(mime, 1, length(?)) = ?");
            args.push(m.clone().into());
            args.push(m.clone().into());
        }
        if let Some(a) = &anchor {
            // Newest first. IDs sort by age only within one cycle of their clock, so they only break ties of time.
            clauses.push(if previous {
                "(time_created > ? OR (time_created = ? AND id < ?))"
            } else {
                "(time_created < ? OR (time_created = ? AND id > ?))"
            });
            args.push(rusqlite::types::Value::Real(a.time));
            args.push(rusqlite::types::Value::Real(a.time));
            args.push(a.id.clone().into());
        }
        let filter = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
        let order = if previous { "time_created ASC, id DESC" } else { "time_created DESC, id ASC" };
        args.push(input.limit.unwrap_or(LIST_LIMIT).into());
        let sql = format!("SELECT {COLUMNS} FROM blob_v2{filter} ORDER BY {order} LIMIT ?");
        let mut data: Vec<Info> = self
            .db
            .with(|c| {
                let mut s = c.prepare(&sql)?;
                let rows = s.query_map(rusqlite::params_from_iter(args.iter()), row)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default();
        if previous {
            data.reverse();
        }
        let cursor = |info: &Info, previous: bool| {
            Anchor { session_id: session_id.clone(), mime: mime.clone(), time: info.time_created as f64, id: info.id.clone(), previous }
                .encode()
        };
        let previous = data.first().map(|b| cursor(b, true));
        let next = data.last().map(|b| cursor(b, false));
        Ok(Page { data, previous, next })
    }

    /// `content`: the blob and its file; missing when there is no row or its file is gone.
    pub fn content(&self, id: &str) -> Result<(Info, PathBuf), NotFound> {
        let info = self.get(id)?;
        let path = directory(&self.data).join(&info.hash);
        if !path.is_file() {
            return Err(NotFound { id: id.to_string() });
        }
        Ok((info, path))
    }

    /// `update`: replaces the name or metadata given; the bytes and what was read from them never change.
    pub fn update(&self, id: &str, name: Option<String>, metadata: Option<Value>) -> Result<Info, NotFound> {
        if name.is_none() && metadata.is_none() {
            return self.get(id);
        }
        if !valid_id(id) {
            return Err(NotFound { id: id.to_string() });
        }
        let mut sets = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(n) = name {
            sets.push("name = ?");
            args.push(n.into());
        }
        if let Some(m) = metadata {
            sets.push("metadata = ?");
            args.push(m.to_string().into());
        }
        sets.push("time_updated = ?");
        args.push(oc_storage::db::now_ms().into());
        args.push(id.to_string().into());
        let sql = format!("UPDATE blob_v2 SET {} WHERE id = ? RETURNING {COLUMNS}", sets.join(", "));
        self.db
            .with(|c| c.query_row(&sql, rusqlite::params_from_iter(args.iter()), row).optional())
            .ok()
            .flatten()
            .ok_or_else(|| NotFound { id: id.to_string() })
    }

    /// `remove`: deletes the row, and the file when no other row shares its bytes, in one write transaction with the
    /// check, so a write of the same bytes can't land between them and lose its file. A blob a session still
    /// references stays (2.6.4).
    pub fn remove(&self, id: &str) -> Result<(), RemoveError> {
        let missing = || RemoveError::NotFound(NotFound { id: id.to_string() });
        if !valid_id(id) {
            return Err(missing());
        }
        let dir = directory(&self.data);
        let removed = self.db.immediate(|c| {
            let shown = c.query_row("SELECT blob_id FROM blob_ref_v2 WHERE blob_id = ? LIMIT 1", [id], |_| Ok(())).optional()?;
            if shown.is_some() {
                return Ok(Err(RemoveError::InUse { id: id.to_string() }));
            }
            let Some(hash) =
                c.query_row("DELETE FROM blob_v2 WHERE id = ? RETURNING hash", [id], |r| r.get::<_, String>(0)).optional()?
            else {
                return Ok(Err(missing()));
            };
            let shared = c.query_row("SELECT id FROM blob_v2 WHERE hash = ? LIMIT 1", [&hash], |_| Ok(())).optional()?;
            if shared.is_none() {
                oc_storage::blob_files::unlink(&dir.join(&hash));
            }
            Ok(Ok(()))
        });
        match removed {
            Ok(result) => result,
            Err(e) => {
                tracing::warn!(id, error = %e, "blob remove failed");
                Err(missing())
            }
        }
    }

    /// `write`: stores the stream as a new blob, flushed to disk before it returns. A failed write leaves no blob.
    pub async fn write<E>(
        &self,
        mut stream: impl Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        options: WriteOptions,
    ) -> Result<Info, WriteError<E>> {
        let id = create_id();
        let unavailable =
            |cause: &dyn std::fmt::Display| WriteError::Unavailable(format!("Could not store blob {id}: {cause}"));
        let dir = directory(&self.data);
        let part = dir.join(format!("{id}.part"));
        let written = async {
            tokio::fs::create_dir_all(&dir).await.map_err(|e| unavailable(&e))?;
            let mut open = tokio::fs::OpenOptions::new();
            open.write(true).create(true).truncate(true);
            #[cfg(unix)]
            open.mode(0o600);
            let mut file = open.open(&part).await.map_err(|e| unavailable(&e))?;
            let mut hash = Sha256::new();
            let mut head: Vec<u8> = Vec::with_capacity(64);
            let mut total: u64 = 0;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(WriteError::Stream)?;
                file.write_all(&chunk).await.map_err(|e| unavailable(&e))?;
                hash.update(&chunk);
                if head.len() < 64 {
                    head.extend_from_slice(&chunk[..chunk.len().min(64 - head.len())]);
                }
                total += chunk.len() as u64;
            }
            file.sync_all().await.map_err(|e| unavailable(&e))?;
            drop(file);
            let mime = oc_ai::media::detect_media_type(&head)
                .map(str::to_string)
                .or(options.mime.clone())
                .unwrap_or_else(|| "application/octet-stream".into());
            let now = oc_storage::db::now_ms();
            let info = Info {
                id: id.clone(),
                session_id: options.session_id.clone(),
                hash: hex::encode(hash.finalize()),
                mime,
                bytes: total,
                name: options.name.clone(),
                width: None,
                height: None,
                duration_ms: None,
                metadata: None,
                time_created: now,
                time_updated: now,
            };
            // The row and the file land together.
            self.db
                .immediate(|c| {
                    c.execute(
                        &format!("INSERT INTO blob_v2 ({COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, NULL, NULL, NULL, NULL, ?, ?)"),
                        params![info.id, info.session_id, info.hash, info.mime, info.bytes as i64, info.name, now, now],
                    )?;
                    // A file already there has the same bytes, so the new one is dropped rather than renamed over
                    // it; stored files are read-only (2.6.4).
                    oc_storage::blob_files::BlobFiles::new(&self.data).publish(&part, &info.hash)?;
                    Ok(())
                })
                .map_err(|e| unavailable(&e))?;
            Ok(info)
        }
        .await;
        if written.is_err() {
            let _ = tokio::fs::remove_file(&part).await;
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(parts: &[&[u8]]) -> impl Stream<Item = Result<bytes::Bytes, String>> + Unpin {
        futures::stream::iter(parts.iter().map(|p| Ok(bytes::Bytes::copy_from_slice(p))).collect::<Vec<_>>())
    }

    // A PNG signature and IHDR: enough for the type.
    const PNG: [u8; 24] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 3, 0, 0, 0, 2];

    fn sha256(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn store(dir: &Path) -> Store {
        Store::new(oc_storage::Database::memory().unwrap(), dir.join("data"))
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory(&dir.join("data")))
            .map(|r| r.map(|e| e.unwrap().file_name().into_string().unwrap()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    fn ids(page: &Page) -> Vec<String> {
        page.data.iter().map(|b| b.id.clone()).collect()
    }

    fn opts(session: Option<&str>, name: Option<&str>, mime: Option<&str>) -> WriteOptions {
        WriteOptions { session_id: session.map(String::from), name: name.map(String::from), mime: mime.map(String::from) }
    }

    #[test]
    fn ids_are_strict() {
        let id = create_id();
        assert!(valid_id(&id), "{id}");
        assert!(!valid_id("video_0123456789abABCDEFGHIJKLMN_0"));
        assert!(!valid_id("blob_../../etc/passwd"));
        assert!(!valid_id(&format!("{id}x")));
    }

    // blob-store.test.ts: "stores each blob as a file named by its hash and pages through them".
    #[tokio::test]
    async fn stores_each_blob_as_a_file_named_by_its_hash_and_pages_through_them() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = store(dir.path());
        let session = oc_schema::id::ascending("ses");
        let image = blobs.write(chunks(&[&PNG]), opts(Some(&session), Some("dot.png"), Some("text/plain"))).await.unwrap();
        assert_eq!(
            (image.kind(), image.session_id.as_deref(), image.name.as_deref(), image.mime.as_str(), image.bytes),
            ("image", Some(session.as_str()), Some("dot.png"), "image/png", 24)
        );
        // Written in the same millisecond, the newer blob still lists first: its ID sorts first.
        let large = vec![7u8; 2 * 1024 * 1024];
        let big = blobs.write(chunks(&[&large[..1000], &large[1000..]]), opts(None, None, Some("text/plain"))).await.unwrap();
        assert_eq!((big.kind(), big.mime.as_str(), big.bytes), ("file", "text/plain", large.len() as u64));
        let mut expected = vec![sha256(&large), sha256(&PNG)];
        expected.sort();
        assert_eq!(files(dir.path()), expected);

        let (_, path) = blobs.content(&image.id).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), PNG);
        let (_, path) = blobs.content(&big.id).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), large);

        let by_session = blobs.list(ListInput { session_id: Some(session.clone()), ..Default::default() }).unwrap();
        assert_eq!(ids(&by_session), [image.id.as_str()]);
        let first = blobs.list(ListInput { limit: Some(1), ..Default::default() }).unwrap();
        assert_eq!(ids(&first), [big.id.as_str()]);
        let second = blobs.list(ListInput { cursor: first.next.clone(), ..Default::default() }).unwrap();
        assert_eq!(ids(&second), [image.id.as_str()]);
        let back = blobs.list(ListInput { cursor: second.previous.clone(), ..Default::default() }).unwrap();
        assert_eq!(ids(&back), [big.id.as_str()]);

        let updated = blobs.update(&image.id, None, Some(json!({ "starred": true }))).unwrap();
        assert_eq!(
            (updated.kind(), updated.name.as_deref(), updated.metadata.clone()),
            ("image", Some("dot.png"), Some(json!({ "starred": true })))
        );
        assert!(updated.time_updated >= image.time_updated);

        // A blob whose file is gone reads as missing.
        std::fs::rename(directory(&dir.path().join("data")).join(sha256(&large)), dir.path().join("moved")).unwrap();
        assert!(blobs.content(&big.id).is_err());

        blobs.remove(&big.id).unwrap();
        assert!(blobs.get(&big.id).is_err());
        blobs.remove(&image.id).unwrap();
        assert!(files(dir.path()).is_empty());
        assert_eq!(blobs.remove(&image.id), Err(RemoveError::NotFound(NotFound { id: image.id.clone() })));
    }

    // "filters the list by a mime prefix, and a cursor keeps the filter".
    #[tokio::test]
    async fn filters_the_list_by_a_mime_prefix_and_a_cursor_keeps_the_filter() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = store(dir.path());
        let write = |mime: &'static str| {
            let blobs = blobs.clone();
            async move { blobs.write(chunks(&[&[1, 2, 3]]), opts(None, None, Some(mime))).await.unwrap() }
        };
        let older = write("video/mp4").await;
        let image = blobs.write(chunks(&[&PNG]), WriteOptions::default()).await.unwrap();
        write("audio/mpeg").await;
        let newer = write("video/webm").await;
        write("Video/MP4").await;
        let odd = write("text/x-%*").await;
        let list = |mime: Option<&str>, limit: Option<i64>, cursor: Option<String>| {
            blobs.list(ListInput { mime: mime.map(String::from), limit, cursor, ..Default::default() }).unwrap()
        };
        assert_eq!(ids(&list(Some("image/png"), None, None)), [image.id.as_str()]);
        assert_eq!(ids(&list(Some("text/x-%*"), None, None)), [odd.id.as_str()]);
        assert!(list(Some("%"), None, None).data.is_empty());
        assert!(list(Some("*"), None, None).data.is_empty());
        let first = list(Some("video/"), Some(1), None);
        assert_eq!(ids(&first), [newer.id.as_str()]);
        let second = list(Some("image/"), None, first.next.clone());
        assert_eq!(ids(&second), [older.id.as_str()]);
        assert!(list(None, None, second.next.clone()).data.is_empty());
        assert_eq!(blobs.list(ListInput { cursor: Some("nope".into()), ..Default::default() }), Err(InvalidCursor));
    }

    // "blobs with the same bytes share one file until the last is removed".
    #[tokio::test]
    async fn blobs_with_the_same_bytes_share_one_file_until_the_last_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = store(dir.path());
        let cat = opts(Some(&oc_schema::id::ascending("ses")), Some("cat.png"), None);
        let first = blobs.write(chunks(&[&PNG]), cat).await.unwrap();
        let kitten = opts(Some(&oc_schema::id::ascending("ses")), Some("kitten.png"), None);
        let second = blobs.write(chunks(&[&PNG]), kitten).await.unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(second.name.as_deref(), Some("kitten.png"));
        assert_eq!(files(dir.path()), [sha256(&PNG)]);
        blobs.remove(&first.id).unwrap();
        assert_eq!(std::fs::read(blobs.content(&second.id).unwrap().1).unwrap(), PNG);
        blobs.remove(&second.id).unwrap();
        assert!(files(dir.path()).is_empty());
    }

    // "never ... deletes one a message shows" (2.6.4): a blob a session references can't be removed directly.
    #[tokio::test]
    async fn a_blob_a_session_references_is_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = store(dir.path());
        let shown = blobs.write(chunks(&[&PNG]), WriteOptions::default()).await.unwrap();
        blobs
            .db
            .with(|c| {
                c.execute_batch(
                    "PRAGMA foreign_keys = OFF;
                     INSERT INTO blob_ref_v2 (session_id, message_id, blob_id, seq) VALUES ('ses_shown', 'msg_shown', '__ID__', 1);
                     PRAGMA foreign_keys = ON;"
                        .replace("__ID__", &shown.id)
                        .as_str(),
                )
            })
            .unwrap();
        assert_eq!(blobs.remove(&shown.id), Err(RemoveError::InUse { id: shown.id.clone() }));
        assert_eq!(blobs.remove(&shown.id).unwrap_err().to_string(), format!("Blob {} is still referenced by a session", shown.id));
        assert_eq!(files(dir.path()), [sha256(&PNG)]);
        blobs.db.with(|c| c.execute("DELETE FROM blob_ref_v2", [])).unwrap();
        blobs.remove(&shown.id).unwrap();
        assert!(files(dir.path()).is_empty());
    }

    // "a failed write leaves no blob".
    #[tokio::test]
    async fn a_failed_write_leaves_no_blob() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = store(dir.path());
        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(vec![0u8; 1024])), Err("broken".to_string())]);
        assert_eq!(blobs.write(stream, WriteOptions::default()).await, Err(WriteError::Stream("broken".to_string())));
        assert!(blobs.list(ListInput::default()).unwrap().data.is_empty());
        assert!(files(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn sniffs_the_type_and_shapes_the_info_by_it() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = store(dir.path());
        let mp4 = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2";
        let info = blobs.write(chunks(&[mp4]), opts(None, Some("clip.mp4"), Some("text/plain"))).await.unwrap();
        assert_eq!(info.mime, "video/mp4");
        let v = info.to_value();
        assert_eq!(v.as_object().unwrap().keys().collect::<Vec<_>>(), ["type", "id", "mime", "bytes", "name", "time"]);
        assert_eq!(v["type"], "video");
        let text = blobs.write(chunks(&[b"words"]), WriteOptions::default()).await.unwrap();
        assert_eq!((text.kind(), text.mime.as_str()), ("file", "application/octet-stream"));
    }
}
