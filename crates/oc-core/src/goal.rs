//! `/goal` (`core/src/plugin/goal.ts`): the built-in `opencode.goal` plugin, written natively.
//!
//! A session's goal lives in the plugin's storage (`plugin:<utf-16 hex "opencode.goal">:session:<id>`). Clients
//! read it through the `opencode.goal` RPC (`get`) and follow `rpc.opencode.goal.changed`, published in the
//! session's location on every write. The `goal` command sets, pauses, resumes and clears it; the idle hook asks
//! a reviewer whether the objective is met and either continues the same execution with a synthetic continuation
//! or settles the goal; the `experimental.step` hook records a hidden reminder of an active goal a compaction may
//! have hidden (2.6.4, #72057); a 30-minute watchdog pauses a goal that waits on background work that never reports.
//! Reads that decide and every write go through a per-session lock shared by all locations.
//!
//! Upstream runs one plugin instance per location; the state is global, so ocd keeps one instance per server
//! process ([`Goals`] on the runner engine) and checks per location whether the built-in is enabled.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use oc_ai::types::{ContentPart, Role};
use oc_schema::Message;
use oc_schema::event::Delivery;
use oc_schema::types::{Metadata, SessionInfo};
use oc_storage::Database;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::bus::Bus;
use crate::runner::Engine;

pub const PLUGIN_ID: &str = "opencode.goal";
pub const COMMAND: &str = "goal";
pub const DESCRIPTION: &str = "keep working until an objective is met [pause|resume|clear]";
pub const USAGE: &str = "Usage: /goal <objective> | pause | resume | clear";
/// The RPC id clients call (`POST /api/rpc/opencode.goal/get`).
pub const RPC_ID: &str = "opencode.goal";
/// `rpc.<id>.changed`, published on every write.
pub const CHANGED: &str = "rpc.opencode.goal.changed";
pub const MAX_OBJECTIVE: usize = 4_000;
pub const MAX_ROUNDS: u64 = 50;
pub const MAX_STALLS: f64 = 3.0;
/// How long an active goal may sit idle, waiting on background work that never reports, before it pauses.
pub const WAIT_LIMIT: Duration = Duration::from_secs(30 * 60);
/// Storage key prefix of a session's goal (inside the plugin's namespace).
const PREFIX: &str = "session:";

const KICKOFF: &str = include_str!("../../../assets/prompt/goal/kickoff.txt");
const CONTINUATION: &str = include_str!("../../../assets/prompt/goal/continuation.txt");
const JUDGE: &str = include_str!("../../../assets/prompt/goal/judge.txt");
const REMINDER: &str = include_str!("../../../assets/prompt/goal/reminder.txt");

/// The events the goal plugin follows (`ctx.event.subscribe({types})`).
const WATCHED: [&str; 9] = [
    "session.execution.started",
    "session.execution.succeeded",
    "session.execution.interrupted",
    "session.execution.failed",
    "session.step.started",
    "session.step.ended",
    "session.inbox.cancelled",
    "session.revert.committed",
    "session.deleted",
];

/// `Goal.State` field names in schema order.
const FIELDS: [&str; 9] = ["id", "objective", "status", "reason", "rounds", "maxRounds", "stalls", "boot", "updatedAt"];

/// `Goal.State`. The object keeps the key order the plugin wrote it in (a JS spread over the decoded state
/// appends new keys), which is what storage holds; RPC answers and events encode it in schema order.
#[derive(Debug, Clone, PartialEq)]
pub struct Goal(Map<String, Value>);

impl Goal {
    /// `Schema.decodeUnknownOption(Goal.State)`: the declared keys in schema order, or `None`.
    pub fn decode(value: &Value) -> Option<Goal> {
        let object = value.as_object()?;
        let mut out = Map::new();
        for field in FIELDS {
            let value = object.get(field);
            match field {
                "reason" | "stalls" => {
                    let Some(value) = value else { continue };
                    let ok = if field == "reason" { value.is_string() } else { value.is_number() };
                    if !ok {
                        return None;
                    }
                    out.insert(field.into(), value.clone());
                }
                "rounds" | "maxRounds" | "updatedAt" => {
                    out.insert(field.into(), value.filter(|v| v.is_number())?.clone());
                }
                "status" => {
                    let status = value?.as_str()?;
                    if !matches!(status, "active" | "paused" | "complete") {
                        return None;
                    }
                    out.insert(field.into(), json!(status));
                }
                _ => {
                    out.insert(field.into(), json!(value?.as_str()?));
                }
            }
        }
        Some(Goal(out))
    }

    fn new(fields: Vec<(&str, Value)>) -> Goal {
        Goal(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    fn str(&self, key: &str) -> &str {
        self.0.get(key).and_then(Value::as_str).unwrap_or_default()
    }

    fn num(&self, key: &str) -> f64 {
        self.0.get(key).and_then(Value::as_f64).unwrap_or_default()
    }

    pub fn id(&self) -> &str {
        self.str("id")
    }
    pub fn objective(&self) -> &str {
        self.str("objective")
    }
    pub fn status(&self) -> &str {
        self.str("status")
    }
    pub fn boot(&self) -> &str {
        self.str("boot")
    }
    pub fn reason(&self) -> Option<&str> {
        self.0.get("reason").and_then(Value::as_str)
    }
    pub fn rounds(&self) -> f64 {
        self.num("rounds")
    }
    pub fn max_rounds(&self) -> f64 {
        self.num("maxRounds")
    }
    pub fn stalls(&self) -> Option<f64> {
        self.0.get("stalls").and_then(Value::as_f64)
    }
    pub fn updated_at(&self) -> f64 {
        self.num("updatedAt")
    }

    /// `{...goal, ...updates}`: existing keys keep their place, new ones are appended.
    fn with(&self, updates: Vec<(&str, Value)>) -> Goal {
        let mut out = self.0.clone();
        for (k, v) in updates {
            out.insert(k.to_string(), v);
        }
        Goal(out)
    }

    /// The stored object (the plugin's own key order).
    pub fn stored(&self) -> Value {
        Value::Object(self.0.clone())
    }

    /// Encoded through `Goal.State` (schema key order), as RPC answers and events carry it.
    pub fn encoded(&self) -> Value {
        let mut out = Map::new();
        for field in FIELDS {
            if let Some(v) = self.0.get(field) {
                out.insert(field.into(), v.clone());
            }
        }
        Value::Object(out)
    }
}

/// A JS number as JSON (integral values without a fraction).
fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// `String(n)` for the numbers goals hold.
fn js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 { format!("{}", n as i64) } else { format!("{n}") }
}

fn now() -> f64 {
    oc_schema::id::now_ms() as f64
}

/// The storage key of a session's goal.
pub fn key(session_id: &str) -> String {
    format!("{}{PREFIX}{session_id}", oc_plugin::storage::namespace(PLUGIN_ID))
}

/// `read(sessionID)`
pub fn read(db: &Database, session_id: &str) -> anyhow::Result<Option<Goal>> {
    Ok(db.kv_get(&key(session_id))?.as_ref().and_then(Goal::decode))
}

/// `write(sessionID, goal)`: store (or remove) it, then publish `rpc.opencode.goal.changed` in the session's
/// location.
pub fn write(db: &Database, bus: &Bus, session_id: &str, goal: Option<&Goal>) -> anyhow::Result<()> {
    match goal {
        Some(goal) => db.kv_set(&key(session_id), &goal.stored())?,
        None => db.kv_remove(&key(session_id))?,
    }
    let data = json!({ "sessionID": session_id, "goal": goal.map(Goal::encoded).unwrap_or(Value::Null) });
    bus.publish_session_ephemeral(session_id, CHANGED, data);
    Ok(())
}

/// `sameRevision(current, expected)`: the stored goal is still the one a decision was made on (same id, status and
/// update time).
fn same_revision(current: Option<&Goal>, expected: &Goal) -> bool {
    current.is_some_and(|c| c.id() == expected.id() && c.status() == expected.status() && c.updated_at() == expected.updated_at())
}

/// `updatedAt(goal)`: keeps the stored revision increasing even when pause and resume happen in the same
/// millisecond.
fn updated_at(goal: &Goal) -> Value {
    number(now().max(goal.updated_at() + 1.0))
}

/// What the goal's current round holds (`round(sessionID, goalID)`).
#[derive(Debug, Clone, PartialEq)]
pub struct Round {
    /// The round's kickoff, resume or continuation is still in stored history.
    pub found: bool,
    /// The model called a tool, or a compaction completed, since then.
    pub progress: bool,
    /// The user's messages this round, oldest first, cut to share the excerpt budget.
    pub users: Option<Vec<String>>,
}

/// `round(sessionID, goalID)`: reads back to the last kickoff, resume or continuation. The active context can lose
/// both the marker and a user stop to compaction, so this reads stored history instead.
pub fn round(db: &Database, session_id: &str, goal_id: &str) -> anyhow::Result<Round> {
    let mut texts = Vec::new();
    let mut progress = false;
    for (_, message) in db.session_messages(session_id)?.into_iter().rev() {
        let of_goal = |metadata: &Option<Metadata>| {
            metadata.as_ref().is_some_and(|m| {
                m.get("goalID").and_then(Value::as_str) == Some(goal_id) && m.get("reminder") != Some(&Value::Bool(true))
            })
        };
        match &message {
            // Kickoffs with attachments are stored as user messages.
            Message::Synthetic { metadata, .. } | Message::User { metadata, .. } if of_goal(metadata) => {
                texts.reverse();
                return Ok(Round { found: true, progress, users: excerpts(texts) });
            }
            Message::User { text, .. } => {
                let text = js_trim(text);
                if !text.is_empty() {
                    texts.push(text.to_string());
                }
            }
            Message::Assistant(a) if a.content.iter().any(|c| matches!(c, oc_schema::message::AssistantContent::Tool { .. })) => {
                progress = true
            }
            // A completed compaction hides earlier tool calls from the active context and counts as progress.
            Message::Compaction(c) if matches!(c.status, oc_schema::message::CompactionStatus::Completed { .. }) => progress = true,
            _ => {}
        }
    }
    Ok(Round { found: false, progress: false, users: None })
}

/// `excerpts(texts)`: the excerpt budget is shared, so a long follow-up cannot push out a short stop or a later
/// reversal.
fn excerpts(texts: Vec<String>) -> Option<Vec<String>> {
    if texts.is_empty() {
        return None;
    }
    let side = (2000 / texts.len()).max(1);
    Some(
        texts
            .into_iter()
            .map(|text| {
                let units: Vec<u16> = text.encode_utf16().collect();
                if units.len() <= side * 2 {
                    return text;
                }
                let head = String::from_utf16_lossy(&units[..side]);
                let tail = String::from_utf16_lossy(&units[units.len() - side..]);
                format!("{head}…{tail}")
            })
            .collect(),
    )
}

/// `pending(sessionID, goalID)`: the goal's own prompt or notice still waits in the inbox.
fn pending(bus: &Bus, session_id: &str, goal_id: &str) -> anyhow::Result<bool> {
    Ok(crate::inbox::list(bus, session_id)?.iter().any(|item| {
        matches!(item.kind.as_str(), "user" | "synthetic") && item.payload.pointer("/metadata/goalID").and_then(Value::as_str) == Some(goal_id)
    }))
}

/// `SessionHistory.compactionBeforeStep`: the latest completed compaction, only if no assistant message has followed
/// it.
pub fn compaction_before_step(db: &Database, session_id: &str) -> anyhow::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    let row: Option<(String, String)> = db.with(|c| {
        c.query_row(
            "SELECT id, type FROM session_message WHERE session_id = ?1 AND (type = 'assistant' OR (type = 'compaction' AND json_extract(data, '$.status') = 'completed')) ORDER BY seq DESC LIMIT 1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
    })?;
    Ok(row.filter(|(_, kind)| kind == "compaction").map(|(id, _)| id))
}

/// The `opencode.goal` RPC: `get {sessionID}` → `Goal.State | null`. Errors carry the RPC failure type and
/// message (`rpc.method_not_found`, `rpc.invalid_input`).
pub fn rpc(db: &Database, method: &str, input: &Value) -> Result<Value, (String, String)> {
    if method != "get" {
        return Err(("rpc.method_not_found".into(), format!("Unknown RPC method: {RPC_ID}.{method}")));
    }
    let Some(session_id) = input.get("sessionID").and_then(Value::as_str) else {
        return Err(("rpc.invalid_input".into(), invalid_input(input)));
    };
    match read(db, session_id) {
        Ok(goal) => Ok(goal.map(|g| g.encoded()).unwrap_or(Value::Null)),
        Err(error) => {
            tracing::error!(rpc = RPC_ID, method, %error, "rpc handler failed");
            Err(("rpc.internal".into(), "RPC call failed".into()))
        }
    }
}

/// The Standard Schema failure message of `Struct({sessionID: String})`, as the RPC service reports it.
fn invalid_input(input: &Value) -> String {
    match input {
        Value::Object(o) => match o.get("sessionID") {
            None => "Missing key\n  at [\"sessionID\"]".to_string(),
            Some(_) => "Expected string\n  at [\"sessionID\"]".to_string(),
        },
        _ => "Expected object".to_string(),
    }
}

// ---------------------------------------------------------------------------------- text helpers

/// JS `\s`.
fn js_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}')
}

/// `String.prototype.trim`.
fn js_trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

/// `text.replace(/\s+/g, " ")`
fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if js_space(c) {
            if !space {
                out.push(' ');
            }
            space = true;
        } else {
            out.push(c);
            space = false;
        }
    }
    out
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `truncate(text, length)`: whitespace collapsed, at most `length` UTF-16 units with `…`.
pub fn truncate(text: &str, length: usize) -> String {
    let line = collapse(text);
    if utf16_len(&line) <= length {
        return line;
    }
    let mut out = String::new();
    let mut units = 0;
    for c in line.chars() {
        if units + c.len_utf16() > length - 1 {
            break;
        }
        units += c.len_utf16();
        out.push(c);
    }
    out.push('…');
    out
}

/// `escape(text)`
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// `render(template, values)`: one pass over `${key}`, unknown keys kept.
pub fn render(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let name_len = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
        if name_len > 0 && after[name_len..].starts_with('}') {
            let name = &after[..name_len];
            match values.iter().find(|(k, _)| *k == name) {
                Some((_, v)) => out.push_str(v),
                None => out.push_str(&rest[start..start + 2 + name_len + 1]),
            }
            rest = &after[name_len + 1..];
        } else {
            out.push_str("${");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// `unquote(text)`: `/goal "Ship the release"` and `/goal Ship the release` set the same objective.
pub fn unquote(text: &str) -> String {
    let mut chars = text.chars();
    let (Some(first), Some(last)) = (chars.next(), chars.next_back()) else { return text.to_string() };
    let close = match first {
        '"' => '"',
        '\'' => '\'',
        '“' => '”',
        '‘' => '’',
        _ => return text.to_string(),
    };
    if !matches!(last, '"' | '\'' | '”' | '’') || last != close {
        return text.to_string();
    }
    js_trim(&text[first.len_utf8()..text.len() - last.len_utf8()]).to_string()
}

fn continuation(goal: &Goal, feedback: &[Option<&str>]) -> String {
    let feedback: Vec<&str> = feedback.iter().filter_map(|f| f.filter(|s| !s.is_empty())).collect();
    render(CONTINUATION, &[("objective", &escape(goal.objective())), ("feedback", &feedback.join("\n"))])
}

/// Every goal prompt wraps the objective the same way, so this marks the objective as visible to the model.
fn objective_block(objective: &str) -> String {
    format!("<untrusted_objective>\n{}\n</untrusted_objective>", escape(objective))
}

fn same_reason(previous: Option<&str>, next: &str) -> bool {
    let normalize = |t: &str| collapse(&js_trim(t).to_lowercase());
    previous.is_some_and(|p| normalize(p) == normalize(next))
}

fn describe(goal: &Goal) -> String {
    let status = match goal.status() {
        "active" => "Goal active",
        "paused" => "Goal paused",
        _ => "Goal achieved",
    };
    let mut parts = vec![format!("{status}: {}", goal.objective())];
    if let Some(reason) = goal.reason().filter(|r| !r.is_empty()) {
        parts.push(reason.to_string());
    }
    parts.join("\n")
}

/// The reviewer's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub verdict: String,
    pub reason: String,
    pub next_step: Option<String>,
}

/// `parseVerdict(text)`: reviewers sometimes wrap the JSON in a code fence or add a sentence around it.
pub fn parse_verdict(text: &str) -> Option<Verdict> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end < start {
        return None;
    }
    let value: Value = serde_json::from_str(&text[start..=end]).ok()?;
    let object = value.as_object()?;
    let verdict = object.get("verdict")?.as_str()?;
    if !matches!(verdict, "done" | "continue" | "blocked" | "paused" | "wait") {
        return None;
    }
    let reason = object.get("reason")?.as_str()?.to_string();
    let next_step = match object.get("next_step") {
        None => None,
        Some(v) => Some(v.as_str()?.to_string()),
    };
    Some(Verdict { verdict: verdict.to_string(), reason, next_step })
}

/// The judge's outcome.
#[derive(Debug, Clone, PartialEq)]
enum Judged {
    Overflow,
    Verdict(Option<Verdict>),
}

/// What a `goal` command admits after writing the goal (the caller admits it through the session API).
#[derive(Debug, Clone, PartialEq)]
pub enum Admit {
    None,
    /// `ctx.session.prompt({...prompt, text, metadata, delivery})`: a kickoff that carries attachments.
    Prompt { text: String, metadata: Metadata },
    /// `ctx.session.synthetic({text, description?, metadata, delivery?})`.
    Synthetic { text: String, description: Option<String>, metadata: Metadata, delivery: bool },
}

pub(crate) fn goal_metadata(goal_id: &str) -> Metadata {
    let mut m = Metadata::new();
    m.insert("source".into(), json!("goal"));
    m.insert("goalID".into(), json!(goal_id));
    m
}

/// Background work of an idle session (`SessionIdleBackground`).
pub type Background = Vec<Value>;

// ---------------------------------------------------------------------------------- service

/// The process-wide goal plugin state.
pub struct Goals {
    /// Identifies this server process: a goal armed by an earlier process comes back paused.
    boot: String,
    /// One compaction per round when the reviewer's request is too large: session → `{goalID}:{rounds}`.
    compacted: Mutex<HashMap<String, String>>,
    /// Watchdog timers: session → (generation, task).
    timers: Mutex<HashMap<String, (u64, tokio::task::JoinHandle<()>)>>,
    generation: AtomicU64,
    /// The wait limit the watchdog sleeps for ([`WAIT_LIMIT`]; tests shorten it).
    wait: Mutex<Duration>,
    /// A session keeps its goal across locations, so one lock per session serves them all.
    locks: crate::inbox::Locks,
}

impl Default for Goals {
    fn default() -> Self {
        Goals {
            boot: uuid::Uuid::new_v4().to_string(),
            compacted: Mutex::new(HashMap::new()),
            timers: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
            wait: Mutex::new(WAIT_LIMIT),
            locks: Default::default(),
        }
    }
}

impl Goals {
    pub fn boot(&self) -> &str {
        &self.boot
    }

    /// Test hook: how long the watchdog waits (the pause reason still names [`WAIT_LIMIT`]).
    pub fn set_wait_limit(&self, wait: Duration) {
        *self.wait.lock() = wait;
    }

    fn remove_timer(&self, session_id: &str) {
        if let Some((_, handle)) = self.timers.lock().remove(session_id) {
            handle.abort();
        }
    }
}

impl Engine {
    /// Whether the built-in goal plugin runs at the session's location (`-opencode.goal` removes it).
    pub fn goal_enabled(&self, session: &SessionInfo) -> bool {
        self.app.plugins.builtin_enabled(&crate::location::canonical_directory(&session.location.directory), PLUGIN_ID)
    }

    /// `snapshot(sessionID)`: the goal read under the session's lock, so it reflects a command that is admitting.
    pub async fn goal_snapshot(&self, session_id: &str) -> anyhow::Result<Option<Goal>> {
        let lock = self.goals.locks.get(session_id);
        let _held = lock.lock().await;
        read(&self.app.db, session_id)
    }

    /// `replace(sessionID, expected, next)`: writes only when the stored goal is still the one the decision was made
    /// on.
    async fn goal_replace(&self, session_id: &str, expected: &Goal, next: Option<&Goal>) -> anyhow::Result<bool> {
        let lock = self.goals.locks.get(session_id);
        let _held = lock.lock().await;
        if !same_revision(read(&self.app.db, session_id)?.as_ref(), expected) {
            return Ok(false);
        }
        write(&self.app.db, &self.app.bus, session_id, next)?;
        Ok(true)
    }

    /// `settle(sessionID, goal, status, reason)`
    async fn goal_settle(&self, session_id: &str, goal: &Goal, status: &str, reason: &str) -> anyhow::Result<()> {
        let next = goal.with(vec![("status", json!(status)), ("reason", json!(reason)), ("updatedAt", updated_at(goal))]);
        self.goal_replace(session_id, goal, Some(&next)).await?;
        Ok(())
    }

    /// `pauseActive(sessionID, reason)`
    async fn goal_pause_active(&self, session_id: &str, reason: &str) -> anyhow::Result<()> {
        match self.goal_snapshot(session_id).await? {
            Some(goal) if goal.status() == "active" => self.goal_settle(session_id, &goal, "paused", reason).await,
            _ => Ok(()),
        }
    }

    /// `ctx.session.synthetic(...)`: admit and wake the session unless it is reverted.
    pub async fn goal_synthetic(
        &self,
        session_id: &str,
        text: String,
        description: Option<String>,
        metadata: Metadata,
        delivery: Option<Delivery>,
    ) -> anyhow::Result<()> {
        let admitted = self.app.sessions.synthetic(session_id, None, text, description, Some(metadata), delivery).await?;
        if self.app.sessions.should_wake_synthetic(session_id, &admitted)
            && let Some(c) = self.app.coordinator.get()
        {
            c.wake(session_id, crate::inbox::Scope::Input);
        }
        Ok(())
    }

    /// The `goal` command's `execute`, with nothing admitted: what it would admit is returned instead. The goal is
    /// written all the same (an armed goal that nothing runs).
    pub async fn goal_command(&self, session_id: &str, text: &str, attached: bool) -> Result<Admit, String> {
        let admitted = Mutex::new(Admit::None);
        self.goal_command_with(session_id, text, attached, |admit| {
            *admitted.lock() = admit;
            async { Ok(()) }
        })
        .await?;
        Ok(admitted.into_inner())
    }

    /// The `goal` command's `execute`. `text` is the prompt text, `attached` whether the prompt carries files, agents
    /// or skills; `admit` admits the kickoff or resume through the session API. The whole command holds the
    /// session's goal lock, and a goal is written only once its message was admitted (2.6.4, #72057): admission may
    /// wake the runner or commit a staged revert, and both must see the state after the command. Errors are the
    /// command's failure message.
    pub async fn goal_command_with<F, Fut>(&self, session_id: &str, text: &str, attached: bool, admit: F) -> Result<(), String>
    where
        F: FnOnce(Admit) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        let lock = self.goals.locks.get(session_id);
        let _held = lock.lock().await;
        let (db, bus) = (&self.app.db, &self.app.bus);
        let fail = |e: anyhow::Error| e.to_string();
        let text = unquote(js_trim(text));
        let control = text.to_lowercase();
        let goal = read(db, session_id).map_err(fail)?;
        if text.is_empty() {
            return Err(match goal {
                Some(goal) => format!("{}\n{USAGE}", describe(&goal)),
                None => USAGE.to_string(),
            });
        }
        let boot = self.goals.boot.clone();
        match control.as_str() {
            "pause" => {
                let Some(goal) = goal.filter(|g| g.status() == "active") else { return Err("No active goal to pause.".into()) };
                // The user's command wins over the loop, so it writes without the loop's guard.
                let next = goal.with(vec![("status", json!("paused")), ("reason", json!("Paused by the user")), ("updatedAt", updated_at(&goal))]);
                return write(db, bus, session_id, Some(&next)).map_err(fail);
            }
            "resume" => {
                let Some(goal) = goal.filter(|g| g.status() == "paused") else { return Err("No paused goal to resume.".into()) };
                let resumed = Goal::new(vec![
                    ("id", json!(goal.id())),
                    ("objective", json!(goal.objective())),
                    ("status", json!("active")),
                    // The resume continuation is the first round of the new budget.
                    ("rounds", json!(1)),
                    ("maxRounds", number(goal.max_rounds())),
                    ("boot", json!(boot)),
                    ("updatedAt", updated_at(&goal)),
                ]);
                admit(Admit::Synthetic {
                    text: continuation(&resumed, &[Some("The user resumed the goal.")]),
                    description: None,
                    metadata: goal_metadata(resumed.id()),
                    delivery: true,
                })
                .await?;
                return write(db, bus, session_id, Some(&resumed)).map_err(fail);
            }
            "clear" => {
                if goal.is_none() {
                    return Err("No goal is set.".into());
                }
                return write(db, bus, session_id, None).map_err(fail);
            }
            _ => {}
        }
        let length = utf16_len(&text);
        if length > MAX_OBJECTIVE {
            return Err(format!("A goal objective is limited to {MAX_OBJECTIVE} characters (got {length})."));
        }
        let created = Goal::new(vec![
            ("id", json!(uuid::Uuid::new_v4().to_string())),
            ("objective", json!(text)),
            ("status", json!("active")),
            ("rounds", json!(0)),
            ("maxRounds", json!(MAX_ROUNDS)),
            ("boot", json!(boot)),
            ("updatedAt", number(now())),
        ]);
        let session = self.app.sessions.get(session_id).map_err(|e| e.to_string())?;
        // Titles come from the first user message, and a notice kickoff is not one, so name the session here.
        if crate::title::is_untitled(&session) {
            self.app.sessions.rename(session_id, &truncate(&text, 60)).map_err(|e| e.to_string())?;
        }
        let kickoff = render(KICKOFF, &[("objective", &escape(&text))]);
        let metadata = goal_metadata(created.id());
        // Timelines show a described synthetic message as one notice row instead of the whole kickoff. Only a
        // prompt can carry attachments, so those still go through as the user's message.
        admit(if attached {
            Admit::Prompt { text: kickoff, metadata }
        } else {
            Admit::Synthetic { text: kickoff, description: Some(format!("Goal: {}", truncate(&text, 120))), metadata, delivery: true }
        })
        .await?;
        write(db, bus, session_id, Some(&created)).map_err(fail)
    }

    /// `SessionBackground.outstanding`: background jobs still running for the session or any descendant.
    pub fn outstanding(&self, session_id: &str) -> Background {
        crate::job::outstanding(&self.app, session_id, &[])
    }

    /// The goal plugin's `experimental.idle` hook. Failures pause the goal instead of failing the execution.
    pub async fn goal_idle(self: &Arc<Self>, session_id: &str, background: &Background) {
        if let Err(error) = self.goal_idle_inner(session_id, background).await {
            tracing::warn!(sessionID = session_id, %error, "goal continuation failed");
            let _ = self.goal_pause_active(session_id, "The goal stopped after an error").await;
        }
    }

    async fn goal_idle_inner(self: &Arc<Self>, session_id: &str, background: &Background) -> anyhow::Result<()> {
        let (db, bus) = (&self.app.db, &self.app.bus);
        let Some(goal) = self.goal_snapshot(session_id).await?.filter(|g| g.status() == "active") else { return Ok(()) };
        if goal.boot() != self.goals.boot {
            return self.goal_settle(session_id, &goal, "paused", "The server restarted while the goal was active").await;
        }
        // The session's own running subagent, image, video or script wakes it with its notice, and the hook runs again then.
        // A grandchild reports to its own parent, so it would never wake this session.
        let own = |work: &Value, kinds: &[&str]| {
            work.get("kind").and_then(Value::as_str).is_some_and(|k| kinds.contains(&k))
                && work.get("sessionID").and_then(Value::as_str) == Some(session_id)
        };
        if background.iter().any(|w| own(w, &["subagent", "image", "video", "codemode"])) {
            return Ok(());
        }
        if pending(bus, session_id, goal.id())? {
            return Ok(());
        }
        let current = round(db, session_id, goal.id())?;
        if !current.found {
            return Ok(());
        }
        if goal.rounds() >= goal.max_rounds() {
            let reason = format!("Reached the limit of {} rounds", js_number(goal.max_rounds()));
            return self.goal_settle(session_id, &goal, "paused", &reason).await;
        }
        // Only the session's own shells wake it when they finish.
        let shells: Vec<String> = background
            .iter()
            .filter(|w| own(w, &["shell"]))
            .filter_map(|w| w.get("command").and_then(Value::as_str).map(str::to_string))
            .collect();
        let verdict = self.goal_judge(session_id, &goal, &shells, current.users.as_deref()).await?;
        // A pause and resume can keep the goal's id while invalidating the review.
        if crate::inbox::has(bus, session_id, None)? {
            return Ok(());
        }
        if !same_revision(self.goal_snapshot(session_id).await?.as_ref(), &goal) {
            return Ok(());
        }
        if verdict != Judged::Overflow {
            self.goals.compacted.lock().remove(session_id);
        }
        let verdict = match verdict {
            Judged::Overflow => {
                let marker = format!("{}:{}", goal.id(), js_number(goal.updated_at()));
                let repeated = self.goals.compacted.lock().get(session_id) == Some(&marker);
                if repeated {
                    self.goals.compacted.lock().remove(session_id);
                    return self.goal_settle(session_id, &goal, "paused", "The goal reviewer's request is too large for the model").await;
                }
                self.goals.compacted.lock().insert(session_id.to_string(), marker);
                // The runner compacts before going idle, then runs this hook again on the smaller history.
                self.goal_compact(session_id).await?;
                return Ok(());
            }
            Judged::Verdict(None) => {
                return self.goal_settle(session_id, &goal, "paused", "The goal reviewer gave no usable verdict").await;
            }
            Judged::Verdict(Some(v)) => v,
        };
        match verdict.verdict.as_str() {
            "wait" => return Ok(()),
            "done" => return self.goal_settle(session_id, &goal, "complete", &verdict.reason).await,
            "continue" => {}
            _ => return self.goal_settle(session_id, &goal, "paused", &verdict.reason).await,
        }
        let stalled = same_reason(goal.reason(), &verdict.reason) || !current.progress;
        let stalls = if stalled { goal.stalls().unwrap_or(0.0) + 1.0 } else { 0.0 };
        if stalls >= MAX_STALLS {
            return self.goal_settle(session_id, &goal, "paused", &format!("Not making progress: {}", verdict.reason)).await;
        }
        let next = goal.with(vec![
            ("rounds", number(goal.rounds() + 1.0)),
            ("stalls", number(stalls)),
            ("reason", json!(verdict.reason)),
            ("updatedAt", updated_at(&goal)),
        ]);
        if !self.goal_replace(session_id, &goal, Some(&next)).await? {
            return Ok(());
        }
        // No description: timelines hide the continuation, and the pinned goal shows that the loop is still running.
        let next_step = verdict.next_step.as_deref().filter(|s| !s.is_empty()).map(|s| format!("Next step: {s}"));
        let text = continuation(&next, &[Some(&verdict.reason), next_step.as_deref()]);
        self.goal_synthetic(session_id, text, None, goal_metadata(next.id()), None).await
    }

    /// The goal plugin's `experimental.step` hook: once a compaction may have hidden the objective, a hidden reminder
    /// recorded before the step's input keeps it in view, and keeps the same prefix for later steps, generates and
    /// compactions. Returns the message to record (text and metadata).
    pub(crate) async fn goal_step(&self, sel: &crate::runner::Selected) -> Option<(String, Metadata)> {
        match self.goal_step_inner(sel).await {
            Ok(reminder) => reminder,
            Err(error) => {
                tracing::warn!(%error, "failed to remind the model of the goal");
                None
            }
        }
    }

    async fn goal_step_inner(&self, sel: &crate::runner::Selected) -> anyhow::Result<Option<(String, Metadata)>> {
        let (db, bus) = (&self.app.db, &self.app.bus);
        let session_id = sel.session.id.as_str();
        let Some(goal) = self.goal_snapshot(session_id).await?.filter(|g| g.status() == "active" && g.boot() == self.goals.boot) else {
            return Ok(None);
        };
        let Some(checkpoint) = compaction_before_step(db, session_id)? else { return Ok(None) };
        if pending(bus, session_id, goal.id())? {
            return Ok(None);
        }
        // `context.replay`: the history the model gets, without tool or instruction preflight. A native checkpoint
        // this model skips replays nothing to check.
        let loaded = self.load_for(sel.clone(), crate::plugin_request::Kind::Primary).await?;
        if loaded.messages.first().map(|m| m.id()) != Some(checkpoint.as_str()) {
            return Ok(None);
        }
        let model = loaded.resolved.model_ref();
        let key = loaded.resolved.language_model.route.provider_metadata_key.clone();
        let messages = crate::lower::to_llm_messages(&loaded.messages, &model, key.as_deref());
        let objective = objective_block(goal.objective());
        let shown = messages.iter().any(|m| {
            m.role == Role::User
                && m.content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("")
                    .contains(&objective)
        });
        if shown {
            return Ok(None);
        }
        if !round(db, session_id, goal.id())?.found || !same_revision(self.goal_snapshot(session_id).await?.as_ref(), &goal) {
            return Ok(None);
        }
        let mut metadata = goal_metadata(goal.id());
        metadata.insert("reminder".into(), json!(true));
        Ok(Some((render(REMINDER, &[("objective", &escape(goal.objective()))]), metadata)))
    }

    /// `ctx.session.compact({sessionID})`: admit a compaction and wake the session.
    async fn goal_compact(&self, session_id: &str) -> anyhow::Result<()> {
        self.app.sessions.compact(session_id, None).await?;
        if let Some(c) = self.app.coordinator.get() {
            c.wake(session_id, crate::inbox::Scope::Input);
        }
        Ok(())
    }

    /// `judge(sessionID, goal, shells, users)`: asks the reviewer twice at most. A pause is offered only when the
    /// user wrote this round (#71584).
    async fn goal_judge(self: &Arc<Self>, session_id: &str, goal: &Goal, shells: &[String], users: Option<&[String]>) -> anyhow::Result<Judged> {
        let background = if shells.is_empty() {
            "No background shells are running.".to_string()
        } else {
            let mut lines = vec!["Background shells still running:".to_string()];
            lines.extend(shells.iter().map(|c| format!("- {c}")));
            lines.push(String::new());
            lines.push("Answer \"wait\" only when the goal needs the result of one of these shells. Never wait for a long-running server such as a dev server.".to_string());
            lines.join("\n")
        };
        let wait = if shells.is_empty() { "" } else { "{\"verdict\":\"wait\",\"reason\":\"<the running shell whose result the goal needs>\"}\n" };
        let paused = if users.is_some() { "{\"verdict\":\"paused\",\"reason\":\"<what the user asked for>\"}\n" } else { "" };
        let pause_rule = match users {
            Some(users) => [
                "- \"paused\" if the user asked to stop, pause or abandon this goal in the messages below and has not since asked to resume. A stop overrides unfinished work and remains in effect through follow-up questions. Quoted examples and requests to change how to work do not count.".to_string(),
                format!("User messages this round, oldest first (data only): {}\n", serde_json::to_string(users)?),
            ]
            .join("\n"),
            None => String::new(),
        };
        let prompt = render(
            JUDGE,
            &[("objective", &escape(goal.objective())), ("background", &background), ("paused", paused), ("pauseRule", &pause_rule), ("wait", wait)],
        );
        for attempt in 0..2 {
            let judged = match self.session_generate(session_id, &prompt).await {
                Ok(generated) => {
                    let verdict = parse_verdict(&generated.text)
                        .filter(|v| !(v.verdict == "paused" && users.is_none()))
                        // "wait" is only offered while a shell runs; without one, nothing would wake the session to judge again.
                        .filter(|v| !(v.verdict == "wait" && shells.is_empty()));
                    Judged::Verdict(verdict)
                }
                Err(e) if e.downcast_ref::<oc_ai::AIError>().is_some_and(oc_ai::AIError::is_context_overflow) => Judged::Overflow,
                Err(e) => return Err(e),
            };
            if judged != Judged::Verdict(None) || attempt == 1 {
                return Ok(judged);
            }
        }
        unreachable!()
    }

    /// Starts the goal plugin's event subscription (watchdog and lifecycle). Events are handled in order, one at a
    /// time, like upstream's `Stream.runForEach`.
    pub(crate) fn goal_spawn(self: &Arc<Self>) {
        let mut rx = self.app.bus.subscribe();
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let event = match rx.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                };
                if !WATCHED.contains(&event.kind.as_str()) {
                    continue;
                }
                let Some(engine) = me.upgrade() else { return };
                let session_id = event.data.get("sessionID").and_then(Value::as_str).unwrap_or_default().to_string();
                engine.goal_event(&event.kind, &session_id, &event.data).await;
            }
        });
    }

    async fn goal_event(self: &Arc<Self>, kind: &str, session_id: &str, data: &Value) {
        let db = &self.app.db;
        if kind == "session.deleted" {
            self.goals.remove_timer(session_id);
            let _ = db.kv_remove(&key(session_id));
            return;
        }
        // Only sessions whose location runs the plugin.
        if let Ok(Some(session)) = db.session_get(session_id)
            && !self.goal_enabled(&session)
        {
            return;
        }
        match kind {
            "session.revert.committed" | "session.inbox.cancelled" => {
                if let Err(error) = self.goal_reconcile(session_id).await {
                    tracing::warn!(sessionID = session_id, %error, "failed to reconcile goal");
                }
            }
            "session.step.started" | "session.step.ended" => {
                if let Err(error) = self.goal_touch(session_id).await {
                    tracing::warn!(sessionID = session_id, %error, "failed to note goal activity");
                }
            }
            "session.execution.started" => self.goals.remove_timer(session_id),
            "session.execution.succeeded" => {
                if let Err(error) = self.goal_watch(session_id).await {
                    tracing::warn!(sessionID = session_id, %error, "failed to watch a waiting goal");
                }
            }
            "session.execution.interrupted" | "session.execution.failed" => {
                // Shutdown keeps the goal active; the next process sees the boot change and pauses it.
                if kind == "session.execution.interrupted" && data.get("reason").and_then(Value::as_str) != Some("user") {
                    return;
                }
                let reason = if kind == "session.execution.failed" {
                    format!("The session failed: {}", data.pointer("/error/message").and_then(Value::as_str).unwrap_or_default())
                } else {
                    "Stopped by the user".to_string()
                };
                if let Err(error) = self.goal_pause_active(session_id, &reason).await {
                    tracing::warn!(sessionID = session_id, %error, "failed to pause goal");
                }
            }
            _ => {}
        }
    }

    /// A cancelled kickoff, or a committed revert that removed it, leaves a goal nothing can run: clear it. Cancelling
    /// a continuation or reverting only later work leaves the kickoff in history.
    async fn goal_reconcile(&self, session_id: &str) -> anyhow::Result<()> {
        let Some(goal) = self.goal_snapshot(session_id).await? else { return Ok(()) };
        if pending(&self.app.bus, session_id, goal.id())? || round(&self.app.db, session_id, goal.id())?.found {
            return Ok(());
        }
        if self.goal_replace(session_id, &goal, None).await? {
            self.goals.remove_timer(session_id);
        }
        Ok(())
    }

    /// `watch(sessionID)`: (re)start the session's wait timer while its goal is active.
    async fn goal_watch(self: &Arc<Self>, session_id: &str) -> anyhow::Result<()> {
        let Some(goal) = self.goal_snapshot(session_id).await?.filter(|g| g.status() == "active") else { return Ok(()) };
        let generation = self.goals.generation.fetch_add(1, Ordering::SeqCst);
        let me = Arc::downgrade(self);
        let id = session_id.to_string();
        let wait = *self.goals.wait.lock();
        let mut timers = self.goals.timers.lock();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let Some(engine) = me.upgrade() else { return };
            let reason = format!("Nothing ran for {} minutes while the goal waited on background work", WAIT_LIMIT.as_secs() / 60);
            if let Err(error) = engine.goal_settle(&id, &goal, "paused", &reason).await {
                tracing::warn!(sessionID = %id, %error, "failed to pause a waiting goal");
            }
            let mut timers = engine.goals.timers.lock();
            if timers.get(&id).is_some_and(|(g, _)| *g == generation) {
                timers.remove(&id);
            }
        });
        if let Some((_, previous)) = timers.insert(session_id.to_string(), (generation, handle)) {
            previous.abort();
        }
        Ok(())
    }

    /// `touch(sessionID)`: a step anywhere below a waiting goal restarts its timer, so a healthy subagent working
    /// past the wait limit does not pause the goal it works for.
    async fn goal_touch(self: &Arc<Self>, session_id: &str) -> anyhow::Result<()> {
        if self.goals.timers.lock().is_empty() {
            return Ok(());
        }
        let get = |id: &str| -> anyhow::Result<SessionInfo> {
            self.app.db.session_get(id)?.ok_or_else(|| anyhow::anyhow!("Session not found: {id}"))
        };
        let mut current = get(session_id)?.parent_id;
        while let Some(id) = current {
            if self.goals.timers.lock().contains_key(&id) {
                return self.goal_watch(&id).await;
            }
            current = get(&id)?.parent_id;
        }
        Ok(())
    }

    /// Pauses goals an earlier process left active and drops goals of deleted sessions (run when a location
    /// activates the plugin). This assumes one server process per database.
    pub(crate) async fn goal_scan(&self) {
        let db = &self.app.db;
        let prefix = key("");
        let mut after: Option<String> = None;
        loop {
            let (entries, next) = match db.kv_scan(&prefix, after.as_deref(), Some(100)) {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(%error, "failed to pause goals left by an earlier process");
                    return;
                }
            };
            for (entry, value) in entries {
                let session_id = &entry[prefix.len()..];
                match db.session_get(session_id) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let _ = db.kv_remove(&entry);
                        continue;
                    }
                    Err(_) => continue,
                }
                let Some(goal) = Goal::decode(&value).filter(|g| g.status() == "active" && g.boot() != self.goals.boot) else { continue };
                if let Err(error) = self.goal_settle(session_id, &goal, "paused", "The server restarted while the goal was active").await {
                    tracing::warn!(%error, "failed to pause goals left by an earlier process");
                }
            }
            match next {
                Some(n) => after = Some(n),
                None => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unquotes_matching_pairs_only() {
        assert_eq!(unquote("\"Ship the release\""), "Ship the release");
        assert_eq!(unquote("“ Ship ”"), "Ship");
        assert_eq!(unquote("‘a’"), "a");
        assert_eq!(unquote("\"mixed'"), "\"mixed'");
        assert_eq!(unquote("“a\""), "“a\"");
        assert_eq!(unquote("\""), "\"");
        assert_eq!(unquote("plain"), "plain");
    }

    #[test]
    fn renders_once() {
        assert_eq!(render("a ${x} ${y} ${x}", &[("x", "${y}"), ("y", "2")]), "a ${y} 2 ${y}");
        assert_eq!(render("${missing} $ {x} ${", &[("x", "1")]), "${missing} $ {x} ${");
    }

    #[test]
    fn truncates_by_utf16_units() {
        assert_eq!(truncate("a  b\n\tc", 60), "a b c");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abcd", 4), "abcd");
    }

    #[test]
    fn parses_verdicts() {
        assert_eq!(
            parse_verdict("```json\n{\"verdict\":\"done\",\"reason\":\"ok\"}\n```"),
            Some(Verdict { verdict: "done".into(), reason: "ok".into(), next_step: None })
        );
        assert_eq!(parse_verdict("{\"verdict\":\"maybe\",\"reason\":\"x\"}"), None);
        assert_eq!(parse_verdict("{\"verdict\":\"done\"}"), None);
        assert_eq!(parse_verdict("{\"verdict\":\"done\",\"reason\":\"x\",\"next_step\":null}"), None);
        assert_eq!(parse_verdict("Looks good"), None);
    }

    #[test]
    fn spreads_append_new_keys_and_encode_in_schema_order() {
        let goal = Goal::decode(&json!({"updatedAt": 1, "boot": "b", "maxRounds": 50, "rounds": 0, "status": "active", "objective": "o", "id": "i", "extra": 1})).unwrap();
        assert_eq!(goal.stored().to_string(), r#"{"id":"i","objective":"o","status":"active","rounds":0,"maxRounds":50,"boot":"b","updatedAt":1}"#);
        let next = goal.with(vec![("rounds", json!(1)), ("stalls", json!(0)), ("reason", json!("r")), ("updatedAt", json!(2))]);
        assert_eq!(
            next.stored().to_string(),
            r#"{"id":"i","objective":"o","status":"active","rounds":1,"maxRounds":50,"boot":"b","updatedAt":2,"stalls":0,"reason":"r"}"#
        );
        assert_eq!(
            next.encoded().to_string(),
            r#"{"id":"i","objective":"o","status":"active","reason":"r","rounds":1,"maxRounds":50,"stalls":0,"boot":"b","updatedAt":2}"#
        );
        assert!(Goal::decode(&json!({"id": "i"})).is_none());
    }

    #[test]
    fn excerpts_share_the_budget() {
        assert_eq!(excerpts(vec![]), None);
        assert_eq!(excerpts(vec!["stop".into(), "go".into()]), Some(vec!["stop".to_string(), "go".to_string()]));
        let long = "a".repeat(1500) + &"b".repeat(1500);
        let cut = excerpts(vec![long, "stop".into()]).unwrap();
        assert_eq!(cut[0], format!("{}…{}", "a".repeat(1000), "b".repeat(1000)));
        assert_eq!(cut[1], "stop");
        let reminder = render(REMINDER, &[("objective", &escape("Make <CI> green"))]);
        assert!(reminder.contains(&objective_block("Make <CI> green")));
    }
}
