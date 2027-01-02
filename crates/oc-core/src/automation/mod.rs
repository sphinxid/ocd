//! Automations (`core/src/automation.ts`, `automation/sql.ts`, `schema/src/automation.ts`), opencode 2.3.1's
//! replacement for scheduled prompts. 2.4.1 turns them on by default; the top-level `automations: false` turns them off
//! for a directory (`experimental.automations` and its old name `schedules` before).
//!
//! An automation belongs to a project. On a timer (`at` once, `every` interval or `cron`, each in a zone) it either
//! sends a prompt (`{type: "prompt"}`) to an existing session or to a new child of its creating session with a
//! subagent on every run, or runs a Code Mode program with no model (`{type: "code"}`, see [`code`]) that keeps JSON
//! state between runs and can hand off one prompt. `expires` stops it for good. Rows live in the `automation` table;
//! [`Automations::run`] runs due rows. Every server process runs the loop, and a lease on KV `automation:leader`
//! (TTL 60 s, heartbeat 20 s while ticking, released when nothing is active) elects one leader per database, so an
//! automation runs once across processes sharing a data directory.
//!
//! An `event` trigger watches a connected MCP server's push event instead: the leader follows each active watch
//! through its Location's MCP service ([`event`]), runs the action on each event with the event as input, and keeps
//! its place in `event_position` (`{agent, cursor}`), so a restart, or another process taking the lease, resumes from
//! the last committed cursor. Like a timer, a watch where automations are off stays active and is checked again an
//! hour later, starting from now when it reopens. Watches a 2.3.1 process created in the same database run here too.
//!
//! 2.6.4: an automation is updated in place ([`Automations::update`]), keeping its id, owning session, run count and
//! state, and authorized again only when its action or trigger changes (#69833, #71556). Each row is decoded into a
//! [`lifecycle::Record`] and changed only through the pure transitions of [`lifecycle`] inside one transaction
//! (#70111), so a run in flight records against the automation as an edit left it (#70050, #70091). Code and shell
//! runs take an optional `timeout` (the `automation.timeout` column) in place of the fixed 30 s code cap (#69595).
//! Each due automation runs in a task of its own, at most four at a time, so a stuck run holds only its own
//! automation (#68471). A run hands off its prompt as a synthetic notice (#71388), and an automatic pause tells the
//! owning session (#70144).

pub mod code;
pub mod event;
pub mod lifecycle;
pub mod shell;
pub mod time;
pub mod tools;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use rusqlite::OptionalExtension;
use rusqlite::types::Value as Sql;
use serde_json::{Map, Value, json};

use oc_schema::types::{ModelRef, SessionInfo};
use oc_storage::Database;

use crate::permission::{AssertInput, PermissionError, Source};

use lifecycle::{Claim, Definition, Expires, Note, Outcome, Plan, Record, Run, Tag};

pub use time::Zone;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const MIN_PROMPT_INTERVAL: f64 = MINUTE as f64;
const MIN_CODE_INTERVAL: f64 = 15_000.0;
use lifecycle::LATE_AFTER;

/// The loop re-reads the table at least this often, so clock jumps and missed doorbells are caught.
pub const MAX_SLEEP: i64 = 30_000;
pub const LEADER_KEY: &str = "automation:leader";
pub const LEADER_TTL: i64 = 2 * MAX_SLEEP;
/// How long a due automation waits before its location's flag is read again, while automations are off there.
const DISABLED_RETRY: i64 = HOUR;
/// How long an automation whose prompt failed waits before trying again.
const FAILED_RETRY: i64 = 5 * MINUTE;
/// How many scheduled runs this process works on at once (`RUN_CONCURRENCY`, 2.6.4 #68471).
const RUN_CONCURRENCY: usize = 4;

/// `Automation.DisabledError`'s message.
pub const DISABLED: &str = "Automations are disabled. Set automations to true in config to enable them.";

/// What an unset top-level `automations` means: 2.4.1 (#65296) reads `Config.latest(entries, "automations") ?? true`, so
/// automations are on unless a config turns them off.
pub const DEFAULT_ENABLED: bool = true;

/// The `/automation` command template (`plugin/command/automation.txt`).
pub const COMMAND_TEMPLATE: &str = include_str!("../../../../assets/prompt/command/automation.txt");
pub const COMMAND: &str = "automation";
pub const COMMAND_DESCRIPTION: &str = "create an automation, or list, update, pause, resume and delete this project's automations";
pub const PLUGIN_ID: &str = "opencode.tool.automation";

/// `Automation.runSessionID`: the child session a `{subagent}` run starts, derived from the run so a retry adopts it.
pub fn run_session_id(id: &str, run: i64) -> String {
    format!("ses_{id}_{run}")
}

/// `Automation.isRunSession`: a `{subagent}` run's child, which finishes without reporting to or waking its parent.
pub fn is_run_session(session_id: &str) -> bool {
    session_id.starts_with("ses_aut_")
}

/// The failures of the automation service.
#[derive(Debug, Clone, PartialEq)]
pub enum AutomationError {
    /// `Automation.NotFoundError`
    NotFound(String),
    /// `Automation.InvalidError`
    Invalid(String),
    /// `Automation.DisabledError`
    Disabled,
    /// `Session.NotFoundError`
    SessionNotFound(String),
    /// `Permission.BlockedError` (its message)
    Blocked(String),
    /// `Permission.CorrectedError` (the feedback)
    Corrected(String),
    /// A declined permission: a defect upstream (it ends the tool call, or the HTTP request with a 500).
    Declined,
    /// `FileSystem.DirectoryNotFoundError`: a location whose folder is gone.
    DirectoryNotFound(String),
    /// Anything else a run can fail with (a failed admission, a storage error).
    Other(String),
    /// An unexpected failure, a defect upstream (a wake that dies): a run never records it as its own failure, so a
    /// timer backs off and an event watch stops on it.
    Defect(String),
}

impl AutomationError {
    pub fn message(&self) -> String {
        match self {
            AutomationError::NotFound(id) => format!("Automation not found: {id}"),
            AutomationError::Invalid(reason) => reason.clone(),
            AutomationError::Disabled => DISABLED.to_string(),
            AutomationError::SessionNotFound(id) => format!("Session not found: {id}"),
            AutomationError::Blocked(message) => message.clone(),
            AutomationError::Corrected(feedback) => feedback.clone(),
            AutomationError::Declined => "The user declined this tool call".to_string(),
            AutomationError::DirectoryNotFound(directory) => format!("Directory not found: {directory}"),
            AutomationError::Other(message) | AutomationError::Defect(message) => message.clone(),
        }
    }

    pub(crate) fn from_permission(error: PermissionError) -> AutomationError {
        match error {
            blocked @ PermissionError::Blocked { .. } => AutomationError::Blocked(blocked.to_string()),
            PermissionError::Corrected { feedback } => AutomationError::Corrected(feedback),
            PermissionError::Declined => AutomationError::Declined,
            // A location shutdown cancelled the prompt (2.6.4): a defect, as upstream lets it die.
            cancelled @ PermissionError::Cancelled => AutomationError::Defect(cancelled.to_string()),
        }
    }
}

impl std::fmt::Display for AutomationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

/// `Permission.invocation(context)`: the tool call that creates an automation. A tool call belongs to the model
/// request that issued it, even if the session has since switched agents.
#[derive(Debug, Clone, PartialEq)]
pub struct Invocation {
    pub session_id: String,
    pub agent: String,
    pub source: Source,
}

impl Invocation {
    pub fn of(ctx: &oc_tools::ToolContext) -> Invocation {
        Invocation {
            session_id: ctx.session_id.clone(),
            agent: ctx.agent.clone(),
            source: Source { kind: "tool".into(), message_id: ctx.message_id.clone(), id: ctx.call_id.clone() },
        }
    }
}

/// `matchesAuthor(owner, agent, invocation)`
pub(crate) fn matches_author(owner: &SessionInfo, agent: Option<&str>, invocation: &Invocation) -> bool {
    invocation.session_id == owner.id && Some(invocation.agent.as_str()) == agent
}

/// `Automation.CreateInput`: the decoded request (`trigger` and `action` in their JSON forms).
#[derive(Debug, Clone, Default)]
pub struct CreateInput {
    pub session_id: Option<String>,
    pub directory: Option<String>,
    pub name: String,
    pub trigger: Value,
    pub action: Value,
    pub expires: Option<String>,
    /// The run time limit for code and shell, a duration (2.6.4); `false` only reaches here past a schema check, and
    /// is refused.
    pub timeout: Option<Value>,
    /// The initial JSON state (2.6.4); `null` when left out.
    pub state: Option<Value>,
}

impl CreateInput {
    /// From a `CreateInput` / `Request` JSON object (already checked against its schema).
    pub fn from_value(input: &Value) -> CreateInput {
        let text = |k: &str| input.get(k).and_then(Value::as_str).map(String::from);
        CreateInput {
            session_id: text("sessionID"),
            directory: text("directory"),
            name: text("name").unwrap_or_default(),
            trigger: input.get("trigger").cloned().unwrap_or(Value::Null),
            action: input.get("action").cloned().unwrap_or(Value::Null),
            expires: text("expires"),
            timeout: input.get("timeout").cloned(),
            state: input.get("state").cloned(),
        }
    }
}

/// `Automation.UpdateInput` (2.6.4, #69833): changes to automation `id`. Fields left out stay as they are; `false`
/// removes an expiry or timeout, and a `state` of `null` resets it.
#[derive(Debug, Clone, Default)]
pub struct UpdateInput {
    pub id: String,
    pub name: Option<String>,
    pub trigger: Option<Value>,
    pub action: Option<Value>,
    pub expires: Option<Value>,
    pub timeout: Option<Value>,
    pub state: Option<Value>,
}

impl UpdateInput {
    /// From an `Automation.Update` JSON object (already checked against its schema): a key that is present, `null`
    /// included, is a change.
    pub fn from_value(id: &str, input: &Value) -> UpdateInput {
        let get = |k: &str| input.get(k).cloned();
        UpdateInput {
            id: id.to_string(),
            name: input.get("name").and_then(Value::as_str).map(String::from),
            trigger: get("trigger"),
            action: get("action"),
            expires: get("expires"),
            timeout: get("timeout"),
            state: get("state"),
        }
    }
}

/// An expiry or timeout as given: left out keeps it, `false` removes it.
fn removable(value: Option<&Value>) -> Expires {
    match value {
        None => Expires::Keep,
        Some(Value::Bool(false)) => Expires::Remove,
        Some(Value::String(s)) => Expires::Set(s.clone()),
        Some(other) => Expires::Set(other.to_string()),
    }
}

fn kind(value: &Value) -> &str {
    value.get("type").and_then(Value::as_str).unwrap_or_default()
}

/// Copies `keys` of `value` in this order.
fn pick(value: &Value, keys: &[&str]) -> Value {
    let mut out = Map::new();
    for key in keys {
        if let Some(v) = value.get(*key) {
            out.insert((*key).into(), v.clone());
        }
    }
    Value::Object(out)
}

/// `Automation.Trigger` in schema key order.
pub fn encode_trigger(trigger: &Value) -> Value {
    match kind(trigger) {
        "at" => pick(trigger, &["type", "at", "tz"]),
        "every" => pick(trigger, &["type", "every", "tz"]),
        "cron" => pick(trigger, &["type", "cron", "tz"]),
        "event" => pick(trigger, &["type", "server", "event", "args"]),
        _ => trigger.clone(),
    }
}

/// `Automation.Target`'s keys in schema order: a subagent target may name the child's `model` (2.4.6, #68503).
const TARGET_KEYS: [&str; 3] = ["session", "subagent", "model"];

/// `Automation.Action` in schema key order.
pub fn encode_action(action: &Value) -> Value {
    match kind(action) {
        "prompt" => {
            let mut out = pick(action, &["type", "prompt"]);
            if let Some(to) = action.get("to") {
                out["to"] = pick(to, &TARGET_KEYS);
            }
            out
        }
        "code" => pick(action, &["type", "code", "args"]),
        "shell" => pick(action, &["type", "command"]),
        _ => action.clone(),
    }
}

/// An `automation` row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: String,
    pub project_id: String,
    /// The session that created it. No foreign key: deleting that session keeps the automation.
    pub session_id: Option<String>,
    /// Where it runs, recorded at creation.
    pub directory: String,
    pub name: String,
    pub trigger: Value,
    pub tz: String,
    pub action: Value,
    pub status: String,
    pub next_due_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub run_count: i64,
    pub failures: i64,
    pub last_run_at: Option<i64>,
    pub last_message_id: Option<String>,
    pub last_outcome: Option<String>,
    pub last_output: Option<String>,
    /// The run time limit as given, a duration string (2.6.4, migration 77). `None` means no limit.
    pub timeout: Option<String>,
    /// The loop leaves a due row alone until then, e.g. while its location has automations turned off.
    pub retry_at: Option<i64>,
    /// Code action state persisted across runs; `null` is stored as SQL NULL.
    pub state: Value,
    /// An event watch's authorizing agent and resume point.
    pub event_position: Option<Value>,
    pub time_created: i64,
    pub time_updated: i64,
}

const COLUMNS: &str = "id, project_id, session_id, directory, name, \"trigger\", tz, action, status, next_due_at, expires_at, \
     run_count, failures, last_run_at, last_message_id, last_outcome, last_output, retry_at, state, event_position, \
     time_created, time_updated, timeout";

fn json_column(text: Option<String>) -> Option<Value> {
    text.and_then(|t| serde_json::from_str(&t).ok())
}

impl Row {
    fn read(r: &rusqlite::Row) -> rusqlite::Result<Row> {
        Ok(Row {
            id: r.get(0)?,
            project_id: r.get(1)?,
            session_id: r.get(2)?,
            directory: r.get(3)?,
            name: r.get(4)?,
            trigger: json_column(r.get(5)?).unwrap_or(Value::Null),
            tz: r.get(6)?,
            action: json_column(r.get(7)?).unwrap_or(Value::Null),
            status: r.get(8)?,
            next_due_at: r.get(9)?,
            expires_at: r.get(10)?,
            run_count: r.get(11)?,
            failures: r.get(12)?,
            last_run_at: r.get(13)?,
            last_message_id: r.get(14)?,
            last_outcome: r.get(15)?,
            last_output: r.get(16)?,
            retry_at: r.get(17)?,
            state: json_column(r.get(18)?).unwrap_or(Value::Null),
            event_position: json_column(r.get(19)?).filter(|v| !v.is_null()),
            time_created: r.get(20)?,
            time_updated: r.get(21)?,
            timeout: r.get(22)?,
        })
    }

    /// Every column's value, in [`COLUMNS`] order.
    fn values(&self) -> Vec<Sql> {
        let opt_text = |v: &Option<String>| v.clone().map(Sql::Text).unwrap_or(Sql::Null);
        vec![
            text(&self.id),
            text(&self.project_id),
            opt_text(&self.session_id),
            text(&self.directory),
            text(&self.name),
            Sql::Text(self.trigger.to_string()),
            text(&self.tz),
            Sql::Text(self.action.to_string()),
            text(&self.status),
            opt(self.next_due_at),
            opt(self.expires_at),
            Sql::Integer(self.run_count),
            Sql::Integer(self.failures),
            opt(self.last_run_at),
            opt_text(&self.last_message_id),
            opt_text(&self.last_outcome),
            opt_text(&self.last_output),
            opt(self.retry_at),
            json_sql(&self.state),
            self.event_position.as_ref().map(|p| Sql::Text(p.to_string())).unwrap_or(Sql::Null),
            Sql::Integer(self.time_created),
            Sql::Integer(self.time_updated),
            opt_text(&self.timeout),
        ]
    }

    pub fn trigger_type(&self) -> &str {
        kind(&self.trigger)
    }

    /// `toInfo(row)`: `Automation.Info` JSON in schema key order (times in epoch ms), with no run in flight.
    pub fn info(&self) -> Value {
        self.info_running(false)
    }

    /// `toInfo(row, running)`: `running: true` while a run of this automation is in progress in this process (2.4.6,
    /// #68521); absent otherwise.
    pub fn info_running(&self, running: bool) -> Value {
        let mut out = Map::new();
        out.insert("id".into(), json!(self.id));
        out.insert("name".into(), json!(self.name));
        out.insert("projectID".into(), json!(self.project_id));
        if let Some(s) = &self.session_id {
            out.insert("sessionID".into(), json!(s));
        }
        out.insert("directory".into(), json!(self.directory));
        out.insert("trigger".into(), encode_trigger(&self.trigger));
        out.insert("tz".into(), json!(self.tz));
        out.insert("action".into(), encode_action(&self.action));
        if let Some(v) = self.expires_at {
            out.insert("expires".into(), json!(v));
        }
        out.insert("status".into(), json!(self.status));
        if let Some(v) = self.next_due_at {
            out.insert("nextDueAt".into(), json!(v));
        }
        out.insert("runCount".into(), json!(self.run_count));
        if let Some(v) = self.last_run_at {
            out.insert("lastRunAt".into(), json!(v));
        }
        if let Some(v) = &self.last_outcome {
            out.insert("lastOutcome".into(), json!(v));
        }
        if let Some(v) = &self.last_output {
            out.insert("lastOutput".into(), json!(v));
        }
        if let Some(v) = &self.timeout {
            out.insert("timeout".into(), json!(v));
        }
        if running {
            out.insert("running".into(), json!(true));
        }
        if !self.state.is_null() {
            out.insert("state".into(), self.state.clone());
        }
        out.insert("time".into(), json!({ "created": self.time_created, "updated": self.time_updated }));
        Value::Object(out)
    }
}

fn duration(value: &str) -> Result<f64, AutomationError> {
    match time::duration_millis(value) {
        None => Err(AutomationError::Invalid(format!("Invalid duration: {value}"))),
        Some(ms) if ms > 0.0 => Ok(ms),
        Some(_) => Err(AutomationError::Invalid(format!("Duration must be positive: {value}"))),
    }
}

/// `/^in\s+(.+)$/i`: the duration of a relative time.
fn relative(input: &str) -> Option<&str> {
    let head = input.get(..2)?;
    if !head.eq_ignore_ascii_case("in") {
        return None;
    }
    let rest = &input[2..];
    let trimmed = rest.trim_start_matches(|c: char| (c as u32) < 0x10000 && oc_codemode::number::is_js_whitespace(c as u16));
    (trimmed.len() < rest.len() && !trimmed.is_empty() && !trimmed.contains(['\n', '\r', '\u{2028}', '\u{2029}'])).then_some(trimmed)
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c as u32) < 0x10000 && oc_codemode::number::is_js_whitespace(c as u16))
}

/// `parseTime(raw, zone, now)`: `"in 10 minutes"`, an instant with an offset, or a wall-clock time in `zone`.
pub fn parse_time(raw: &str, zone: &Zone, now: i64) -> Option<i64> {
    let input = js_trim(raw);
    if let Some(delay) = relative(input) {
        return time::duration_millis(delay).filter(|d| *d > 0.0).map(|d| (now as f64 + d) as i64);
    }
    time::parse_at(input, zone)
}

/// `nextCron`: the first slot strictly after `now`, stepping past slots a fall-back repeats.
pub fn next_cron(cron: &time::Cron, now: i64) -> Option<i64> {
    let mut from = now;
    loop {
        let at = cron.next(from)?;
        if at > now {
            return Some(at);
        }
        from = at + HOUR;
    }
}

/// `following(trigger, tz, phase, now)`: the first slot strictly after `now`, or `None` for `at`. Missed slots are
/// skipped, so downtime runs once; an `every` keeps the phase of `phase`.
pub fn following_slot(trigger: &Value, tz: &str, phase: Option<i64>, now: i64) -> Option<i64> {
    match kind(trigger) {
        "every" => {
            // Keep the phase: skip every missed slot rather than running them in a burst.
            let every = lifecycle::millis(trigger.get("every").and_then(Value::as_str).unwrap_or_default());
            let due = phase.unwrap_or(now) as f64;
            let next = due + (((now as f64 - due) / every).floor() + 1.0) * every;
            next.is_finite().then_some(next as i64)
        }
        "cron" => {
            let expr = trigger.get("cron").and_then(Value::as_str).unwrap_or_default();
            let cron = time::cron_parse_tz(expr, tz).ok()?;
            next_cron(&cron, now)
        }
        _ => None,
    }
}

/// `deliverySummary(sessionID, subagent?)`
fn delivery_summary(session_id: &str, subagent: bool) -> String {
    format!("{} {session_id}", if subagent { "Started subagent" } else { "Prompted" })
}

/// `timedOut(timeout)`
pub fn timed_out(timeout: &str) -> String {
    format!("Timed out after {timeout}")
}

/// `defaultTarget(to, owner)`
fn default_target(to: Option<&Value>, owner: Option<&SessionInfo>) -> Option<Value> {
    match (to.filter(|t| !t.is_null()), owner) {
        (Some(to), _) => Some(pick(to, &TARGET_KEYS)),
        (None, Some(owner)) => Some(json!({ "session": owner.id })),
        (None, None) => None,
    }
}

/// `sameAction(next, previous, owner)`: whether an update supplies the same action as the stored definition, after
/// defaults are applied. Every stored field is compared: when true the stored action is kept.
fn same_action(next: &Value, previous: &Value, owner: Option<&SessionInfo>) -> bool {
    if next == previous {
        return true;
    }
    let s = |v: &Value, k: &str| v.get(k).cloned();
    match kind(next) {
        "code" => kind(previous) == "code" && s(next, "code") == s(previous, "code") && s(next, "args") == s(previous, "args"),
        "shell" => kind(previous) == "shell" && s(next, "command") == s(previous, "command"),
        "prompt" => {
            if kind(previous) != "prompt" || s(next, "prompt") != s(previous, "prompt") {
                return false;
            }
            let Some(to) = default_target(next.get("to"), owner) else { return false };
            let was = previous.get("to").cloned().unwrap_or(Value::Null);
            ["session", "subagent", "model"].iter().all(|k| to.get(*k) == was.get(*k))
        }
        _ => false,
    }
}

/// `sameTrigger(next, previous)`: whether an update supplies the same trigger as the stored schedule.
fn same_trigger(next: &Value, previous: &Value) -> bool {
    if next == previous {
        return true;
    }
    let keys: &[&str] = match kind(next) {
        "at" => &["at", "tz"],
        "every" => &["every", "tz"],
        "cron" => &["cron", "tz"],
        "event" => &["server", "event", "args"],
        _ => return false,
    };
    kind(previous) == kind(next) && keys.iter().all(|k| next.get(*k) == previous.get(*k))
}

/// The location settings an automation follows (`settings(directory)`): config is per location, so an automation
/// follows the config of the directory it runs in.
#[derive(Debug, Clone)]
pub struct Settings {
    pub enabled: bool,
    pub timezone: Option<String>,
}

/// No config: automations on ([`DEFAULT_ENABLED`]).
impl Default for Settings {
    fn default() -> Self {
        settings_of(&[])
    }
}

/// A synthetic notice for a session (`sessions.synthetic`, 2.6.4): a run's handoff or a pause notice.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub session_id: String,
    /// A run's handoff is `msg_<automation>_<run>` (`_send` for a code action's prompt); a pause notice has none.
    pub id: Option<String>,
    pub text: String,
    pub description: String,
    pub metadata: Map<String, Value>,
}

/// What the automation service needs from the server.
pub trait Prompter: Send + Sync {
    /// `sessions.synthetic({ ..., delivery: "steer" })`: admits a synthetic notice into the session's inbox, ringing
    /// its doorbell in the admission's commit, and pokes the session unless it has a revert staged. A run's handoff (`id` set) is admitted in the session's location
    /// (`instances.provide(target)`), so a missing folder fails it.
    fn admit(&self, notice: Notice) -> BoxFuture<'static, Result<(), AutomationError>>;
    /// `execution.poke(sessionID)`: starts a drain if the session's doorbell rings; never rings it.
    fn poke(&self, session_id: &str);
    /// Boots the location of `directory` the way the server does on first use (reading its config boots it), before
    /// the service reads that config.
    fn boot(&self, _directory: &str) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// The loop's clock (`Clock.currentTimeMillis`). Tests install a manual clock that follows tokio's paused time.
pub enum Clock {
    System,
    /// `base + (tokio now − start) + offset`: follows tokio's (paused) time.
    Manual {
        base: i64,
        start: tokio::time::Instant,
        offset: AtomicI64,
    },
    /// Stands still until set or advanced (`TestClock`).
    Fixed(AtomicI64),
}

impl Clock {
    pub fn manual(base: i64) -> Clock {
        Clock::Manual { base, start: tokio::time::Instant::now(), offset: AtomicI64::new(0) }
    }

    pub fn fixed(at: i64) -> Clock {
        Clock::Fixed(AtomicI64::new(at))
    }

    pub fn now(&self) -> i64 {
        match self {
            Clock::System => oc_schema::id::now_ms() as i64,
            Clock::Manual { base, start, offset } => base + start.elapsed().as_millis() as i64 + offset.load(Ordering::SeqCst),
            Clock::Fixed(at) => at.load(Ordering::SeqCst),
        }
    }

    /// `TestClock.setTime`
    pub fn set(&self, ms: i64) {
        let delta = ms - self.now();
        self.advance(delta);
    }

    /// `TestClock.adjust` without sleeping.
    pub fn advance(&self, ms: i64) {
        match self {
            Clock::Manual { offset, .. } | Clock::Fixed(offset) => {
                offset.fetch_add(ms, Ordering::SeqCst);
            }
            Clock::System => {}
        }
    }
}

/// `Latch`: `open` releases every waiter and stays open until `close`.
#[derive(Default)]
struct Doorbell {
    open: AtomicBool,
    notify: tokio::sync::Notify,
}

impl Doorbell {
    fn open(&self) {
        self.open.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    fn close(&self) {
        self.open.store(false, Ordering::SeqCst);
    }
    /// `doorbell.await.pipe(Effect.timeoutOption(ms))`
    async fn wait(&self, ms: i64) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.open.load(Ordering::SeqCst) {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_millis(ms.max(0) as u64), notified).await;
    }
}

/// `leadership`: `Unchecked` claims once on startup even with nothing active, since a finished automation may have
/// left a prompt pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Leadership {
    #[default]
    Unchecked,
    Leader,
    Follower,
}

/// `ListInput`
#[derive(Debug, Clone, Default)]
pub struct ListInput {
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    /// Only automations in the project that owns this absolute directory, or that ran in it.
    pub directory: Option<String>,
}

/// A task kept by automation id (an entry of a `FiberMap`): it removes itself when it ends, by generation, so a newer
/// task under the same id is left alone.
struct Task {
    generation: u64,
    handle: tokio::task::AbortHandle,
    /// Closes when the task has ended and cleaned up.
    done: tokio::sync::watch::Receiver<()>,
}

/// Removes a task's entry from its map when the task ends or is aborted, and rings the doorbell (`Effect.ensuring`).
struct Finish {
    service: Weak<Automations>,
    id: String,
    generation: u64,
    /// Dropped last, which tells a waiting `remove` that the task is gone.
    _done: tokio::sync::watch::Sender<()>,
}

impl Drop for Finish {
    fn drop(&mut self) {
        let Some(service) = self.service.upgrade() else { return };
        let mut runs = service.runs.lock();
        if runs.get(&self.id).is_some_and(|task| task.generation == self.generation) {
            runs.remove(&self.id);
        }
        drop(runs);
        // The next slot may be sooner than the loop's wait, which was set before this run moved it.
        service.doorbell.open();
    }
}

/// The automation service (`Automation.Service`).
pub struct Automations {
    db: Database,
    app: Weak<crate::app::App>,
    engine: OnceLock<Weak<crate::runner::Engine>>,
    prompter: OnceLock<Arc<dyn Prompter>>,
    doorbell: Doorbell,
    owner: String,
    leadership: Mutex<Leadership>,
    clock: Clock,
    /// The running event watches, by automation (`watches`, a FiberMap).
    watches: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    /// The expiry each open watch waits for, so an update can move it without reopening the stream (2.6.4, #70091).
    deadlines: Mutex<HashMap<String, Arc<tokio::sync::watch::Sender<Option<i64>>>>>,
    /// Scheduled runs, one per automation, owned by leadership like watches (`runs`, 2.6.4 #68471).
    runs: Mutex<HashMap<String, Task>>,
    /// `slots`: at most [`RUN_CONCURRENCY`] scheduled runs at once.
    slots: Arc<tokio::sync::Semaphore>,
    /// The leader's lease heartbeat (`beat`), renewed for as long as this process leads.
    beat: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Automations a Run now is running in this process (`manual`).
    manual: Mutex<HashSet<String>>,
    generation: AtomicU64,
    /// This service, for the work a run leaves running (forked in the service's scope).
    this: Weak<Automations>,
    /// Runs in progress in this process, by automation (`inflight`, 2.4.6, #68521). Counted, because a timer slot can
    /// start before the previous command exits.
    inflight: Arc<Mutex<HashMap<String, usize>>>,
}

/// One run counted in [`Automations::inflight`] until dropped (`running(id, effect)`'s release).
struct Running {
    inflight: Arc<Mutex<HashMap<String, usize>>>,
    id: String,
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut inflight = self.inflight.lock();
        let left = inflight.get(&self.id).copied().unwrap_or(1).saturating_sub(1);
        if left > 0 {
            inflight.insert(self.id.clone(), left);
        } else {
            inflight.remove(&self.id);
        }
    }
}

fn text(v: &str) -> Sql {
    Sql::Text(v.to_string())
}

fn opt(v: Option<i64>) -> Sql {
    v.map(Sql::Integer).unwrap_or(Sql::Null)
}

fn json_sql(v: &Value) -> Sql {
    if v.is_null() { Sql::Null } else { Sql::Text(v.to_string()) }
}

/// A code action's outcome as it is recorded (`Completion`).
#[derive(Debug, Clone, Default)]
struct Completion {
    note: Note,
    state: Option<Value>,
    failures: Option<lifecycle::Failures>,
}

impl Automations {
    pub fn new(app: &Arc<crate::app::App>) -> Arc<Automations> {
        Self::with_clock(app, Clock::System)
    }

    pub fn with_clock(app: &Arc<crate::app::App>, clock: Clock) -> Arc<Automations> {
        Arc::new_cyclic(|this| Automations {
            db: app.db.clone(),
            app: Arc::downgrade(app),
            engine: OnceLock::new(),
            prompter: OnceLock::new(),
            doorbell: Doorbell::default(),
            owner: uuid::Uuid::new_v4().to_string(),
            leadership: Mutex::new(Leadership::Unchecked),
            clock,
            watches: Mutex::new(HashMap::new()),
            deadlines: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
            slots: Arc::new(tokio::sync::Semaphore::new(RUN_CONCURRENCY)),
            beat: Mutex::new(None),
            manual: Mutex::new(HashSet::new()),
            generation: AtomicU64::new(0),
            this: this.clone(),
            inflight: Arc::default(),
        })
    }

    /// Counts a run of automation `id` as in progress until the guard is dropped.
    fn running(&self, id: &str) -> Running {
        *self.inflight.lock().entry(id.to_string()).or_insert(0) += 1;
        Running { inflight: self.inflight.clone(), id: id.to_string() }
    }

    /// `info(record)`: `Automation.Info`, `running` while a run of it is in progress here.
    fn info(&self, record: &Record) -> Value {
        let running = self.inflight.lock().contains_key(&record.id);
        lifecycle::encode(record).info_running(running)
    }

    pub fn set_engine(&self, engine: Weak<crate::runner::Engine>) {
        let _ = self.engine.set(engine);
    }

    pub fn set_prompter(&self, prompter: Arc<dyn Prompter>) {
        let _ = self.prompter.set(prompter);
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    /// This process's lease owner id.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub(crate) fn engine(&self) -> Option<Arc<crate::runner::Engine>> {
        self.engine.get().and_then(Weak::upgrade)
    }

    pub(crate) fn app(&self) -> Option<Arc<crate::app::App>> {
        self.app.upgrade()
    }

    fn runner(&self) -> Result<Arc<crate::runner::Engine>, AutomationError> {
        self.engine().ok_or_else(|| AutomationError::Other("Session runner is not available".into()))
    }

    /// The location services a session's work runs with in `directory` (`instances.provide` / `inDirectory`):
    /// plugins activated, the session's agent and the registered tools.
    pub(crate) async fn env(&self, session: &SessionInfo, directory: &str) -> Result<crate::runner::CheckEnv, AutomationError> {
        if !std::path::Path::new(directory).is_dir() {
            return Err(AutomationError::DirectoryNotFound(directory.to_string()));
        }
        let engine = self.runner()?;
        engine.check_env(session, directory).await.map_err(|e| {
            if std::path::Path::new(directory).is_dir() {
                AutomationError::Other(e.to_string())
            } else {
                AutomationError::DirectoryNotFound(directory.to_string())
            }
        })
    }

    pub(crate) fn session(&self, id: &str) -> Result<SessionInfo, AutomationError> {
        match self.db.session_get(id) {
            Ok(Some(s)) => Ok(s),
            _ => Err(AutomationError::SessionNotFound(id.to_string())),
        }
    }

    /// `existing(sessionID)`: the session, or `None` once it is deleted.
    fn existing(&self, id: &str) -> Option<SessionInfo> {
        self.db.session_get(id).ok().flatten()
    }

    /// `settings(directory)`: fails with `DirectoryNotFound` when the folder is gone.
    pub async fn settings(&self, directory: &str) -> Result<Settings, AutomationError> {
        if !std::path::Path::new(directory).is_dir() {
            return Err(AutomationError::DirectoryNotFound(directory.to_string()));
        }
        if is_absolute(directory)
            && let Some(prompter) = self.prompter.get()
        {
            prompter.boot(directory).await;
        }
        let Some(engine) = self.engine() else { return Ok(Settings::default()) };
        let location = engine.location(directory).await.map_err(|_| AutomationError::DirectoryNotFound(directory.to_string()))?;
        Ok(settings_of(&location.entries))
    }

    /// `enabled(directory)`: whether automations are enabled in the config of `directory`; `Err` when the
    /// folder is gone.
    pub async fn enabled(&self, directory: &str) -> Result<bool, AutomationError> {
        self.settings(directory).await.map(|s| s.enabled)
    }

    /// `visible(directory)`: whether automations in `directory` may be managed. An automation whose folder is gone
    /// stays manageable, so it can be inspected and deleted; its location is not booted (2.6.4, #72721).
    pub async fn visible(&self, directory: &str) -> bool {
        match self.settings(directory).await {
            Ok(settings) => settings.enabled,
            Err(_) => true,
        }
    }

    fn find_row(&self, id: &str) -> Result<Row, AutomationError> {
        let row = self
            .db
            .with(|c| c.query_row(&format!("SELECT {COLUMNS} FROM automation WHERE id = ?"), [id], Row::read).optional())
            .map_err(|e| AutomationError::Other(e.to_string()))?;
        row.ok_or_else(|| AutomationError::NotFound(id.to_string()))
    }

    /// `decoded(row)`: no code path writes a row that doesn't decode, so one that doesn't is a defect.
    fn decoded(row: &Row) -> Result<Record, AutomationError> {
        lifecycle::decode(row).map_err(|reason| AutomationError::Defect(format!("Automation {} is stored in an invalid state: {reason}", row.id)))
    }

    /// `readable(rows)`: lists and the scheduler skip a row that doesn't decode, so one bad row doesn't stop the rest.
    fn readable(rows: Vec<Row>) -> Vec<Record> {
        rows.into_iter()
            .filter_map(|row| match lifecycle::decode(&row) {
                Ok(record) => Some(record),
                Err(reason) => {
                    tracing::warn!(automation = %row.id, reason = %reason, "automation skipped: stored in an invalid state");
                    None
                }
            })
            .collect()
    }

    fn find(&self, id: &str) -> Result<Record, AutomationError> {
        Self::decoded(&self.find_row(id)?)
    }

    /// The row, if any (tests and the HTTP layer).
    pub fn row(&self, id: &str) -> Option<Row> {
        self.find_row(id).ok()
    }

    /// `findVisibleRow(id, projectID?)` (2.4.3, #65986): the row of an automation callers may manage: it exists, is in
    /// `project_id` when given, and its directory has automations on. Ownership is checked first, so another
    /// project's config is never read.
    async fn find_visible_row(&self, id: &str, project_id: Option<&str>) -> Result<Row, AutomationError> {
        let row = self.find_row(id)?;
        if project_id.is_some_and(|project| row.project_id != project) {
            return Err(AutomationError::NotFound(id.to_string()));
        }
        if !self.visible(&row.directory).await {
            return Err(AutomationError::Disabled);
        }
        Ok(row)
    }

    async fn find_visible(&self, id: &str, project_id: Option<&str>) -> Result<Record, AutomationError> {
        Self::decoded(&self.find_visible_row(id, project_id).await?)
    }

    /// `transition(id, change)`: reads the automation, applies `change` to it and writes what it returns, in one
    /// transaction, so nothing written since the caller read it is lost. `None` writes nothing.
    fn transition(&self, id: &str, change: impl FnOnce(&Record) -> Result<Option<Record>, AutomationError>) -> Result<Option<Record>, AutomationError> {
        let mut failed: Option<AutomationError> = None;
        let result = self.db.immediate(|c| {
            let row = c.query_row(&format!("SELECT {COLUMNS} FROM automation WHERE id = ?"), [id], Row::read).optional()?;
            let Some(row) = row else { return Ok(None) };
            let current = match Self::decoded(&row) {
                Ok(current) => current,
                Err(error) => {
                    failed = Some(error);
                    return Ok(None);
                }
            };
            let next = match change(&current) {
                Ok(Some(next)) => next,
                Ok(None) => return Ok(None),
                Err(error) => {
                    failed = Some(error);
                    return Ok(None);
                }
            };
            let assignments: Vec<String> = COLUMNS.split(", ").skip(1).map(|column| format!("{column} = ?")).collect();
            let mut params = lifecycle::encode(&next).values();
            let id = params.remove(0);
            params.push(id);
            c.execute(&format!("UPDATE automation SET {} WHERE id = ?", assignments.join(", ")), rusqlite::params_from_iter(params))?;
            Ok(Some(next))
        });
        if let Some(error) = failed {
            return Err(error);
        }
        result.map_err(|e| AutomationError::Defect(e.to_string()))
    }

    /// `apply(id, change)`: [`Self::transition`] with a pure change; a storage failure is logged.
    fn apply(&self, id: &str, change: impl FnOnce(&Record) -> Option<Record>) -> Option<Record> {
        match self.transition(id, |current| Ok(change(current))) {
            Ok(next) => next,
            Err(error) => {
                tracing::error!(automation = %id, error = %error, "automation update failed");
                None
            }
        }
    }

    /// `settle(record, run, outcome)`
    fn settle(&self, record: &Record, run: &Run, outcome: Outcome) -> Option<Record> {
        self.apply(&record.id, |current| lifecycle::settle(current, run, &outcome))
    }

    /// `pauseWith(id, runCount, now, reason)`: pauses with the reason a run couldn't go on, unless another run was
    /// recorded since `run_count`. An automatic pause of an active automation tells its owning session (2.6.4,
    /// #70144).
    async fn pause_with(&self, id: &str, run_count: i64, now: i64, reason: &str) -> Option<Record> {
        let mut notify = false;
        let paused = self.apply(id, |current| {
            let next = lifecycle::pause(current, now, Some((run_count, reason)));
            notify = next.is_some() && current.schedule.tag() == Tag::Active;
            next
        });
        let paused = paused?;
        let Some(session_id) = paused.session_id.clone().filter(|_| notify) else { return Some(paused) };
        let mut automation = Map::new();
        automation.insert("id".into(), json!(paused.id));
        automation.insert("name".into(), json!(paused.name));
        let mut metadata = Map::new();
        metadata.insert("automation".into(), Value::Object(automation));
        let notice = Notice {
            session_id: session_id.clone(),
            id: None,
            text: format!("Automation \"{}\" ({}) paused{}", paused.name, paused.id, if reason.is_empty() { String::new() } else { format!(": {reason}") }),
            description: format!("Automation \"{}\" paused", paused.name),
            metadata,
        };
        if let Some(prompter) = self.prompter.get().cloned() {
            match prompter.admit(notice).await {
                Ok(()) | Err(AutomationError::SessionNotFound(_)) => {}
                Err(error) => tracing::warn!(automation = %paused.id, session = %session_id, cause = %error, "automation pause notice failed"),
            }
        }
        Some(paused)
    }

    /// A coalesced timer prompt still pending: rings the target's doorbell in the same transaction as the check, in
    /// case the first wake was lost (2.6.7). False when the prompt is gone.
    fn ring_pending(&self, message_id: &str, target: &str) -> bool {
        self.db
            .immediate(|c| {
                let pending = c.query_row("SELECT id FROM session_inbox WHERE id = ?", [message_id], |_| Ok(())).optional()?.is_some();
                if pending {
                    crate::doorbell::ring(c, target)?;
                }
                Ok(pending)
            })
            .unwrap_or_else(|error| {
                tracing::error!(%error, "automation coalesced prompt check failed");
                false
            })
    }

    fn poke(&self, session_id: &str) {
        if let Some(prompter) = self.prompter.get() {
            prompter.poke(session_id);
        }
    }

    /// `Model.resolveRef(models, input)` in `env`'s location: an available chat model, and a variant it offers. Its
    /// reason becomes an `InvalidError`.
    async fn resolve_model(&self, env: &crate::runner::CheckEnv, input: &str) -> Result<ModelRef, AutomationError> {
        use oc_tools::tools::subagent::{OTHER_MODEL_TYPES, parse_model_ref, unavailable_model, variant_issue};
        let reference = parse_model_ref(input).map_err(AutomationError::Invalid)?;
        let catalog = self
            .runner()?
            .models
            .catalog_at(&env.location.entries, Some(&env.location.key))
            .await
            .map_err(|e| AutomationError::Other(e.to_string()))?;
        let matches = |m: &&oc_ai::catalog::ModelInfo| m.provider_id == reference.provider_id && m.id == reference.id;
        let Some(model) = catalog.available_models().into_iter().find(matches) else {
            let types: Vec<String> = OTHER_MODEL_TYPES.iter().map(|t| t.to_string()).collect();
            let other = catalog.available_models_of(&types).into_iter().find(matches).map(|m| m.kind.clone().unwrap_or_default());
            return Err(AutomationError::Invalid(unavailable_model(&reference, other.as_deref())));
        };
        let variants: Vec<String> = model.variants.iter().map(|v| v.id.clone()).collect();
        match variant_issue(&reference, &variants) {
            Some(issue) => Err(AutomationError::Invalid(issue)),
            None => Ok(reference),
        }
    }

    /// `subagent(owner, id, invocation?, model?, authorize)`: the agent a run's child starts with, if `owner` could
    /// start it with the subagent tool: not hidden, not primary-only, within the depth limit and already allowed in
    /// the owner's current location. The tools authorized when the automation was created do not grant permission to
    /// start a child. A `model` the target names is resolved here too, in the same location as the agent (2.4.6,
    /// #68503). An update that keeps the target validates it without asking again (`authorize` false, 2.6.4).
    async fn subagent(
        &self,
        owner: &SessionInfo,
        id: &str,
        invocation: Option<&Invocation>,
        model: Option<&str>,
        authorize: bool,
    ) -> Result<(crate::agent::Agent, Option<ModelRef>), AutomationError> {
        let env = self.env(owner, &owner.location.directory).await?;
        if env.location.project.id != owner.project_id {
            return Err(AutomationError::Invalid("The creating session's location is no longer in its project".into()));
        }
        // `SubagentDepth.reached`: the configured limit if another generation of children would exceed it.
        let limit = oc_config::fold::subagent_depth(&env.location.entries);
        let mut current = owner.clone();
        let mut reached = true;
        for _ in 0..limit {
            let Some(parent) = current.parent_id.clone() else {
                reached = false;
                break;
            };
            current = self.session(&parent).map_err(|e| AutomationError::Other(e.message()))?;
        }
        if reached {
            return Err(AutomationError::Invalid(format!("Subagent depth limit reached ({limit})")));
        }
        let Some(agent) = env.agents.select(Some(id)).cloned() else {
            return Err(AutomationError::Invalid(format!("Unknown subagent: {id}")));
        };
        if agent.hidden {
            return Err(AutomationError::Invalid(format!("Subagent {id} is hidden")));
        }
        if agent.mode == crate::agent::Mode::Primary {
            return Err(AutomationError::Invalid(format!("Agent {id} is primary-only")));
        }
        let Some(creator) = env.agents.select(owner.agent.as_deref()).cloned() else {
            return Err(AutomationError::Invalid(format!(
                "Creating session's agent not found: {}",
                owner.agent.as_deref().unwrap_or("(default)")
            )));
        };
        if let Some(invocation) = invocation
            && !matches_author(owner, Some(&creator.id), invocation)
        {
            return Err(AutomationError::Invalid("Use the session's current agent for the automation".into()));
        }
        let resolved = match model {
            None => None,
            Some(model) => Some(self.resolve_model(&env, model).await?),
        };
        if !authorize {
            return Ok((agent, resolved));
        }
        let app = self.app().ok_or(AutomationError::Declined)?;
        let input = AssertInput {
            id: None,
            session_id: invocation.map(|i| i.session_id.clone()).unwrap_or_else(|| owner.id.clone()),
            action: "subagent".into(),
            resources: vec![agent.id.clone()],
            save: None,
            metadata: None,
            source: invocation.map(|i| i.source.clone()),
            agent: Some(invocation.map(|i| i.agent.clone()).unwrap_or_else(|| creator.id.clone())),
            location: Some(owner.location.directory.clone()),
        };
        // Only consulted for an ask. Never borrow an ambient grant, even if a hook turned a config allow into an ask.
        let deny = vec![oc_schema::types::PermissionRule {
            action: "subagent".into(),
            resource: "*".into(),
            effect: oc_schema::types::Effect::Deny,
        }];
        match crate::permission::unattended(deny, app.permissions.assert(input)).await {
            Ok(()) => Ok((agent, resolved)),
            Err(blocked @ PermissionError::Blocked { .. }) => Err(AutomationError::Invalid(format!("Cannot start subagent {id}: {blocked}"))),
            Err(other) => Err(AutomationError::from_permission(other)),
        }
    }

    /// `promptTarget(record, run, to)`: the session a prompt goes to; a `{subagent}` target starts this run's child.
    /// A closed Code Mode worker takes no new input (`requireOpen`).
    async fn prompt_target(&self, record: &Record, run: &Run, to: &Value) -> Result<SessionInfo, AutomationError> {
        let open = |session: SessionInfo| {
            crate::session::Sessions::require_open(&session).map_err(|e| AutomationError::Other(e.to_string()))?;
            Ok(session)
        };
        if let Some(session) = to.get("session").and_then(Value::as_str) {
            let Some(target) = self.existing(session) else {
                return Err(AutomationError::Invalid(format!("Target session {session} no longer exists")));
            };
            if target.project_id != record.project_id {
                return Err(AutomationError::Invalid(format!("Target session {session} moved to another project")));
            }
            return open(target);
        }
        let subagent = to.get("subagent").and_then(Value::as_str).unwrap_or_default();
        // The child hangs off the creating session, so a run needs that session.
        let Some(owner) = record.session_id.as_deref().and_then(|id| self.existing(id)) else {
            return Err(AutomationError::Invalid("The session that created this automation no longer exists".into()));
        };
        if owner.project_id != record.project_id {
            return Err(AutomationError::Invalid("The session that created this automation moved to another project".into()));
        }
        let model = to.get("model").and_then(Value::as_str);
        let (agent, model) = self.subagent(&owner, subagent, None, model, true).await?;
        let app = self.app().ok_or_else(|| AutomationError::Other("The server is shutting down".into()))?;
        // The id is derived from the run too, so a retry adopts the child it already started instead of leaking one.
        // Like the subagent tool's children it inherits the parent's location and permissions, but it reports to no
        // one.
        let child = app
            .sessions
            .create(crate::session::CreateInput {
                id: Some(run_session_id(&record.id, run.run_count + 1)),
                parent_id: Some(owner.id.clone()),
                agent: Some(agent.id.clone()),
                model: model.clone().or_else(|| agent.model.clone()).or_else(|| owner.model.clone()),
                title: Some(record.name.clone()),
                ..Default::default()
            })
            .await
            .map_err(|e| AutomationError::Other(e.to_string()))?;
        // Session.create adopts an existing ID, even if its caller requested a different parent, agent or model.
        let other_model = model.as_ref().is_some_and(|model| {
            child.model.as_ref().is_none_or(|child| {
                child.provider_id != model.provider_id
                    || child.id != model.id
                    || child.variant.as_deref().unwrap_or("default") != model.variant.as_deref().unwrap_or("default")
            })
        });
        if child.parent_id.as_deref() != Some(owner.id.as_str())
            || child.agent.as_deref() != Some(agent.id.as_str())
            || child.project_id != record.project_id
            || other_model
        {
            return Err(AutomationError::Invalid(format!("Run child {} has a different parent, agent, model or project", child.id)));
        }
        if child.location != owner.location {
            return Err(AutomationError::Invalid(format!("Run child {} is no longer in the creator's location", child.id)));
        }
        if child.permissions != owner.permissions {
            return Err(AutomationError::Invalid(format!("Run child {} no longer matches the creator's permissions", child.id)));
        }
        open(child)
    }

    /// `codeFailed(record, run, outcome)` (2.4.3, #66422): a failed run is recorded and the schedule advances, as the
    /// event cursor moves past the event; nothing retries it or pauses the automation.
    fn code_failed(&self, record: &Record, run: &Run, error: &str, output: Option<&str>) {
        let ended = self.clock.now();
        // Preserve the diagnostic even when logs alone would fill the budget.
        let reason = match output {
            None => error.to_string(),
            Some(output) => format!("{error}\n{output}"),
        };
        self.settle(
            record,
            run,
            Outcome {
                ended,
                updated: Some(ended),
                failures: Some(lifecycle::Failures::Count),
                note: Note::outcome("failed").with_output(code::bounded_output(&reason)),
                ..Default::default()
            },
        );
    }

    /// `complete(result, done)`: commits the action result and advances the timer or cursor together, only after any
    /// handoff is durable.
    fn complete(&self, record: &Record, run: &Run, now: i64, late: bool, result: Completion, done: bool) {
        let ended = self.clock.now();
        let code = kind(&record.action) == "code";
        let mut note = result.note;
        note.last_outcome = Some(Some(if late { "late" } else { "fired" }.into()));
        self.settle(
            record,
            run,
            Outcome {
                ended,
                updated: Some(if code { ended } else { now }),
                ran: Some(now),
                note,
                failures: result.failures,
                state: result.state,
                done,
            },
        );
    }

    /// `admit(target, text, result, done)`: hands the prompt to `target` as a synthetic notice, then commits the run.
    /// A pause or trigger edit must not interrupt an accepted handoff before its checkpoint, so both run in a task of
    /// their own, which an aborted run leaves to finish.
    #[allow(clippy::too_many_arguments)]
    async fn admit(
        &self,
        record: &Record,
        run: &Run,
        now: i64,
        target: &SessionInfo,
        prompt: &str,
        mut result: Completion,
        done: bool,
        event: Option<&event::Message>,
    ) -> Result<(), AutomationError> {
        let number = run.run_count + 1;
        let due_at = run.due.unwrap_or(now);
        let late = now - due_at >= LATE_AFTER;
        let code = kind(&record.action) == "code";
        // A code action's unsuffixed ID identifies its tool calls, not its returned prompt.
        let id = format!("msg_{}_{number}{}", record.id, if code { "_send" } else { "" });
        let trigger = &run.trigger;
        let mut automation = Map::new();
        automation.insert("id".into(), json!(record.id));
        automation.insert("name".into(), json!(record.name));
        automation.insert("run".into(), json!(number));
        automation.insert("dueAt".into(), json!(due_at));
        automation.insert("late".into(), json!(late));
        if kind(trigger) == "event" {
            automation.insert("trigger".into(), json!("event"));
            automation.insert("server".into(), trigger.get("server").cloned().unwrap_or(Value::Null));
            automation.insert("event".into(), trigger.get("event").cloned().unwrap_or(Value::Null));
        } else {
            automation.insert("trigger".into(), json!(if run.claim == Claim::Manual { "manual" } else { "schedule" }));
        }
        let mut metadata = Map::new();
        metadata.insert("source".into(), json!("automation"));
        metadata.insert("automation".into(), Value::Object(automation));
        let notice = Notice {
            session_id: target.id.clone(),
            id: Some(id.clone()),
            text: prompt.to_string(),
            description: event::description(&record.name, trigger, event.map(|e| &e.data)),
            metadata,
        };
        let prompter = self.prompter.get().cloned().ok_or_else(|| AutomationError::Other("Session runner is not available".into()))?;
        let this = self.this.upgrade().ok_or_else(|| AutomationError::Other("The server is shutting down".into()))?;
        let (record, run) = (record.clone(), run.clone());
        result.note.last_message_id = Some(Some(id));
        let handoff = tokio::spawn(async move {
            prompter.admit(notice).await?;
            this.complete(&record, &run, now, late, result, done);
            Ok(())
        });
        handoff.await.unwrap_or_else(|e| Err(AutomationError::Defect(e.to_string())))
    }

    /// `runAction(record, run, now, event?)`: an invalid target or policy pauses the automation with the reason.
    async fn run_action(&self, record: &Record, run: &Run, now: i64, event: Option<&event::Message>) -> Result<(), AutomationError> {
        match self.run_action_inner(record, run, now, event).await {
            Err(AutomationError::Invalid(reason)) => {
                self.pause_with(&record.id, run.run_count, now, &reason).await;
                Ok(())
            }
            other => other,
        }
    }

    /// Milliseconds left of `timeout` for a run that started at `now`, if it has one (`limited`).
    fn remaining(&self, timeout: Option<&str>, now: i64) -> Option<Duration> {
        let timeout = timeout?;
        let left = now as f64 + lifecycle::millis(timeout) - self.clock.now() as f64;
        Some(Duration::from_millis(if left.is_finite() { left.max(0.0) as u64 } else { 0 }))
    }

    /// `runShell(record, run, action, now)`: starts the command and advances the automation on launch; its result is
    /// recorded when it exits. A `timeout` counts from the run's start, launch included, and stops the command (2.6.4,
    /// #69595).
    async fn run_shell(&self, record: &Record, run: &Run, now: i64) -> Result<(), AutomationError> {
        let number = run.run_count + 1;
        let Some(owner) = record.session_id.as_deref().and_then(|id| self.existing(id)) else {
            self.pause_with(&record.id, run.run_count, now, "The session that authorized this command no longer exists").await;
            return Ok(());
        };
        // A workspace session's commands belong in its sandbox, which an automation here cannot reach.
        if owner.location.workspace_id.is_some() {
            self.pause_with(&record.id, run.run_count, now, "The session that authorized this command runs in a workspace environment").await;
            return Ok(());
        }
        let missing = || format!("Directory no longer exists: {}", record.directory);
        // The saved location may still be cached after its directory is removed.
        if !Path::new(&record.directory).is_dir() {
            self.pause_with(&record.id, run.run_count, now, &missing()).await;
            return Ok(());
        }
        let command = record.action.get("command").and_then(Value::as_str).unwrap_or_default().to_string();
        let timeout = record.timeout.clone();
        // Running from launch until the command exits and its result is recorded.
        let running = self.running(&record.id);
        let start = shell::start(self, &owner, &record.project_id, &command, &record.directory);
        let started = match self.remaining(timeout.as_deref(), now) {
            None => start.await,
            Some(left) => match tokio::time::timeout(left, start).await {
                Ok(started) => started,
                Err(_) => Err(AutomationError::Other(timed_out(timeout.as_deref().unwrap_or_default()))),
            },
        };
        if matches!(started, Err(AutomationError::DirectoryNotFound(_))) {
            self.pause_with(&record.id, run.run_count, now, &missing()).await;
            return Ok(());
        }
        // Advance on launch, so the next timer slot or event can start before this command exits.
        self.settle(record, run, Outcome { ended: now, updated: Some(now), ran: Some(now), ..Default::default() });
        let id = record.id.clone();
        let this = self.this.clone();
        let left = self.remaining(timeout.as_deref(), now);
        let finish = async move {
            let _running = running;
            let (output, fired) = match started {
                Ok(started) => match left {
                    None => started.wait().await,
                    // Dropping the wait stops the command.
                    Some(left) => match tokio::time::timeout(left, started.wait()).await {
                        Ok(ended) => ended,
                        Err(_) => (timed_out(timeout.as_deref().unwrap_or_default()), false),
                    },
                },
                Err(error) => (error.message(), false),
            };
            let Some(me) = this.upgrade() else { return };
            let at = me.clock.now();
            let note = Note::outcome(if fired { "fired" } else { "failed" }).with_output(code::bounded_output(&output));
            // A late completion must not replace a newer run's result or the reason the automation paused.
            me.apply(&id, |current| if current.schedule.tag() == Tag::Paused { None } else { lifecycle::note(current, number, &note, at) });
        };
        tokio::spawn(finish);
        Ok(())
    }

    async fn run_action_inner(&self, record: &Record, run: &Run, now: i64, event: Option<&event::Message>) -> Result<(), AutomationError> {
        let action = &record.action;
        if kind(action) == "shell" {
            return self.run_shell(record, run, now).await;
        }

        if kind(action) == "prompt" {
            let prompt = action.get("prompt").and_then(Value::as_str).unwrap_or_default();
            let prompt = match event {
                Some(message) => event::prompt(prompt, message),
                None => prompt.to_string(),
            };
            // One oversized event is skipped, so the watch moves past it instead of stopping on it.
            if event.is_some() && prompt.len() > 32_768 {
                self.settle(
                    record,
                    run,
                    Outcome { ended: now, updated: Some(now), note: Note::outcome("skipped").with_output("Event prompt exceeds 32 KiB"), ..Default::default() },
                );
                return Ok(());
            }
            let to = action.get("to").cloned().unwrap_or(Value::Null);
            let target = self.prompt_target(record, run, &to).await?;
            // Only an unchanging timer prompt can be coalesced. Re-wake it in case the first wake was lost.
            if event.is_none()
                && to.get("session").is_some()
                && let Some(last) = &record.history.last_message_id
                && self.ring_pending(last, &target.id)
            {
                if target.revert.is_none() {
                    self.poke(&target.id);
                }
                self.settle(record, run, Outcome { ended: self.clock.now(), updated: Some(now), note: Note::outcome("skipped"), ..Default::default() });
                return Ok(());
            }
            let summary = delivery_summary(&target.id, to.get("subagent").is_some());
            let result = Completion { note: Note { last_output: Some(Some(summary)), ..Default::default() }, ..Default::default() };
            return self.admit(record, run, now, &target, &prompt, result, false, event).await;
        }

        // The tools were authorized for the creating session's agent and permissions, so a run needs that session.
        let Some(owner) = record.session_id.as_deref().and_then(|id| self.existing(id)) else {
            self.pause_with(&record.id, run.run_count, now, "The session that authorized this automation's tools no longer exists").await;
            return Ok(());
        };
        if owner.project_id != record.project_id {
            self.pause_with(&record.id, run.run_count, now, "The session that authorized this automation's tools moved to another project").await;
            return Ok(());
        }
        // Tool and code runs need a local session, the same as creating an automation from one.
        if owner.location.workspace_id.is_some() {
            self.pause_with(&record.id, run.run_count, now, "The session that authorized this automation's tools runs in a workspace environment")
                .await;
            return Ok(());
        }
        let input = code::RunInput {
            message_id: format!("msg_{}_{}", record.id, run.run_count + 1),
            state: record.state.clone(),
            now,
            runs: record.history.run_count,
            timeout: record.timeout.clone(),
            event: event.map(event::input),
        };
        let outcome = {
            let _running = self.running(&record.id);
            code::run(self, &owner, action, input, &record.directory).await?
        };
        let (state, done, send, output) = match outcome {
            // A tool the program names is missing from the catalog right now: this run is skipped.
            code::Outcome::Failed { error, unavailable: true, .. } => {
                self.settle(
                    record,
                    run,
                    Outcome { ended: self.clock.now(), updated: Some(now), note: Note::outcome("skipped").with_output(format!("skipped: {error}")), ..Default::default() },
                );
                return Ok(());
            }
            code::Outcome::Failed { error, output, .. } => {
                self.code_failed(record, run, &error, output.as_deref());
                return Ok(());
            }
            code::Outcome::Ok { state, done, send, output } => (state, done, send, output),
        };
        let result = Completion { note: Note { last_output: Some(output.clone()), ..Default::default() }, state, failures: Some(lifecycle::Failures::Reset) };
        let Some(send) = send else {
            self.complete(record, run, now, LATE_AFTER <= now - run.due.unwrap_or(now), result, done);
            return Ok(());
        };
        let to = match &send.subagent {
            Some(agent) => {
                let mut to = json!({ "subagent": agent });
                if let Some(model) = &send.model {
                    to["model"] = json!(model);
                }
                to
            }
            None => json!({ "session": owner.id }),
        };
        let sent = async {
            let target = self.prompt_target(record, run, &to).await?;
            let summary = delivery_summary(&target.id, send.subagent.is_some());
            let mut result = result.clone();
            result.note.last_output = Some(Some(code::handoff_output(&summary, output.as_deref())));
            self.admit(record, run, now, &target, &send.prompt, result, done, event).await
        }
        .await;
        match sent {
            // An invalid target pauses the automation; a missing folder and a defect are the caller's to handle.
            Err(
                error @ (AutomationError::Invalid(_)
                | AutomationError::DirectoryNotFound(_)
                | AutomationError::Declined
                | AutomationError::Defect(_)),
            ) => Err(error),
            Err(error) => {
                self.code_failed(record, run, &error.message(), output.as_deref());
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    /// `runDue(record, run, now)`: runs one due automation after checking leadership, expiry and whether automations
    /// are enabled.
    async fn run_due(&self, record: &Record, run: &Run, now: i64) -> Result<(), AutomationError> {
        // Claimed for each run, not once per tick: the lease may have passed to another process since the tick began.
        if !self.claim_leader(now) {
            return Ok(());
        }
        // A slot that only comes up late, after the automation expired (downtime, a retry), never runs.
        if lifecycle::expire(record, now).is_some() {
            self.apply(&record.id, |current| lifecycle::expire(current, now));
            return Ok(());
        }
        if !self.settings(&record.directory).await?.enabled {
            // Reading config boots the location, so check again in an hour rather than every tick. The row keeps its
            // due time, so once automations are enabled it catches up like any missed slot.
            self.apply(&record.id, |current| lifecycle::defer(current, run.run_count, now + DISABLED_RETRY, &Note::outcome("disabled"), now));
            return Ok(());
        }
        self.run_action(record, run, now, None).await
    }

    const ELIGIBLE: &'static str = "status = 'active' AND next_due_at <= ?1 AND (retry_at IS NULL OR retry_at <= ?1)";

    fn due_ids(&self, from: i64) -> Result<Vec<String>, String> {
        self.db
            .with(|c| {
                let mut stmt = c.prepare(&format!("SELECT id FROM automation WHERE {} ORDER BY next_due_at ASC", Self::ELIGIBLE))?;
                stmt.query_map([from], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()
            })
            .map_err(|e| e.to_string())
    }

    /// `runScheduled(id, from)`
    async fn run_scheduled(&self, id: &str, from: i64) {
        // A Run now that started first has the automation; its slot stays due for the next tick.
        if self.manual.lock().contains(id) {
            return;
        }
        // Selection isn't admission: a timer queued behind slow actions can be paused, removed or rescheduled.
        let rows = self
            .db
            .with(|c| {
                let mut stmt = c.prepare(&format!("SELECT {COLUMNS} FROM automation WHERE id = ?2 AND {}", Self::ELIGIBLE))?;
                stmt.query_map(rusqlite::params![from, id], Row::read)?.collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default();
        let Some(record) = Self::readable(rows).into_iter().next() else { return };
        let Some(run) = lifecycle::claim(&record, Claim::Scheduled { now: from }) else { return };
        let now = self.clock.now();
        let result = {
            let _running = self.running(&record.id);
            self.run_due(&record, &run, now).await
        };
        match result {
            Ok(()) => {}
            // The folder (e.g. a removed worktree) is gone; pause rather than retrying every 5 minutes.
            Err(AutomationError::DirectoryNotFound(directory)) => {
                self.pause_with(&record.id, run.run_count, now, &format!("Directory no longer exists: {directory}")).await;
            }
            Err(error) => {
                // Back off rather than retrying a failing run on every tick.
                tracing::warn!(automation = %record.id, cause = %error, "automation failed to run");
                let note = Note::outcome("failed").with_output(error.message());
                self.apply(&record.id, |current| lifecycle::defer(current, run.run_count, now + FAILED_RETRY, &note, now));
            }
        }
    }

    /// `startDue(from)`: starts each due automation that isn't already running here, without waiting for it. A run
    /// that never ends holds only its own automation and one slot, so the rest keep their schedule.
    fn start_due(&self, from: i64) -> Result<Vec<tokio::task::JoinHandle<()>>, String> {
        let due = self.due_ids(from)?;
        let mut started = Vec::new();
        for id in due {
            if self.manual.lock().contains(&id) {
                continue;
            }
            let mut runs = self.runs.lock();
            if runs.contains_key(&id) {
                continue;
            }
            let Some(this) = self.this.upgrade() else { break };
            let generation = self.generation.fetch_add(1, Ordering::SeqCst);
            let (sender, done) = tokio::sync::watch::channel(());
            let finish = Finish { service: self.this.clone(), id: id.clone(), generation, _done: sender };
            let slots = self.slots.clone();
            // Free slots go out in selection order (oldest due first); the rest wait their turn.
            let ready = slots.clone().try_acquire_owned().ok();
            let key = id.clone();
            let handle = tokio::spawn(async move {
                let _finish = finish;
                let _permit = match ready {
                    Some(permit) => permit,
                    None => match slots.acquire_owned().await {
                        Ok(permit) => permit,
                        Err(_) => return,
                    },
                };
                this.run_scheduled(&key, from).await;
            });
            runs.insert(id, Task { generation, handle: handle.abort_handle(), done });
            started.push(handle);
        }
        Ok(started)
    }

    /// `tickAt(from)`: runs every automation due at `from`, at most once each, and waits for them. A run interrupted
    /// by remove, or by losing leadership, just didn't happen.
    pub async fn tick_at(&self, from: i64) {
        let started = self.start_due(from).unwrap_or_else(|e| {
            tracing::error!(error = %e, "automation tick failed");
            Vec::new()
        });
        for task in started {
            let _ = task.await;
        }
    }

    /// `tick`: runs every automation that is due now.
    pub async fn tick(&self) {
        self.tick_at(self.clock.now()).await
    }

    /// `nextWake(from)`: rows due by `from` that could not run are rechecked after at most MAX_SLEEP.
    fn next_wake(&self, from: i64) -> Result<i64, String> {
        let at: Option<i64> = self
            .db
            .with(|c| c.query_row("SELECT min(next_due_at) FROM automation WHERE status = 'active' AND next_due_at > ?", [from], |r| r.get(0)))
            .map_err(|e| e.to_string())?;
        Ok(match at {
            None => MAX_SLEEP,
            Some(at) => (at - self.clock.now()).clamp(0, MAX_SLEEP),
        })
    }

    /// `rewake`: a crash between admission and a session claiming the work can lose the wake. Admission rang the
    /// durable doorbell, so a poke hears it, and a user stop that silenced it since stays silent (2.6.7). Each
    /// automation records only its last admission, not earlier pending children. A session with a revert staged, or
    /// one claimed (the restart resumes it), is left alone.
    fn rewake(&self) {
        let sessions: Vec<String> = self
            .db
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT DISTINCT session_inbox.session_id FROM automation \
                     INNER JOIN session_inbox ON session_inbox.id = automation.last_message_id \
                     INNER JOIN session_v2 ON session_v2.id = session_inbox.session_id \
                     WHERE session_v2.revert IS NULL AND session_v2.time_suspended IS NULL",
                )?;
                stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "automation rewake failed");
                Vec::new()
            });
        for session in sessions {
            self.poke(&session);
        }
    }

    /// `hasActiveTimers`: only an active timer has a due time.
    fn has_active_timers(&self) -> Result<bool, String> {
        self.db
            .with(|c| c.query_row("SELECT id FROM automation WHERE status = 'active' AND next_due_at IS NOT NULL LIMIT 1", [], |_| Ok(())).optional())
            .map(|row| row.is_some())
            .map_err(|e| e.to_string())
    }

    /// `hasEnabledRows` (2.6.4, #68839): a process whose config turns automations off for every active directory never
    /// takes the lease, so another process sharing the database can run them. A missing directory counts as enabled:
    /// the leader pauses it.
    async fn has_enabled_rows(&self) -> Result<bool, String> {
        let directories: Vec<String> = self
            .db
            .with(|c| {
                let mut stmt = c.prepare("SELECT DISTINCT directory FROM automation WHERE status = 'active'")?;
                stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|e| e.to_string())?;
        for directory in directories {
            if self.visible(&directory).await {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `hasWork`: a run still in flight keeps leadership after its automation is paused, so what it did is still
    /// recorded.
    async fn has_work(&self) -> Result<bool, String> {
        if !self.runs.lock().is_empty() {
            return Ok(true);
        }
        self.has_enabled_rows().await
    }

    /// Stops every running event watch (`FiberMap.clear(watches)`). Tasks are aborted outside the map's lock, since a
    /// stopped task cleans up after itself.
    fn clear_watches(&self) {
        let watches: Vec<_> = self.watches.lock().drain().collect();
        for (_, watch) in watches {
            watch.abort();
        }
    }

    /// Stops one event watch (`FiberMap.remove(watches, id)`).
    fn remove_watch(&self, id: &str) {
        let watch = self.watches.lock().remove(id);
        if let Some(watch) = watch {
            watch.abort();
        }
    }

    /// Stops one scheduled run and waits for it to end (`FiberMap.remove(runs, id)`).
    async fn remove_run(&self, id: &str) {
        let task = self.runs.lock().remove(id);
        if let Some(mut task) = task {
            task.handle.abort();
            while task.done.changed().await.is_ok() {}
        }
    }

    /// `claimLeader(now)`: takes or renews the lease on KV `automation:leader` when it is ours or has expired.
    pub fn claim_leader(&self, now: i64) -> bool {
        self.try_claim_leader(now).unwrap_or(false)
    }

    /// [`Self::claim_leader`], or the storage failure that stopped the claim.
    fn try_claim_leader(&self, now: i64) -> Result<bool, String> {
        let value = json!({ "owner": self.owner, "until": now + LEADER_TTL }).to_string();
        self.db
            .with(|c| {
                c.query_row(
                    "INSERT INTO kv (key, value, time_created, time_updated) VALUES (?1, ?2, ?3, ?3) \
                     ON CONFLICT (key) DO UPDATE SET value = ?2, time_updated = ?3 \
                     WHERE json_extract(kv.value, '$.owner') = ?4 OR json_extract(kv.value, '$.until') <= ?3 \
                     RETURNING key",
                    rusqlite::params![LEADER_KEY, value, now, self.owner],
                    |_| Ok(()),
                )
                .optional()
            })
            .map(|claimed| claimed.is_some())
            .map_err(|e| e.to_string())
    }

    /// `demote`: stops the watches, the scheduled runs and the heartbeat this process ran as leader.
    fn demote(&self) {
        self.clear_watches();
        let runs: Vec<_> = self.runs.lock().drain().collect();
        for (_, task) in runs {
            task.handle.abort();
        }
        let beat = self.beat.lock().take();
        if let Some(beat) = beat {
            beat.abort();
        }
        *self.leadership.lock() = Leadership::Follower;
    }

    /// `releaseLeader`
    pub fn release_leader(&self) {
        self.demote();
        let _ = self
            .db
            .with(|c| c.execute("DELETE FROM kv WHERE key = ? AND json_extract(value, '$.owner') = ?", rusqlite::params![LEADER_KEY, self.owner]));
    }

    /// One iteration of the loop; `Err` when the loop's own queries fail (a full disk, a lock held past
    /// busy_timeout).
    async fn iteration(self: &Arc<Self>) -> Result<(), String> {
        self.doorbell.close();
        let active = self.has_work().await?;
        let leadership = *self.leadership.lock();
        if !active && leadership != Leadership::Unchecked {
            if leadership == Leadership::Leader {
                self.release_leader();
            }
            self.doorbell.wait(MAX_SLEEP).await;
            return Ok(());
        }
        let now = self.clock.now();
        if !self.try_claim_leader(now)? {
            self.demote();
            self.doorbell.wait(MAX_SLEEP).await;
            return Ok(());
        }
        if leadership != Leadership::Leader {
            *self.leadership.lock() = Leadership::Leader;
            // Renewed for as long as this process leads, so a long run can't let the lease lapse mid-run.
            let me = Arc::downgrade(self);
            let beat = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis((LEADER_TTL / 3) as u64)).await;
                    let Some(me) = me.upgrade() else { return };
                    me.claim_leader(me.clock.now());
                }
            });
            if let Some(old) = self.beat.lock().replace(beat) {
                old.abort();
            }
            self.rewake();
        }
        if !active {
            self.release_leader();
            self.doorbell.wait(MAX_SLEEP).await;
            return Ok(());
        }
        // No timer tick or next-slot query for event-only databases; timer-only databases need no extra probe.
        if self.reconcile_watches(now).await > 0 && !self.has_active_timers()? {
            self.doorbell.wait(MAX_SLEEP).await;
            return Ok(());
        }
        if let Err(error) = self.start_due(now) {
            tracing::error!(error = %error, "automation tick failed");
        }
        if !self.has_work().await? {
            self.release_leader();
            self.doorbell.wait(MAX_SLEEP).await;
            return Ok(());
        }
        let wait = self.next_wake(now)?;
        if wait > 0 {
            self.doorbell.wait(wait).await;
        }
        Ok(())
    }

    /// `run`: runs automations whenever one falls due, until the task is dropped; the lease is released on the way
    /// out.
    pub async fn run(self: Arc<Self>) {
        struct Release(Arc<Automations>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.release_leader();
            }
        }
        let _release = Release(self.clone());
        loop {
            // A failure in the loop's own work is logged and retried after MAX_SLEEP instead of ending the scheduler
            // for the life of the process (2.4.5, #68145).
            let failed = match std::panic::AssertUnwindSafe(self.iteration()).catch_unwind().await {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(panic) => Some(panic_message(&panic)),
            };
            if let Some(error) = failed {
                tracing::error!(error = %error, "automation scheduler failed");
                tokio::time::sleep(Duration::from_millis(MAX_SLEEP as u64)).await;
            }
        }
    }

    fn resolve_zone(tz: Option<&str>) -> Result<Zone, AutomationError> {
        match tz {
            None => Ok(time::zone_make_local()),
            Some(tz) => time::zone_make_named(tz).ok_or_else(|| AutomationError::Invalid(format!("Unknown time zone: {tz}"))),
        }
    }

    /// `firstDue(trigger, action, zone, now)`: the timer trigger as stored, with a relative `at` fixed to an instant,
    /// and its first due time.
    fn first_due(trigger: &Value, action: &Value, zone: &Zone, now: i64) -> Result<Plan, AutomationError> {
        let s = |k: &str| trigger.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let trigger = encode_trigger(trigger);
        match kind(&trigger) {
            "at" => {
                let input = s("at");
                let Some(at) = parse_time(&input, zone, now) else {
                    return Err(AutomationError::Invalid(format!("Invalid time: {input}")));
                };
                if at <= now {
                    return Err(AutomationError::Invalid(format!("Time is in the past: {input}")));
                }
                let stored = if relative(js_trim(&input)).is_some() {
                    let mut stored = json!({ "type": "at", "at": time::format_iso(at) });
                    if let Some(tz) = trigger.get("tz") {
                        stored["tz"] = tz.clone();
                    }
                    stored
                } else {
                    trigger
                };
                Ok(Plan::Timer { trigger: stored, first_due: Some(at) })
            }
            "every" => {
                let every = duration(&s("every"))?;
                let code = kind(action) == "code";
                if every < if code { MIN_CODE_INTERVAL } else { MIN_PROMPT_INTERVAL } {
                    return Err(AutomationError::Invalid(
                        if code { "every must be at least 15 seconds" } else { "every must be at least 1 minute" }.into(),
                    ));
                }
                Ok(Plan::Timer { trigger, first_due: Some(now + every as i64) })
            }
            _ => {
                let expr = s("cron");
                let cron = time::cron_parse(&expr, Some(zone)).map_err(AutomationError::Invalid)?;
                if cron.seconds_len() != 1 {
                    return Err(AutomationError::Invalid("cron must run at most once a minute".into()));
                }
                let next = next_cron(&cron, now).ok_or_else(|| AutomationError::Invalid(format!("cron never runs: {expr}")))?;
                Ok(Plan::Timer { trigger, first_due: Some(next) })
            }
        }
    }

    /// `resolveAction`: resolves an action to its stored form, validating and authorizing it unless `retained` (the
    /// stored action an update keeps) is given.
    #[allow(clippy::too_many_arguments)]
    async fn resolve_action(
        &self,
        name: &str,
        action: &Value,
        owner: Option<&SessionInfo>,
        trigger: &Value,
        directory: &str,
        project_id: &str,
        invocation: Option<&Invocation>,
        retained: Option<&Value>,
    ) -> Result<Value, AutomationError> {
        let action = retained.unwrap_or(action);
        if kind(action) == "prompt" {
            let Some(to) = default_target(action.get("to"), owner) else {
                return Err(AutomationError::Invalid("A prompt action needs `to` when there is no session".into()));
            };
            // Another project's session is out of reach, as it is for the automation tools.
            if let Some(session) = to.get("session").and_then(Value::as_str)
                && self.session(session)?.project_id != project_id
            {
                return Err(AutomationError::Invalid(format!("Session {session} is in another project")));
            }
            if let Some(subagent) = to.get("subagent").and_then(Value::as_str) {
                // The child of each run hangs off the creating session.
                let Some(owner) = owner else {
                    return Err(AutomationError::Invalid("A prompt to a subagent needs a session to be its parent".into()));
                };
                self.subagent(owner, subagent, invocation, to.get("model").and_then(Value::as_str), retained.is_none()).await?;
            }
            return Ok(json!({ "type": "prompt", "prompt": action.get("prompt").cloned().unwrap_or(json!("")), "to": to }));
        }
        if kind(action) == "shell" {
            let Some(owner) = owner else { return Err(AutomationError::Invalid("A shell action needs a session".into())) };
            let command = action.get("command").and_then(Value::as_str).unwrap_or_default();
            if retained.is_none() {
                shell::authorize(self, owner, name, trigger, command, invocation).await?;
            }
            return Ok(json!({ "type": "shell", "command": command }));
        }
        // Tool permissions are asked in, and checked against, the creating session.
        let Some(owner) = owner else { return Err(AutomationError::Invalid("A code action needs a session".into())) };
        if let Some(retained) = retained {
            return Ok(retained.clone());
        }
        let mut code = json!({ "type": "code", "code": action.get("code").cloned().unwrap_or(json!("")) });
        if let Some(args) = action.get("args") {
            code["args"] = args.clone();
        }
        code::authorize(self, owner, name, trigger, &code, invocation, directory).await?;
        Ok(code)
    }

    /// `assertAuthor(owner, invocation, reason)`: a tool call must come from the session's current agent.
    async fn assert_author(&self, owner: &SessionInfo, invocation: &Invocation, reason: &str) -> Result<(), AutomationError> {
        let env = self.env(owner, &owner.location.directory).await?;
        if !matches_author(owner, env.agent.as_ref().map(|a| a.id.as_str()), invocation) {
            return Err(AutomationError::Invalid(reason.into()));
        }
        Ok(())
    }

    /// `prepare(input, invocation?, previous?)`: validates an automation's definition and authorizes it when it
    /// changed, as create runs it. An update passes its `previous` record, whose directory, project and, while the
    /// trigger and action are unchanged, zone and approval it keeps. The schedule is left to [`lifecycle`], which
    /// applies the definition to the automation as it is when it's written.
    async fn prepare(&self, input: &Prepare, invocation: Option<&Invocation>, previous: Option<&Record>) -> Result<Prepared, AutomationError> {
        let owner = match &input.session_id {
            Some(id) => Some(self.session(id)?),
            None => None,
        };
        // Every action type outlives its creating session and runs against this server, so a session confined to a
        // workspace environment may not create one (2.4.5, #67211).
        if owner.as_ref().is_some_and(|owner| owner.location.workspace_id.is_some()) {
            return Err(AutomationError::Invalid("Create or update an automation from a local session, not one in a workspace environment".into()));
        }
        let directory = match (previous, &owner, &input.directory) {
            (Some(previous), _, _) => previous.directory.clone(),
            (None, Some(owner), _) => owner.location.directory.clone(),
            (None, None, Some(directory)) => directory.clone(),
            (None, None, None) => self.app().map(|a| a.global.home.display().to_string()).unwrap_or_default(),
        };
        if !is_absolute(&directory) {
            return Err(AutomationError::Invalid(format!("Directory must be an absolute path: {directory}")));
        }
        let missing = |e: AutomationError| match e {
            AutomationError::DirectoryNotFound(_) => AutomationError::Invalid(format!("Directory does not exist: {directory}")),
            other => other,
        };
        let config = self.settings(&directory).await.map_err(missing)?;
        if !config.enabled {
            return Err(AutomationError::Disabled);
        }
        let kept = previous.filter(|previous| same_trigger(&input.trigger, previous.schedule.trigger()));
        let trigger = match kept {
            Some(previous) => previous.schedule.trigger().clone(),
            None => input.trigger.clone(),
        };
        let unchanged = kept.filter(|previous| same_action(&input.action, &previous.action, owner.as_ref()));
        // A kept approval still requires a tool call to come from the session's current agent. Subagent prompts check
        // this in `subagent`; session prompts never did.
        if let (Some(previous), Some(owner), Some(invocation)) = (unchanged, &owner, invocation)
            && (kind(&trigger) == "event" || kind(&previous.action) != "prompt")
        {
            let reason = format!("Use the session's current agent for the {}", if kind(&trigger) == "event" { "watch" } else { "automation" });
            self.assert_author(owner, invocation, &reason).await.map_err(missing)?;
        }
        let tz = match kept {
            Some(previous) => Some(previous.tz.clone()),
            None if kind(&trigger) == "event" => config.timezone.clone(),
            None => trigger.get("tz").and_then(Value::as_str).map(String::from).or(config.timezone.clone()),
        };
        let zone = Self::resolve_zone(tz.as_deref())?;
        let plan = if kind(&trigger) == "event" {
            match unchanged.and_then(|previous| previous.schedule.agent()) {
                Some(agent) => Plan::Watch { trigger: encode_trigger(&trigger), agent: agent.to_string() },
                None => {
                    let (Some(owner), Some(invocation)) = (&owner, invocation) else {
                        return Err(AutomationError::Invalid("Create or update an event automation from a tool call in a local session".into()));
                    };
                    self.authorize_watch(owner, invocation, &input.name, &trigger, &directory).await.map_err(missing)?;
                    Plan::Watch { trigger: encode_trigger(&trigger), agent: invocation.agent.clone() }
                }
            }
        } else {
            match kept {
                // A kept `at` may already be past, so only an interval or cron is checked again.
                Some(previous) if !previous.schedule.is_watch() && kind(previous.schedule.trigger()) == "at" => {
                    Plan::Timer { trigger: previous.schedule.trigger().clone(), first_due: None }
                }
                _ => Self::first_due(&trigger, &input.action, &zone, self.clock.now())?,
            }
        };
        let now = self.clock.now();
        // An update leaves out what it keeps and passes false for what it removes.
        let expires_at = match &input.expires {
            Expires::Keep => previous.and_then(|p| p.expires_at),
            Expires::Remove => None,
            Expires::Set(expires) => Some(parse_time(expires, &zone, now).ok_or_else(|| AutomationError::Invalid(format!("Invalid time: {expires}")))?),
        };
        if lifecycle::expires_first(previous, &plan, expires_at, &input.expires, now) {
            return Err(AutomationError::Invalid("The automation expires before it first runs".into()));
        }
        let timeout = match (&input.timeout, previous) {
            (Expires::Keep, previous) => previous.and_then(|p| p.timeout.clone()).map(Expires::Set),
            (Expires::Remove, Some(_)) => None,
            (given, _) => Some(given.clone()),
        };
        if let Some(timeout) = &timeout {
            if kind(&input.action) == "prompt" {
                return Err(AutomationError::Invalid(
                    if input.timeout == Expires::Keep && previous.is_some() {
                        "timeout is only allowed for code and shell actions; pass timeout: false when switching to prompt"
                    } else {
                        "timeout is only allowed for code and shell actions"
                    }
                    .into(),
                ));
            }
            let valid = match timeout {
                Expires::Set(value) => input.timeout_text && time::duration_millis(value).is_some_and(|ms| ms > 0.0),
                _ => false,
            };
            if !valid {
                let shown = match timeout {
                    Expires::Set(value) => value.clone(),
                    _ => "false".into(),
                };
                return Err(AutomationError::Invalid(format!("Invalid timeout: {shown}. Use a positive duration like \"10 minutes\", or omit for no limit.")));
            }
        }
        let timeout = match timeout {
            Some(Expires::Set(value)) => Some(value),
            _ => None,
        };
        let project_id = match (previous, &owner) {
            (Some(previous), _) => previous.project_id.clone(),
            (None, Some(owner)) => owner.project_id.clone(),
            (None, None) => {
                let app = self.app().ok_or_else(|| AutomationError::Other("The server is shutting down".into()))?;
                crate::project::resolve_and_persist(&app.bus, std::path::Path::new(&directory)).await.map_err(|e| AutomationError::Other(e.to_string()))?.id
            }
        };
        let action = self
            .resolve_action(&input.name, &input.action, owner.as_ref(), plan.trigger(), &directory, &project_id, invocation, unchanged.map(|p| &p.action))
            .await
            .map_err(missing)?;
        let session_id = previous.and_then(|p| p.session_id.clone()).or(owner.map(|o| o.id));
        let definition = Definition { session_id, name: input.name.clone(), tz: time::zone_to_string(&zone), action, timeout, expires_at, plan };
        Ok(Prepared { project_id, directory, definition, now })
    }

    /// `create(input, invocation?)`: validates and authorizes, then stores the automation. Returns `Automation.Info`.
    pub async fn create(&self, input: CreateInput, invocation: Option<&Invocation>) -> Result<Value, AutomationError> {
        let prepare = Prepare {
            session_id: input.session_id.clone(),
            directory: input.directory.clone(),
            name: input.name.clone(),
            trigger: input.trigger.clone(),
            action: input.action.clone(),
            expires: input.expires.clone().map(Expires::Set).unwrap_or(Expires::Keep),
            timeout: removable(input.timeout.as_ref()),
            timeout_text: input.timeout.as_ref().is_none_or(Value::is_string),
        };
        let prepared = self.prepare(&prepare, invocation, None).await?;
        let id = oc_schema::id::ascending("aut");
        let record = lifecycle::create(&id, &prepared.project_id, &prepared.directory, input.state.unwrap_or(Value::Null), &prepared.definition, prepared.now);
        let values = lifecycle::encode(&record).values();
        let marks = vec!["?"; values.len()].join(", ");
        self.db
            .with(|c| c.execute(&format!("INSERT INTO automation ({COLUMNS}) VALUES ({marks})"), rusqlite::params_from_iter(values)))
            .map_err(|e| AutomationError::Other(e.to_string()))?;
        self.doorbell.open();
        Ok(self.info(&record))
    }

    /// `update(input, invocation?)` (2.6.4, #69833): changes an automation in place, keeping its id, owning session, run
    /// count and state. Changing its action or trigger authorizes the result as create does, and only from the owning
    /// session; other updates validate without reauthorizing. A run already in progress finishes, and is recorded
    /// against the automation as edited. Returns `Automation.Info`.
    pub async fn update(&self, input: UpdateInput, invocation: Option<&Invocation>) -> Result<Value, AutomationError> {
        let record = self.find_visible(&input.id, None).await?;
        let owner = record.session_id.as_deref().and_then(|id| self.existing(id));
        let trigger = input.trigger.clone().unwrap_or_else(|| record.schedule.trigger().clone());
        let action = input.action.clone().unwrap_or_else(|| record.action.clone());
        // What create approves in the creating session is approved there again, so only that session can change it.
        if let (Some(owner), Some(invocation)) = (&owner, invocation)
            && invocation.session_id != owner.id
            && (kind(&trigger) == "event" || kind(&action) != "prompt" || action.get("to").and_then(|t| t.get("subagent")).is_some())
        {
            return Err(AutomationError::Invalid(format!(
                "Update this automation from its owning session ({}) to approve the action or trigger",
                owner.id
            )));
        }
        let expires = match input.expires.as_ref() {
            None => Expires::Keep,
            Some(Value::Bool(false)) => Expires::Remove,
            Some(value) => Expires::Set(value.as_str().map(String::from).unwrap_or_else(|| value.to_string())),
        };
        let prepare = Prepare {
            session_id: owner.as_ref().map(|o| o.id.clone()),
            directory: None,
            name: input.name.clone().unwrap_or_else(|| record.name.clone()),
            trigger,
            action,
            expires: expires.clone(),
            timeout: removable(input.timeout.as_ref()),
            timeout_text: input.timeout.as_ref().is_none_or(|t| t.is_string() || t == &Value::Bool(false)),
        };
        let prepared = self.prepare(&prepare, invocation, Some(&record)).await?;
        let change = lifecycle::Change { definition: prepared.definition, expires, state: input.state.clone() };
        // `prepare` may have waited on a permission ask while a run settled, so the edit applies to the automation as
        // it is now.
        self.transition(&record.id, |current| {
            if lifecycle::expires_first(Some(current), &change.definition.plan, change.definition.expires_at, &change.expires, prepared.now) {
                return Err(AutomationError::Invalid("The automation expires before it first runs".into()));
            }
            Ok(Some(lifecycle::edit(current, &change, prepared.now)))
        })?;
        // The new row is written before the old watch closes, so the loop reopens it on the new trigger. An open watch
        // on the same trigger only moves its expiry.
        if record.schedule.trigger() != change.definition.plan.trigger() {
            self.remove_watch(&record.id);
        }
        if input.expires.is_some()
            && let Some(deadline) = self.deadlines.lock().get(&record.id).cloned()
        {
            deadline.send_replace(change.definition.expires_at);
        }
        self.doorbell.open();
        Ok(self.info(&self.find(&record.id)?))
    }

    /// `list({sessionID, projectID, directory})`: oldest first, leaving out automations whose directory has
    /// automations off. A session filter needs that session and automations on where it lives; a directory filter
    /// must be absolute and needs them on there, and matches automations of the project that owns the directory or
    /// that ran in it.
    pub async fn list(&self, input: &ListInput) -> Result<Vec<Value>, AutomationError> {
        if let Some(id) = &input.session_id {
            let session = self.session(id)?;
            if !self.visible(&session.location.directory).await {
                return Err(AutomationError::Disabled);
            }
        }
        let directory = input.directory.as_deref();
        if let Some(directory) = directory {
            if !is_absolute(directory) {
                return Err(AutomationError::Invalid(format!("Directory must be an absolute path: {directory}")));
            }
            if !self.visible(directory).await {
                return Err(AutomationError::Disabled);
            }
        }
        // Reading ownership must not record a project for a folder that was only asked about.
        let owner = match directory {
            Some(directory) => Some(crate::project::resolve(std::path::Path::new(directory)).await.id),
            None => None,
        };
        // Snapshot `inflight` before reading SQLite and awaiting `visible`: `inflight` clears only after a run's
        // settle commits, preventing a torn snapshot.
        let active: HashSet<String> = self.inflight.lock().keys().cloned().collect();
        // A deleted folder may no longer resolve to its project, so also match automations that ran there.
        let matching: Vec<Row> = self
            .rows(input)
            .into_iter()
            .filter(|row| directory.is_none() || owner.as_deref() == Some(row.project_id.as_str()) || Some(row.directory.as_str()) == directory)
            .collect();
        let mut shown = HashSet::new();
        let mut seen = HashSet::new();
        for row in &matching {
            if seen.insert(row.directory.clone()) && self.visible(&row.directory).await {
                shown.insert(row.directory.clone());
            }
        }
        let rows = matching.into_iter().filter(|row| shown.contains(&row.directory)).collect();
        Ok(Self::readable(rows).iter().map(|record| lifecycle::encode(record).info_running(active.contains(&record.id))).collect())
    }

    pub fn rows(&self, input: &ListInput) -> Vec<Row> {
        self.db
            .with(|c| {
                let mut filters = Vec::new();
                let mut params = Vec::new();
                if let Some(s) = &input.session_id {
                    filters.push("session_id = ?");
                    params.push(s.clone());
                }
                if let Some(p) = &input.project_id {
                    filters.push("project_id = ?");
                    params.push(p.clone());
                }
                let filter = if filters.is_empty() { String::new() } else { format!("WHERE {}", filters.join(" AND ")) };
                let mut stmt = c.prepare(&format!("SELECT {COLUMNS} FROM automation {filter} ORDER BY time_created ASC, id ASC"))?;
                stmt.query_map(rusqlite::params_from_iter(params), Row::read)?.collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default()
    }

    /// `get(id)`: fails with `Disabled` where the automation's directory has automations off.
    pub async fn get(&self, id: &str) -> Result<Value, AutomationError> {
        self.get_in(id, None).await
    }

    /// `get(id, { projectID })`: an automation in another project is missing, whatever its directory's config.
    pub async fn get_in(&self, id: &str, project_id: Option<&str>) -> Result<Value, AutomationError> {
        let running = self.inflight.lock().contains_key(id);
        Ok(lifecycle::encode(&self.find_visible(id, project_id).await?).info_running(running))
    }

    pub async fn pause(&self, id: &str) -> Result<Value, AutomationError> {
        let record = self.find_visible(id, None).await?;
        if record.schedule.tag() != Tag::Active {
            return Ok(self.info(&record));
        }
        let now = self.clock.now();
        self.apply(id, |current| lifecycle::pause(current, now, None));
        if record.schedule.is_watch() {
            self.remove_watch(id);
        }
        Ok(self.info(&self.find(id)?))
    }

    pub async fn resume(&self, id: &str) -> Result<Value, AutomationError> {
        let record = self.find_visible(id, None).await?;
        if record.schedule.tag() != Tag::Paused {
            return Ok(self.info(&record));
        }
        let now = self.clock.now();
        self.apply(id, |current| lifecycle::resume(current, now));
        self.doorbell.open();
        Ok(self.info(&self.find(id)?))
    }

    /// `runNow(id)` (2.4.5): runs an active timer automation once now, leaving its schedule as it was. Event watches
    /// can't run now, and neither can an automation this process is already running. A run that fails is recorded on
    /// the automation; a missing folder pauses it.
    pub async fn run_now(&self, id: &str) -> Result<Value, AutomationError> {
        // `exclusive`
        {
            let mut manual = self.manual.lock();
            if manual.contains(id) || self.runs.lock().contains_key(id) {
                return Err(AutomationError::Invalid("The automation is already running".into()));
            }
            manual.insert(id.to_string());
        }
        struct Exclusive<'a>(&'a Automations, String);
        impl Drop for Exclusive<'_> {
            fn drop(&mut self) {
                self.0.manual.lock().remove(&self.1);
                // A scheduled slot skipped meanwhile is still due.
                self.0.doorbell.open();
            }
        }
        let _exclusive = Exclusive(self, id.to_string());
        let record = self.find_visible(id, None).await?;
        if record.schedule.tag() != Tag::Active {
            return Err(AutomationError::Invalid("Resume the automation before running it".into()));
        }
        // An event watch's action expects the event that triggered it.
        let Some(run) = lifecycle::claim(&record, Claim::Manual) else {
            return Err(AutomationError::Invalid("An event automation runs only when its event arrives".into()));
        };
        let now = self.clock.now();
        match self.run_action(&record, &run, now, None).await {
            Ok(()) => {}
            Err(AutomationError::DirectoryNotFound(directory)) => {
                self.pause_with(id, run.run_count, now, &format!("Directory no longer exists: {directory}")).await;
            }
            Err(error) => {
                let note = Note::outcome("failed").with_output(code::bounded_output(&error.message()));
                self.apply(id, |current| (current.schedule.tag() == Tag::Active).then(|| lifecycle::note(current, run.run_count, &note, now)).flatten());
            }
        }
        Ok(self.info(&self.find(id)?))
    }

    pub async fn remove(&self, id: &str) -> Result<(), AutomationError> {
        self.find_visible_row(id, None).await?;
        let _ = self.db.with(|c| c.execute("DELETE FROM automation WHERE id = ?", [id]));
        self.remove_watch(id);
        // Frees the slot of a run that never ends.
        self.remove_run(id).await;
        Ok(())
    }
}

/// What create and update validate (`PrepareInput`): create's input, where an update may also pass `false` to remove
/// an expiry or timeout.
struct Prepare {
    session_id: Option<String>,
    directory: Option<String>,
    name: String,
    trigger: Value,
    action: Value,
    expires: Expires,
    timeout: Expires,
    /// Whether the timeout given is a string (or `false` on an update): anything else is an invalid timeout.
    timeout_text: bool,
}

struct Prepared {
    project_id: String,
    directory: String,
    definition: Definition,
    now: i64,
}

fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into())
}

/// Node's `path.isAbsolute` for the platform.
pub fn is_absolute(input: &str) -> bool {
    std::path::Path::new(input).is_absolute() || (cfg!(windows) && (input.starts_with('/') || input.starts_with('\\')))
}

/// The location settings from its config entries: the top-level `automations` setting (see [`DEFAULT_ENABLED`]) and
/// `timezone`.
pub fn settings_of(entries: &[oc_config::Entry]) -> Settings {
    Settings {
        enabled: oc_config::fold::latest(entries, |i| i.automations.as_ref()).copied().unwrap_or(DEFAULT_ENABLED),
        timezone: oc_config::fold::latest(entries, |i| i.timezone.as_ref()).cloned(),
    }
}
