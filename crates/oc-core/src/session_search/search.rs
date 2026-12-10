//! `SessionSearch` (`core/src/session/search.ts`, 2.4.5): searches the full-text index and lists or reads sessions.

use std::sync::LazyLock;

use oc_schema::message::{AssistantContent, CompactionStatus, ToolState};
use oc_schema::types::ToolContent;
use oc_schema::Message;
use oc_storage::Database;
use regex::Regex;
use rusqlite::types::Value as Sql;
use rusqlite::OptionalExtension;
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;

use super::index;

/// Characters of context on each side of a snippet's match.
const SNIPPET_CONTEXT: usize = 120;
/// Characters of a tool's input shown in its one-line summary.
const TOOL_SUMMARY_INPUT: usize = 120;
const MAX_MATCHES_PER_SESSION: usize = 3;

const VISIBLE_TYPES: &[&str] = &["user", "assistant", "compaction", "shell", "synthetic", "skill"];
const VISIBLE_WITH_SYSTEM: &[&str] = &["user", "assistant", "compaction", "shell", "synthetic", "skill", "system"];

/// The failures of search and read; `message()` is what the tools report.
#[derive(Debug, Clone, PartialEq)]
pub enum SearchError {
    IndexUnavailable(String),
    SessionNotFound(String),
    MessageNotFound { session_id: String, message_id: String },
}

impl SearchError {
    pub fn message(&self) -> String {
        match self {
            SearchError::IndexUnavailable(reason) => reason.clone(),
            SearchError::SessionNotFound(id) => format!("Session not found: {id}"),
            SearchError::MessageNotFound { session_id, message_id } => format!("Message {message_id} not found in session {session_id}"),
        }
    }

    pub fn tag(&self) -> &'static str {
        match self {
            SearchError::IndexUnavailable(_) => "SessionSearch.IndexUnavailableError",
            SearchError::SessionNotFound(_) => "SessionSearch.SessionNotFoundError",
            SearchError::MessageNotFound { .. } => "SessionSearch.MessageNotFoundError",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SearchInput {
    pub query: Option<String>,
    /// Only sessions in this project. Ignored when `session_id` is set.
    pub project_id: Option<String>,
    pub session_id: Option<String>,
    pub directory: Option<String>,
    pub subagents: Option<bool>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct ReadInput {
    pub session_id: String,
    pub message_id: Option<String>,
    /// `around` (default), `before` or `after`.
    pub direction: Option<String>,
    pub limit: Option<i64>,
    pub full: bool,
}

struct SessionRow {
    id: String,
    title: Option<String>,
    directory: String,
    parent_id: Option<String>,
    created: i64,
    updated: i64,
}

const SESSION_COLUMNS: &str = "id, title, directory, parent_id, time_created, time_updated";

fn session_row(r: &rusqlite::Row) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: r.get(0)?,
        title: r.get(1)?,
        directory: r.get(2)?,
        parent_id: r.get::<_, Option<String>>(3)?,
        created: r.get(4)?,
        updated: r.get(5)?,
    })
}

/// `formatTime`: `YYYY-MM-DD HH:MM`, in UTC.
pub fn format_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

/// `toSummary`: keys in `SessionSummary` order.
fn summary(row: &SessionRow) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("sessionID".into(), json!(row.id));
    m.insert("title".into(), json!(row.title.as_deref().filter(|t| !t.is_empty()).unwrap_or("(untitled)")));
    m.insert("directory".into(), json!(row.directory));
    m.insert("created".into(), json!(format_time(row.created)));
    m.insert("updated".into(), json!(format_time(row.updated)));
    if let Some(parent) = &row.parent_id {
        m.insert("parentID".into(), json!(parent));
    }
    m
}

fn clamp(value: i64, min: i64, max: i64) -> i64 {
    value.max(min).min(max)
}

fn normalize_dir(directory: &str) -> String {
    let slashed = directory.trim().replace('\\', "/");
    let slashed = slashed.trim_end_matches('/');
    if slashed.is_empty() { "/".into() } else { slashed.to_string() }
}

fn escape_like(value: &str) -> String {
    value.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// `sessionConditions`: SQL over `session_v2` and its parameters.
fn session_conditions(session_id: Option<&str>, project_id: Option<&str>, directory: Option<&str>, subagents: bool) -> (Vec<String>, Vec<Sql>) {
    let mut conditions = Vec::new();
    let mut params = Vec::new();
    if let Some(id) = session_id.filter(|s| !s.is_empty()) {
        conditions.push("session_v2.id = ?".to_string());
        params.push(Sql::Text(id.into()));
    }
    if let Some(project) = project_id.filter(|s| !s.is_empty()) {
        conditions.push("session_v2.project_id = ?".to_string());
        params.push(Sql::Text(project.into()));
    }
    if let Some(directory) = directory.filter(|s| !s.is_empty()) {
        let dir = normalize_dir(directory);
        let prefix = if dir == "/" { "/%".to_string() } else { format!("{}/%", escape_like(&dir)) };
        conditions.push("(session_v2.directory = ? OR session_v2.directory LIKE ? ESCAPE '\\')".to_string());
        params.push(Sql::Text(dir));
        params.push(Sql::Text(prefix));
    }
    if !subagents {
        conditions.push("session_v2.parent_id IS NULL".to_string());
    }
    (conditions, params)
}

/// `search`: lists sessions without a query, searches the index with one.
pub fn search(db: &Database, input: &SearchInput) -> Result<Value, SearchError> {
    let query = input.query.as_deref().map(str::trim).unwrap_or_default();
    if query.is_empty() {
        return Ok(list_sessions(db, input));
    }
    search_sessions(db, input, query)
}

fn list_sessions(db: &Database, input: &SearchInput) -> Value {
    let limit = clamp(input.limit.unwrap_or(20), 1, 100);
    let offset = input.offset.unwrap_or(0).max(0);
    let scoped = input.session_id.as_deref().filter(|s| !s.is_empty());
    let (conditions, mut params) = session_conditions(
        scoped,
        if scoped.is_some() { None } else { input.project_id.as_deref() },
        input.directory.as_deref(),
        if scoped.is_some() { true } else { input.subagents.unwrap_or(false) },
    );
    let filter = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };
    params.push(Sql::Integer(limit + 1));
    params.push(Sql::Integer(offset));
    let rows: Vec<SessionRow> = db
        .with(|c| {
            let mut s = c.prepare(&format!(
                "SELECT {SESSION_COLUMNS} FROM session_v2{filter} ORDER BY session_v2.time_updated DESC, session_v2.id DESC LIMIT ? OFFSET ?"
            ))?;
            s.query_map(rusqlite::params_from_iter(params), session_row)?.collect()
        })
        .unwrap_or_default();
    let next = if rows.len() as i64 > limit { json!(offset + limit) } else { Value::Null };
    let sessions: Vec<Value> = rows.iter().take(limit as usize).map(|r| Value::Object(summary(r))).collect();
    // `SearchOutput` encodes in schema order: next, results, sessions.
    json!({ "next": next, "sessions": sessions })
}

static FTS_SYNTAX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"["*]|(?-u:\b)(?:AND|OR|NOT)(?-u:\b)"#).unwrap());
static LETTER_OR_NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]").unwrap());
static NOT_LETTER_OR_NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").unwrap());
static DIACRITIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Diacritic}").unwrap());
static SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:ies|ing|ed|es|s|ly|er|est|tion|ment|ness)$").unwrap());

fn has_fts_syntax(query: &str) -> bool {
    FTS_SYNTAX.is_match(query)
}

/// `plainOrQuery`: every word with a letter or digit as a quoted phrase, joined with OR.
fn plain_or_query(folded: &str) -> Option<String> {
    let terms: Vec<String> = folded
        .split(|c: char| c.is_whitespace())
        .filter_map(|raw| {
            let cleaned = raw.replace('"', "");
            LETTER_OR_NUMBER.is_match(&cleaned).then(|| format!("\"{cleaned}\""))
        })
        .collect();
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

fn search_sessions(db: &Database, input: &SearchInput, query: &str) -> Result<Value, SearchError> {
    let folded = index::fold_text(query);
    let Some(fallback) = plain_or_query(&folded) else { return Ok(json!({ "results": [] })) };
    let limit = clamp(input.limit.unwrap_or(5), 1, 20);
    let hit_limit = (limit * 20).clamp(100, 400);
    let scoped = input.session_id.as_deref().filter(|s| !s.is_empty());
    let (conditions, params) = session_conditions(
        scoped,
        if scoped.is_some() { None } else { input.project_id.as_deref() },
        input.directory.as_deref(),
        if scoped.is_some() { true } else { input.subagents.unwrap_or(true) },
    );
    let filter = if conditions.is_empty() { String::new() } else { format!(" AND {}", conditions.join(" AND ")) };
    let run = |expression: &str| -> anyhow::Result<Vec<(String, String)>> {
        let mut bound = vec![Sql::Text(expression.to_string())];
        bound.extend(params.iter().cloned());
        bound.push(Sql::Integer(hit_limit));
        db.with(|c| {
            let mut s = c.prepare(&format!(
                "SELECT d.source_id AS source_id, d.session_id AS session_id,
        bm25(session_search, 3.0, 2.0, 1.5, 1.0) AS score
      FROM session_search
      JOIN session_search_document AS d ON d.id = session_search.rowid
      JOIN session_v2 ON session_v2.id = d.session_id
      WHERE session_search MATCH ?{filter}
      ORDER BY score
      LIMIT ?"
            ))?;
            s.query_map(rusqlite::params_from_iter(bound), |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
        })
    };
    let unavailable = || SearchError::IndexUnavailable("Session search index is unavailable.".into());
    let raw = if has_fts_syntax(&folded) { folded.clone() } else { fallback.clone() };
    let hits = match run(&raw) {
        Ok(hits) => hits,
        Err(e) if index::is_query_error(&e) => {
            if raw == fallback {
                return Err(unavailable());
            }
            match run(&fallback) {
                Ok(hits) => hits,
                Err(e) if index::is_query_error(&e) => return Err(unavailable()),
                Err(e) => return Err(SearchError::IndexUnavailable(e.to_string())),
            }
        }
        Err(e) => return Err(SearchError::IndexUnavailable(e.to_string())),
    };

    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    for (source, session) in hits {
        if let Some((_, list)) = grouped.iter_mut().find(|(s, _)| *s == session) {
            if list.len() < MAX_MATCHES_PER_SESSION && !list.contains(&source) {
                list.push(source);
            }
            continue;
        }
        if grouped.len() as i64 >= limit {
            continue;
        }
        grouped.push((session, vec![source]));
    }
    if grouped.is_empty() {
        return Ok(json!({ "results": [] }));
    }
    let session_ids: Vec<&str> = grouped.iter().map(|(s, _)| s.as_str()).collect();
    let sessions: Vec<SessionRow> = db
        .with(|c| {
            let marks = vec!["?"; session_ids.len()].join(", ");
            let mut s = c.prepare(&format!("SELECT {SESSION_COLUMNS} FROM session_v2 WHERE id IN ({marks})"))?;
            s.query_map(rusqlite::params_from_iter(session_ids.iter()), session_row)?.collect()
        })
        .unwrap_or_default();
    let message_ids: Vec<String> =
        grouped.iter().flat_map(|(session, sources)| sources.iter().filter(move |s| *s != session).cloned()).collect();
    let messages = decode_window_rows(db, &rows_by_id(db, &message_ids));
    let terms = parse_snippet_terms(query);

    let mut results = Vec::new();
    for (session_id, sources) in &grouped {
        let Some(session) = sessions.iter().find(|s| &s.id == session_id) else { continue };
        let mut matches = Vec::new();
        for source in sources {
            if source == session_id {
                let Some(title) = session.title.as_deref().filter(|t| !t.is_empty()) else { continue };
                matches.push(json!({ "type": "title", "time": format_time(session.created), "snippet": make_snippet(title, &terms) }));
                continue;
            }
            let Some((row, message)) = messages.iter().find(|(row, _)| &row.id == source) else { continue };
            let text = extract_indexed_text(message);
            if text.is_empty() {
                continue;
            }
            matches.push(json!({
                "messageID": row.id,
                "type": row.kind,
                "time": format_time(row.created),
                "snippet": make_snippet(&text, &terms),
            }));
        }
        if matches.is_empty() {
            continue;
        }
        let mut result = summary(session);
        result.insert("matches".into(), Value::Array(matches));
        results.push(Value::Object(result));
    }
    Ok(json!({ "results": results }))
}

#[derive(Clone)]
struct MessageRow {
    id: String,
    kind: String,
    data: String,
    created: i64,
}

impl oc_storage::stored::MessageRow for MessageRow {
    fn row(&mut self) -> (&str, &str, &mut String) {
        (&self.id, &self.kind, &mut self.data)
    }
}

fn message_row(r: &rusqlite::Row) -> rusqlite::Result<(i64, MessageRow)> {
    Ok((r.get(0)?, MessageRow { id: r.get(1)?, kind: r.get(2)?, data: r.get(3)?, created: r.get(4)? }))
}

fn rows_by_id(db: &Database, ids: &[String]) -> Vec<MessageRow> {
    if ids.is_empty() {
        return vec![];
    }
    db.with(|c| {
        let marks = vec!["?"; ids.len()].join(", ");
        let mut s = c.prepare(&format!("SELECT seq, id, type, data, time_created FROM session_message WHERE id IN ({marks})"))?;
        s.query_map(rusqlite::params_from_iter(ids.iter()), message_row)?.map(|r| r.map(|(_, m)| m)).collect()
    })
    .unwrap_or_default()
}

/// `decodeWindowRows`: rows with their parts, without hydrating media. A row that no longer decodes is skipped.
fn decode_window_rows(db: &Database, rows: &[MessageRow]) -> Vec<(MessageRow, Message)> {
    let mut rows = rows.to_vec();
    let _ = db.with(|c| oc_storage::stored::with_parts(c, &mut rows));
    rows.into_iter().filter_map(|row| Message::from_row(&row.id, &row.kind, &row.data).ok().map(|m| (row, m))).collect()
}

/// `text.slice(0, max)` in UTF-16 units.
fn slice16(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = end.min(units.len());
    let start = start.min(end);
    String::from_utf16_lossy(&units[start..end])
}

fn len16(text: &str) -> usize {
    text.encode_utf16().count()
}

fn extract_indexed_text(message: &Message) -> String {
    match message {
        Message::User { text, .. } => slice16(text, 0, index::MAX_TEXT),
        Message::Compaction(c) => match &c.status {
            CompactionStatus::Completed { summary, .. } => slice16(summary, 0, index::MAX_TEXT),
            _ => String::new(),
        },
        Message::Assistant(a) => {
            let joined = a
                .content
                .iter()
                .filter_map(|part| match part {
                    AssistantContent::Text { text, .. } if !text.trim().is_empty() => Some(slice16(text, 0, index::MAX_TEXT)),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            slice16(&joined, 0, index::MAX_TEXT)
        }
        _ => String::new(),
    }
}

/// `normalizeText`: folded, decomposed, without diacritics, lowercased.
fn normalize_text(value: &str) -> String {
    let decomposed: String = index::fold_text(value).nfd().collect();
    DIACRITIC.replace_all(&decomposed, "").to_lowercase()
}

/// `normalizeWithOffsets`: the normalized text in UTF-16 units, each mapped to its source character's UTF-16 offset.
/// ASCII is lowercased as it is (only `^` and `` ` ``, which `\p{Diacritic}` strips, drop out); other characters are
/// normalized one at a time.
fn normalize_with_offsets(value: &str) -> (Vec<u16>, Vec<usize>) {
    let mut normalized = Vec::with_capacity(value.len());
    let mut offsets = Vec::with_capacity(value.len());
    let mut offset = 0;
    let mut buf = [0u8; 4];
    for ch in value.chars() {
        if ch.is_ascii() {
            if ch != '^' && ch != '`' {
                normalized.push(ch.to_ascii_lowercase() as u16);
                offsets.push(offset);
            }
            offset += 1;
            continue;
        }
        for unit in normalize_text(ch.encode_utf8(&mut buf)).encode_utf16() {
            normalized.push(unit);
            offsets.push(offset);
        }
        offset += ch.len_utf16();
    }
    (normalized, offsets)
}

fn index_of(haystack: &[u16], needle: &[u16]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `stemPrefix`: strips common English inflection suffixes (and a doubled final consonant) for snippet centering.
fn stem_prefix(term: &str) -> String {
    let stripped = SUFFIX
        .replace(term, |caps: &regex::Captures| {
            let suffix = &caps[0];
            if len16(term) - len16(suffix) >= 3 { String::new() } else { suffix.to_string() }
        })
        .into_owned();
    if len16(&stripped) < 4 {
        return stripped;
    }
    let chars: Vec<char> = stripped.chars().collect();
    let n = chars.len();
    if n >= 2 && chars[n - 1] == chars[n - 2] && "bcdfghjklmnpqrstvwxyz".contains(chars[n - 1]) {
        return chars[..n - 1].iter().collect();
    }
    stripped
}

/// `parseSnippetTerms`: the query's normalized words (no `and`/`or`/`not`), each once, longest first. Parsed once per
/// search and shared by every snippet.
pub fn parse_snippet_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for term in NOT_LETTER_OR_NUMBER.split(&normalize_text(query)) {
        if !term.is_empty() && term != "and" && term != "or" && term != "not" && !terms.iter().any(|t| t == term) {
            terms.push(term.to_string());
        }
    }
    terms.sort_by_key(|t| std::cmp::Reverse(len16(t)));
    terms
}

/// `makeSnippet`: up to [`SNIPPET_CONTEXT`] characters each side of the first query word found, matched the way the
/// index folds and stems them, in the text's original spelling.
pub fn make_snippet(text: &str, terms: &[String]) -> String {
    let (normalized, offsets) = normalize_with_offsets(text);
    let find = |needle: &str| index_of(&normalized, &needle.encode_utf16().collect::<Vec<_>>());
    let exact = terms.iter().find_map(|t| find(t));
    let at = exact.or_else(|| terms.iter().find_map(|t| find(&stem_prefix(t))));
    let origin = at.map(|i| offsets.get(i).copied().unwrap_or(0)).unwrap_or(0);
    let length = len16(text);
    let start = origin.saturating_sub(SNIPPET_CONTEXT);
    let end = (origin + SNIPPET_CONTEXT).min(length);
    let body = slice16(text, start, end).split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{}{body}{}", if start > 0 { "…" } else { "" }, if end < length { "…" } else { "" })
}

/// Reads up to `limit` messages around, before or after `message_id`, or from the newest (around, before) or oldest
/// (after) message without one. Before and after exclude the anchor, and the cursors are the oldest and newest message
/// returned, so passing one back with the same direction never repeats a message.
pub fn read(db: &Database, input: &ReadInput) -> Result<Value, SearchError> {
    let session: Option<SessionRow> = db
        .with(|c| c.query_row(&format!("SELECT {SESSION_COLUMNS} FROM session_v2 WHERE id = ?"), [&input.session_id], session_row).optional())
        .unwrap_or(None);
    let Some(session) = session else { return Err(SearchError::SessionNotFound(input.session_id.clone())) };
    let visible = if input.full { VISIBLE_WITH_SYSTEM } else { VISIBLE_TYPES };
    let types = visible.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(", ");
    let limit = clamp(input.limit.unwrap_or(7), 1, 50) as usize;
    let direction = input.direction.as_deref().unwrap_or("around");
    let page = |seq: Option<i64>, count: usize, newer: bool| -> Vec<(i64, MessageRow)> {
        let (cmp, order) = if newer { (">", "ASC") } else { ("<", "DESC") };
        let bound = if seq.is_some() { format!(" AND seq {cmp} ?2") } else { " AND (?2 IS NULL)".to_string() };
        db.with(|c| {
            let mut s = c.prepare(&format!(
                "SELECT seq, id, type, data, time_created FROM session_message WHERE session_id = ?1 AND type IN ({types}){bound} ORDER BY seq {order} LIMIT ?3"
            ))?;
            s.query_map(rusqlite::params![input.session_id, seq, (count + 1) as i64], message_row)?.collect()
        })
        .unwrap_or_default()
    };
    let anchor: Option<(i64, MessageRow)> = match &input.message_id {
        Some(id) => {
            let row = db
                .with(|c| {
                    c.query_row(
                        "SELECT seq, id, type, data, time_created FROM session_message WHERE session_id = ? AND id = ?",
                        [&input.session_id, id],
                        message_row,
                    )
                    .optional()
                })
                .unwrap_or(None);
            if row.is_none() {
                return Err(SearchError::MessageNotFound { session_id: input.session_id.clone(), message_id: id.clone() });
            }
            row
        }
        None => None,
    };
    let anchor_seq = anchor.as_ref().map(|(seq, _)| *seq);
    let anchor_id = anchor.as_ref().map(|(_, r)| r.id.clone());

    if let Some((seq, anchor_row)) = anchor.clone().filter(|_| direction == "around") {
        let before_count = (limit - 1) / 2;
        let after_count = limit - 1 - before_count;
        let before = page(Some(seq), before_count, false);
        let after = page(Some(seq), after_count, true);
        let mut rows: Vec<MessageRow> = before.iter().take(before_count).rev().map(|(_, r)| r.clone()).collect();
        rows.push(anchor_row);
        rows.extend(after.iter().take(after_count).map(|(_, r)| r.clone()));
        let older = (before.len() > before_count).then(|| rows.first().map(|r| r.id.clone())).flatten();
        let newer = (after.len() > after_count).then(|| rows.last().map(|r| r.id.clone())).flatten();
        return Ok(format_read_output(&session, &decode_window_rows(db, &rows), input.full, older, newer));
    }
    if direction == "after" {
        let rows = page(anchor_seq, limit, true);
        let page_rows: Vec<MessageRow> = rows.iter().take(limit).map(|(_, r)| r.clone()).collect();
        let older = anchor_id.as_ref().map(|a| page_rows.first().map(|r| r.id.clone()).unwrap_or_else(|| a.clone()));
        let newer = (rows.len() > limit).then(|| page_rows.last().map(|r| r.id.clone())).flatten();
        return Ok(format_read_output(&session, &decode_window_rows(db, &page_rows), input.full, older, newer));
    }
    let rows = page(anchor_seq, limit, false);
    let page_rows: Vec<MessageRow> = rows.iter().take(limit).rev().map(|(_, r)| r.clone()).collect();
    let older = (rows.len() > limit).then(|| page_rows.first().map(|r| r.id.clone())).flatten();
    let newer = anchor_id.as_ref().map(|a| page_rows.last().map(|r| r.id.clone()).unwrap_or_else(|| a.clone()));
    Ok(format_read_output(&session, &decode_window_rows(db, &page_rows), input.full, older, newer))
}

/// The cursors come before messages, so they survive when a long page is cut at the tool output limit.
fn format_read_output(session: &SessionRow, rows: &[(MessageRow, Message)], full: bool, older: Option<String>, newer: Option<String>) -> Value {
    let mut out = Map::new();
    out.insert("session".into(), Value::Object(summary(session)));
    if let Some(older) = older {
        out.insert("older".into(), json!(older));
    }
    if let Some(newer) = newer {
        out.insert("newer".into(), json!(newer));
    }
    out.insert("messages".into(), Value::Array(rows.iter().map(|(row, message)| format_message(row, message, full)).collect()));
    Value::Object(out)
}

fn non_empty(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}

fn format_message(row: &MessageRow, message: &Message, full: bool) -> Value {
    let mut base = Map::new();
    base.insert("messageID".into(), json!(row.id));
    base.insert("type".into(), json!(row.kind));
    base.insert("time".into(), json!(format_time(row.created)));
    let text = match message {
        Message::User { text, .. } | Message::Synthetic { text, .. } | Message::System { text, .. } | Message::Skill { text, .. } => {
            non_empty(text)
        }
        Message::Compaction(c) => non_empty(match &c.status {
            CompactionStatus::Completed { summary, .. } => summary,
            CompactionStatus::Failed { error, .. } => &error.message,
            CompactionStatus::Running { .. } => "(compaction running)",
        }),
        Message::Shell { command, output, .. } => non_empty(&match output.as_ref().filter(|o| full && !o.output.is_empty()) {
            Some(o) => format!("$ {command}\n{}", o.output),
            None => format!("$ {command}"),
        }),
        Message::Assistant(a) => {
            let joined = a
                .content
                .iter()
                .filter_map(|part| match part {
                    AssistantContent::Text { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            let calls: Vec<Value> = a.content.iter().filter_map(|part| format_call(part, full)).collect();
            if let Some(text) = non_empty(&joined) {
                base.insert("text".into(), json!(text));
            }
            if !calls.is_empty() {
                base.insert("calls".into(), Value::Array(calls));
            }
            return Value::Object(base);
        }
        _ => None,
    };
    if let Some(text) = text {
        base.insert("text".into(), json!(text));
    }
    Value::Object(base)
}

/// `cap`: at most `max` UTF-16 units, then how many were left out.
fn cap(text: &str, max: usize) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let length = len16(text);
    if length <= max {
        return Some(text.to_string());
    }
    Some(format!("{}… [{} more chars]", slice16(text, 0, max), length - max))
}

fn tool_content_text(content: &[ToolContent]) -> String {
    content
        .iter()
        .map(|item| match item {
            ToolContent::Text { text } => text.clone(),
            ToolContent::File { name, mime, .. } => format!("[file: {}]", name.as_deref().unwrap_or(mime)),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `formatCall`: a one-line summary, or with `full` the call's input, output and error (in `CallDetail` order).
fn format_call(part: &AssistantContent, full: bool) -> Option<Value> {
    let AssistantContent::Tool { name, state, .. } = part else { return None };
    let (status, input) = match state {
        ToolState::Streaming { input } => ("streaming", input.clone()),
        ToolState::Running { input, .. } => ("running", Value::Object(input.clone()).to_string()),
        ToolState::Completed { input, .. } => ("completed", Value::Object(input.clone()).to_string()),
        ToolState::Error { input, .. } => ("error", Value::Object(input.clone()).to_string()),
    };
    if !full {
        let args = cap(&input, TOOL_SUMMARY_INPUT).unwrap_or_default();
        let suffix = if status == "error" { " → error" } else { "" };
        return Some(json!(format!("{name}({args}){suffix}")));
    }
    let mut detail = Map::new();
    detail.insert("name".into(), json!(name));
    detail.insert("status".into(), json!(status));
    let mut output = None;
    let mut error = None;
    match state {
        ToolState::Completed { content, .. } => output = non_empty(&tool_content_text(content)),
        ToolState::Error { error: e, content, .. } => {
            error = non_empty(&e.message);
            if let Some(content) = content {
                output = non_empty(&tool_content_text(content));
            }
        }
        _ => {}
    }
    if let Some(error) = error {
        detail.insert("error".into(), json!(error));
    }
    if let Some(input) = non_empty(&input) {
        detail.insert("input".into(), json!(input));
    }
    if let Some(output) = output {
        detail.insert("output".into(), json!(output));
    }
    Some(Value::Object(detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stems_and_folds_like_upstream() {
        assert_eq!(stem_prefix("running"), "run");
        assert_eq!(stem_prefix("notes"), "not");
        assert_eq!(stem_prefix("is"), "is");
        assert_eq!(normalize_text("Hóa ĐƠN Straße"), "hoa don strasse");
        assert!(has_fts_syntax("a AND b"));
        assert!(!has_fts_syntax("ANDROID"));
        assert_eq!(plain_or_query("GLM-5.3 -- \"x\"").as_deref(), Some("\"GLM-5.3\" OR \"x\""));
        assert_eq!(plain_or_query("  --  "), None);
        assert_eq!(format_time(Date::parse("2026-11-20T12:00:00Z")), "2026-11-20 12:00");
    }

    struct Date;
    impl Date {
        fn parse(s: &str) -> i64 {
            chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
        }
    }
}
