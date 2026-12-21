//! Context usage and the raw context index (`core/session/context-usage.ts`, 2.4.6 #68429): what the prompt of
//! a session's active epoch holds, per step and per bucket, from the provider's own prompt counts.
//!
//! Each assistant step with usage is a measurement. The parts that went into the prompt since the previous step
//! are estimated from their characters and, when the estimate is plausible, scaled to the provider's own delta, so
//! the buckets add up to what the provider counted. Media is never loaded: a stored blob is sized by its row.
//!
//! The system prompt and tool definitions are the session's own when its location is running (`live`), else
//! rebuilt from the instruction values the session stored (`estimated`).

pub mod classify;

use std::collections::{HashMap, HashSet};

use oc_ai::types::{ContentPart, Message as LlmMessage, Role, ToolContent as LlmToolContent, ToolResultValue};
use oc_schema::message::{AssistantContent, CompactionStatus, ToolState};
use oc_schema::types::{AttachmentSource, FileAttachment, ModelRef};
use oc_schema::Message;
use oc_storage::Database;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::instructions::Source;
pub use classify::GlobalPaths;
use classify::{
    bucket_for_source, classify_synthetic, classify_tool_call, compact, estimate_tokens, is_global_agents_path,
    js_len, js_round, js_slice, prompt_chars_per_token, route_system_update, split_instruction_blocks,
};

// ---- the response (`SessionContextUsage.*`, fields in schema order) -------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ItemRef {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(rename = "messageID", skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(rename = "partID", skip_serializing_if = "Option::is_none")]
    pub part_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "toolName", skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl ItemRef {
    fn new(kind: &'static str) -> ItemRef {
        ItemRef { kind, source: None, message_id: None, part_id: None, index: None, name: None, tool_name: None }
    }

    fn system(source: &str) -> ItemRef {
        ItemRef { source: Some(source.into()), ..ItemRef::new("system") }
    }

    /// `msgRef`
    fn message(id: &str, index: Option<i64>, name: Option<&str>, source: Option<&str>) -> ItemRef {
        ItemRef {
            message_id: Some(id.into()),
            index,
            name: name.filter(|n| !n.is_empty()).map(str::to_string),
            source: source.filter(|s| !s.is_empty()).map(str::to_string),
            ..ItemRef::new("message")
        }
    }

    fn part(message: &str, part: &str, tool: &str) -> ItemRef {
        ItemRef {
            message_id: Some(message.into()),
            part_id: Some(part.into()),
            tool_name: Some(tool.into()),
            ..ItemRef::new("part")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MediaDim {
    pub width: i64,
    pub height: i64,
    pub mime: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Window {
    pub measured: i64,
    pub limit: i64,
    #[serde(rename = "compactionTrigger", skip_serializing_if = "Option::is_none")]
    pub compaction_trigger: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserve: Option<i64>,
    #[serde(rename = "lastOutput")]
    pub last_output: i64,
    #[serde(rename = "lastReasoning")]
    pub last_reasoning: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct CacheTokens {
    pub input: i64,
    #[serde(rename = "cacheRead")]
    pub cache_read: i64,
    #[serde(rename = "cacheWrite")]
    pub cache_write: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cache {
    pub last: CacheTokens,
    pub session: CacheTokens,
    pub misses: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Media {
    pub count: i64,
    pub bytes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dims: Option<Vec<MediaDim>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PromptPart {
    pub label: String,
    pub source: String,
    pub chars: i64,
    pub tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Prompt {
    pub source: &'static str,
    pub system: Vec<PromptPart>,
    pub tools: Vec<PromptPart>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BucketItem {
    pub id: String,
    pub label: String,
    pub tokens: i64,
    pub chars: i64,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub item_ref: Option<ItemRef>,
    #[serde(rename = "inTok", skip_serializing_if = "Option::is_none")]
    pub in_tok: Option<i64>,
    #[serde(rename = "outTok", skip_serializing_if = "Option::is_none")]
    pub out_tok: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Bucket {
    pub id: &'static str,
    pub tokens: i64,
    pub count: i64,
    pub items: Vec<BucketItem>,
    #[serde(rename = "inTok", skip_serializing_if = "Option::is_none")]
    pub in_tok: Option<i64>,
    #[serde(rename = "outTok", skip_serializing_if = "Option::is_none")]
    pub out_tok: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Step {
    pub seq: i64,
    #[serde(rename = "messageID")]
    pub message_id: String,
    pub prompt: i64,
    pub input: i64,
    pub output: i64,
    pub reasoning: i64,
    #[serde(rename = "cacheRead")]
    pub cache_read: i64,
    #[serde(rename = "cacheWrite")]
    pub cache_write: i64,
    pub delta: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<&'static str>,
    pub label: String,
}

/// `SessionContextUsage.Info`
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Info {
    #[serde(rename = "sessionID")]
    pub session_id: String,
    #[serde(rename = "throughSeq")]
    pub through_seq: i64,
    pub compacted: bool,
    #[serde(rename = "compactionCount")]
    pub compaction_count: i64,
    #[serde(rename = "estimatedTotal")]
    pub estimated_total: i64,
    pub window: Window,
    pub cache: Cache,
    pub media: Media,
    pub prompt: Prompt,
    pub buckets: Vec<Bucket>,
    pub steps: Vec<Step>,
}

/// `SessionContextUsage.RawPart`
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RawPart {
    pub index: i64,
    pub slot: &'static str,
    pub wire: String,
    pub role: &'static str,
    pub category: &'static str,
    pub title: String,
    pub chars: i64,
    pub tokens: i64,
    #[serde(rename = "offsetTokens")]
    pub offset_tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub item_ref: Option<ItemRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// `SessionContextUsage.RawInfo`
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RawInfo {
    #[serde(rename = "sessionID")]
    pub session_id: String,
    #[serde(rename = "throughSeq")]
    pub through_seq: i64,
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(rename = "measuredPrompt")]
    pub measured_prompt: i64,
    pub parts: Vec<RawPart>,
}

// ---- what the caller supplies ---------------------------------------------------------------------------------

/// The session's running selection (`SessionContext.select`), when its location is live.
pub struct LiveSelection {
    pub agent_id: String,
    /// The agent's own system prompt, which replaces the harness prompt.
    pub agent_system: Option<String>,
    /// The instruction sources, in request order.
    pub sources: std::sync::Arc<Vec<Source>>,
    /// The tool definitions, `(name, description, inputSchema)`.
    pub tools: Vec<(String, String, Value)>,
}

/// What the session's location knows, when it is live: the selection (when it could be made), the model's
/// catalog name and window, and the configured compaction buffer.
#[derive(Default)]
pub struct Environment {
    pub paths: GlobalPaths,
    /// `None` when the location isn't live: the prompt is then rebuilt from stored values.
    pub live: Option<LiveSelection>,
    /// The model's catalog entry `(name, context, input)`, when the location is live and lists it.
    pub model: Option<(String, i64, Option<i64>)>,
    /// The model's catalog family, when the location lists it and it has one.
    pub family: Option<String>,
    pub buffer: Option<oc_config::schema::CompactionBuffer>,
}

// ---- loading the active epoch ---------------------------------------------------------------------------------

/// A stored user file kept as a ref (`SessionStored.FileRef`), with its blob's size and dimensions.
#[derive(Debug, Clone, Default)]
struct FileRef {
    uri: String,
    bytes: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
}

/// One message of the epoch: decoded with its media refs kept, user files' refs stubbed as `toLLMMessages` can
/// lower them (`stubMsg`), and the refs alongside, by file index.
struct Entry {
    seq: i64,
    message: Message,
    refs: Vec<Option<FileRef>>,
}

struct BlobMeta {
    bytes: i64,
    width: Option<i64>,
    height: Option<i64>,
    mime: String,
}

/// Everything read from the database: the session's header and active epoch.
pub struct Loaded {
    session_id: String,
    through_seq: i64,
    compaction_count: i64,
    /// The model of the last assistant message, else the session's.
    pub model: Option<ModelRef>,
    pub directory: String,
    visible: Vec<Entry>,
    raw_values: Map<String, Value>,
    tool_blobs: HashMap<String, BlobMeta>,
}

const IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// `isMediaMime`: what `toLLMMessages` sends as media (so skipped types such as `image/bmp` don't shift indices).
fn is_media_mime(mime: &str) -> bool {
    IMAGE_MIMES.contains(&mime) || mime == "application/pdf" || oc_tools::mime::is_audio_video(mime)
}

/// `nonNeg`
fn non_neg(v: f64) -> i64 {
    if v.is_finite() { js_round(v).max(0) } else { 0 }
}

fn decode_model(value: &Value) -> Option<ModelRef> {
    let o = value.as_object()?;
    let id = o.get("id")?.as_str()?;
    let provider = o.get("providerID")?.as_str()?;
    let variant = match o.get("variant") {
        None => None,
        Some(Value::String(v)) => Some(v.clone()),
        Some(_) => return None,
    };
    Some(ModelRef { id: id.into(), provider_id: provider.into(), variant })
}

fn decode_model_text(text: Option<&str>) -> Option<ModelRef> {
    decode_model(&serde_json::from_str(text?).ok()?)
}

fn ref_hash(uri: &str) -> Option<&str> {
    oc_storage::stored::is_media_ref(uri).then(|| &uri["media:".len()..])
}

type Row = (i64, String, String, String);

/// `decodeMessageRowsWithRefs` + `stubMsg`. A row that doesn't decode is left out.
fn decode_rows(c: &Connection, mut rows: Vec<Row>) -> rusqlite::Result<Vec<Entry>> {
    let meta = oc_storage::stored::keep_refs(c, &mut rows)?;
    let mut out = Vec::with_capacity(rows.len());
    for (seq, id, kind, data) in rows {
        let mut refs = Vec::new();
        let data = if kind == "user" && data.contains("\"uri\"") {
            let mut value: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
            if let Some(files) = value.get_mut("files").and_then(Value::as_array_mut) {
                for file in files.iter_mut() {
                    let Some(obj) = file.as_object_mut() else {
                        refs.push(None);
                        continue;
                    };
                    let Some(uri) = obj.get("uri").and_then(Value::as_str).map(str::to_string) else {
                        refs.push(None);
                        continue;
                    };
                    let mut found = FileRef {
                        uri: uri.clone(),
                        bytes: obj.get("bytes").and_then(Value::as_i64),
                        width: obj.get("width").and_then(Value::as_i64),
                        height: obj.get("height").and_then(Value::as_i64),
                    };
                    // `SessionBlob.describe`
                    if let Some(m) = ref_hash(&uri).and_then(|h| meta.get(h)) {
                        found.bytes = Some(m.bytes);
                        if m.width.is_some() {
                            found.width = m.width;
                        }
                        if m.height.is_some() {
                            found.height = m.height;
                        }
                    }
                    for key in ["uri", "bytes", "width", "height"] {
                        obj.shift_remove(key);
                    }
                    let mime = obj.get("mime").and_then(Value::as_str).unwrap_or_default();
                    let stub = if is_media_mime(mime) { uri } else { String::new() };
                    obj.insert("data".into(), Value::String(stub));
                    refs.push(Some(found));
                }
            }
            value.to_string()
        } else {
            data
        };
        match Message::from_row(&id, &kind, &data) {
            Ok(message) => {
                let count = match &message {
                    Message::User { files, .. } => files.as_ref().map_or(0, Vec::len),
                    _ => 0,
                };
                refs.resize(count, None);
                out.push(Entry { seq, message, refs });
            }
            Err(e) => tracing::warn!(id, kind, error = %e, "context usage: failed to decode session message"),
        }
    }
    Ok(out)
}

fn rows_between(c: &Connection, session: &str, from: Option<i64>, through: i64, before: Option<i64>) -> rusqlite::Result<Vec<Row>> {
    let mut s = c.prepare(
        "SELECT seq, id, type, data FROM session_message WHERE session_id = ?1 AND seq >= ?2 AND seq <= ?3 AND seq < ?4 ORDER BY seq ASC",
    )?;
    s.query_map(params![session, from.unwrap_or(i64::MIN), through, before.unwrap_or(i64::MAX)], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?
    .collect()
}

fn is_native(m: &Message) -> bool {
    crate::history::is_native_compaction(m)
}

fn compaction_model(m: &Message) -> Option<&ModelRef> {
    match m {
        Message::Compaction(c) => match &c.status {
            CompactionStatus::Completed { model, .. } => model.as_ref(),
            _ => None,
        },
        _ => None,
    }
}

/// `hydrateRecentText`: a summary that references its kept messages gets their text back.
fn hydrate_recent_text(c: &Connection, session: &str, first_seq: i64, entry: &mut Entry) -> rusqlite::Result<()> {
    let Message::Compaction(cmp) = &mut entry.message else { return Ok(()) };
    let Some(keep) = cmp.metadata.as_ref().and_then(|m| m.get("keepID")).and_then(Value::as_str).map(str::to_string) else {
        return Ok(());
    };
    if !keep.starts_with("msg") {
        return Ok(());
    }
    let start: Option<i64> = c
        .query_row("SELECT seq FROM session_message WHERE session_id = ? AND id = ?", params![session, keep], |r| r.get(0))
        .optional()?;
    let Some(start) = start else { return Ok(()) };
    let kept = decode_rows(c, rows_between(c, session, Some(start), i64::MAX, Some(first_seq))?)?;
    let recent = kept
        .iter()
        .map(|e| crate::recent_text::message_to_text(&e.message))
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    cmp.metadata.get_or_insert_with(Default::default).insert("recent".into(), Value::String(recent));
    Ok(())
}

/// Reads the session's header and the messages of its active epoch (`loadAndPrepare`'s database half). `None`
/// for a session that doesn't exist.
pub fn load(db: &Database, session: &str) -> anyhow::Result<Option<Loaded>> {
    Ok(db.with(|c| load_in(c, session))?)
}

fn load_in(c: &Connection, session: &str) -> rusqlite::Result<Option<Loaded>> {
    type Header = (String, Option<String>, Option<String>, Option<i64>, Option<String>);
    let header: Option<Header> = c
        .query_row(
            "SELECT s.directory, s.workspace_id, s.model, i.epoch_start, i.initial_values FROM session_v2 s \
             LEFT JOIN instruction_state i ON i.session_id = s.id WHERE s.id = ?",
            [session],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((directory, _workspace, header_model, epoch_start, initial_values)) = header else { return Ok(None) };
    let watermark: Option<i64> =
        c.query_row("SELECT max(seq) FROM session_message WHERE session_id = ?", [session], |r| r.get(0))?;

    let (last_model, comp_rows): (Option<String>, Vec<(i64, Option<String>, bool)>) = match watermark {
        None => (None, vec![]),
        Some(hi) => {
            let last: Option<Option<String>> = c
                .query_row(
                    "SELECT json_extract(data, '$.model') FROM session_message WHERE session_id = ? AND seq <= ? \
                     AND type = 'assistant' ORDER BY seq DESC LIMIT 1",
                    params![session, hi],
                    |r| r.get(0),
                )
                .optional()?;
            let mut s = c.prepare(
                "SELECT seq, json_extract(data, '$.model'), coalesce(json_extract(data, '$.native.messages'), \
                 json_extract(data, '$.providerContext')) IS NOT NULL FROM session_message WHERE session_id = ? \
                 AND type = 'compaction' AND json_extract(data, '$.status') = 'completed' AND seq <= ? ORDER BY seq DESC",
            )?;
            let rows = s
                .query_map(params![session, hi], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, bool>(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            (last.flatten(), rows)
        }
    };

    let header_ref = header_model.as_deref().and_then(|t| serde_json::from_str::<Value>(t).ok()).and_then(|v| {
        let o = v.as_object()?;
        Some(ModelRef {
            id: o.get("id")?.as_str()?.to_string(),
            provider_id: o.get("providerID")?.as_str()?.to_string(),
            variant: o.get("variant").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string),
        })
    });
    let model = decode_model_text(last_model.as_deref()).or(header_ref);
    let same_model = |m: Option<&ModelRef>| match &model {
        None => true,
        Some(model) => m.is_some_and(|m| m.provider_id == model.provider_id && m.id == model.id),
    };
    let can_replay = |m: &Message| {
        !is_native(m) || (same_model(compaction_model(m)) && crate::history::native_window(m).and_then(crate::history::decode_window).is_some())
    };
    let mut bounds: Vec<Option<i64>> = comp_rows
        .iter()
        .filter(|(_, model, native)| !native || same_model(decode_model_text(model.as_deref()).as_ref()))
        .map(|(seq, _, _)| Some(*seq))
        .collect();
    bounds.push(None);

    let mut active: Vec<Entry> = Vec::new();
    if let Some(hi) = watermark {
        for bound in bounds {
            let decoded = decode_rows(c, rows_between(c, session, bound, hi, None)?)?;
            if bound.is_some() && !decoded.first().is_some_and(|e| can_replay(&e.message)) {
                continue;
            }
            active = decoded;
            break;
        }
    }
    if let Some(first) = active.first_mut()
        && matches!(&first.message, Message::Compaction(c) if matches!(c.status, CompactionStatus::Completed { .. }))
    {
        let seq = first.seq;
        hydrate_recent_text(c, session, seq, first)?;
    }

    let native = active.iter().rev().find(|e| is_native(&e.message)).map(|e| e.seq);
    let epoch = epoch_start.unwrap_or(i64::MAX);
    let visible: Vec<Entry> = active
        .into_iter()
        .filter(|e| {
            let system = matches!(e.message, Message::System { .. });
            let notice = matches!(&e.message, Message::System { metadata: Some(m), .. } if m.get("notice").and_then(Value::as_str) == Some("instructions"));
            !(system && native.is_some_and(|n| e.seq < n)) && !(notice && e.seq < epoch) && can_replay(&e.message)
        })
        .collect();

    let raw_values = instruction_values(c, initial_values.as_deref())?;
    let tool_blobs = tool_blob_meta(c, &visible)?;
    Ok(Some(Loaded {
        session_id: session.to_string(),
        through_seq: watermark.unwrap_or(0).max(0),
        compaction_count: comp_rows.len() as i64,
        model,
        directory,
        visible,
        raw_values,
        tool_blobs,
    }))
}

/// `loadInstructionBlobs`: the epoch's initial instruction values. A value whose blob is gone is left out.
fn instruction_values(c: &Connection, initial: Option<&str>) -> rusqlite::Result<Map<String, Value>> {
    let entries: Map<String, Value> = initial.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
    let mut out = Map::new();
    let mut cache: HashMap<String, Option<Value>> = HashMap::new();
    for (key, hash) in &entries {
        let Some(hash) = hash.as_str() else { continue };
        if !cache.contains_key(hash) {
            let v: Option<Option<String>> =
                c.query_row("SELECT value FROM instruction_blob WHERE hash = ?", [hash], |r| r.get(0)).optional()?;
            let parsed = v.flatten().and_then(|s| serde_json::from_str::<Value>(&s).ok()).filter(|v| !v.is_null());
            cache.insert(hash.to_string(), parsed);
        }
        if let Some(Some(v)) = cache.get(hash) {
            out.insert(key.clone(), v.clone());
        }
    }
    Ok(out)
}

/// `loadToolBlobMeta`: size, dimensions and type of the blobs settled tool results name.
fn tool_blob_meta(c: &Connection, visible: &[Entry]) -> rusqlite::Result<HashMap<String, BlobMeta>> {
    let mut hashes = HashSet::new();
    for e in visible {
        let Message::Assistant(a) = &e.message else { continue };
        for part in &a.content {
            let AssistantContent::Tool { state, .. } = part else { continue };
            let content = match state {
                ToolState::Completed { content, .. } => Some(content),
                ToolState::Error { content, .. } => content.as_ref(),
                _ => None,
            };
            for item in content.into_iter().flatten() {
                if let oc_schema::types::ToolContent::File { uri, .. } = item
                    && let Some(h) = ref_hash(uri)
                {
                    hashes.insert(h.to_string());
                }
            }
        }
    }
    // `SessionBlob.loadMeta(..., {referencedOnly: false})`: `blob_v2`, then the legacy table (2.6.4).
    Ok(oc_storage::stored::load_meta(c, &hashes, false)?
        .into_iter()
        .map(|(hash, m)| (hash, BlobMeta { bytes: m.bytes, width: m.width, height: m.height, mime: m.mime }))
        .collect())
}

// ---- the prompt -----------------------------------------------------------------------------------------------

/// One system prompt slice.
struct Slice {
    wire: String,
    label: String,
    source: String,
    category: &'static str,
    chars: i64,
    tokens: i64,
    item_ref: ItemRef,
    text: Option<String>,
}

struct ResolvedPrompt {
    source: &'static str,
    system: Vec<Slice>,
    tools: Vec<PromptPart>,
}

/// `resolvePrompt`: the system prompt split into its sources, and the tool definitions.
fn resolve_prompt(loaded: &Loaded, env: &Environment, keep: bool) -> ResolvedPrompt {
    let sel = env.live.as_ref();
    let model = loaded.model.as_ref();
    let model_name = env.model.as_ref().map(|m| m.0.clone()).or_else(|| model.map(|m| m.id.clone()));

    let mut values = loaded.raw_values.clone();
    if let Some(sel) = sel
        && values.is_empty()
        && let Ok(admission) = crate::instructions::diff(&sel.sources, None)
    {
        let blobs: HashMap<String, Value> = admission.blobs.into_iter().collect();
        values = admission
            .delta
            .iter()
            .filter_map(|(k, h)| {
                let h = h.as_str()?;
                (h != crate::instructions::REMOVED).then(|| blobs.get(h).map(|v| (k.clone(), v.clone()))).flatten()
            })
            .collect();
    }

    let tool_names: Vec<String> = match sel {
        Some(sel) => sel.tools.iter().map(|t| t.0.clone()).collect(),
        None if values.contains_key(crate::codemode::KEY) => vec!["execute".into()],
        None => vec![],
    };
    let names: Vec<&str> = tool_names.iter().map(String::as_str).collect();
    let agent_system = sel.and_then(|s| s.agent_system.clone());
    let raw_base = agent_system.clone().unwrap_or_else(|| crate::prompt::render(crate::prompt::SYSTEM, &names));
    let agent_prompt = agent_system.as_deref().is_some_and(|s| !s.is_empty());
    let base_text = match model {
        Some(model) if !agent_prompt => {
            // `{id, name: modelName, family: info?.family}`.
            let name = model_name.clone().unwrap_or_else(|| model.id.clone());
            let identity = crate::prompt::ModelIdentity { id: &model.id, name: &name, provider_id: &model.provider_id, family: env.family.as_deref() };
            crate::prompt::optimize(raw_base.clone(), &identity, &names)
        }
        _ => raw_base.clone(),
    };
    let base_src = if agent_prompt {
        format!("agent/{}", sel.map(|s| s.agent_id.as_str()).unwrap_or_default())
    } else if base_text != raw_base {
        "core/system-model".to_string()
    } else {
        "core/system".to_string()
    };

    let mut system: Vec<Slice> = Vec::new();
    let add = |system: &mut Vec<Slice>, wire: String, source: &str, label: String, category: &'static str, text: &str, item_ref: ItemRef| {
        let chars = js_len(text);
        let tokens = estimate_tokens(chars, prompt_chars_per_token(source));
        system.push(Slice {
            wire,
            label,
            source: source.to_string(),
            category,
            chars: chars as i64,
            tokens,
            item_ref,
            text: keep.then(|| text.to_string()),
        });
    };
    if !base_text.is_empty() {
        let label = if agent_prompt {
            format!("Agent prompt: {}", sel.map(|s| s.agent_id.as_str()).unwrap_or_default())
        } else if base_text != raw_base && let Some(model) = model {
            format!("Model system prompt ({})", model.id)
        } else {
            "Base harness prompt".to_string()
        };
        add(&mut system, "system[0]".into(), &base_src, label, "baseline", &base_text, ItemRef::system(&base_src));
    }
    if let (Some(model), Some(name)) = (model, model_name.as_deref().filter(|n| !n.is_empty())) {
        let text = crate::prompt::identity_text(name, &model.provider_id, &model.id);
        let wire = format!("system[{}]", system.len());
        add(&mut system, wire, "plugin/identity", "Model identity".into(), "baseline", &text, ItemRef::system("plugin/identity"));
    }

    let slot = system.len();
    let push_instr = |system: &mut Vec<Slice>, key: &str, text: &str| {
        if text.is_empty() {
            return;
        }
        let wire = format!("system[{slot}] · {key}");
        if key == "core/instructions" || key == "core/cwd-instructions" {
            for block in split_instruction_blocks(text).into_iter().filter(|b| !b.is_empty()) {
                let line = block.split('\n').next().unwrap_or("");
                let file = line.strip_prefix("Instructions from: ").map(|f| f.trim_matches(classify::js_space)).unwrap_or("");
                let cat = if !file.is_empty() && is_global_agents_path(file, &env.paths) { "agents_global" } else { "agents_local" };
                let item_ref = ItemRef {
                    source: Some(key.into()),
                    name: (!file.is_empty()).then(|| file.to_string()),
                    ..ItemRef::new("instruction")
                };
                let label = if file.is_empty() { key.to_string() } else { file.to_string() };
                add(system, wire.clone(), key, label, cat, block, item_ref);
            }
            return;
        }
        let label = match key.strip_prefix("api/") {
            Some(name) => name.to_string(),
            None => key.strip_prefix("core/").unwrap_or(key).to_string(),
        };
        let item_ref = ItemRef {
            source: Some(key.into()),
            name: key.starts_with("api/").then(|| label.clone()),
            ..ItemRef::new("instruction")
        };
        add(system, wire, key, label, bucket_for_source(key), text, item_ref);
    };

    match sel {
        Some(sel) => {
            for (key, text) in crate::instructions::render_initial_keyed(&sel.sources, &values) {
                push_instr(&mut system, &key, &text);
            }
        }
        None => {
            let mut keys: Vec<&String> = values.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            for key in keys {
                let val = &values[key];
                if key == crate::codemode::KEY
                    && let Some(text) = crate::codemode::render_stored(val)
                {
                    push_instr(&mut system, key, &text);
                    continue;
                }
                if key == "core/instructions" || key == "core/cwd-instructions" {
                    let file = |v: &Value| -> Option<(String, String)> {
                        let o = v.as_object()?;
                        Some((o.get("path")?.as_str()?.to_string(), o.get("content")?.as_str()?.to_string()))
                    };
                    let files: Vec<(String, String)> = match val {
                        Value::Array(items) => items.iter().filter_map(file).collect(),
                        other => file(other).into_iter().collect(),
                    };
                    if !files.is_empty() {
                        let text = files.iter().map(|(p, c)| format!("Instructions from: {p}\n{c}")).collect::<Vec<_>>().join("\n\n");
                        push_instr(&mut system, key, &text);
                        continue;
                    }
                }
                let text = match val {
                    Value::String(s) => s.clone(),
                    other => oc_ai::json::encode(other),
                };
                push_instr(&mut system, key, &text);
            }
        }
    }

    let tools = sel
        .map(|sel| {
            sel.tools
                .iter()
                .map(|(name, description, schema)| {
                    let text = oc_ai::json::encode(&serde_json::json!({ "name": name, "description": description, "inputSchema": schema }));
                    let chars = js_len(&text);
                    PromptPart {
                        label: name.clone(),
                        source: format!("tool/{name}"),
                        chars: chars as i64,
                        tokens: estimate_tokens(chars, 3.5),
                        text: keep.then_some(text),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    ResolvedPrompt { source: if sel.is_some() { "live" } else { "estimated" }, system, tools }
}

/// `toolsLen`: the characters of the tool definitions as one JSON array.
fn tools_len(tools: &[PromptPart]) -> i64 {
    if tools.is_empty() { 0 } else { tools.iter().map(|t| t.chars).sum::<i64>() + tools.len() as i64 + 1 }
}

// ---- projecting the epoch -------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum Dir {
    In,
    Out,
}

/// A part of the request, in wire order (`RawPart` without its index and offset).
#[derive(Debug, Clone)]
struct Draft {
    wire: String,
    role: &'static str,
    category: &'static str,
    title: String,
    chars: i64,
    tokens: i64,
    item_ref: ItemRef,
    meta: Option<String>,
}

#[derive(Debug, Clone)]
struct WireItem {
    part: Draft,
    gid: Option<String>,
    dir: Option<Dir>,
    is_cm: bool,
    media: Option<(i64, Option<MediaDim>)>,
}

#[derive(Debug, Clone)]
struct StepEvent {
    seq: i64,
    message_id: String,
    /// `providerID/id` of the step's model: the first step after a model switch starts its cache afresh (2.6.4).
    model_key: String,
    prompt: i64,
    input: i64,
    output: i64,
    reasoning: i64,
    cache_read: i64,
    cache_write: i64,
}

#[derive(Debug, Clone)]
enum Item {
    Wire(WireItem),
    Step(StepEvent),
}

struct Put<'a> {
    items: &'a mut Vec<Item>,
}

impl Put<'_> {
    #[allow(clippy::too_many_arguments)]
    fn put(
        &mut self,
        wire: &str,
        role: &'static str,
        category: &'static str,
        title: String,
        chars: usize,
        tokens: i64,
        item_ref: ItemRef,
        extra: Extra,
    ) {
        self.items.push(Item::Wire(WireItem {
            part: Draft { wire: wire.into(), role, category, title, chars: chars as i64, tokens, item_ref, meta: extra.meta },
            gid: extra.gid,
            dir: extra.dir,
            is_cm: extra.is_cm,
            media: extra.media,
        }));
    }
}

#[derive(Default)]
struct Extra {
    gid: Option<String>,
    dir: Option<Dir>,
    is_cm: bool,
    meta: Option<String>,
    media: Option<(i64, Option<MediaDim>)>,
}

fn role_of(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::User => "user",
    }
}

fn snip(s: &str) -> String {
    compact(s, 56)
}

/// `partChars`
fn part_chars(p: &ContentPart) -> usize {
    match p {
        ContentPart::Text(t) => js_len(&t.text),
        ContentPart::Reasoning(r) => js_len(&r.text),
        ContentPart::Compaction(c) => c.text.clone().flatten().map_or(0, |t| js_len(&t)),
        ContentPart::ToolCall(c) => js_len(&c.name) + js_len(&oc_ai::json::encode(&c.input)),
        ContentPart::ToolResult(r) => match &r.result {
            ToolResultValue::Content(items) => items
                .iter()
                .map(|c| match c {
                    LlmToolContent::Text { text } => js_len(text),
                    _ => 0,
                })
                .sum(),
            ToolResultValue::Json(v) | ToolResultValue::Text(v) | ToolResultValue::Error(v) => match v {
                Value::String(s) => js_len(s),
                other => js_len(&oc_ai::json::encode(other)),
            },
        },
        _ => 0,
    }
}

/// The wire messages of one stored message (`toLLMMessages([message], model)`).
fn wire_of(m: &Message, model: &ModelRef) -> Vec<LlmMessage> {
    crate::lower::to_llm_messages(std::slice::from_ref(m), model, None)
}

fn wire_name(mi: usize, pi: usize, many: bool) -> String {
    if many { format!("messages[{mi}].content[{pi}]") } else { format!("messages[{mi}]") }
}

/// `projectMessages`: the epoch as wire parts in request order, with a step event before each measured assistant
/// message (its prompt is everything before it).
fn project(entries: &[Entry], target: &ModelRef, blobs: &HashMap<String, BlobMeta>, paths: &GlobalPaths) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    let mut mi = 0usize;
    for Entry { seq, message: m, refs } in entries {
        if let Message::Assistant(a) = m
            && let Some(t) = &a.tokens
        {
            let prompt = non_neg((t.input + t.cache.read + t.cache.write) as f64);
            if prompt > 0 {
                items.push(Item::Step(StepEvent {
                    seq: *seq,
                    message_id: a.id.clone(),
                    model_key: format!("{}/{}", a.model.provider_id, a.model.id),
                    prompt,
                    input: t.input as i64,
                    output: t.output as i64,
                    reasoning: t.reasoning as i64,
                    cache_read: t.cache.read as i64,
                    cache_write: t.cache.write as i64,
                }));
            }
        }
        let wired = wire_of(m, target);
        if wired.is_empty() {
            continue;
        }
        let mut put = Put { items: &mut items };
        let id = m.id();
        match m {
            Message::User { text, files, skills, .. } => {
                let wm = &wired[0];
                let skills: Vec<(usize, &str)> = skills
                    .iter()
                    .flatten()
                    .enumerate()
                    .filter(|(_, s)| s.text.is_some())
                    .map(|(i, s)| (i, s.name.as_str()))
                    .collect();
                let files = files.as_deref().unwrap_or(&[]);
                let mut seen: HashMap<String, HashSet<String>> = HashMap::new();
                let listed: Vec<(usize, &FileAttachment, Option<&FileRef>)> = files
                    .iter()
                    .enumerate()
                    .filter_map(|(index, file)| {
                        let file_ref = refs.get(index).and_then(Option::as_ref);
                        if is_media_mime(&file.mime)
                            && matches!(file.source, AttachmentSource::Inline)
                            && let Some(mention) = file.mention.as_ref().filter(|m| !m.text.is_empty())
                        {
                            let meta = serde_json::to_string(&serde_json::json!([file.mime, file.name, file.description, mention.text])).unwrap_or_default();
                            let payload = file_ref.map_or(file.data.clone(), |r| r.uri.clone());
                            if !seen.entry(meta).or_default().insert(payload) {
                                return None;
                            }
                        }
                        Some((index, file, file_ref))
                    })
                    .collect();
                let mut fi = 0usize;
                let mut pick = |pred: &dyn Fn(&FileAttachment) -> bool, advance: bool| {
                    let mut k = fi;
                    while k < listed.len() && !pred(listed[k].1) {
                        k += 1;
                    }
                    let entry = listed.get(k).copied();
                    if advance {
                        fi = if entry.is_some() { k + 1 } else { k };
                    }
                    entry
                };
                let file_ref_of = |hit: &Option<(usize, &FileAttachment, Option<&FileRef>)>| match hit {
                    Some((index, file, _)) => ItemRef::message(id, Some(*index as i64), file.name.as_deref(), None),
                    None => ItemRef::message(id, None, None, None),
                };
                let many = wm.content.len() > 1;
                for (pi, p) in wm.content.iter().enumerate() {
                    let wire = wire_name(mi, pi, many);
                    match p {
                        ContentPart::Text(t) if pi < skills.len() => {
                            let (index, name) = skills[pi];
                            let len = js_len(&t.text);
                            put.put(&wire, "user", "skills", name.into(), len, estimate_tokens(len, 4.0), ItemRef::message(id, Some(index as i64), Some(name), None), Extra::default());
                        }
                        ContentPart::Text(t) if !text.is_empty() && pi == skills.len() => {
                            let len = js_len(&t.text);
                            let label = snip(text);
                            let label = if label.is_empty() { "User message".into() } else { label };
                            put.put(&wire, "user", "chat", label, len, estimate_tokens(len, 4.0), ItemRef::message(id, None, None, None), Extra::default());
                        }
                        ContentPart::Text(t) if t.text.starts_with("\n\nAttached ") => {
                            let hit = pick(&|f: &FileAttachment| f.mime == "text/plain" || f.mime == "application/x-directory", true);
                            let extra_bytes = hit.and_then(|h| h.2).map_or(0, |r| r.bytes.unwrap_or(0).max(0) as usize);
                            let chars = js_len(&t.text) + extra_bytes;
                            let label = hit.and_then(|h| h.1.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| "attachment".into());
                            put.put(&wire, "user", "files", label, chars, estimate_tokens(chars, 4.0), file_ref_of(&hit), Extra::default());
                        }
                        ContentPart::Text(t) => {
                            let hit = pick(&|f: &FileAttachment| is_media_mime(&f.mime), false);
                            let len = js_len(&t.text);
                            let label = hit
                                .and_then(|h| h.1.name.clone())
                                .filter(|n| !n.is_empty())
                                .or_else(|| Some(snip(&t.text)).filter(|s| !s.is_empty()))
                                .unwrap_or_else(|| "attachment".into());
                            put.put(&wire, "user", "files", label, len, estimate_tokens(len, 4.0), file_ref_of(&hit), Extra::default());
                        }
                        ContentPart::Media(media) => {
                            let hit = pick(&|f: &FileAttachment| is_media_mime(&f.mime), true);
                            let mime = hit.map_or_else(|| media.media.media_type(), |h| h.1.mime.clone());
                            let (bytes, b64_len, dim) = match hit {
                                Some((_, _, Some(r))) => {
                                    let bytes = r.bytes.unwrap_or(0);
                                    let b64 = if bytes > 0 { (bytes as u64 * 4).div_ceil(3) as usize } else { js_len(&r.uri) };
                                    let dim = match (r.width, r.height) {
                                        (Some(w), Some(h)) if w != 0 && h != 0 => Some(MediaDim { width: w, height: h, mime: mime.clone() }),
                                        _ => None,
                                    };
                                    (bytes, b64, dim)
                                }
                                Some((_, f, None)) => (js_round(js_len(&f.data) as f64 * 0.75), js_len(&f.data), None),
                                None => (0, 0, None),
                            };
                            let name = hit.map_or_else(|| media.filename.clone(), |h| h.1.name.clone()).filter(|n| !n.is_empty());
                            let item_ref = ItemRef::message(id, hit.map(|h| h.0 as i64), name.as_deref(), None);
                            let title = name.clone().unwrap_or_else(|| mime.clone());
                            let tokens = crate::compaction::estimate_media(&mime, b64_len) as i64;
                            put.put(&wire, "user", "media", title, 0, tokens, item_ref, Extra { meta: Some(mime), media: Some((bytes, dim)), ..Extra::default() });
                        }
                        _ => {}
                    }
                }
            }
            Message::Synthetic { .. } => {
                let wire = format!("messages[{mi}]");
                let slices = classify_synthetic(m, paths);
                let many = slices.len() > 1;
                for (i, s) in slices.into_iter().enumerate() {
                    let item_ref = ItemRef::message(id, many.then_some(i as i64), None, None);
                    put.put(&wire, "user", s.cat, s.label, s.chars, s.est, item_ref, Extra::default());
                }
            }
            Message::System { description, .. } => {
                let wire = format!("messages[{mi}]");
                for s in route_system_update(m) {
                    let label = description
                        .clone()
                        .filter(|d| !d.is_empty())
                        .or_else(|| Some(s.source.clone()).filter(|s| !s.is_empty()))
                        .unwrap_or_else(|| "system update".into());
                    let item_ref = ItemRef::message(id, None, None, Some(&s.source));
                    put.put(&wire, "system", s.cat, label, s.chars, s.est, item_ref, Extra::default());
                }
            }
            Message::Skill { name, text, .. } => {
                let len = js_len(text);
                put.put(&format!("messages[{mi}]"), "user", "skills", name.clone(), len, estimate_tokens(len, 4.0), ItemRef::message(id, None, Some(name), None), Extra::default());
            }
            Message::Shell { command, .. } => {
                let chars: usize = wired[0].content.iter().map(part_chars).sum();
                let label = compact(command, 48);
                let label = if label.is_empty() { "shell".into() } else { label };
                put.put(&format!("messages[{mi}]"), "user", "shell", label, chars, estimate_tokens(chars, 3.5), ItemRef::message(id, None, None, None), Extra::default());
            }
            Message::LocationSwitched { .. } | Message::ModelSwitched { .. } => {
                let chars: usize = wired[0].content.iter().map(part_chars).sum();
                let label = match m {
                    Message::LocationSwitched { location, .. } => location.directory.clone(),
                    _ => "Effort change".into(),
                };
                put.put(&format!("messages[{mi}]"), role_of(&wired[0].role), "notices", label, chars, estimate_tokens(chars, 4.0), ItemRef::message(id, None, None, None), Extra::default());
            }
            Message::Compaction(c) => {
                let nat = is_native(m);
                let recent_len = c.metadata.as_ref().and_then(|m| m.get("recent")).and_then(Value::as_str).map_or(0, js_len);
                let many = wired.len() > 1;
                for (wi, wm) in wired.iter().enumerate() {
                    let chars: usize = wm.content.iter().map(part_chars).sum();
                    // Summary prose averages about 4.0 chars a token; `<recent-context>` serializes dense tool JSON
                    // and code (about 3.1).
                    let summary = if recent_len > 0 && recent_len < chars {
                        estimate_tokens(chars - recent_len, 4.0) + estimate_tokens(recent_len, 3.1)
                    } else {
                        estimate_tokens(chars, if recent_len > 0 { 3.1 } else { 4.0 })
                    };
                    let tokens = if nat { wm.content.iter().map(crate::compaction::estimate_part).sum::<u64>() as i64 } else { summary };
                    let item_ref = ItemRef { message_id: Some(id.into()), index: many.then_some(wi as i64), ..ItemRef::new("compaction") };
                    let title = if nat { "Native compaction window" } else { "Compaction checkpoint" };
                    put.put(&format!("messages[{}]", mi + wi), role_of(&wm.role), "compaction", title.into(), chars, tokens, item_ref, Extra::default());
                }
            }
            Message::Assistant(a) => {
                let tools: HashMap<&str, &ToolState> = a
                    .content
                    .iter()
                    .filter_map(|p| match p {
                        AssistantContent::Tool { id, state, .. } => Some((id.as_str(), state)),
                        _ => None,
                    })
                    .collect();
                let rsn_parts = wired.iter().map(|wm| wm.content.iter().filter(|p| matches!(p, ContentPart::Reasoning(_))).count()).sum::<usize>() as i64;
                let rsn_tok = a.tokens.as_ref().map_or(0, |t| t.reasoning as i64);
                let mut rsn_seen = 0i64;
                let meta_of = |call: &str| -> Option<Value> {
                    match tools.get(call) {
                        Some(ToolState::Completed { metadata, .. }) | Some(ToolState::Error { metadata, .. }) => metadata.clone().map(Value::Object),
                        _ => None,
                    }
                };
                let input_of = |call: &str| -> Option<Value> {
                    tools.get(call).map(|state| match state {
                        ToolState::Streaming { input } => Value::String(input.clone()),
                        ToolState::Running { input, .. } | ToolState::Completed { input, .. } | ToolState::Error { input, .. } => Value::Object(input.clone()),
                    })
                };
                for (wi, wm) in wired.iter().enumerate() {
                    let role = role_of(&wm.role);
                    let many = wm.content.len() > 1;
                    for (pi, p) in wm.content.iter().enumerate() {
                        let wire = wire_name(mi + wi, pi, many);
                        let part_ref = |name: Option<&str>| ItemRef {
                            message_id: Some(id.into()),
                            index: Some(pi as i64),
                            name: name.map(str::to_string),
                            ..ItemRef::new("part")
                        };
                        match p {
                            ContentPart::Text(t) => {
                                let len = js_len(&t.text);
                                let label = snip(&t.text);
                                let label = if label.is_empty() { "Assistant reply".into() } else { label };
                                put.put(&wire, role, "chat", label, len, estimate_tokens(len, 4.0), part_ref(None), Extra::default());
                            }
                            ContentPart::Reasoning(r) => {
                                let len = js_len(&r.text);
                                let tokens = if rsn_tok > 0 && rsn_parts > 0 {
                                    let extra = if rsn_seen < rsn_tok % rsn_parts { 1 } else { 0 };
                                    rsn_seen += 1;
                                    rsn_tok / rsn_parts + extra
                                } else {
                                    estimate_tokens(len, 4.0)
                                };
                                let label = if r.text.is_empty() {
                                    "Encrypted thinking".to_string()
                                } else {
                                    Some(snip(&r.text)).filter(|s| !s.is_empty()).unwrap_or_else(|| "Reasoning".into())
                                };
                                put.put(&wire, role, "reasoning", label, len, tokens, part_ref(Some("reasoning")), Extra::default());
                            }
                            ContentPart::ToolCall(call) => {
                                let cls = classify_tool_call(&call.name, Some(&call.input), meta_of(&call.id).as_ref());
                                let chars = js_len(&call.name) + js_len(&oc_ai::json::encode(&call.input));
                                let item_ref = ItemRef::part(id, &call.id, &call.name);
                                let extra = Extra { gid: Some(format!("{id}:{}", call.id)), dir: Some(Dir::In), is_cm: cls.is_cm, ..Extra::default() };
                                put.put(&wire, role, cls.cat, cls.label, chars, estimate_tokens(chars, 3.5), item_ref, extra);
                            }
                            ContentPart::ToolResult(result) => {
                                let cls = classify_tool_call(&result.name, input_of(&result.id).as_ref(), meta_of(&result.id).as_ref());
                                let item_ref = ItemRef::part(id, &result.id, &result.name);
                                let mut text_chars = 0usize;
                                match &result.result {
                                    ToolResultValue::Content(content) => {
                                        for (ci, c) in content.iter().enumerate() {
                                            let (uri, cmime, cname) = match c {
                                                LlmToolContent::Text { text } => {
                                                    text_chars += js_len(text);
                                                    continue;
                                                }
                                                LlmToolContent::File { uri, mime, name } => (uri, mime, name),
                                            };
                                            let blob = ref_hash(uri).and_then(|h| blobs.get(h));
                                            let comma = if blob.is_none() && uri.starts_with("data:") { uri.find(',') } else { None };
                                            let b64_len = match (blob, comma) {
                                                (Some(b), _) if b.bytes > 0 => (b.bytes as u64 * 4).div_ceil(3) as usize,
                                                (Some(_), _) => js_len(uri),
                                                (None, Some(i)) => uri.len() - i - 1,
                                                (None, None) => js_len(uri),
                                            };
                                            let bytes = match (blob, comma) {
                                                (Some(b), _) => b.bytes,
                                                (None, Some(_)) => js_round(b64_len as f64 * 0.75),
                                                (None, None) => 0,
                                            };
                                            let mime = blob.map(|b| b.mime.clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| cmime.clone());
                                            let tokens = crate::compaction::estimate_media(&mime, b64_len) as i64;
                                            if tokens <= 0 {
                                                continue;
                                            }
                                            let dim = blob.and_then(|b| match (b.width, b.height) {
                                                (Some(w), Some(h)) if w != 0 && h != 0 => Some(MediaDim { width: w, height: h, mime: mime.clone() }),
                                                _ => None,
                                            });
                                            let name = cname.clone().filter(|n| !n.is_empty());
                                            let media_ref = ItemRef { index: Some(ci as i64), name: name.clone(), ..item_ref.clone() };
                                            let title = name.unwrap_or_else(|| mime.clone());
                                            put.put(&wire, role, "media", title, 0, tokens, media_ref, Extra { meta: Some(mime), media: Some((bytes, dim)), ..Extra::default() });
                                        }
                                    }
                                    ToolResultValue::Json(v) | ToolResultValue::Text(v) | ToolResultValue::Error(v) => {
                                        text_chars = match v {
                                            Value::String(s) => js_len(s),
                                            other => js_len(&oc_ai::json::encode(other)),
                                        };
                                    }
                                }
                                if text_chars > 0 {
                                    let extra = Extra { gid: Some(format!("{id}:{}", result.id)), dir: Some(Dir::Out), is_cm: cls.is_cm, ..Extra::default() };
                                    put.put(&wire, role, cls.cat, cls.label, text_chars, estimate_tokens(text_chars, 3.5), item_ref, extra);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        mi += wired.len();
    }
    items
}

// ---- attribution ----------------------------------------------------------------------------------------------

struct MutItem {
    id: String,
    label: String,
    tokens: i64,
    chars: i64,
    item_ref: Option<ItemRef>,
    in_tok: i64,
    out_tok: i64,
}

#[derive(Default)]
struct MutBucket {
    tokens: i64,
    count: i64,
    in_tok: i64,
    out_tok: i64,
    /// Indices into the item arena.
    items: Vec<usize>,
}

struct Attribution {
    last_step: Option<StepEvent>,
    estimated_total: i64,
    buckets: Vec<Bucket>,
    steps: Vec<Step>,
    media: Media,
    cache: Cache,
}

/// `attributeEpoch`: one pass over the epoch, stopped at the last measured step so the buckets describe the
/// prompt that step sent. Each step after the first calibrates the parts added since the previous one to the
/// provider's delta when the ratio is plausible.
fn attribute(items: &[Item], prompt: &ResolvedPrompt, top_items: usize) -> Attribution {
    let mut order: Vec<&'static str> = Vec::new();
    let mut buckets: HashMap<&'static str, MutBucket> = HashMap::new();
    let mut arena: Vec<MutItem> = Vec::new();
    fn bucket<'a>(order: &mut Vec<&'static str>, buckets: &'a mut HashMap<&'static str, MutBucket>, id: &'static str) -> &'a mut MutBucket {
        if !buckets.contains_key(id) {
            order.push(id);
        }
        buckets.entry(id).or_default()
    }
    for (i, s) in prompt.system.iter().enumerate() {
        if s.tokens <= 0 {
            continue;
        }
        let idx = arena.len();
        arena.push(MutItem {
            id: format!("sys:{i}:{}", s.source),
            label: s.label.clone(),
            tokens: s.tokens,
            chars: s.chars,
            item_ref: Some(s.item_ref.clone()),
            in_tok: 0,
            out_tok: 0,
        });
        let b = bucket(&mut order, &mut buckets, s.category);
        b.tokens += s.tokens;
        b.count += 1;
        b.items.push(idx);
    }
    if !prompt.tools.is_empty() {
        let chars = tools_len(&prompt.tools);
        let tokens = estimate_tokens(chars as usize, 3.5);
        if tokens > 0 {
            let idx = arena.len();
            arena.push(MutItem {
                id: "tools".into(),
                label: format!("Tool definitions ({})", prompt.tools.len()),
                tokens,
                chars,
                item_ref: Some(ItemRef::new("tools")),
                in_tok: 0,
                out_tok: 0,
            });
            let b = bucket(&mut order, &mut buckets, "cm_catalog");
            b.tokens += tokens;
            b.count += 1;
            b.items.push(idx);
        }
    }

    let last_idx = items.iter().rposition(|e| matches!(e, Item::Step(_)));
    let mut merged: HashMap<String, usize> = HashMap::new();
    let mut steps: Vec<Step> = Vec::new();
    let mut pending: Vec<(&'static str, i64)> = Vec::new();
    let mut pending_evs: Vec<&WireItem> = Vec::new();
    let mut dims: Vec<MediaDim> = Vec::new();
    let mut top: (i64, String) = (-1, String::new());
    let mut prev_prompt: Option<i64> = None;
    let mut prev_model_key: Option<String> = None;
    let mut last_step: Option<StepEvent> = None;
    let (mut tot_in, mut tot_cr, mut tot_cw, mut misses) = (0i64, 0i64, 0i64, 0i64);
    let (mut media_count, mut media_bytes) = (0i64, 0i64);
    let mut seq = 0usize;

    let mut commit = |ev: &WireItem,
                      tokens: i64,
                      order: &mut Vec<&'static str>,
                      buckets: &mut HashMap<&'static str, MutBucket>,
                      arena: &mut Vec<MutItem>,
                      pending: &mut Vec<(&'static str, i64)>,
                      top: &mut (i64, String)| {
        if tokens <= 0 {
            return;
        }
        let category = ev.part.category;
        let hit = ev.gid.as_ref().and_then(|g| merged.get(g)).copied();
        let b = bucket(order, buckets, category);
        b.tokens += tokens;
        if ev.is_cm && ev.dir == Some(Dir::In) {
            b.in_tok += tokens;
        }
        if ev.is_cm && ev.dir == Some(Dir::Out) {
            b.out_tok += tokens;
        }
        match hit {
            Some(idx) => {
                let it = &mut arena[idx];
                it.tokens += tokens;
                it.chars += ev.part.chars;
                if ev.dir == Some(Dir::In) {
                    it.in_tok += tokens;
                }
                if ev.dir == Some(Dir::Out) {
                    it.out_tok += tokens;
                }
            }
            None => {
                let id = match &ev.gid {
                    Some(g) => g.clone(),
                    None => {
                        seq += 1;
                        format!("item:{seq}")
                    }
                };
                let idx = arena.len();
                arena.push(MutItem {
                    id,
                    label: ev.part.title.clone(),
                    tokens,
                    chars: ev.part.chars,
                    item_ref: Some(ev.part.item_ref.clone()),
                    in_tok: if ev.dir == Some(Dir::In) { tokens } else { 0 },
                    out_tok: if ev.dir == Some(Dir::Out) { tokens } else { 0 },
                });
                b.count += 1;
                b.items.push(idx);
                if let Some(g) = &ev.gid {
                    merged.insert(g.clone(), idx);
                }
            }
        }
        match pending.iter_mut().find(|(c, _)| *c == category) {
            Some((_, t)) => *t += tokens,
            None => pending.push((category, tokens)),
        }
        if tokens > top.0 {
            *top = (tokens, ev.part.title.clone());
        }
    };

    let end = last_idx.map_or(items.len(), |i| i + 1);
    for ev in &items[..end] {
        let ev = match ev {
            Item::Wire(w) => {
                if let Some((bytes, dim)) = &w.media {
                    media_count += 1;
                    media_bytes += bytes;
                    if let Some(dim) = dim {
                        dims.push(dim.clone());
                    }
                }
                if w.part.tokens > 0 {
                    pending_evs.push(w);
                }
                continue;
            }
            Item::Step(s) => s,
        };
        let model_changed = prev_model_key.as_ref().is_some_and(|k| *k != ev.model_key);
        let first = prev_prompt.is_none() || model_changed;
        let delta = match prev_prompt {
            Some(prev) if !first => ev.prompt - prev,
            _ => ev.prompt,
        };
        // When a provider drops earlier turns' thinking on a new user turn, the prompt shrinks sharply.
        if !first
            && delta < 0
            && let Some(rsn) = buckets.get_mut("reasoning")
            && rsn.tokens > 0
        {
            let keep = (rsn.tokens + delta).max(0);
            let scale = keep as f64 / rsn.tokens as f64;
            rsn.tokens = keep;
            for idx in &rsn.items {
                let it = &mut arena[*idx];
                it.tokens = js_round(it.tokens as f64 * scale);
            }
            rsn.items.retain(|idx| arena[*idx].tokens > 0);
            rsn.count = rsn.items.len() as i64;
        }
        let est_sum: i64 = pending_evs.iter().map(|e| e.part.tokens).sum();
        let ratio = if !first && delta > 0 && est_sum > 0 { delta as f64 / est_sum as f64 } else { 1.0 };
        let use_delta = !first && delta > 0 && est_sum > 0 && (0.3..=3.0).contains(&ratio);
        let mut rem = delta;
        let count = pending_evs.len();
        for (idx, pe) in std::mem::take(&mut pending_evs).into_iter().enumerate() {
            let tok = if use_delta {
                if idx == count - 1 { rem.max(0) } else { js_round(pe.part.tokens as f64 * ratio) }
            } else {
                pe.part.tokens
            };
            rem -= tok;
            commit(pe, tok, &mut order, &mut buckets, &mut arena, &mut pending, &mut top);
        }
        let mut primary: Option<&'static str> = None;
        let mut best = -1;
        for (cat, tok) in &pending {
            if *tok > best {
                primary = Some(*cat);
                best = *tok;
            }
        }
        if primary.is_none() && first && !prompt.system.is_empty() {
            primary = Some("baseline");
        }
        let label = if top.1.is_empty() { if first { "initial request" } else { "continuation" } } else { top.1.as_str() };
        steps.push(Step {
            seq: ev.seq,
            message_id: ev.message_id.clone(),
            prompt: ev.prompt,
            input: ev.input,
            output: ev.output,
            reasoning: ev.reasoning,
            cache_read: ev.cache_read,
            cache_write: ev.cache_write,
            delta,
            primary,
            label: js_slice(label, 64).to_string(),
        });
        tot_in += ev.input;
        tot_cr += ev.cache_read;
        tot_cw += ev.cache_write;
        if steps.len() > 1 && !model_changed && ev.prompt > 0 && (ev.cache_read as f64 / ev.prompt as f64) < 0.5 {
            misses += 1;
        }
        prev_prompt = Some(ev.prompt);
        prev_model_key = Some(ev.model_key.clone());
        last_step = Some(ev.clone());
        pending.clear();
        top = (-1, String::new());
    }
    // A session with no measured step yet counts its estimates as they are.
    if last_idx.is_none() {
        for pe in std::mem::take(&mut pending_evs) {
            commit(pe, pe.part.tokens, &mut order, &mut buckets, &mut arena, &mut pending, &mut top);
        }
    }

    let mut built: Vec<Bucket> = order
        .iter()
        .filter_map(|id| {
            let b = &buckets[id];
            if b.tokens <= 0 {
                return None;
            }
            let cm = *id == "codemode";
            let mut items: Vec<&MutItem> = b.items.iter().map(|i| &arena[*i]).collect();
            items.sort_by(|a, c| c.tokens.cmp(&a.tokens));
            let items = items
                .into_iter()
                .take(top_items)
                .map(|it| BucketItem {
                    id: it.id.clone(),
                    label: it.label.clone(),
                    tokens: it.tokens,
                    chars: it.chars,
                    item_ref: it.item_ref.clone(),
                    in_tok: (cm && it.in_tok > 0).then_some(it.in_tok),
                    out_tok: (cm && it.out_tok > 0).then_some(it.out_tok),
                })
                .collect();
            Some(Bucket {
                id,
                tokens: b.tokens,
                count: b.count,
                items,
                in_tok: (cm && b.in_tok > 0).then_some(b.in_tok),
                out_tok: (cm && b.out_tok > 0).then_some(b.out_tok),
            })
        })
        .collect();
    built.sort_by(|a, b| b.tokens.cmp(&a.tokens));

    let last = CacheTokens {
        input: last_step.as_ref().map_or(0, |s| s.input),
        cache_read: last_step.as_ref().map_or(0, |s| s.cache_read),
        cache_write: last_step.as_ref().map_or(0, |s| s.cache_write),
    };
    let skip = steps.len().saturating_sub(200);
    Attribution {
        estimated_total: built.iter().map(|b| b.tokens).sum(),
        buckets: built,
        steps: steps.split_off(skip),
        media: Media { count: media_count, bytes: media_bytes, dims: (!dims.is_empty()).then_some(dims) },
        cache: Cache { last, session: CacheTokens { input: tot_in, cache_read: tot_cr, cache_write: tot_cw }, misses },
        last_step,
    }
}

// ---- the two routes -------------------------------------------------------------------------------------------

fn fallback_model() -> ModelRef {
    ModelRef { id: "unknown".into(), provider_id: "unknown".into(), variant: None }
}

/// `resolveWindowLimits`: the model's input window, and where compaction triggers when it is known.
fn window_limits(env: &Environment) -> (i64, Option<i64>, Option<i64>) {
    let Some((_, context, input)) = &env.model else { return (0, None, None) };
    let window = match input {
        Some(i) if *i != 0 && *context != 0 => (*i).min(*context),
        Some(i) if *i != 0 => *i,
        _ => *context,
    };
    let limit = window.max(0);
    if limit <= 0 {
        return (0, None, None);
    }
    let Some(ceiling) = crate::compaction::calculate_ceiling(*context, *input, env.buffer.as_ref()) else { return (limit, None, None) };
    let trigger = ceiling.min(limit).max(0);
    (limit, Some(trigger), Some((limit - trigger).max(0)))
}

/// `SessionContextUsage.get`: per-step provider-delta occupancy and the bucket breakdown of the active epoch.
pub fn usage(loaded: &Loaded, env: &Environment, top_items: Option<i64>, include_text: bool) -> Info {
    let prompt = resolve_prompt(loaded, env, include_text);
    let items = project(&loaded.visible, loaded.model.as_ref().unwrap_or(&fallback_model()), &loaded.tool_blobs, &env.paths);
    let attr = attribute(&items, &prompt, top_items.unwrap_or(12).max(0) as usize);
    let (limit, compaction_trigger, reserve) = window_limits(env);
    let window = Window {
        measured: attr.last_step.as_ref().map_or(0, |s| s.prompt),
        limit,
        compaction_trigger,
        reserve,
        last_output: attr.last_step.as_ref().map_or(0, |s| s.output),
        last_reasoning: attr.last_step.as_ref().map_or(0, |s| s.reasoning),
        model: loaded.model.clone(),
    };
    Info {
        session_id: loaded.session_id.clone(),
        through_seq: loaded.through_seq,
        compacted: loaded.compaction_count > 0,
        compaction_count: loaded.compaction_count,
        estimated_total: attr.estimated_total,
        window,
        cache: attr.cache,
        media: attr.media,
        prompt: Prompt {
            source: prompt.source,
            system: prompt
                .system
                .iter()
                .map(|s| PromptPart { label: s.label.clone(), source: s.source.clone(), chars: s.chars, tokens: s.tokens, text: s.text.clone() })
                .collect(),
            tools: prompt.tools,
        },
        buckets: attr.buckets,
        steps: attr.steps,
    }
}

/// `SessionContextUsage.raw`: the request's parts in wire order, without message bodies.
pub fn raw(loaded: &Loaded, env: &Environment, include_prompt: bool) -> RawInfo {
    let keep = include_prompt;
    let prompt = resolve_prompt(loaded, env, keep);
    let items = project(&loaded.visible, loaded.model.as_ref().unwrap_or(&fallback_model()), &loaded.tool_blobs, &env.paths);
    let mut parts: Vec<RawPart> = Vec::new();
    let mut offset = 0i64;
    let mut push = |parts: &mut Vec<RawPart>, slot: &'static str, d: Draft, text: Option<String>| {
        let tokens = d.tokens.max(0);
        parts.push(RawPart {
            index: parts.len() as i64,
            slot,
            wire: d.wire,
            role: d.role,
            category: d.category,
            title: d.title,
            chars: d.chars.max(0),
            tokens,
            offset_tokens: offset,
            meta: d.meta,
            item_ref: Some(d.item_ref),
            text,
        });
        offset += tokens;
    };
    for s in &prompt.system {
        let d = Draft {
            wire: s.wire.clone(),
            role: "system",
            category: s.category,
            title: s.label.clone(),
            chars: s.chars,
            tokens: s.tokens,
            item_ref: s.item_ref.clone(),
            meta: None,
        };
        push(&mut parts, "system", d, if keep { s.text.clone() } else { None });
    }
    if !prompt.tools.is_empty() {
        let n = prompt.tools.len();
        let text = keep.then(|| {
            let joined = prompt.tools.iter().filter_map(|t| t.text.as_deref()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(",");
            format!("[{joined}]")
        });
        let chars = text.as_deref().map_or_else(|| tools_len(&prompt.tools), |t| js_len(t) as i64);
        let d = Draft {
            wire: "tools.definitions[]".into(),
            role: "tools",
            category: "cm_catalog",
            title: format!("Tool definitions ({n})"),
            chars,
            tokens: estimate_tokens(chars as usize, 3.5),
            item_ref: ItemRef::new("tools"),
            meta: Some(format!("{n} {}", if n == 1 { "tool" } else { "tools" })),
        };
        push(&mut parts, "tools", d, text);
    }
    let measured = items.iter().rev().find_map(|e| match e {
        Item::Step(s) => Some(s.prompt),
        _ => None,
    });
    for it in items {
        if let Item::Wire(w) = it {
            push(&mut parts, "messages", w.part, None);
        }
    }
    RawInfo {
        session_id: loaded.session_id.clone(),
        through_seq: loaded.through_seq,
        source: prompt.source,
        model: loaded.model.clone(),
        measured_prompt: measured.unwrap_or(0),
        parts,
    }
}
