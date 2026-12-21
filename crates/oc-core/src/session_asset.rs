//! Session assets (2.6.4 `core/src/session/asset.ts`, #69730, behind `session_asset`): an index of the images, videos,
//! audio files and documents a session shows, kept in the `session_asset` table. It follows only the sessions a client
//! listed since this process started, from their durable events; any other session catches up when it is listed, so
//! the index is correct for sessions from before it and after a restart. Each followed session has its own writer and
//! its own events, so a slow environment holds up only its own session. Changes reach clients as the ephemeral
//! `session.asset.added`, `session.asset.updated` and `session.asset.removed` events; a staged revert hides its message
//! and what follows, and a committed one removes the rows of the messages it deleted.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use futures::StreamExt;
use indexmap::{IndexMap, IndexSet};
use oc_machine::path::Rules;
use oc_storage::Database;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::asset_media::{self, AssetType, asset_mime, asset_type, file_url_path, network_path, path_flavor};
use crate::bus::{Bus, Event};

/// The page size when a list names none.
pub const DEFAULT_LIMIT: usize = 100;
/// How long one file check may take before its environment counts as not answering.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// How long events leave files alone that could not be checked while their environment was ready. A list doesn't wait.
pub const RETRY_AFTER: i64 = 30_000;
/// A part holds fewer items than this.
const SLOTS: i64 = 1_000_000;
/// Ids per `IN (...)` query.
const BATCH: usize = 500;

const GENERATORS: [&str; 4] = ["generate_image", "experimental_image_generate", "generate_video", "experimental_video_generate"];

/// A run that ends settles the reply it was writing, which no step ended.
const SETTLING: [&str; 3] = ["session.execution.succeeded", "session.execution.failed", "session.execution.interrupted"];

// ---- environments ---------------------------------------------------------------------------------------------

/// Whether an environment answers now (`Environments.availability`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Ready,
    /// It can't answer without being woken, as a cold sandbox.
    Cold,
    Unavailable,
}

/// What a path is, a final symlink followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileInfo {
    pub kind: Kind,
    pub size: u64,
}

/// Why a path could not be checked (`Environment.NotFound`, `WrongKind`, `Failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckError {
    NotFound,
    WrongKind,
    /// The environment refused (a path too long, unreadable or looping) or, `transient`, could not answer.
    Failed { transient: bool },
}

/// Where a session's files are checked: the server's own disk, or a workspace sandbox or paired machine.
#[async_trait]
pub trait AssetEnvironment: Send + Sync {
    /// Whether `~` resolves here at all (`environment.home`).
    fn has_home(&self) -> bool {
        true
    }
    /// The home folder, or nothing when the lookup failed.
    async fn home(&self) -> Option<String>;
    /// `environment.available`: a refusal from an environment that can take work names no file there.
    fn available(&self) -> bool {
        true
    }
    /// What `path` is, a final symlink followed.
    async fn stat(&self, path: &str) -> Result<FileInfo, CheckError>;
}

/// `Environments`: each environment ID's availability and handle.
#[async_trait]
pub trait AssetEnvironments: Send + Sync {
    async fn availability(&self, id: &str) -> Availability;
    async fn get(&self, id: &str) -> Option<Arc<dyn AssetEnvironment>>;
}

/// The server's own disk (`Environment.local`).
pub struct LocalEnvironment {
    pub home: String,
}

#[async_trait]
impl AssetEnvironment for LocalEnvironment {
    async fn home(&self) -> Option<String> {
        Some(self.home.clone())
    }

    async fn stat(&self, path: &str) -> Result<FileInfo, CheckError> {
        match tokio::fs::metadata(path).await {
            Ok(meta) => Ok(FileInfo {
                kind: if meta.is_file() {
                    Kind::File
                } else if meta.is_dir() {
                    Kind::Directory
                } else {
                    Kind::Other
                },
                size: meta.len(),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(CheckError::NotFound),
            Err(_) => Err(CheckError::Failed { transient: false }),
        }
    }
}

/// This server's environments: its own disk. It registers no workspace provider and keeps sessions off paired
/// machines, so any other environment a session names is unavailable: what its messages hold still lists, and the
/// files they name are not checked.
pub struct ServerEnvironments {
    pub home: String,
}

#[async_trait]
impl AssetEnvironments for ServerEnvironments {
    async fn availability(&self, id: &str) -> Availability {
        if id == oc_machine::path::LOCAL { Availability::Ready } else { Availability::Unavailable }
    }

    async fn get(&self, id: &str) -> Option<Arc<dyn AssetEnvironment>> {
        (id == oc_machine::path::LOCAL).then(|| Arc::new(LocalEnvironment { home: self.home.clone() }) as Arc<dyn AssetEnvironment>)
    }
}

// ---- rows -------------------------------------------------------------------------------------------------------

/// A `session_asset` row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: String,
    pub session_id: String,
    pub message_id: String,
    pub seq: i64,
    pub position: i64,
    pub call_id: Option<String>,
    pub source: String,
    pub kind: String,
    pub mime: String,
    pub name: Option<String>,
    pub key: String,
    pub blob_id: Option<String>,
    pub path: Option<String>,
    pub environment_id: Option<String>,
    pub bytes: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_ms: Option<i64>,
    pub text: Option<String>,
    pub time_created: i64,
    pub time_updated: i64,
}

const COLUMNS: &str = "id, session_id, message_id, seq, position, call_id, source, type, mime, name, key, blob_id, path, \
                       environment_id, bytes, width, height, duration_ms, text, time_created, time_updated";

impl Row {
    fn read(r: &rusqlite::Row) -> rusqlite::Result<Row> {
        Ok(Row {
            id: r.get(0)?,
            session_id: r.get(1)?,
            message_id: r.get(2)?,
            seq: r.get(3)?,
            position: r.get(4)?,
            call_id: r.get(5)?,
            source: r.get(6)?,
            kind: r.get(7)?,
            mime: r.get(8)?,
            name: r.get(9)?,
            key: r.get(10)?,
            blob_id: r.get(11)?,
            path: r.get(12)?,
            environment_id: r.get(13)?,
            bytes: r.get(14)?,
            width: r.get(15)?,
            height: r.get(16)?,
            duration_ms: r.get(17)?,
            text: r.get(18)?,
            time_created: r.get(19)?,
            time_updated: r.get(20)?,
        })
    }

    /// Every column the index sets but the keys and `time_updated` (`COMPARED`).
    fn same(&self, next: &Row) -> bool {
        self.seq == next.seq
            && self.position == next.position
            && self.call_id == next.call_id
            && self.source == next.source
            && self.kind == next.kind
            && self.mime == next.mime
            && self.name == next.name
            && self.key == next.key
            && self.blob_id == next.blob_id
            && self.path == next.path
            && self.bytes == next.bytes
            && self.width == next.width
            && self.height == next.height
            && self.duration_ms == next.duration_ms
            && self.text == next.text
            && self.environment_id == next.environment_id
            && self.time_created == next.time_created
    }

    /// `SessionAsset.Info`.
    pub fn info(&self) -> Value {
        let mut out = serde_json::Map::new();
        out.insert("id".into(), json!(self.id));
        out.insert("sessionID".into(), json!(self.session_id));
        out.insert("messageID".into(), json!(self.message_id));
        if let Some(call) = &self.call_id {
            out.insert("callID".into(), json!(call));
        }
        out.insert("source".into(), json!(self.source));
        out.insert("type".into(), json!(self.kind));
        out.insert("mime".into(), json!(self.mime));
        if let Some(name) = &self.name {
            out.insert("name".into(), json!(name));
        }
        out.insert("key".into(), json!(self.key));
        if let Some(blob) = &self.blob_id {
            out.insert("blobID".into(), json!(blob));
        }
        if let Some(path) = &self.path {
            out.insert("path".into(), json!(path));
        }
        if let Some(environment) = &self.environment_id {
            out.insert("environmentID".into(), json!(environment));
        }
        if let Some(bytes) = self.bytes {
            out.insert("bytes".into(), json!(bytes));
        }
        if let (Some(width), Some(height)) = (self.width, self.height) {
            out.insert("size".into(), json!({ "width": width, "height": height }));
        }
        if let Some(duration) = self.duration_ms {
            out.insert("durationMs".into(), json!(duration));
        }
        if let Some(text) = &self.text {
            out.insert("text".into(), json!(text));
        }
        out.insert("time".into(), json!({ "created": self.time_created, "updated": self.time_updated }));
        Value::Object(out)
    }
}

/// What a write changed.
#[derive(Debug, Default)]
struct Diff {
    added: Vec<Row>,
    updated: Vec<Row>,
    removed: Vec<Row>,
}

// ---- extraction -------------------------------------------------------------------------------------------------

/// One asset a message shows, before its bytes or file are looked up.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub slot: String,
    /// Where it is in its message, from its part's index and its own within the part, so it never moves.
    pub position: i64,
    pub source: &'static str,
    pub kind: AssetType,
    pub mime: String,
    pub name: Option<String>,
    pub call_id: Option<String>,
    /// The SHA-256 of its bytes, stored or inline.
    pub hash: Option<String>,
    pub bytes: Option<i64>,
    /// The paths it may be at, most likely first.
    pub candidates: Option<Vec<String>>,
    /// How a reply named it, as written.
    pub text: Option<String>,
}

fn ordinal(part: usize, item: usize) -> i64 {
    part as i64 * SLOTS + item as i64
}

fn s<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `Buffer.from(text, "base64")`: whitespace and other characters are skipped, URL-safe letters count, and decoding
/// stops at padding.
pub fn node_base64(text: &str) -> Vec<u8> {
    let mut clean: Vec<u8> = Vec::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'=' => break,
            b'-' => clean.push(b'+'),
            b'_' => clean.push(b'/'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => clean.push(b),
            _ => {}
        }
    }
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    engine.decode(&clean).unwrap_or_default()
}

/// `SessionStored.Ref`: `media:` and 64 lowercase hex digits.
fn is_media_ref(uri: &str) -> bool {
    oc_storage::stored::is_media_ref(uri)
}

/// A `file:` URL's path in the server's own flavor, so it keys the same file as a path written out does.
fn local_file(uri: &str, directory: &str) -> Option<String> {
    if !uri.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("file:")) {
        return None;
    }
    let file = file_url_path(uri)?;
    Some(path_flavor(directory).resolve(directory, &file))
}

/// `EnvironmentPath.isHomePath`.
fn is_home_path(written: &str, flavor: Rules) -> bool {
    written == "~" || written.starts_with("~/") || (flavor.windows && written.starts_with("~\\"))
}

/// `extract`: the assets a message shows, in order. Reads nothing: bytes, blobs and files are looked up afterwards.
/// `message` is a decoded message (`{id, type, ...}`), its stored refs kept.
pub fn extract(message: &Value, directory: &str, home: Option<&str>) -> Vec<Draft> {
    let flavor = path_flavor(directory);
    // A UNC path, a device path or a protocol-relative URL names another host, which a check would contact, whatever
    // named it: only the session's own folder may be on one. What is left with no path and no bytes shows nothing.
    let reachable = |file: &str| {
        if !network_path(file) {
            return true;
        }
        network_path(directory) && asset_media::inside(flavor, directory, file)
    };
    drafts_of(message, directory, home)
        .into_iter()
        .filter_map(|mut draft| {
            let Some(candidates) = draft.candidates.take() else { return Some(draft) };
            let candidates: Vec<String> = candidates.into_iter().filter(|c| reachable(c)).collect();
            if !candidates.is_empty() {
                draft.candidates = Some(candidates);
                return Some(draft);
            }
            // Its bytes still show, and as it names no file there is nothing to check.
            draft.hash.is_some().then_some(draft)
        })
        .collect()
}

/// `nestedFile`: a completed `read` or `write` call within Code Mode's `execute`, with a string path.
fn nested_file(call: &Value) -> Option<(&str, &str)> {
    let tool = s(call, "tool").filter(|tool| matches!(*tool, "read" | "write"))?;
    if s(call, "status") != Some("completed") {
        return None;
    }
    Some((tool, s(call.get("input")?, "path")?))
}

fn drafts_of(message: &Value, directory: &str, home: Option<&str>) -> Vec<Draft> {
    match s(message, "type") {
        Some("user") => {
            let mut out = Vec::new();
            if let Some(files) = message.get("files").and_then(Value::as_array) {
                for (index, file) in files.iter().enumerate() {
                    let mime = s(file, "mime").unwrap_or_default();
                    let name = s(file, "name");
                    let Some(kind) = asset_type(mime, name) else { continue };
                    let (hash, bytes) = match file.get("uri") {
                        Some(uri) => {
                            let uri = uri.as_str().unwrap_or_default();
                            (uri.strip_prefix("media:").unwrap_or(uri).to_string(), None)
                        }
                        None => {
                            let bytes = node_base64(s(file, "data").unwrap_or_default());
                            (sha256(&bytes), Some(bytes.len() as i64))
                        }
                    };
                    // The file it was read from, while it is still there, gives it the file's key, as a reply naming it
                    // later has.
                    let source = file.get("source");
                    let from = match source.and_then(|source| s(source, "type")) {
                        Some("uri") => source.and_then(|source| s(source, "uri")).and_then(|uri| local_file(uri, directory)),
                        _ => None,
                    };
                    out.push(Draft {
                        slot: format!("file:{index}"),
                        position: ordinal(0, index),
                        source: "user",
                        kind,
                        mime: mime.to_string(),
                        name: name.map(str::to_string),
                        call_id: None,
                        hash: Some(hash),
                        bytes,
                        candidates: from.map(|from| vec![from]),
                        text: None,
                    });
                }
            }
            out.extend(attachments(message.get("metadata"), directory));
            out
        }
        Some("synthetic") => generated(s(message, "text").unwrap_or_default(), message.get("metadata")),
        Some("assistant") => assistant(message, directory, home),
        _ => Vec::new(),
    }
}

fn assistant(message: &Value, directory: &str, home: Option<&str>) -> Vec<Draft> {
    let flavor = path_flavor(directory);
    // A machine-qualified path is never a relative path on this machine.
    let resolve = |name: &str| -> Option<String> {
        if is_home_path(name, flavor) {
            return home.map(|home| flavor.join(home, &name[1..]));
        }
        if oc_machine::path::parse(name).is_some() || name.contains("://") {
            return None;
        }
        Some(flavor.resolve(directory, name))
    };
    let empty = Vec::new();
    let content = message.get("content").and_then(Value::as_array).unwrap_or(&empty);
    let mut out: Vec<Draft> = Vec::new();
    for (at, part) in content.iter().enumerate() {
        // A failed call's output isn't something the session made.
        if s(part, "type") != Some("tool") {
            continue;
        }
        let Some(state) = part.get("state") else { continue };
        if s(state, "status") != Some("completed") {
            continue;
        }
        let part_id = s(part, "id").unwrap_or_default();
        let part_name = s(part, "name").unwrap_or_default();
        let input = state.get("input").cloned().unwrap_or(Value::Null);
        let named = ["path", "filePath", "file_path"].iter().find_map(|key| s(&input, key));
        let source = if GENERATORS.contains(&part_name) { "generated" } else { "tool" };
        let items = state.get("content").and_then(Value::as_array).unwrap_or(&empty);
        // Code Mode flattens file results onto execute. Read preserves its input path in the file name, so join by
        // that name, never by the order parallel calls completed.
        let calls = if part_name == "execute" {
            state.get("metadata").and_then(|m| m.get("toolCalls")).and_then(Value::as_array)
        } else {
            None
        };
        let nested: Vec<(usize, &str, &str)> = calls
            .map(|calls| {
                calls.iter().enumerate().filter_map(|(index, call)| nested_file(call).map(|(tool, path)| (index, tool, path))).collect()
            })
            .unwrap_or_default();
        let reads: HashSet<&str> = nested.iter().filter(|(_, tool, _)| *tool == "read").map(|(_, _, path)| *path).collect();
        let direct = if part_name == "read" { named.and_then(&resolve) } else { None };
        let mut files: Vec<Draft> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if s(item, "type") != Some("file") {
                continue;
            }
            let mime = s(item, "mime").unwrap_or_default();
            let name = s(item, "name");
            let Some(kind) = asset_type(mime, name) else { continue };
            let target = match name {
                Some(name) if !name.is_empty() && reads.contains(name) => resolve(name),
                _ => direct.clone(),
            };
            let common = Draft {
                slot: format!("tool:{part_id}:{index}"),
                position: ordinal(at, index),
                source,
                kind,
                mime: mime.to_string(),
                name: name.map(str::to_string),
                call_id: Some(part_id.to_string()),
                hash: None,
                bytes: None,
                candidates: None,
                text: None,
            };
            // What `read` shows is a file: its appearances share the file's key, and it stays current.
            let read = target.map(|target| vec![target]);
            let uri = s(item, "uri").unwrap_or_default();
            // Any tool may return a URI, so a malformed `media:` one falls through to name nothing.
            if is_media_ref(uri) {
                files.push(Draft { candidates: read, hash: Some(uri["media:".len()..].to_string()), ..common });
                continue;
            }
            if let Some(data) = data_uri_base64(uri) {
                let bytes = node_base64(data);
                files.push(Draft { candidates: read, hash: Some(sha256(&bytes)), bytes: Some(bytes.len() as i64), ..common });
                continue;
            }
            if let Some(file) = local_file(uri, directory) {
                files.push(Draft { candidates: Some(vec![file]), ..common });
            }
        }
        // A document read as text has no file item; the completed call is its only record.
        let path_draft = |tool: &str, path: &str, index: Option<usize>| -> Option<Draft> {
            let mime = asset_mime(path, flavor)?;
            let kind = asset_type(mime, None)?;
            if tool == "read" && kind != AssetType::Document {
                return None;
            }
            let target = resolve(path)?;
            let slot = format!("{}:{part_id}", if tool == "read" { "read" } else { "written" });
            Some(Draft {
                slot: match index {
                    None => slot,
                    Some(index) => format!("{slot}:{index}"),
                },
                position: ordinal(at, items.len() + index.unwrap_or(0)),
                source: if tool == "read" { "tool" } else { "written" },
                kind,
                mime: mime.to_string(),
                name: None,
                call_id: Some(part_id.to_string()),
                hash: None,
                bytes: None,
                candidates: Some(vec![target]),
                text: None,
            })
        };
        if part_name == "execute" {
            let returned: HashSet<Option<String>> = files.iter().map(|file| file.name.clone()).collect();
            out.extend(files);
            for (index, tool, path) in &nested {
                if *tool == "read" && returned.contains(&Some(path.to_string())) {
                    continue;
                }
                out.extend(path_draft(*tool, *path, Some(*index)));
            }
            continue;
        }
        match named {
            Some(named) if part_name == "write" => {
                out.extend(files);
                out.extend(path_draft("write", named, None));
            }
            Some(named) if part_name == "read" && files.is_empty() => out.extend(path_draft("read", named, None)),
            _ => out.extend(files),
        }
    }
    // A reply is read once it is finished, not while it streams.
    if message.get("time").and_then(|time| time.get("completed")).is_none_or(Value::is_null) {
        return out;
    }
    let texts: Vec<(&str, usize)> = content
        .iter()
        .enumerate()
        .filter(|(_, part)| s(part, "type") == Some("text"))
        .map(|(at, part)| (s(part, "text").unwrap_or_default(), at))
        .collect();
    let only: Vec<&str> = texts.iter().map(|(text, _)| *text).collect();
    for (part, mentions) in asset_media::mentioned_assets(&only, directory, home).into_iter().enumerate() {
        for (index, mention) in mentions.into_iter().enumerate() {
            let Some(kind) = asset_type(mention.mime, None) else { continue };
            out.push(Draft {
                slot: format!("text:{part}:{index}"),
                position: ordinal(texts[part].1, index),
                source: "reply",
                kind,
                mime: mention.mime.to_string(),
                name: None,
                call_id: None,
                hash: None,
                bytes: None,
                candidates: Some(mention.candidates),
                text: Some(mention.text),
            });
        }
    }
    out
}

/// `/^data:[^,]*;base64,(.+)$/s`.
fn data_uri_base64(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix("data:")?;
    let comma = rest.find(',')?;
    if !rest[..comma].ends_with(";base64") {
        return None;
    }
    let data = &rest[comma + 1..];
    (!data.is_empty()).then_some(data)
}

/// Desktop sends a file the model can't take inline, as a video or one over 20 MB, as a path on the server, listed in
/// the message's metadata. A malformed entry is skipped rather than the rest.
fn attachments(metadata: Option<&Value>, directory: &str) -> Vec<Draft> {
    let Some(listed) = metadata.and_then(|m| m.get("attachments")).and_then(Value::as_array) else { return Vec::new() };
    let mut out = Vec::new();
    for (index, entry) in listed.iter().enumerate() {
        let (Some(name), Some(mime), Some(path)) = (s(entry, "name"), s(entry, "mime"), s(entry, "path")) else { continue };
        // Desktop normalizes text-like path attachments to text/plain, including RTF and SVG.
        let named = if mime == "text/plain" { asset_mime(name, asset_media::host_flavor()) } else { None };
        let mime = match named {
            Some(named @ ("application/rtf" | "image/svg+xml")) => named,
            _ => mime,
        };
        let Some(kind) = asset_type(mime, Some(name)) else { continue };
        out.push(Draft {
            slot: format!("attachment:{index}"),
            position: ordinal(1, index),
            source: "user",
            kind,
            mime: mime.to_string(),
            name: Some(name.to_string()),
            call_id: None,
            hash: None,
            bytes: None,
            candidates: Some(vec![path_flavor(directory).resolve(directory, path)]),
            text: None,
        });
    }
    out
}

static SAVED_IMAGES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?m)Saved (?:image|[0-9]+(?: of [0-9]+)? images): (.+?) \([^()\r\n]+\)(?:\.$|; stopped at )").unwrap()
});
static SAVED_VIDEOS: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)Saved (?:video|[0-9]+ videos): (.+)\.$").unwrap());

/// A notice names the saved files, server paths: `Saved image: <path> (<model>).`, `Saved 2 images: <path>, <path>
/// (<model>).`, `Saved 1 of 2 images: <path> (<model>); stopped at …`, `Saved video: <path>.` or `Saved 2 videos:
/// <path>, <path>.`
fn generated(text: &str, metadata: Option<&Value>) -> Vec<Draft> {
    let source = metadata.and_then(|m| m.get("source"));
    let source = match source {
        Some(Value::String(source)) => source.clone(),
        _ => String::new(),
    };
    if !GENERATORS.contains(&source.as_str()) || metadata.and_then(|m| s(m, "state")) != Some("completed") {
        return Vec::new();
    }
    let images = SAVED_IMAGES.captures(text).and_then(|c| c.get(1)).map(|m| m.as_str());
    let videos = SAVED_VIDEOS.captures(text).and_then(|c| c.get(1)).map(|m| m.as_str());
    let listed = images.or(videos).map(|list| list.split(", ").collect::<Vec<_>>()).unwrap_or_default();
    listed
        .into_iter()
        .filter(|file| {
            let b = file.as_bytes();
            file.starts_with('/') || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
        })
        .enumerate()
        .map(|(index, file)| {
            // Only media is generated: a name with another extension is taken for what the notice says it saved.
            let named = asset_mime(file, path_flavor(file));
            let mime = match named {
                Some(named) if asset_type(named, None) != Some(AssetType::Document) => named,
                _ if images.is_some() => "image/png",
                _ => "video/mp4",
            };
            Draft {
                slot: format!("generated:{index}"),
                position: ordinal(0, index),
                source: "generated",
                kind: asset_type(mime, None).unwrap_or(AssetType::Image),
                mime: mime.to_string(),
                name: None,
                call_id: None,
                hash: None,
                bytes: None,
                candidates: Some(vec![file.to_string()]),
                text: None,
            }
        })
        .collect()
}

// ---- SQL --------------------------------------------------------------------------------------------------------

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// `namesMedia`: LIKE folds ASCII case, as `.PNG` counts too. The extensions are constants written into the statement.
fn names_media(column: &str) -> String {
    let likes: Vec<String> =
        asset_media::ASSET_EXTENSIONS.iter().map(|(extension, _)| format!("{column} LIKE '%{extension}%'")).collect();
    format!("({})", likes.join(" OR "))
}

fn file_content(column: &str) -> String {
    format!("instr({column}, '\"type\":\"file\"')")
}

// Direct calls use name; Code Mode keeps nested calls in metadata.toolCalls with a tool field.
fn write_call(column: &str) -> String {
    format!("(instr({column}, '\"name\":\"write\"') OR instr({column}, '\"tool\":\"write\"'))")
}

fn read_call(column: &str) -> String {
    format!("(instr({column}, '\"name\":\"read\"') OR instr({column}, '\"tool\":\"read\"'))")
}

/// A `session_message` row being indexed.
struct MessageRow {
    id: String,
    kind: String,
    seq: i64,
    time_created: i64,
    data: String,
}

const MESSAGE_COLUMNS: &str = "id, type, seq, time_created, data";

fn message_row(r: &rusqlite::Row) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow { id: r.get(0)?, kind: r.get(1)?, seq: r.get(2)?, time_created: r.get(3)?, data: r.get(4)? })
}

/// `decodeMessageRowsWithRefs` on one row: its parts folded in and its refs kept; nothing when it doesn't decode.
fn decode(c: &Connection, row: &MessageRow) -> rusqlite::Result<Option<Value>> {
    let mut rows = vec![(row.id.clone(), row.kind.clone(), row.data.clone())];
    oc_storage::stored::keep_refs(c, &mut rows)?;
    let (id, kind, data) = rows.remove(0);
    let Ok(input) = oc_schema::message::row_input(&id, &kind, &data) else { return Ok(None) };
    let value = Value::Object(input);
    let (decodable, _) = oc_storage::stored::without_refs(value.clone());
    if serde_json::from_value::<oc_schema::Message>(decodable).is_err() {
        return Ok(None);
    }
    Ok(Some(value))
}

#[derive(Debug, Clone)]
struct Blob {
    id: String,
    bytes: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    duration_ms: Option<i64>,
    session_id: Option<String>,
}

/// The blob holding each hash's bytes that a message still references, the session's own first.
fn blobs_of(c: &Connection, session: &str, hashes: &[String]) -> rusqlite::Result<HashMap<String, Blob>> {
    let mut found: HashMap<String, Blob> = HashMap::new();
    for chunk in hashes.chunks(BATCH) {
        // One no message references any more waits to be swept.
        let mut statement = c.prepare(&format!(
            "SELECT id, hash, bytes, width, height, duration_ms, session_id FROM blob_v2 WHERE hash IN ({}) \
             AND EXISTS (SELECT 1 FROM blob_ref_v2 WHERE blob_ref_v2.blob_id = blob_v2.id) ORDER BY time_created ASC",
            placeholders(chunk.len())
        ))?;
        let rows = statement.query_map(params_from_iter(chunk.iter()), |r| {
            Ok((
                r.get::<_, String>(1)?,
                Blob {
                    id: r.get(0)?,
                    bytes: r.get(2)?,
                    width: r.get(3)?,
                    height: r.get(4)?,
                    duration_ms: r.get(5)?,
                    session_id: r.get(6)?,
                },
            ))
        })?;
        for row in rows {
            let (hash, blob) = row?;
            let replace = match found.get(&hash) {
                None => true,
                Some(current) => current.session_id.as_deref() != Some(session) && blob.session_id.as_deref() == Some(session),
            };
            if replace {
                found.insert(hash, blob);
            }
        }
    }
    Ok(found)
}

/// The seq a session's staged revert hides from, if it has one.
fn revert_seq(c: &Connection, session: &str) -> rusqlite::Result<Option<i64>> {
    let revert: Option<Option<String>> =
        c.query_row("SELECT revert FROM session_v2 WHERE id = ?", [session], |r| r.get(0)).optional()?;
    let Some(message) = revert
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|revert| s(&revert, "messageID").map(str::to_string))
    else {
        return Ok(None);
    };
    c.query_row("SELECT seq FROM session_message WHERE session_id = ? AND id = ?", params![session, message], |r| r.get(0))
        .optional()
}

fn last_assistant(c: &Connection, session: &str) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT id FROM session_message WHERE session_id = ? AND type = 'assistant' ORDER BY seq DESC LIMIT 1",
        [session],
        |r| r.get(0),
    )
    .optional()
}

/// Replaces the rows of `messages` (every message when `None`) with `next` in one transaction, and returns what
/// changed. Rows that are the same are left alone, so indexing again changes nothing. `unchecked`: messages whose files
/// could not be checked: their rows that name a file keep it. A message that is gone has none.
fn write(
    db: &Database,
    session: &str,
    messages: Option<&[String]>,
    next: Vec<Row>,
    unchecked: Option<&IndexSet<String>>,
) -> anyhow::Result<Diff> {
    let now = oc_schema::id::now_ms() as i64;
    db.transaction(|c| {
        let mut existing: IndexMap<String, Row> = IndexMap::new();
        let mut read = |sql: &str, args: Vec<&str>| -> rusqlite::Result<()> {
            let mut statement = c.prepare(sql)?;
            for row in statement.query_map(params_from_iter(args.iter()), Row::read)? {
                let row = row?;
                existing.insert(row.id.clone(), row);
            }
            Ok(())
        };
        match messages {
            Some(messages) => {
                for chunk in messages.chunks(BATCH) {
                    let mut args = vec![session];
                    args.extend(chunk.iter().map(String::as_str));
                    read(
                        &format!(
                            "SELECT {COLUMNS} FROM session_asset WHERE session_id = ? AND message_id IN ({}) ORDER BY seq, position",
                            placeholders(chunk.len())
                        ),
                        args,
                    )?;
                }
            }
            None => read(&format!("SELECT {COLUMNS} FROM session_asset WHERE session_id = ? ORDER BY seq, position"), vec![session])?,
        }
        let held = |row: &Row| row.path.is_some() && unchecked.is_some_and(|u| u.contains(&row.message_id));
        let wanted: HashSet<&str> = next.iter().map(|row| row.id.as_str()).collect();
        let removed: Vec<Row> = existing.values().filter(|row| !wanted.contains(row.id.as_str()) && !held(row)).cloned().collect();
        let mut diff = Diff { removed, ..Default::default() };
        for mut row in next {
            row.time_updated = now;
            let Some(current) = existing.get(&row.id) else {
                insert(c, &row)?;
                diff.added.push(row);
                continue;
            };
            // Unchecked, a row its file keyed doesn't fall back to the bytes it showed.
            if current.same(&row) || (current.path.is_some() && row.path.is_none() && unchecked.is_some_and(|u| u.contains(&row.message_id))) {
                continue;
            }
            update(c, &row)?;
            diff.updated.push(row);
        }
        for chunk in diff.removed.chunks(BATCH) {
            let ids: Vec<&str> = chunk.iter().map(|row| row.id.as_str()).collect();
            c.execute(&format!("DELETE FROM session_asset WHERE id IN ({})", placeholders(ids.len())), params_from_iter(ids.iter()))?;
        }
        Ok(diff)
    })
}

fn insert(c: &Connection, row: &Row) -> rusqlite::Result<()> {
    c.execute(
        &format!("INSERT INTO session_asset ({COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"),
        params![
            row.id,
            row.session_id,
            row.message_id,
            row.seq,
            row.position,
            row.call_id,
            row.source,
            row.kind,
            row.mime,
            row.name,
            row.key,
            row.blob_id,
            row.path,
            row.environment_id,
            row.bytes,
            row.width,
            row.height,
            row.duration_ms,
            row.text,
            row.time_created,
            row.time_updated
        ],
    )?;
    Ok(())
}

fn update(c: &Connection, row: &Row) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE session_asset SET session_id = ?, message_id = ?, seq = ?, position = ?, call_id = ?, source = ?, type = ?, \
         mime = ?, name = ?, key = ?, blob_id = ?, path = ?, environment_id = ?, bytes = ?, width = ?, height = ?, \
         duration_ms = ?, text = ?, time_created = ?, time_updated = ? WHERE id = ?",
        params![
            row.session_id,
            row.message_id,
            row.seq,
            row.position,
            row.call_id,
            row.source,
            row.kind,
            row.mime,
            row.name,
            row.key,
            row.blob_id,
            row.path,
            row.environment_id,
            row.bytes,
            row.width,
            row.height,
            row.duration_ms,
            row.text,
            row.time_created,
            row.time_updated,
            row.id
        ],
    )?;
    Ok(())
}

// ---- the service ------------------------------------------------------------------------------------------------

/// Where a session's files are. Its environment is left out while it can't answer without being woken, as a cold
/// sandbox: then files are not checked, and the rows they have stay.
struct Placement {
    directory: String,
    environment_id: String,
    environment: Option<Arc<dyn AssetEnvironment>>,
    home: Option<String>,
}

/// A session a client listed.
struct Follow {
    /// One writer per session, so a catch-up and an event never index it at once.
    lock: tokio::sync::Mutex<State>,
    /// Its events not handled yet, in order, and whether a task is handling them.
    queue: parking_lot::Mutex<Queue>,
}

#[derive(Default)]
struct Queue {
    events: VecDeque<Event>,
    draining: bool,
}

#[derive(Default)]
struct State {
    /// The last session event its index reflects.
    seq: Option<i64>,
    /// The messages that name files it could not check, which are checked again once its environment answers.
    unchecked: IndexSet<String>,
    /// When an event may check them again.
    retry_at: i64,
}

struct Indexed {
    diff: Diff,
    unchecked: IndexSet<String>,
}

/// `SessionAsset.ListInput`.
#[derive(Debug, Clone, Default)]
pub struct ListInput {
    pub types: Option<Vec<AssetType>>,
    /// `order: "desc"`: newest first.
    pub desc: bool,
    pub counts: bool,
    pub source: Option<String>,
    pub message_id: Option<String>,
    /// Only the first appearance of each file, by key, whatever the order.
    pub distinct: bool,
    pub limit: Option<usize>,
    /// `<seq>.<position>` of the last row of the previous page.
    pub cursor: Option<String>,
}

/// `SessionAsset.Counts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub image: usize,
    pub video: usize,
    pub audio: usize,
    pub document: usize,
}

/// A page of a session's assets.
#[derive(Debug, Clone, PartialEq)]
pub struct ListResult {
    pub data: Vec<Row>,
    pub next: Option<String>,
    pub counts: Option<Counts>,
}

/// The session asset index (`SessionAsset.Service`).
pub struct SessionAssets {
    db: Database,
    bus: Bus,
    environments: Arc<dyn AssetEnvironments>,
    /// The sessions a client listed since this process started, which events keep current.
    followed: parking_lot::Mutex<HashMap<String, Arc<Follow>>>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    check_timeout: Duration,
    /// A second subscription, read only by a list: the bus sends as it commits, so the events committed before a list
    /// are here even when the listener task hasn't taken them yet.
    pending: parking_lot::Mutex<tokio::sync::broadcast::Receiver<Event>>,
}

impl SessionAssets {
    /// The index over `bus`'s database, listening to its events from now on.
    pub fn start(bus: Bus, environments: Arc<dyn AssetEnvironments>) -> Arc<SessionAssets> {
        Self::start_with(bus, environments, Arc::new(|| oc_schema::id::now_ms() as i64), CHECK_TIMEOUT)
    }

    /// [`Self::start`] with a clock for the retry back-off and a file check time limit (for tests).
    pub fn start_with(
        bus: Bus,
        environments: Arc<dyn AssetEnvironments>,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
        check_timeout: Duration,
    ) -> Arc<SessionAssets> {
        let this = Arc::new(SessionAssets {
            db: bus.db().clone(),
            bus: bus.clone(),
            environments,
            followed: Default::default(),
            clock,
            check_timeout,
            pending: parking_lot::Mutex::new(bus.subscribe()),
        });
        let mut events = bus.subscribe();
        let weak: Weak<SessionAssets> = Arc::downgrade(&this);
        tokio::spawn(async move {
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    // A gap: the next event of each session it touched, or its next list, indexes it again.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                let Some(this) = weak.upgrade() else { return };
                this.receive(event);
            }
        });
        this
    }

    /// Every durable session event of a followed session, so a gap in its sequence is seen.
    fn receive(self: &Arc<Self>, event: Event) {
        let Some(durable) = &event.durable else { return };
        if !event.kind.starts_with("session.") {
            return;
        }
        let session = durable.aggregate_id.clone();
        // A session no client listed changes nothing here.
        let Some(follow) = self.followed.lock().get(&session).cloned() else { return };
        {
            let mut queue = follow.queue.lock();
            queue.events.push_back(event);
            if queue.draining {
                return;
            }
            queue.draining = true;
        }
        let this = self.clone();
        tokio::spawn(async move { this.drain(&session, &follow).await });
    }

    /// Each session's events in order, one session at a time, so a slow check holds up only its own session. Only the
    /// worker removes a failed event; the next event or list recovers from the gap.
    async fn drain(&self, session: &str, follow: &Arc<Follow>) {
        loop {
            {
                let mut queue = follow.queue.lock();
                if queue.events.is_empty() {
                    queue.draining = false;
                    return;
                }
            }
            let mut state = follow.lock.lock().await;
            let event = follow.queue.lock().events.pop_front();
            if let Some(event) = event
                && let Err(error) = self.handle(session, follow, &mut state, &event).await
            {
                // What failed is indexed again on the session's next event or list.
                tracing::warn!(session, error = %error, "could not index session assets");
            }
        }
    }

    fn follow(&self, session: &str) -> Arc<Follow> {
        self.followed
            .lock()
            .entry(session.to_string())
            .or_insert_with(|| Arc::new(Follow { lock: tokio::sync::Mutex::new(State::default()), queue: Default::default() }))
            .clone()
    }

    fn latest(&self, session: &str) -> anyhow::Result<i64> {
        self.db.with(|c| oc_storage::projector::latest_seq(c, session))
    }

    async fn placement(&self, session: &str) -> anyhow::Result<Option<Placement>> {
        let row: Option<(String, Option<String>)> = self.db.with(|c| {
            c.query_row("SELECT directory, workspace_id FROM session_v2 WHERE id = ?", [session], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
        })?;
        let Some((directory, workspace)) = row else { return Ok(None) };
        let environment_id = workspace.unwrap_or_else(|| oc_machine::path::LOCAL.to_string());
        let mut place = Placement { directory, environment_id, environment: None, home: None };
        if self.environments.availability(&place.environment_id).await != Availability::Ready {
            return Ok(Some(place));
        }
        let Some(environment) = self.environments.get(&place.environment_id).await else { return Ok(Some(place)) };
        if environment.has_home() {
            place.home = tokio::time::timeout(self.check_timeout, environment.home()).await.ok().flatten();
        }
        place.environment = Some(environment);
        Ok(Some(place))
    }

    /// A staged revert hides its message and what follows, so a client learns of changes to those rows only once it is
    /// cleared, when it lists again.
    fn publish(&self, session: &str, diff: &Diff) -> anyhow::Result<()> {
        let hidden = self.db.with(|c| revert_seq(c, session))?;
        let shown = |row: &&Row| hidden.is_none_or(|hidden| row.seq < hidden);
        for row in diff.added.iter().filter(shown) {
            self.bus.publish("session.asset.added", json!({ "sessionID": session, "asset": row.info() }), None);
        }
        for row in diff.updated.iter().filter(shown) {
            self.bus.publish("session.asset.updated", json!({ "sessionID": session, "asset": row.info() }), None);
        }
        for row in diff.removed.iter().filter(shown) {
            self.bus.publish("session.asset.removed", json!({ "sessionID": session, "assetID": row.id }), None);
        }
        Ok(())
    }

    /// Sets when events may check `unchecked` again: right away if the environment was cold, else after
    /// [`RETRY_AFTER`].
    fn back_off(&self, state: &mut State, place: &Placement, unchecked: &IndexSet<String>) {
        if place.environment.is_some() && !unchecked.is_empty() {
            state.retry_at = (self.clock)() + RETRY_AFTER;
        }
    }

    /// Indexes messages again, and remembers which of them still name files that could not be checked.
    async fn reindex(&self, session: &str, state: &mut State, place: &Placement, messages: &[String]) -> anyhow::Result<()> {
        let indexed = self.index_messages(session, place, messages).await?;
        self.publish(session, &indexed.diff)?;
        for message in messages {
            if indexed.unchecked.contains(message) {
                state.unchecked.insert(message.clone());
            } else {
                state.unchecked.shift_remove(message);
            }
        }
        self.back_off(state, place, &indexed.unchecked);
        Ok(())
    }

    async fn catch_up(&self, session: &str, state: &mut State, latest: i64) -> anyhow::Result<()> {
        // A move or gap handled during a read may already have caught up past that read's target.
        let current = state.seq.is_some_and(|seq| seq >= latest);
        if current && state.unchecked.is_empty() {
            return Ok(());
        }
        let Some(place) = self.placement(session).await? else {
            // Deleted, as while a list waited for its writer.
            self.followed.lock().remove(session);
            return Ok(());
        };
        // Nothing happened since: only the files that could not be checked are, once the environment answers.
        if current {
            if place.environment.is_some() {
                let messages: Vec<String> = state.unchecked.iter().cloned().collect();
                self.reindex(session, state, &place, &messages).await?;
            }
            return Ok(());
        }
        let indexed = self.index_session(session, &place).await?;
        self.publish(session, &indexed.diff)?;
        state.seq = Some(latest);
        self.back_off(state, &place, &indexed.unchecked);
        state.unchecked = indexed.unchecked;
        Ok(())
    }

    async fn handle(&self, session: &str, follow: &Arc<Follow>, state: &mut State, event: &Event) -> anyhow::Result<()> {
        let Some(durable) = &event.durable else { return Ok(()) };
        if event.kind == "session.deleted" {
            self.followed.lock().remove(session);
            follow.queue.lock().events.clear();
            return Ok(());
        }
        if state.seq.is_some_and(|cursor| durable.seq <= cursor) {
            return Ok(());
        }
        // A gap means an event this process never saw, as one published elsewhere, or an index that failed: index the
        // whole session again. So does a move, as paths resolve against the session's directory.
        if state.seq.is_none_or(|cursor| durable.seq != cursor + 1) || event.kind == "session.moved" {
            let latest = self.latest(session)?;
            return self.catch_up(session, state, latest).await;
        }
        // A run that ends settles the reply it was writing, which no step ended: its text is read now.
        let message = if SETTLING.contains(&event.kind.as_str()) {
            self.db.with(|c| last_assistant(c, session))?
        } else {
            changed_message(event)
        };
        // Files that could not be checked are checked again on a later event once the environment answers, but not
        // more often than RETRY_AFTER while it answers and they still can't be.
        let retry = !state.unchecked.is_empty() && (self.clock)() >= state.retry_at;
        let place = if message.is_some() || retry { self.placement(session).await? } else { None };
        let mut messages: Vec<String> = message.iter().cloned().collect();
        if retry && place.as_ref().is_some_and(|place| place.environment.is_some()) {
            messages.extend(state.unchecked.iter().filter(|id| Some(*id) != message.as_ref()).cloned());
        }
        if let Some(place) = &place
            && !messages.is_empty()
        {
            self.reindex(session, state, place, &messages).await?;
        }
        if event.kind == "session.revert.committed" {
            let diff = self.sweep(session)?;
            self.publish(session, &diff)?;
        }
        state.seq = Some(durable.seq);
        Ok(())
    }

    /// Handles the events queued up to the sequence this read observed, even if the session keeps streaming, then
    /// catches up.
    async fn sync(&self, session: &str, follow: &Arc<Follow>, state: &mut State) -> anyhow::Result<()> {
        let latest = self.latest(session)?;
        self.pull(session, follow, latest);
        loop {
            let front = follow.queue.lock().events.front().cloned();
            let Some(event) = front else { break };
            if event.durable.as_ref().is_none_or(|durable| durable.seq > latest) {
                break;
            }
            self.handle(session, follow, state, &event).await?;
            // A cancelled reader must leave the event for the worker waiting on this lock.
            {
                let mut queue = follow.queue.lock();
                if queue.events.front().is_some_and(|front| Arc::ptr_eq(front, &event)) {
                    queue.events.pop_front();
                }
            }
            if state.seq.is_some_and(|seq| seq >= latest) {
                break;
            }
        }
        self.catch_up(session, state, latest).await
    }

    /// Queues this session's events up to `latest` that the listener task hasn't delivered yet, so a list right after
    /// a commit handles them one by one instead of indexing the whole session again. An event queued twice is skipped
    /// by its sequence; one this subscription lagged past is a gap, as before.
    fn pull(&self, session: &str, follow: &Arc<Follow>, latest: i64) {
        let mut pending = self.pending.lock();
        loop {
            let event = match pending.try_recv() {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => return,
            };
            let Some(durable) = &event.durable else { continue };
            if durable.aggregate_id != session || !event.kind.starts_with("session.") || durable.seq > latest {
                continue;
            }
            let mut queue = follow.queue.lock();
            if !queue.events.iter().any(|queued| queued.durable.as_ref().is_some_and(|d| d.seq == durable.seq)) {
                let at = queue.events.iter().position(|queued| queued.durable.as_ref().is_some_and(|d| d.seq > durable.seq));
                match at {
                    Some(at) => queue.events.insert(at, event),
                    None => queue.events.push_back(event),
                }
            }
        }
    }

    /// The rows a session shows now, oldest first: a staged revert hides its message and everything after it.
    async fn visible(&self, session: &str, filter: &[(&str, &str)]) -> anyhow::Result<Vec<Row>> {
        let follow = self.follow(session);
        {
            let mut state = follow.lock.lock().await;
            self.sync(session, &follow, &mut state).await?;
        }
        // Read now: the revert may have been staged or cleared while the list waited for the session's writer.
        self.db.with(|c| {
            let boundary = revert_seq(c, session)?;
            let mut sql = format!("SELECT {COLUMNS} FROM session_asset WHERE session_id = ?");
            let mut args: Vec<rusqlite::types::Value> = vec![session.to_string().into()];
            if let Some(boundary) = boundary {
                sql.push_str(" AND seq < ?");
                args.push(boundary.into());
            }
            for (column, value) in filter {
                sql.push_str(&format!(" AND {column} = ?"));
                args.push(value.to_string().into());
            }
            sql.push_str(" ORDER BY seq ASC, position ASC");
            let mut statement = c.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(args.iter()), Row::read)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// `SessionAsset.list`: a session's assets, oldest first. Brings the index up to date with the session's events
    /// first, so it is correct for sessions from before the index and after a restart; from then on, events keep it
    /// current.
    pub async fn list(&self, session: &str, input: &ListInput) -> anyhow::Result<ListResult> {
        let mut filter: Vec<(&str, &str)> = Vec::new();
        if let Some(source) = &input.source {
            filter.push(("source", source));
        }
        if let Some(message) = &input.message_id {
            filter.push(("message_id", message));
        }
        let rows = self.visible(session, &filter).await?;
        // A session holds a few hundred at most, so filters, the first appearance of each file and the page are picked
        // here. The first appearance wins whatever the order.
        let distinct: Vec<Row> = if input.distinct {
            let mut seen = HashSet::new();
            rows.into_iter().filter(|row| seen.insert(row.key.clone())).collect()
        } else {
            rows
        };
        let types: Option<HashSet<&str>> =
            input.types.as_ref().filter(|types| !types.is_empty()).map(|types| types.iter().map(|t| t.as_str()).collect());
        let mut ordered: Vec<&Row> = distinct.iter().filter(|row| types.as_ref().is_none_or(|t| t.contains(row.kind.as_str()))).collect();
        if input.desc {
            ordered.reverse();
        }
        // A keyset cursor, so rows added while a client pages neither repeat nor go missing.
        let after: Option<(f64, f64)> = input.cursor.as_ref().and_then(|cursor| {
            let (seq, position) = cursor.split_once('.')?;
            Some((seq.parse().ok()?, position.parse().ok()?))
        });
        let start = match after {
            None => Some(0),
            Some((seq, position)) => ordered.iter().position(|row| {
                let compare = (row.seq as f64).partial_cmp(&seq).unwrap_or(std::cmp::Ordering::Equal).then(
                    (row.position as f64).partial_cmp(&position).unwrap_or(std::cmp::Ordering::Equal),
                );
                if input.desc { compare.is_lt() } else { compare.is_gt() }
            }),
        };
        let limit = input.limit.unwrap_or(DEFAULT_LIMIT);
        let page: Vec<Row> = match start {
            None => Vec::new(),
            Some(start) => ordered.iter().skip(start).take(limit).map(|row| (*row).clone()).collect(),
        };
        let more = start.is_some_and(|start| start + page.len() < ordered.len());
        let next = match page.last() {
            Some(last) if more => Some(format!("{}.{}", last.seq, last.position)),
            _ => None,
        };
        let counts = input.counts.then(|| {
            let count = |kind: &str| distinct.iter().filter(|row| row.kind == kind).count();
            Counts { image: count("image"), video: count("video"), audio: count("audio"), document: count("document") }
        });
        Ok(ListResult { data: page, next, counts })
    }

    /// `SessionAsset.get`: one asset the session shows now: nothing for an unknown ID or one a staged revert hides.
    pub async fn get(&self, session: &str, asset: &str) -> anyhow::Result<Option<Row>> {
        Ok(self.visible(session, &[("id", asset)]).await?.into_iter().next())
    }

    /// Indexes every message of a session that can hold an asset, and drops the rows of every other.
    async fn index_session(&self, session: &str, place: &Placement) -> anyhow::Result<Indexed> {
        let media = names_media("data");
        let rows: Vec<MessageRow> = self.db.with(|c| {
            let parts = format!(
                "SELECT message_id FROM session_part WHERE session_id = ?1 AND ((type = 'tool' AND ({} OR {} OR ({} AND {}))) \
                 OR (type = 'text' AND {media}))",
                file_content("data"),
                write_call("data"),
                read_call("data"),
                media
            );
            let generators: Vec<String> = GENERATORS.iter().map(|name| format!("instr(data, '\"{name}\"')")).collect();
            let sql = format!(
                "SELECT {MESSAGE_COLUMNS} FROM session_message WHERE session_id = ?1 AND (\
                 (type = 'user' AND (instr(data, '\"files\":[{{') OR instr(data, '\"attachments\":['))) \
                 OR (type = 'synthetic' AND ({})) \
                 OR (type = 'assistant' AND ({} OR {} OR {media} OR id IN ({parts})))) ORDER BY seq ASC",
                generators.join(" OR "),
                file_content("data"),
                write_call("data"),
            );
            let mut statement = c.prepare(&sql)?;
            let rows = statement.query_map([session], message_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })?;
        let next = self.asset_rows_of(session, place, &rows).await?;
        let unchecked: IndexSet<String> =
            rows.iter().zip(&next).filter(|(_, (_, checked))| !checked).map(|(row, _)| row.id.clone()).collect();
        let diff = write(&self.db, session, None, next.into_iter().flat_map(|(rows, _)| rows).collect(), Some(&unchecked))?;
        Ok(Indexed { diff, unchecked })
    }

    /// Indexes some messages again; a message that is gone loses its rows.
    async fn index_messages(&self, session: &str, place: &Placement, messages: &[String]) -> anyhow::Result<Indexed> {
        let rows: Vec<MessageRow> = self.db.with(|c| {
            let mut out = Vec::new();
            for chunk in messages.chunks(BATCH) {
                let mut statement = c.prepare(&format!(
                    "SELECT {MESSAGE_COLUMNS} FROM session_message WHERE session_id = ? AND id IN ({}) ORDER BY seq ASC",
                    placeholders(chunk.len())
                ))?;
                let mut args: Vec<&str> = vec![session];
                args.extend(chunk.iter().map(String::as_str));
                out.extend(statement.query_map(params_from_iter(args.iter()), message_row)?.collect::<rusqlite::Result<Vec<_>>>()?);
            }
            Ok(out)
        })?;
        let next = self.asset_rows_of(session, place, &rows).await?;
        let unchecked: IndexSet<String> =
            rows.iter().zip(&next).filter(|(_, (_, checked))| !checked).map(|(row, _)| row.id.clone()).collect();
        let diff = write(&self.db, session, Some(messages), next.into_iter().flat_map(|(rows, _)| rows).collect(), Some(&unchecked))?;
        Ok(Indexed { diff, unchecked })
    }

    /// Drops the rows of messages a committed revert deleted.
    fn sweep(&self, session: &str) -> anyhow::Result<Diff> {
        let gone: Vec<String> = self.db.with(|c| {
            let mut statement = c.prepare(
                "SELECT DISTINCT message_id FROM session_asset WHERE session_id = ? \
                 AND NOT EXISTS (SELECT 1 FROM session_message WHERE session_message.id = session_asset.message_id)",
            )?;
            let rows = statement.query_map([session], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })?;
        if gone.is_empty() {
            return Ok(Diff::default());
        }
        write(&self.db, session, Some(&gone), Vec::new(), None)
    }

    async fn asset_rows_of(&self, session: &str, place: &Placement, rows: &[MessageRow]) -> anyhow::Result<Vec<(Vec<Row>, bool)>> {
        let pending: Vec<_> = rows.iter().map(|row| self.asset_rows(session, place, row)).collect();
        futures::stream::iter(pending)
            .buffered(4)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect()
    }

    /// What one message shows, as rows, and whether every file it names was checked. Corrupt messages show nothing
    /// rather than stopping the index.
    async fn asset_rows(&self, session: &str, place: &Placement, row: &MessageRow) -> anyhow::Result<(Vec<Row>, bool)> {
        let Some(message) = self.db.with(|c| decode(c, row))? else { return Ok((Vec::new(), true)) };
        let drafts = extract(&message, &place.directory, place.home.as_deref());
        let mut hashes: Vec<String> = Vec::new();
        for hash in drafts.iter().filter_map(|draft| draft.hash.clone()) {
            if !hashes.contains(&hash) {
                hashes.push(hash);
            }
        }
        let blobs = if hashes.is_empty() { HashMap::new() } else { self.db.with(|c| blobs_of(c, session, &hashes))? };
        let environment = place.environment.clone();
        // None for a draft whose file could not be checked, as in a cold sandbox or one that stopped answering.
        let checks: Vec<_> = drafts
            .iter()
            .map(|draft| {
                let environment = environment.clone();
                let candidates = draft.candidates.clone();
                async move {
                    match (candidates, environment) {
                        (None, _) => Some(None),
                        (Some(candidates), Some(environment)) => self.find_file(&environment, &candidates).await,
                        (Some(_), None) => None,
                    }
                }
            })
            .collect();
        let resolved: Vec<Option<Option<(String, u64)>>> = futures::stream::iter(checks)
        .buffered(8)
        .collect()
        .await;
        let flavor = path_flavor(&place.directory);
        let mut keys: HashSet<String> = HashSet::new();
        let mut rows = Vec::new();
        for (draft, found) in drafts.iter().zip(&resolved) {
            // Unchecked, a row that names a file keeps what it had, and one with bytes of its own shows them meanwhile.
            if found.is_none() && draft.hash.is_none() {
                continue;
            }
            let file = found.clone().flatten();
            let blob = draft.hash.as_ref().and_then(|hash| blobs.get(hash));
            // A file's appearances share its path, whatever bytes each showed.
            let key = match (&file, &draft.hash) {
                (Some((path, _)), _) => format!("file:{}:{path}", place.environment_id),
                (None, Some(hash)) => format!("sha256:{hash}"),
                (None, None) => continue,
            };
            // A file that is not there shows nothing, and a file the message shows twice shows once.
            if !keys.insert(key.clone()) {
                continue;
            }
            // Code Mode matches returned files to reads by the full input path. Shorten it only for display.
            let name = match &draft.name {
                Some(name) if draft.source == "tool" && !name.is_empty() => Some(flavor.basename(name)),
                other => other.clone(),
            };
            let name = name.or_else(|| file.as_ref().map(|(path, _)| path_flavor(path).basename(path)));
            rows.push(Row {
                id: format!("{}:{}", row.id, draft.slot),
                session_id: session.to_string(),
                message_id: row.id.clone(),
                seq: row.seq,
                position: draft.position,
                call_id: draft.call_id.clone(),
                source: draft.source.to_string(),
                kind: draft.kind.as_str().to_string(),
                mime: draft.mime.clone(),
                name,
                key,
                blob_id: blob.map(|blob| blob.id.clone()),
                path: file.as_ref().map(|(path, _)| path.clone()),
                environment_id: file.as_ref().map(|_| place.environment_id.clone()),
                // The bytes it showed when the message holds them, whether or not they are stored as a blob; else the
                // file's.
                bytes: blob.and_then(|blob| blob.bytes).or(draft.bytes).or(file.as_ref().map(|(_, size)| *size as i64)),
                width: blob.and_then(|blob| blob.width),
                height: blob.and_then(|blob| blob.height),
                duration_ms: blob.and_then(|blob| blob.duration_ms),
                text: draft.text.clone(),
                time_created: row.time_created,
                time_updated: 0,
            });
        }
        // Without a home, even a completed tool or reply naming ~/… can produce no candidates.
        let pending_home = row.kind == "assistant"
            && match &environment {
                None => true,
                Some(environment) => environment.has_home() && place.home.is_none(),
            };
        Ok((rows, !pending_home && resolved.iter().all(Option::is_some)))
    }

    /// The first candidate that is a file in the session's environment, with its size, or nothing when the environment
    /// could not say: it failed, or took longer than the check time limit.
    async fn find_file(&self, environment: &Arc<dyn AssetEnvironment>, candidates: &[String]) -> Option<Option<(String, u64)>> {
        let search = async {
            for candidate in candidates {
                if let Some(info) = file_info(environment.as_ref(), candidate).await?
                    && info.kind == Kind::File
                {
                    return Ok(Some((candidate.clone(), info.size)));
                }
            }
            Ok::<_, ()>(None)
        };
        match tokio::time::timeout(self.check_timeout, search).await {
            Ok(Ok(found)) => Some(found),
            _ => None,
        }
    }
}

/// Follows a final symlink. A path that is missing, not a file, or that the environment refuses, as one too long,
/// unreadable or looping, names no file there, and the next candidate is tried. A dropped link or an environment that
/// can't take work fails: then nothing is known.
async fn file_info(environment: &dyn AssetEnvironment, path: &str) -> Result<Option<FileInfo>, ()> {
    match environment.stat(path).await {
        Ok(info) => Ok(Some(info)),
        Err(CheckError::NotFound | CheckError::WrongKind) => Ok(None),
        Err(CheckError::Failed { transient }) if !transient && environment.available() => Ok(None),
        Err(CheckError::Failed { .. }) => Err(()),
    }
}

/// The message an event may have added media to, or taken it from.
fn changed_message(event: &Event) -> Option<String> {
    let field = |key: &str| event.data.get(key).and_then(Value::as_str).map(str::to_string);
    match event.kind.as_str() {
        "session.synthetic" => Some(oc_schema::id::message_from_event(&event.id)),
        "session.inbox.delivered" => field("inboxID"),
        "session.message.content.updated" => field("messageID"),
        "session.tool.success" | "session.tool.failed" | "session.step.ended" | "session.step.failed" => {
            field("assistantMessageID")
        }
        _ => None,
    }
}
