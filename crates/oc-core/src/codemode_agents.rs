//! `codemode_agents` (2.4.6, off in a release build): Code Mode's `agent()`, `agent.start()` and `llm()`
//! (`codemode/agents.ts`, `tool/plugin/codemode-agents.ts`, `tool/plugin/codemode-worker.ts`).
//!
//! - `agent(prompt, { schema, agent, model, label, retries })` runs a subagent in a child session marked
//!   `metadata.codemodeAgent` (`kind: "agent"`), waits for its final text or for a value it returned through
//!   `structured_output`, retries in the same child, and closes it when it ends. A script that ends first stops it.
//! - `agent.start({ agent, model, label })` starts a worker (`kind: "worker"`) whose `ask()` turns run one at a time in
//!   call order. Workers close when the script ends; a closed worker stays readable but refuses prompts.
//! - `llm(prompt, { schema, system, model, label, retries })` is one model call without tools or history, on the
//!   model's `low` variant unless one is named, asked again up to 3 times while its answer misses the schema.
//! - After a usage or rate limit no new call starts in that script.
//! - With `full_codemode` too, an `agent()` wait lets its child take its own background scripts' notices before it
//!   reads the reply (2.4.6).
//! - With `subagent_join` (2.6.4, #71470) an `agent()` wait and a worker's `ask()` join the work the child owns
//!   (unacknowledged background jobs other than persistent shells, pending prompts and active descendants in its
//!   subtree) before reading anything, with no round cap; the reply is the final text of every turn since the
//!   attempt's own task prompt (or since the ask); the task no longer tells the child to wait for its background work;
//!   and a worker's `stop()` stops everything the worker owns.
//!
//! ocd keeps no interpreter snapshots, so a script never resumes after a restart: an `agent()` child whose script
//! is gone is released and closed at boot, like a worker.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, LazyLock, Weak};

use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use oc_codemode::host::{Extension, GlobalsExtension, HostCall, HostFn, HostValue};
use oc_schema::types::{Metadata, ModelRef, PermissionRule, SessionInfo};
use oc_schema::Message;
use oc_tools::host::PermissionError;
use oc_tools::tool::{DefinitionContext, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult};

use crate::app::App;
use crate::codemode_schema::{self as schema, Output};
use crate::instructions::{Read, Source};

pub const PLUGIN_ID: &str = "opencode.tool.codemode-agents";
/// Key stored in a child session's metadata when started by `agent()` or `agent.start()`.
pub const METADATA_KEY: &str = "codemodeAgent";
/// The tool an `agent()` child with a schema returns its result through. Only those children see it.
pub const OUTPUT_TOOL: &str = "structured_output";
pub const INSTRUCTIONS_KEY: &str = "core/codemode-agents";
pub const SKILL_ID: &str = "codemode-agents";
pub const SKILL_DESCRIPTION: &str = "Read before writing a Code Mode script that calls agent(), agent.start() or llm(): the full API, schemas, and patterns for fanning work out, verifying it and combining the results.";
/// The "Code Mode agents" skill, as 2.4.5 ships it.
pub const SKILL_CONTENT: &str = include_str!("codemode_agents.md");

const DEFAULT_AGENT: &str = "general";
const LLM_ATTEMPTS: usize = 3;

pub const GUIDE: &str = "## agent(), agent.start() and llm() in Code Mode

Scripts you run with `execute` also have these globals:
- `await agent(prompt, { schema?, agent?, model?, label?, retries? })` starts a subagent (default `\"general\"`, use `\"explore\"` for read-only work) in its own child session, waits for it, returns its final text or a value checked against `schema` (a JSON Schema object), and stops anything it left running.
- `await agent.start({ agent?, model?, label? })` starts a reusable worker handle (`id`, `await ask(message, { schema?, retries? })`, `await jobs()`, `await stop()`, `await close()`). Handles close automatically when `execute` returns — put multi-turn `w.ask()` calls in the same `execute` script; closed workers stay readable in history, not promptable.
- `await llm(prompt, { schema?, system?, model?, label?, retries? })` makes one fast model call with no tools and no history (defaults to the model's low variant). Use it whenever the script already has the text to classify, extract, summarize or verify.

For speed, put scouting, per-item pipelining (`Promise.all(items.map(async (item) => { const a = await ...; const b = a.flagged ? await ... : null; return ... }))`), and writing final files in ONE `execute` call instead of bouncing intermediate results back to the main session between turns. Read small shared files once in the script and include them in prompts instead of having every worker re-read them. `model` is `\"providerID/modelID\"` or `\"providerID/modelID#variant\"` (for example a `#low` variant for mechanical stages); omit it to inherit. Look ids and variants up with `tools.opencode.models`. After any usage/rate limit, no more calls start.

Each `agent()` or `agent.start()` worker is a full subagent run. Start agents only when the user asks for parallel agents, multi-agent work or a workflow; otherwise describe what a script would do and ask. Load the `codemode-agents` skill only if you need advanced multi-stage patterns.";

pub const LLM_ONLY_GUIDE: &str = "## llm() in Code Mode

Scripts you run with `execute` also have this global:
- `await llm(prompt, { schema?, system?, model?, label?, retries? })` makes one fast model call with no tools and no history (defaults to the model's low variant; pass `model: \"providerID/modelID#variant\"` to pick another, see `tools.opencode.models`). Use it whenever the script already has the text to classify, extract, summarize or verify. After any usage/rate limit, no more calls start.";

pub const REMOVED: &str = "agent(), agent.start() and llm() are no longer available in Code Mode scripts.";

/// Put before the `llm()`-only guide when it replaces the full one.
pub const GUIDE_DROPPED: &str = "agent() and agent.start() are no longer available in Code Mode scripts; llm() still is.\n\n";

const REMINDER: &str = "You ended without calling structured_output. Call it now with your result, and do nothing else.";

/// Whether a location runs agent() and llm(): the flag, and the built-in plugin that implements them.
pub fn enabled(app: &App, entries: &[oc_config::schema::Entry], key: &str) -> bool {
    oc_config::flag::enabled(entries, "codemode_agents") && app.plugins.builtin_enabled(key, PLUGIN_ID)
}

/// The marker written on a child session created by `agent()` or `agent.start()`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionMarker {
    pub child_id: String,
    /// `"agent"` for an `agent()` child, `"worker"` for an `agent.start()` handle; absent on older markers, which
    /// behave as workers.
    pub kind: Option<String>,
    pub run_id: Option<String>,
    pub structured: bool,
    pub schema: Option<Value>,
    pub wrapped: Option<bool>,
    pub closed: Option<bool>,
}

/// `sessionMarker`: the marker of this session's own, ignoring one inherited from its parent.
pub fn session_marker(session_id: &str, metadata: Option<&Metadata>) -> Option<SessionMarker> {
    let entry = metadata?.get(METADATA_KEY)?.as_object()?;
    if entry.get("childID").and_then(Value::as_str) != Some(session_id) {
        return None;
    }
    let structured = entry.get("structured")?.as_bool()?;
    Some(SessionMarker {
        child_id: session_id.to_string(),
        kind: entry.get("kind").and_then(Value::as_str).filter(|k| *k == "agent" || *k == "worker").map(String::from),
        run_id: entry.get("runID").and_then(Value::as_str).map(String::from),
        structured,
        schema: entry.get("schema").filter(|s| s.is_object()).cloned(),
        wrapped: entry.get("wrapped").and_then(Value::as_bool),
        closed: entry.get("closed").and_then(Value::as_bool),
    })
}

/// True when this session was durably marked closed.
pub fn is_closed_worker(session_id: &str, metadata: Option<&Metadata>) -> bool {
    session_marker(session_id, metadata).is_some_and(|m| m.closed == Some(true))
}

/// Whether a session is an `agent.start()` worker (or an older child marker), from its persisted marker.
pub fn is_worker_session(session: &SessionInfo) -> bool {
    session.parent_id.is_some()
        && session_marker(&session.id, session.metadata.as_ref()).is_some_and(|m| m.kind.as_deref() != Some("agent"))
}

// Live worker handles in this process, and sessions being torn down.
static OPEN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static STOPPING: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Default::default);

pub fn open_worker(session_id: &str) {
    OPEN.lock().insert(session_id.to_string());
}

pub fn release_worker(session_id: &str) {
    OPEN.lock().remove(session_id);
}

pub fn is_open_worker(session_id: &str) -> bool {
    OPEN.lock().contains(session_id)
}

pub fn mark_stopping(session_id: &str) {
    *STOPPING.lock().entry(session_id.to_string()).or_default() += 1;
}

pub fn unmark_stopping(session_id: &str) {
    let mut stopping = STOPPING.lock();
    match stopping.get_mut(session_id) {
        Some(count) if *count > 1 => *count -= 1,
        _ => {
            stopping.remove(session_id);
        }
    }
}

pub fn is_stopping(session_id: &str) -> bool {
    STOPPING.lock().get(session_id).is_some_and(|c| *c > 0)
}

/// `Session.ClosedError`: a closed worker, or one being torn down, takes no new input.
pub fn closed(session: &SessionInfo) -> bool {
    is_closed_worker(&session.id, session.metadata.as_ref()) || is_stopping(&session.id)
}

/// Whether a session has a closed (or stopping) worker above it, or is one: its reports and notices go nowhere.
pub fn inactive_worker_ancestor(app: &App, session_id: &str) -> bool {
    let mut seen = HashSet::new();
    let mut current = Some(session_id.to_string());
    while let Some(id) = current.filter(|id| seen.insert(id.clone())) {
        if is_stopping(&id) {
            return true;
        }
        let Ok(Some(session)) = app.db.session_get(&id) else { return false };
        if is_closed_worker(&session.id, session.metadata.as_ref()) {
            return true;
        }
        current = session.parent_id;
    }
    false
}

/// The `core/codemode-agents` instructions: the guide while the session's Code Mode has these globals, the
/// `llm()` part alone when the agent may not start subagents.
pub fn instruction_source(enabled: bool, can_spawn_agents: bool) -> Source {
    let read = if !enabled {
        Read::Removed
    } else {
        Read::Value(Value::String(if can_spawn_agents { GUIDE } else { LLM_ONLY_GUIDE }.into()))
    };
    Source {
        key: INSTRUCTIONS_KEY.into(),
        read,
        initial: Box::new(|v| v.as_str().map(String::from)),
        // Dropping to the `llm()`-only guide says what went (2.4.6, #68998).
        changed: Box::new(|previous, current| {
            let current = current.as_str()?;
            if current == LLM_ONLY_GUIDE && previous.as_str().is_some_and(|p| p.starts_with("## agent()")) {
                return Some(format!("{GUIDE_DROPPED}{current}"));
            }
            Some(current.to_string())
        }),
        removed: Box::new(|_| Some(REMOVED.into())),
    }
}

/// The "Code Mode agents" skill the plugin adds.
pub fn skill() -> oc_config::sources::Skill {
    oc_config::sources::Skill {
        id: SKILL_ID.into(),
        name: "Code Mode agents".into(),
        description: Some(SKILL_DESCRIPTION.into()),
        autoinvoke: None,
        path: std::path::PathBuf::from("skill://codemode-agents/SKILL.md"),
        content: SKILL_CONTENT.into(),
        files: Vec::new(),
        origin: None,
    }
}

fn field<'a>(value: &'a HostValue, key: &str) -> Option<&'a HostValue> {
    value.field(key)
}

/// `display`: the execute call's progress row for `agent`, `agent.start` and `llm`.
pub fn display(name: &str, args: &[HostValue]) -> Map<String, Value> {
    let mut out = Map::new();
    let string = |v: Option<&HostValue>| v.and_then(HostValue::as_str).map(String::from);
    if name == "agent.start" {
        let options = args.first().filter(|v| matches!(v, HostValue::Object(_)));
        for key in ["label", "agent", "model"] {
            if let Some(v) = string(options.and_then(|o| field(o, key))) {
                out.insert(key.into(), v.into());
            }
        }
        return out;
    }
    let prompt = args.first().and_then(HostValue::as_str).unwrap_or("");
    let prompt = if prompt.encode_utf16().count() > 200 {
        let units: Vec<u16> = prompt.encode_utf16().take(199).collect();
        format!("{}…", String::from_utf16_lossy(&units))
    } else {
        prompt.to_string()
    };
    out.insert("prompt".into(), prompt.into());
    let options = args.get(1).filter(|v| matches!(v, HostValue::Object(_)));
    if let Some(v) = string(options.and_then(|o| field(o, "label"))) {
        out.insert("label".into(), v.into());
    }
    if name == "agent"
        && let Some(v) = string(options.and_then(|o| field(o, "agent")))
    {
        out.insert("agent".into(), v.into());
    }
    if let Some(v) = string(options.and_then(|o| field(o, "model"))) {
        out.insert("model".into(), v.into());
    }
    if options.and_then(|o| field(o, "schema")).is_some_and(|s| !matches!(s, HostValue::Undefined)) {
        out.insert("schema".into(), true.into());
    }
    out
}

/// A failed agent() or llm() call. `limit` marks a usage, quota or rate limit, which stops the run starting more.
#[derive(Debug, Clone, PartialEq)]
pub struct CallError {
    pub message: String,
    pub limit: bool,
}

fn fail(message: impl Into<String>) -> CallError {
    CallError { message: message.into(), limit: false }
}

/// `/rate-limit|quota|-limit$/` on a session error's type.
pub fn is_limit(kind: &str) -> bool {
    kind.contains("rate-limit") || kind.contains("quota") || kind.ends_with("-limit")
}

fn title(prompt: &str) -> String {
    let line = prompt.trim().split('\n').next().unwrap_or("");
    if line.encode_utf16().count() > 60 {
        let units: Vec<u16> = line.encode_utf16().take(59).collect();
        format!("{}…", String::from_utf16_lossy(&units))
    } else {
        line.to_string()
    }
}

fn follow_up_structured(message: &str) -> String {
    format!(
        "{message}\n\nWhen you are done, call the `{OUTPUT_TOOL}` tool once with your result. Its input schema is the shape the script needs; your turn ends as soon as it is accepted. Do not put the result in a text reply."
    )
}

/// The task an `agent()` child or a worker's first turn gets. With `subagent_join` (2.6.4, #71470) the script itself
/// waits for the child's owned work, so the line telling the child to wait for its background work goes.
pub fn frame(prompt: &str, structured: bool, subagent_join: bool) -> String {
    let last = if structured {
        format!("- When you are done, call the `{OUTPUT_TOOL}` tool once with your result. Its input schema is the shape the script needs; your turn ends as soon as it is accepted. Do not put the result in a text reply.")
    } else {
        "- End with the result itself as your final message: no greetings, confirmations or summary of what you did. If asked for JSON, reply with only the JSON, with no code fence.".to_string()
    };
    let mut lines = vec![
        "You are a subagent started by a Code Mode script. The script reads your response as data as soon as you stop; no person reads it.",
        "- Do the task below, and only that task.",
    ];
    if !subagent_join {
        lines.push("- If a background script or shell command is running and your answer depends on it, wait for it before finishing instead of ending your turn early. Anything still running when the worker closes is stopped.");
    }
    lines.extend([last.as_str(), "", "Task:", prompt]);
    lines.join("\n")
}

// ------------------------------------------------------------------------------------------------------------------
// The structured_output tool.

/// `structured_output`: how an `agent()` child or a worker's turn with a schema returns its result. Each child sees
/// its own schema as the tool's input; the result is checked against it here.
pub struct StructuredOutputTool {
    app: Weak<App>,
    schema: Option<Value>,
}

impl StructuredOutputTool {
    pub fn shared(app: &Arc<App>) -> Arc<dyn Tool> {
        Arc::new(StructuredOutputTool { app: Arc::downgrade(app), schema: None })
    }

    /// The tool as `session_id` sees it: its own schema, or `None` when it isn't a session started with one.
    pub fn for_session(app: &Arc<App>, session: &SessionInfo) -> Option<Arc<dyn Tool>> {
        let (schema, _) = expected(session)?;
        Some(Arc::new(StructuredOutputTool { app: Arc::downgrade(app), schema: Some(schema) }))
    }
}

/// The `context`, `compaction` and `generate` hooks: a child that must answer with a schema sees `structured_output`
/// with that schema as its input; every other session doesn't see it.
pub fn shape(app: &Arc<App>, snapshot: &mut oc_tools::registry::Snapshot, session: &SessionInfo) {
    let Some(index) = snapshot.direct.iter().position(|(name, _)| name == OUTPUT_TOOL) else { return };
    match StructuredOutputTool::for_session(app, session) {
        Some(tool) => snapshot.direct[index].1 = tool,
        None => {
            snapshot.direct.remove(index);
        }
    }
}

/// The schema a session's turn must answer with: a structured, open marker with a schema.
fn expected(session: &SessionInfo) -> Option<(Value, bool)> {
    let marker = session_marker(&session.id, session.metadata.as_ref())?;
    if !marker.structured || marker.closed == Some(true) {
        return None;
    }
    Some((marker.schema?, marker.wrapped == Some(true)))
}

#[async_trait::async_trait]
impl Tool for StructuredOutputTool {
    fn name(&self) -> &str {
        OUTPUT_TOOL
    }

    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new(
            OUTPUT_TOOL,
            "Return your final result to the script that started you. Call it once when your work is done; your turn ends immediately once the result is accepted.",
            self.schema.clone().unwrap_or_else(|| json!({ "type": "object" })),
        )
    }

    /// Registered with `{ type: "object" }` as its input: the child's own schema is what it is shown, and the
    /// result is checked against that when it runs.
    fn validate(&self, input: &Value) -> Vec<oc_tools::validate::Issue> {
        oc_tools::validate::validate(&json!({ "type": "object" }), input, oc_tools::validate::Flavor::Effect)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        // A script can call the direct tools its request offers (2.6.4, #69434), but not this one, nor can a tool the
        // script called reach it through `tool.call` (whose calls stay Code Mode calls).
        if ctx.codemode {
            return Err(ToolError::new(format!("{OUTPUT_TOOL} must be called directly, not inside execute.")));
        }
        let session = self.app.upgrade().and_then(|app| app.sessions.get(&ctx.session_id).ok());
        let Some((stored, wrapped)) = session.as_ref().and_then(expected) else {
            return Err(ToolError::new(format!("{OUTPUT_TOOL} only works in an agent started by a Code Mode script with a schema.")));
        };
        let compiled = schema::compile(stored, wrapped).map_err(|e| ToolError::new(format!("Invalid stored output schema: {e}")))?;
        if let Err(lines) = schema::check(&compiled, &input) {
            return Err(ToolError::new(format!(
                "The result does not match the required schema:\n{lines}\n\nCall {OUTPUT_TOOL} again with a corrected result."
            )));
        }
        Ok(ToolResult::text("Result recorded and returned to the script."))
    }
}

// ------------------------------------------------------------------------------------------------------------------
// Sessions.

fn messages(app: &App, session_id: &str) -> Vec<Message> {
    app.db.session_messages(session_id).unwrap_or_default().into_iter().map(|(_, m)| m).collect()
}

fn last_assistant(app: &App, session_id: &str) -> Option<oc_schema::message::Assistant> {
    messages(app, session_id).into_iter().rev().find_map(|m| match m {
        Message::Assistant(a) => Some(*a),
        _ => None,
    })
}

fn last_user_text(app: &App, session_id: &str) -> Option<String> {
    messages(app, session_id).into_iter().rev().find_map(|m| match m {
        Message::User { text, .. } => Some(text),
        _ => None,
    })
}

fn user_texts(app: &App, session_id: &str) -> Vec<String> {
    messages(app, session_id)
        .into_iter()
        .filter_map(|m| match m {
            Message::User { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

/// The value the child recorded through `structured_output` in an assistant message after `after_id`, newest first.
fn recorded_output(app: &App, session_id: &str, output: &Output, after_id: Option<&str>) -> Option<Value> {
    for message in messages(app, session_id).into_iter().rev() {
        let Message::Assistant(a) = message else { continue };
        if after_id == Some(a.id.as_str()) {
            break;
        }
        for part in a.content.iter().rev() {
            let oc_schema::message::AssistantContent::Tool { name, state, .. } = part else { continue };
            let oc_schema::message::ToolState::Completed { input, .. } = state else { continue };
            if name != OUTPUT_TOOL {
                continue;
            }
            if let Ok(value) = schema::check(output, &serde_json::to_value(input).unwrap_or(Value::Null)) {
                return Some(value);
            }
        }
    }
    None
}

fn assistant_text(a: &oc_schema::message::Assistant) -> String {
    crate::job::subagent_text(Some(&Message::Assistant(Box::new(a.clone()))))
}

fn assistant_error(session_id: &str, a: &oc_schema::message::Assistant) -> Option<CallError> {
    let error = a.error.as_ref()?;
    Some(CallError { message: format!("{} (session {session_id})", error.message), limit: is_limit(&error.kind) })
}

async fn admit(app: &Arc<App>, session_id: &str, text: &str, wake: bool) -> Result<(), CallError> {
    let session = app.sessions.get(session_id).map_err(|e| fail(e.to_string()))?;
    if closed(&session) {
        return Err(fail(format!("Session is closed and read-only: {session_id}")));
    }
    app.sessions
        .prompt(session_id, crate::session::PromptInput { text: text.into(), ..Default::default() })
        .await
        .map_err(|e| fail(e.to_string()))?;
    if wake {
        app.coordinator().wake(session_id, crate::inbox::Scope::Input);
    }
    Ok(())
}

/// `sessions.resume`: runs the session until it is idle (joining a run in progress). A closed session is skipped.
async fn resume(app: &Arc<App>, session_id: &str) -> Result<(), CallError> {
    if app.sessions.get(session_id).is_ok_and(|s| closed(&s)) {
        return Ok(());
    }
    match app.coordinator().run(session_id).await {
        crate::coordinator::Exit::Failure(error) => Err(fail(error.to_string())),
        _ => Ok(()),
    }
}

/// `resume` inside `agent.wait` (2.6.4, #71173): resuming joins the child's active run. When something else
/// interrupts the child (`opencode.session.interrupt`, the user), that run ends interrupted, which fails only this call
/// rather than the whole Code Mode run and every sibling `agent()` with it.
async fn resume_child(app: &Arc<App>, session_id: &str) -> Result<(), CallError> {
    if app.sessions.get(session_id).is_ok_and(|s| closed(&s)) {
        return Ok(());
    }
    match app.coordinator().run(session_id).await {
        crate::coordinator::Exit::Failure(error) => Err(fail(error.to_string())),
        crate::coordinator::Exit::Interrupted => Err(fail(format!("The agent was interrupted (session {session_id})"))),
        crate::coordinator::Exit::Success => Ok(()),
    }
}

/// Whether a turn's error says it was stopped on purpose (an `aborted` turn): retrying it would start the child
/// again right after it was told to stop (2.6.4, #71173).
fn aborted(a: &oc_schema::message::Assistant) -> bool {
    a.error.as_ref().is_some_and(|error| error.kind == "aborted")
}

/// Rounds an `agent()` wait allows its child to take its own script notices before giving up (`BACKGROUND_ROUNDS`).
const BACKGROUND_ROUNDS: usize = 100;

/// `awaitScripts` (2.4.6, #68385, #68401): a child can end its turn while its own Code Mode script still runs in the
/// background. The script's notice is a later turn that wakes the child, so wait for it and resume the child again
/// before reading its reply; closing the child first would cancel the script and report the interim text. A settled
/// script is no longer in the job table while its delivery admits the notice, so this waits on the delivery.
async fn await_scripts(app: &Arc<App>, child: &str) -> Option<CallError> {
    let mut turn = 0;
    while turn < BACKGROUND_ROUNDS {
        if crate::codemode_job::wait_background(child).await {
            continue;
        }
        // A wake may already have started the child's next turn, which promotes the notice and leaves none in the
        // inbox while it still runs. Wait for that turn before reading the reply.
        if app.coordinator().is_active(child) {
            app.coordinator().await_idle(child).await;
            continue;
        }
        let notice = crate::inbox::list(&app.bus, child).unwrap_or_default().iter().any(|item| {
            item.kind == "synthetic" && item.payload.pointer("/metadata/source").and_then(Value::as_str) == Some("codemode")
        });
        if !notice {
            return None;
        }
        turn += 1;
        if let Err(error) = resume_child(app, child).await {
            return Some(error);
        }
    }
    None
}

// ------------------------------------------------------------------------------------------------------------------
// `subagent_join` (2.6.4, #71470): an `agent()` child or a worker's ask waits for the work it owns.

/// Where an attempt's or an ask's turns start: the sequence of its task prompt (or of the child's history before the
/// ask) and the assistant message before it.
#[derive(Debug, Clone, Default)]
struct Cursor {
    after_id: Option<String>,
    after_seq: Option<i64>,
}

/// `lastAssistantAfter`: the child's newest assistant message, unless it is `after_id` itself.
fn last_assistant_after(app: &App, session_id: &str, after_id: Option<&str>) -> Option<oc_schema::message::Assistant> {
    let last = last_assistant(app, session_id)?;
    if after_id == Some(last.id.as_str()) {
        return None;
    }
    Some(last)
}

/// `Bus.latestSequence`: the newest event sequence of a session.
fn latest_sequence(app: &App, session_id: &str) -> Option<i64> {
    app.db.session_seq(session_id).ok().filter(|seq| *seq >= 0)
}

/// `joinedText`: the final text of every turn after the cursor, joined (`SubagentCompletion.texts`): read by
/// sequence when the cursor has one, otherwise from the messages after its assistant message.
fn joined_text(app: &App, session_id: &str, cursor: Option<&Cursor>) -> Value {
    if cursor.is_none_or(|c| c.after_seq.is_some()) {
        let after_seq = cursor.and_then(|c| c.after_seq);
        let finals = app
            .db
            .with(|c| crate::subagent_report::turn_final_assistants_after(c, session_id, after_seq).map_err(|e| rusqlite::Error::InvalidParameterName(e.to_string())))
            .unwrap_or_default();
        return Value::String(crate::job::subagent_texts(&finals));
    }
    let after_id = cursor.and_then(|c| c.after_id.as_deref());
    let all = messages(app, session_id);
    let start = match after_id {
        None => 0,
        Some(id) => match all.iter().position(|m| m.id() == id) {
            Some(index) => index + 1,
            None => return Value::String(crate::job::NO_TEXT.into()),
        },
    };
    let complete = |m: &Option<Message>| matches!(m, Some(Message::Assistant(a)) if a.time.completed.is_some() && a.error.is_none());
    let mut finals = Vec::new();
    let mut last: Option<Message> = None;
    for message in all.into_iter().skip(start) {
        match message {
            Message::Assistant(_) => last = Some(message),
            Message::Idle { .. } => {
                if complete(&last) {
                    finals.extend(last.take());
                }
                last = None;
            }
            _ => {}
        }
    }
    if complete(&last) {
        finals.extend(last);
    }
    Value::String(crate::job::subagent_texts(&finals))
}

/// Joins the session's execution in progress, if any, without starting one: an interrupted run fails only this
/// call (`resumeSession` on an active session).
async fn join_run(app: &Arc<App>, session_id: &str) -> Result<(), CallError> {
    match app.coordinator().join(session_id).await {
        Some(crate::coordinator::Exit::Failure(error)) => Err(fail(error.to_string())),
        Some(crate::coordinator::Exit::Interrupted) => Err(fail(format!("The agent was interrupted (session {session_id})"))),
        _ => Ok(()),
    }
}

/// `awaitQuiescence`: holds an `agent()` child or a worker until every non-persistent job, pending prompt and active
/// descendant in its subtree has settled (`SessionBackground.blocking`), waiting on each job's acknowledgement rather
/// than polling, with no round cap: a forgotten owned loop waits until it is cancelled. Persistent shells never block.
/// A failed turn after the cursor ends the wait (the caller reads it).
async fn await_quiescence(app: &Arc<App>, session_id: &str, cursor: Option<&Cursor>) -> Result<(), CallError> {
    use crate::subagent_report::BlockingItem;
    let coordinator = app.coordinator();
    let mut skipped: HashSet<String> = HashSet::new();
    loop {
        if let Some(cursor) = cursor
            && last_assistant_after(app, session_id, cursor.after_id.as_deref()).is_some_and(|a| a.error.is_some())
        {
            return Ok(());
        }
        if coordinator.is_active(session_id) && !is_stopping(session_id) {
            join_run(app, session_id).await?;
            continue;
        }
        let items = crate::subagent_report::blocking(app, session_id);
        if items.is_empty() {
            return Ok(());
        }
        let jobs: Vec<&str> = items.iter().filter_map(|item| if let BlockingItem::Job { id, .. } = item { Some(id.as_str()) } else { None }).collect();
        if !jobs.is_empty() {
            let mut waits: Vec<BoxFuture<'_, Result<(), CallError>>> = Vec::new();
            let mut pending = false;
            for id in jobs {
                let Some(acknowledged) = app.jobs.acknowledged(id) else { continue };
                pending |= !acknowledged.is_cancelled();
                waits.push(Box::pin(async move {
                    acknowledged.cancelled_owned().await;
                    Ok(())
                }));
            }
            if coordinator.is_active(session_id) && !is_stopping(session_id) {
                pending = true;
                waits.push(Box::pin(join_run(app, session_id)));
            }
            if !waits.is_empty() {
                let (first, _, _) = futures::future::select_all(waits).await;
                first?;
            }
            // A job whose notice is acknowledged but not yet off the list (a cancel settling) is not spun on.
            if !pending {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            continue;
        }
        let mut inbox: Vec<String> = Vec::new();
        for item in &items {
            if let BlockingItem::Inbox { session_id: id, .. } = item
                && !inbox.contains(id)
            {
                inbox.push(id.clone());
            }
        }
        let mut actionable = 0;
        for id in inbox {
            if is_stopping(&id) {
                continue;
            }
            if id != session_id {
                if skipped.contains(&id) {
                    continue;
                }
                let Ok(info) = app.sessions.get(&id) else { continue };
                if is_closed_worker(&info.id, info.metadata.as_ref()) || is_open_worker(&info.id) || info.revert.is_some() {
                    continue;
                }
                if coordinator.is_active(&id) {
                    actionable += 1;
                    coordinator.await_idle(&id).await;
                    continue;
                }
                if !matches!(coordinator.run(&id).await, crate::coordinator::Exit::Success) {
                    skipped.insert(id);
                    continue;
                }
                actionable += 1;
                continue;
            }
            actionable += 1;
            if coordinator.is_active(session_id) {
                join_run(app, session_id).await?;
                continue;
            }
            let pending = crate::inbox::list(&app.bus, session_id).unwrap_or_default();
            if !pending.iter().any(|item| item.kind == "user" || item.kind == "synthetic") {
                continue;
            }
            resume_child(app, session_id).await?;
        }
        if actionable > 0 {
            continue;
        }
        let active: Vec<String> =
            items.iter().filter_map(|item| if let BlockingItem::Active { session_id } = item { Some(session_id.clone()) } else { None }).collect();
        if !active.is_empty() {
            futures::future::join_all(active.iter().map(|id| coordinator.await_idle(id))).await;
            continue;
        }
        return Ok(());
    }
}

/// `closeAgent`: marks the child durably closed and stops everything it owns.
pub async fn close_agent(app: &Arc<App>, child_id: &str) {
    release_worker(child_id);
    if let Ok(current) = app.sessions.get(child_id)
        && !is_closed_worker(&current.id, current.metadata.as_ref())
    {
        let mut metadata = current.metadata.clone().unwrap_or_default();
        metadata.insert(METADATA_KEY.into(), json!({ "childID": child_id, "structured": false, "closed": true }));
        let _ = app.sessions.set_metadata(child_id, metadata);
    }
    stop_tree(app, child_id).await;
    // A closed child's REPL is forgotten too (2.4.6, #68385/#68401).
    crate::codemode_repl::global().forget(child_id);
}

fn children(app: &App, session: &str) -> Vec<String> {
    app.db
        .with(|c| {
            let mut s = c.prepare("SELECT id FROM session_v2 WHERE parent_id = ? ORDER BY id")?;
            s.query_map([session], |r| r.get(0))?.collect()
        })
        .unwrap_or_default()
}

pub(crate) async fn cancel_pending_inbox(app: &App, session: &str) {
    for item in crate::inbox::list(&app.bus, session).unwrap_or_default() {
        let _ = app.cancel_inbox(session, &item.id).await;
    }
}

/// `SessionStopTree.stopTree`: stops and joins everything a session owns: queued inbox items, background jobs
/// (quietly, so nothing reports), its execution, and its descendants, until nothing is left running. Children are
/// marked stopping first so no late settlement reports to a parent.
pub fn stop_tree<'a>(app: &'a App, session: &'a str) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        mark_stopping(session);
        struct Unmark(Vec<String>);
        impl Drop for Unmark {
            fn drop(&mut self) {
                for id in &self.0 {
                    unmark_stopping(id);
                }
            }
        }
        let _unmark = Unmark(vec![session.to_string()]);
        let mut stopped: HashSet<String> = HashSet::new();
        loop {
            cancel_pending_inbox(app, session).await;
            let known = children(app, session);
            for child in &known {
                mark_stopping(child);
            }
            {
                let _children = Unmark(known);
                app.jobs.cancel_session_quiet(session);
                app.stop_execution(session, crate::coordinator::Reason::User).await;
                if let Some(coordinator) = app.coordinator.get() {
                    coordinator.await_idle(session).await;
                }
                app.jobs.cancel_session_quiet(session);
                for child in children(app, session) {
                    stopped.insert(child.clone());
                    stop_tree(app, &child).await;
                }
            }
            let inbox = crate::inbox::list(&app.bus, session).unwrap_or_default();
            let active = app.coordinator.get().is_some_and(|c| c.is_active(session));
            let new_child = children(app, session).iter().any(|child| !stopped.contains(child));
            if inbox.is_empty() && !active && !new_child {
                return;
            }
        }
    })
}

// ------------------------------------------------------------------------------------------------------------------
// One execute call's agents.

/// What an execute call's `agent`, `agent.start` and `llm` act through.
#[derive(Clone)]
pub struct Setup {
    pub app: Arc<App>,
    pub engine: Weak<crate::runner::Engine>,
    /// `full_codemode` at the location: only then does a script outlive its session's turn as a background job, so an
    /// `agent()` wait also waits for its child's own scripts.
    pub full_codemode: bool,
}

/// A run's limit state: once a call hits a usage or rate limit, no more start (`RunState`).
#[derive(Default)]
struct Limits {
    stopped: Mutex<Option<String>>,
}

impl Limits {
    fn stopped(&self) -> Option<String> {
        self.stopped.lock().clone()
    }

    fn record(&self, error: &CallError) {
        if error.limit {
            self.stopped.lock().get_or_insert_with(|| error.message.clone());
        }
    }

    fn not_started(&self, kind: &str) -> Option<String> {
        self.stopped().map(|s| format!("{kind}() was not started: an earlier call hit a limit ({s})."))
    }

    /// `gateCall`: runs the call unless the run already hit a limit, and retries failures that are not limits.
    async fn gate<F, Fut, T>(&self, kind: &str, retries: u32, mut call: F) -> Result<T, CallError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, CallError>>,
    {
        if let Some(message) = self.not_started(kind) {
            return Err(CallError { message, limit: true });
        }
        let mut attempt = 0;
        loop {
            let result = match self.stopped() {
                None => call().await,
                Some(s) => Err(CallError { message: format!("an earlier call hit a limit ({s})"), limit: true }),
            };
            match result {
                Ok(v) => return Ok(v),
                Err(e) if !e.limit && attempt < retries => attempt += 1,
                Err(e) => {
                    self.record(&e);
                    return Err(e);
                }
            }
        }
    }
}

/// The agents of one execute call: their limit state, the workers to close and the `agent()` children to stop when
/// the script ends.
pub struct Run {
    setup: Setup,
    ctx: ToolContext,
    run_id: Option<String>,
    decline: Arc<dyn Fn(ToolError) + Send + Sync>,
    limits: Arc<Limits>,
    workers: Mutex<Vec<Arc<Worker>>>,
    /// `agent()` children whose wait has not finished.
    children: Mutex<Vec<String>>,
}

impl Run {
    pub fn new(setup: Setup, ctx: ToolContext, run_id: Option<String>, decline: Arc<dyn Fn(ToolError) + Send + Sync>) -> Arc<Run> {
        Arc::new(Run {
            setup,
            ctx,
            run_id,
            decline,
            limits: Arc::default(),
            workers: Mutex::new(Vec::new()),
            children: Mutex::new(Vec::new()),
        })
    }

    /// The script ended: its workers close and the `agent()` children it still waited on are stopped, with
    /// everything they own.
    pub async fn finish(&self) {
        let workers = std::mem::take(&mut *self.workers.lock());
        for worker in workers {
            worker.close().await;
        }
        let children = std::mem::take(&mut *self.children.lock());
        for child in children {
            close_agent(&self.setup.app, &child).await;
        }
    }

    /// The `agents` extension: the `agent` (with `agent.start`) and `llm` globals.
    pub fn extension(self: &Arc<Self>) -> Arc<dyn Extension> {
        let run = self.clone();
        let start_run = self.clone();
        let llm_run = self.clone();
        let start = HostFn::new("start", 1, move |args| {
            let run = start_run.clone();
            HostCall::Pending(Box::pin(async move { run.start_call(args).await }))
        })
        .asynchronous()
        .into_value();
        let agent = HostFn::new("agent", 0, move |args| {
            let run = run.clone();
            HostCall::Pending(Box::pin(async move { run.agent_call(args).await }))
        })
        .asynchronous()
        .properties(vec![("start".into(), start)])
        .into_value();
        let llm = HostFn::new("llm", 1, move |args| {
            let run = llm_run.clone();
            HostCall::Pending(Box::pin(async move { run.llm_call(args).await }))
        })
        .asynchronous()
        .into_value();
        Arc::new(GlobalsExtension { name: "agents".into(), globals: vec![("agent".into(), agent), ("llm".into(), llm)], modules: Vec::new() })
    }

    fn engine(&self) -> Option<Arc<crate::runner::Engine>> {
        self.setup.engine.upgrade()
    }

    async fn agent_call(&self, args: Vec<HostValue>) -> Result<HostValue, HostValue> {
        let input = parse_agent(&args).map_err(type_error)?;
        if let Some(message) = self.limits.not_started("agent") {
            return Err(error(message));
        }
        started().await;
        let child = match self.start_agent(&input).await {
            Ok(child) => child,
            Err(e) => {
                self.limits.record(&e);
                return Err(error(e.message));
            }
        };
        let result = self.wait_agent(&child, &input).await;
        self.children.lock().retain(|c| *c != child);
        close_agent(&self.setup.app, &child).await;
        match result {
            Ok(value) => Ok(to_host(&value)),
            Err(e) => {
                self.limits.record(&e);
                Err(error(e.message))
            }
        }
    }

    async fn start_call(&self, args: Vec<HostValue>) -> Result<HostValue, HostValue> {
        let options = parse_options("agent.start", &START_OPTIONS, args.first()).map_err(type_error)?;
        if let Some(message) = self.limits.not_started("agent") {
            return Err(error(message));
        }
        let worker = match self.start_worker(
            options.get("agent").and_then(Value::as_str),
            options.get("model").and_then(Value::as_str),
            options.get("label").and_then(Value::as_str),
        )
        .await
        {
            Ok(worker) => worker,
            Err(e) => {
                self.limits.record(&e);
                return Err(error(e.message));
            }
        };
        Ok(handle(worker, self.limits.clone()))
    }

    async fn llm_call(&self, args: Vec<HostValue>) -> Result<HostValue, HostValue> {
        let (prompt, options) = parse_input("llm", &LLM_OPTIONS, args.first(), args.get(1)).map_err(type_error)?;
        let output = parse_output("llm", options.get("schema")).map_err(type_error)?;
        let retries = options.get("retries").and_then(Value::as_u64).unwrap_or(0) as u32;
        let model = options.get("model").and_then(Value::as_str).map(String::from);
        let system = options.get("system").and_then(Value::as_str).map(String::from);
        let result = self
            .limits
            .gate("llm", retries, || self.llm(&prompt, model.as_deref(), system.as_deref(), output.as_ref()))
            .await;
        match result {
            Ok(value) => Ok(to_host(&value)),
            Err(e) => Err(error(e.message)),
        }
    }

    /// `prepareChild`: the depth limit, the agent, the `subagent` permission and the model.
    async fn prepare_child(&self, agent: Option<&str>, model: Option<&str>) -> Result<(SessionInfo, oc_tools::host::AgentSummary, Option<ModelRef>), CallError> {
        let app = &self.setup.app;
        let parent = app.sessions.get(&self.ctx.session_id).map_err(|e| fail(e.to_string()))?;
        let mut depth = 0u64;
        let mut current = parent.clone();
        while let Some(parent_id) = current.parent_id.clone() {
            depth += 1;
            current = app.sessions.get(&parent_id).map_err(|e| fail(e.to_string()))?;
        }
        let limit = self.ctx.config.subagent_depth.unwrap_or(2);
        if depth >= limit {
            return Err(fail(format!(
                "agent() cannot start agents this deep (limit {limit}). Increase \"experimental.subagent_depth\" to allow nested agents."
            )));
        }
        let name = agent.unwrap_or(DEFAULT_AGENT);
        let info = self
            .ctx
            .host
            .agent_resolve(name)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| fail(format!("Unknown agent: {name}")))?;
        if info.mode == "primary" {
            return Err(fail(format!("Agent {} cannot run as a subagent", info.id)));
        }
        let request = self.ctx.permission("subagent", vec![info.id.clone()], Some(vec![info.id.clone()]), None);
        match self.ctx.host.ask_permission(request).await {
            Ok(()) => {}
            Err(PermissionError::Corrected { feedback }) => return Err(fail(feedback)),
            Err(PermissionError::Blocked { message }) | Err(PermissionError::Other { message }) => return Err(fail(message)),
            Err(defect) => {
                let error = defect.into_tool_error("");
                let message = error.model_message();
                (self.decline)(error);
                return Err(fail(message));
            }
        }
        let model = match model {
            None => info.model.clone().or_else(|| parent.model.clone()),
            Some(reference) => Some(
                oc_tools::tools::subagent::SubagentTool
                    .resolve_model(&self.ctx, reference)
                    .await
                    .map_err(|e| fail(e.model_message()))?,
            ),
        };
        Ok((parent, info, model))
    }

    fn child_permissions(parent: &SessionInfo, structured: bool) -> Vec<PermissionRule> {
        let mut permissions = parent.permissions.clone().unwrap_or_default();
        if structured {
            permissions.push(PermissionRule {
                action: OUTPUT_TOOL.into(),
                resource: "*".into(),
                effect: oc_schema::types::Effect::Allow,
            });
        }
        permissions
    }

    /// `agent.start` of a durable `agent()` call: creates the child and wakes it.
    async fn start_agent(&self, input: &AgentInput) -> Result<String, CallError> {
        let app = &self.setup.app;
        let (parent, info, model) = self.prepare_child(input.agent.as_deref(), input.model.as_deref()).await?;
        let id = oc_schema::id::session();
        let mut marker = Map::new();
        marker.insert("childID".into(), id.clone().into());
        marker.insert("structured".into(), input.output.is_some().into());
        marker.insert("kind".into(), "agent".into());
        if let Some(run_id) = &self.run_id {
            marker.insert("runID".into(), run_id.clone().into());
        }
        if let Some(output) = &input.output {
            marker.insert("schema".into(), output.json.clone());
            marker.insert("wrapped".into(), output.wrapped.into());
        }
        let mut metadata = parent.metadata.clone().unwrap_or_default();
        metadata.insert(METADATA_KEY.into(), Value::Object(marker));
        // Stopped with the script from here on, even if the script ends before this call returns.
        self.children.lock().push(id.clone());
        app.sessions
            .create(crate::session::CreateInput {
                id: Some(id.clone()),
                parent_id: Some(parent.id.clone()),
                title: Some(input.label.clone().unwrap_or_else(|| title(&input.prompt))),
                agent: Some(info.id.clone()),
                model,
                metadata: Some(metadata),
                permissions: Some(Self::child_permissions(&parent, input.output.is_some())),
                ..Default::default()
            })
            .await
            .map_err(|e| fail(e.to_string()))?;
        admit(app, &id, &frame(&input.prompt, input.output.is_some(), self.join()), true).await?;
        Ok(id)
    }

    /// `subagent_join` at the script's location.
    fn join(&self) -> bool {
        self.ctx.config.subagent_join
    }

    /// `agent.wait`: reads the child's result from its history, retrying the task in the same child while retries
    /// remain. Every attempt sends exactly one task prompt, so their count is the attempt budget for errors and schema
    /// misses alike.
    async fn wait_agent(&self, child: &str, input: &AgentInput) -> Result<Value, CallError> {
        if self.join() {
            return self.wait_agent_joined(child, input).await;
        }
        let app = &self.setup.app;
        let task = frame(&input.prompt, input.output.is_some(), false);
        let retries = input.retries as usize;
        let task_prompts = || user_texts(app, child).iter().filter(|t| **t == task).count();
        loop {
            let resumed = resume_child(app, child).await;
            let background = if self.setup.full_codemode { await_scripts(app, child).await } else { None };
            let last = last_assistant(app, child);
            // An aborted turn rejects this call rather than retrying (`failedTurn`, 2.6.4 #71173).
            let retry = |error: CallError, aborted: bool| -> Result<(), CallError> {
                if aborted || error.limit || task_prompts() > retries { Err(error) } else { Ok(()) }
            };
            if let Some(error) = last.as_ref().and_then(|l| assistant_error(child, l)) {
                retry(error, last.as_ref().is_some_and(aborted))?;
                admit(app, child, &task, true).await?;
                continue;
            }
            resumed?;
            if let Some(error) = background {
                return Err(error);
            }
            let Some(output) = &input.output else {
                return Ok(Value::String(last.as_ref().map(assistant_text).unwrap_or_default()));
            };
            if let Some(value) = recorded_output(app, child, output, None) {
                return Ok(value);
            }
            // One reminder per attempt: a model that answered in text usually calls the tool when told.
            if last_user_text(app, child).as_deref() != Some(REMINDER) {
                admit(app, child, REMINDER, true).await?;
                let reminder = resume_child(app, child).await;
                if let Some(value) = recorded_output(app, child, output, None) {
                    return Ok(value);
                }
                if let Err(failure) = reminder {
                    let last = last_assistant(app, child);
                    if let Some(error) = last.as_ref().and_then(|l| assistant_error(child, l)) {
                        retry(error, last.as_ref().is_some_and(aborted))?;
                        admit(app, child, &task, true).await?;
                        continue;
                    }
                    return Err(failure);
                }
            }
            // A schema miss is a failed attempt too.
            if task_prompts() > retries {
                return Err(fail(format!("The agent finished without returning a result that matches the schema (session {child}).")));
            }
            admit(app, child, &task, true).await?;
        }
    }

    /// `agent.wait` under `subagent_join` (2.6.4, #71470): each attempt reads after its own task prompt, waits for the
    /// work the child owns before reading anything (only a succeeded turn waits: a failed one rejects at once), and
    /// answers with the final text of every turn since its task, or the value recorded since then.
    async fn wait_agent_joined(&self, child: &str, input: &AgentInput) -> Result<Value, CallError> {
        let app = &self.setup.app;
        let structured = input.output.is_some();
        let task = frame(&input.prompt, structured, true);
        // A task sent before the flag changed still counts as one.
        let variants = [frame(&input.prompt, structured, false), task.clone()];
        let is_task = |text: &str| variants.iter().any(|v| v == text);
        let retries = input.retries as usize;
        let task_prompts = || user_texts(app, child).iter().filter(|t| is_task(t)).count();
        // `failed`: retry in the same child while attempts remain; a schema miss is a failed attempt too.
        let failed = |error: CallError| -> Result<(), CallError> {
            if error.limit || task_prompts() > retries { Err(error) } else { Ok(()) }
        };
        // `failedTurn`: an aborted turn was stopped on purpose and is not retried.
        let failed_turn = |a: &oc_schema::message::Assistant| -> Result<(), CallError> {
            let error = assistant_error(child, a).unwrap_or_else(|| fail("The agent failed"));
            if aborted(a) { Err(error) } else { failed(error) }
        };
        let errored = |after: Option<&str>| last_assistant_after(app, child, after).filter(|a| a.error.is_some());
        loop {
            let resumed = resume_child(app, child).await;
            let cursor = self.attempt_cursor(child, &is_task);
            let after_id = cursor.after_id.as_deref();
            if let Some(last) = errored(after_id) {
                failed_turn(&last)?;
                admit(app, child, &task, true).await?;
                continue;
            }
            resumed?;
            let background = await_quiescence(app, child, Some(&cursor)).await;
            // A fast background-woken failure may have settled before the wait saw the child active.
            if let Some(last) = errored(after_id) {
                failed_turn(&last)?;
                admit(app, child, &task, true).await?;
                continue;
            }
            background?;
            let Some(output) = &input.output else {
                return Ok(joined_text(app, child, Some(&cursor)));
            };
            if let Some(value) = recorded_output(app, child, output, after_id) {
                return Ok(value);
            }
            // One reminder per attempt; a resumed wait finds it as the latest user turn already.
            if last_user_text(app, child).as_deref() != Some(REMINDER) {
                let before_reminder = last_assistant(app, child).map(|a| a.id).or_else(|| cursor.after_id.clone());
                admit(app, child, REMINDER, true).await?;
                let reminder = resume_child(app, child).await;
                if let Some(last) = errored(before_reminder.as_deref()) {
                    failed_turn(&last)?;
                    admit(app, child, &task, true).await?;
                    continue;
                }
                reminder?;
                let joined = await_quiescence(app, child, Some(&Cursor { after_id: before_reminder.clone(), after_seq: None })).await;
                if let Some(last) = errored(before_reminder.as_deref()) {
                    failed_turn(&last)?;
                    admit(app, child, &task, true).await?;
                    continue;
                }
                if let Some(value) = recorded_output(app, child, output, after_id) {
                    return Ok(value);
                }
                joined?;
            }
            failed(fail(format!("The agent finished without returning a result that matches the schema (session {child}).")))?;
            admit(app, child, &task, true).await?;
        }
    }

    /// `attemptCursor`: the child's latest task prompt anchors the attempt, so a retry never reads an earlier
    /// attempt's turns or structured output; it lives in the child's history, so a resumed wait finds it too.
    fn attempt_cursor(&self, child: &str, is_task: &dyn Fn(&str) -> bool) -> Cursor {
        let app = &self.setup.app;
        let all = app.db.session_messages(child).unwrap_or_default();
        let Some(index) = all.iter().rposition(|(_, m)| matches!(m, Message::User { text, .. } if is_task(text))) else {
            return Cursor::default();
        };
        let prior = all[..index].iter().rev().find_map(|(_, m)| match m {
            Message::Assistant(a) => Some(a.id.clone()),
            _ => None,
        });
        Cursor { after_id: prior, after_seq: Some(all[index].0) }
    }

    async fn start_worker(&self, agent: Option<&str>, model: Option<&str>, label: Option<&str>) -> Result<Arc<Worker>, CallError> {
        let app = self.setup.app.clone();
        let (parent, info, model) = self.prepare_child(agent, model).await?;
        let id = oc_schema::id::session();
        let mut metadata = parent.metadata.clone().unwrap_or_default();
        metadata.insert(METADATA_KEY.into(), worker_marker(&id, None, false));
        app.sessions
            .create(crate::session::CreateInput {
                id: Some(id.clone()),
                parent_id: Some(parent.id.clone()),
                title: Some(label.map(String::from).unwrap_or_else(|| info.id.clone())),
                agent: Some(info.id.clone()),
                model,
                metadata: Some(metadata),
                permissions: Some(Self::child_permissions(&parent, true)),
                ..Default::default()
            })
            .await
            .map_err(|e| fail(e.to_string()))?;
        open_worker(&id);
        let worker = Worker::spawn(app, id, self.limits.clone(), self.join());
        // Closed with the script from here on.
        self.workers.lock().push(worker.clone());
        Ok(worker)
    }

    /// `llm`: one model call without tools or history; with a schema, asked again with what was wrong.
    async fn llm(&self, prompt: &str, model: Option<&str>, system: Option<&str>, output: Option<&Output>) -> Result<Value, CallError> {
        let engine = self.engine().ok_or_else(|| fail("agent() and llm() are not available in this session."))?;
        let app = &self.setup.app;
        let parent = app.sessions.get(&self.ctx.session_id).map_err(|e| fail(e.to_string()))?;
        let reference = match model {
            None => parent.model.clone(),
            Some(m) => Some(
                oc_tools::tools::subagent::SubagentTool.resolve_model(&self.ctx, m).await.map_err(|e| fail(e.model_message()))?,
            ),
        };
        let reference = match reference {
            Some(r) if r.variant.is_none() => Some(self.low_variant(r).await),
            other => other,
        };
        let request = |prompt: String, output: Option<Value>| crate::generate::Stateless {
            prompt,
            system: system.map(String::from),
            model: reference.clone(),
            output,
        };
        let Some(output) = output else {
            let generated = engine.session_generate_stateless(&self.ctx.session_id, request(prompt.to_string(), None)).await.map_err(generate_error)?;
            return Ok(Value::String(generated.text));
        };
        let mut issues: Option<String> = None;
        for remaining in (1..=LLM_ATTEMPTS).rev() {
            let text = match &issues {
                None => prompt.to_string(),
                Some(issues) => format!("{prompt}\n\nYour previous answer did not match the required schema:\n{issues}\nAnswer again, fixing these."),
            };
            let generated = engine
                .session_generate_stateless(&self.ctx.session_id, request(text, Some(output.json.clone())))
                .await
                .map_err(generate_error)?;
            let checked = match &generated.output {
                None => Err("- the answer did not use the required output tool".to_string()),
                Some(value) => schema::check(output, value),
            };
            match checked {
                Ok(value) => return Ok(value),
                Err(lines) if remaining > 1 => issues = Some(lines),
                Err(lines) => {
                    return Err(fail(format!("llm() did not return a value that matches the schema after {LLM_ATTEMPTS} attempts:\n{lines}")));
                }
            }
        }
        unreachable!()
    }

    /// `lowVariant`: the model's `low` variant (else `minimal`, else `none`) when it has one.
    async fn low_variant(&self, reference: ModelRef) -> ModelRef {
        let models = self.ctx.host.models_available().await.unwrap_or_default();
        let Some(info) = models.iter().find(|m| m.provider_id == reference.provider_id && m.id == reference.id) else { return reference };
        match ["low", "minimal", "none"].into_iter().find(|v| info.variants.iter().any(|x| x == v)) {
            Some(variant) => ModelRef { variant: Some(variant.into()), ..reference },
            None => reference,
        }
    }
}

fn generate_error(error: anyhow::Error) -> CallError {
    if let Some(ai) = error.downcast_ref::<oc_ai::AIError>() {
        let session = crate::errors::from_ai(ai);
        return CallError { limit: is_limit(&session.kind), message: session.message };
    }
    if let Some(step) = error.downcast_ref::<crate::errors::StepFailed>() {
        return CallError { limit: is_limit(&step.0.kind), message: step.0.message.clone() };
    }
    fail(error.to_string())
}

fn worker_marker(id: &str, output: Option<&Output>, closed: bool) -> Value {
    let mut marker = Map::new();
    marker.insert("childID".into(), id.into());
    marker.insert("structured".into(), output.is_some().into());
    marker.insert("kind".into(), "worker".into());
    if let Some(output) = output {
        marker.insert("schema".into(), output.json.clone());
        marker.insert("wrapped".into(), output.wrapped.into());
    }
    if closed {
        marker.insert("closed".into(), true.into());
    }
    Value::Object(marker)
}

// ------------------------------------------------------------------------------------------------------------------
// Workers.

struct AskInput {
    message: String,
    output: Option<Output>,
    retries: u32,
}

enum Command {
    Ask { epoch: u64, input: AskInput, done: oneshot::Sender<Result<Value, CallError>> },
    Stop { done: oneshot::Sender<Result<(), CallError>> },
    Close { done: oneshot::Sender<()> },
}

#[derive(Default)]
struct WorkerState {
    epoch: u64,
    active: Option<CancellationToken>,
    /// Set once `close()` is called; it turns true when the close finished.
    closing: Option<watch::Receiver<bool>>,
    dead: Option<CallError>,
}

/// `CodeModeWorker`: one worker's `ask`, `stop` and `close`, run one at a time in the order the script called them.
pub struct Worker {
    pub id: String,
    app: Arc<App>,
    state: Mutex<WorkerState>,
    tx: mpsc::UnboundedSender<Command>,
    exited: watch::Receiver<bool>,
    limits: Arc<Limits>,
    /// `subagent_join` at the script's location: an ask waits for the work the worker owns.
    join: bool,
}

impl Worker {
    fn spawn(app: Arc<App>, id: String, limits: Arc<Limits>, join: bool) -> Arc<Worker> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (exited_tx, exited) = watch::channel(false);
        let worker = Arc::new(Worker { id, app, state: Mutex::new(WorkerState::default()), tx, exited, limits, join });
        let looped = worker.clone();
        tokio::spawn(async move {
            looped.run(rx).await;
            let _ = exited_tx.send(true);
        });
        worker
    }

    fn is_closing(&self) -> bool {
        self.state.lock().closing.is_some()
    }

    fn closed_error(&self) -> CallError {
        fail(format!("Worker {} is closed.", self.id))
    }

    fn stopped_error(&self) -> CallError {
        if self.is_closing() { self.closed_error() } else { fail(format!("Worker {} was stopped.", self.id)) }
    }

    async fn run(self: &Arc<Self>, mut rx: mpsc::UnboundedReceiver<Command>) {
        let mut deferred: Vec<oneshot::Sender<Result<(), CallError>>> = Vec::new();
        while let Some(command) = rx.recv().await {
            match command {
                Command::Close { done } => {
                    self.on_close().await;
                    for stop in deferred.drain(..) {
                        let _ = stop.send(Ok(()));
                    }
                    let _ = done.send(());
                    return;
                }
                Command::Stop { done } => {
                    if self.is_closing() {
                        deferred.push(done);
                        continue;
                    }
                    self.on_stop().await;
                    let _ = done.send(Ok(()));
                }
                Command::Ask { epoch, input, done } => {
                    if epoch < self.state.lock().epoch {
                        let _ = done.send(Err(self.stopped_error()));
                        continue;
                    }
                    let cancel = CancellationToken::new();
                    self.state.lock().active = Some(cancel.clone());
                    let retries = input.retries;
                    let input = Arc::new(input);
                    let outcome = tokio::select! {
                        result = self.limits.gate("agent", retries, || self.run_ask(input.clone())) => result,
                        _ = cancel.cancelled() => {
                            // The turn in progress is interrupted and joined before the ask reports.
                            self.app.stop_execution(&self.id, crate::coordinator::Reason::User).await;
                            self.app.coordinator().await_idle(&self.id).await;
                            Err(self.stopped_error())
                        }
                    };
                    self.state.lock().active = None;
                    let _ = done.send(outcome);
                }
            }
        }
    }

    async fn on_stop(&self) {
        // Under `subagent_join` a stop also stops the work earlier asks left running, persistent shells included, so
        // the next ask starts clean.
        if self.join {
            stop_tree(&self.app, &self.id).await;
            return;
        }
        cancel_pending_inbox(&self.app, &self.id).await;
        self.app.stop_execution(&self.id, crate::coordinator::Reason::User).await;
        self.app.coordinator().await_idle(&self.id).await;
        cancel_pending_inbox(&self.app, &self.id).await;
    }

    async fn on_close(&self) {
        self.set_marker(None, true);
        stop_tree(&self.app, &self.id).await;
    }

    fn set_marker(&self, output: Option<&Output>, closed: bool) {
        if let Ok(current) = self.app.sessions.get(&self.id) {
            let mut metadata = current.metadata.clone().unwrap_or_default();
            metadata.insert(METADATA_KEY.into(), worker_marker(&self.id, output, closed));
            let _ = self.app.sessions.set_metadata(&self.id, metadata);
        }
    }

    /// Runs one turn until idle: the prompt is admitted without waking, then the session runs.
    async fn drain_turn(&self, text: &str) -> Result<Option<oc_schema::message::Assistant>, CallError> {
        let before = last_assistant(&self.app, &self.id).map(|a| a.id);
        admit(&self.app, &self.id, text, false).await?;
        resume(&self.app, &self.id).await?;
        let Some(last) = last_assistant(&self.app, &self.id) else { return Ok(None) };
        if Some(&last.id) == before.as_ref() {
            return Ok(None);
        }
        if let Some(error) = assistant_error(&self.id, &last) {
            return Err(error);
        }
        Ok(Some(last))
    }

    /// `joinQuiescence`: waits for what the worker owns once its turn ended; a failed turn after `after_id`, or a
    /// failed wait, fails the ask.
    async fn join_quiescence(&self, cursor: &Cursor, ask_after: Option<&str>) -> Result<(), CallError> {
        let background = await_quiescence(&self.app, &self.id, Some(cursor)).await;
        if let Some(error) = last_assistant_after(&self.app, &self.id, cursor.after_id.as_deref()).and_then(|a| assistant_error(&self.id, &a)) {
            return Err(error);
        }
        if let Err(failure) = background {
            if let Some(error) = last_assistant_after(&self.app, &self.id, ask_after).and_then(|a| assistant_error(&self.id, &a)) {
                return Err(error);
            }
            return Err(failure);
        }
        Ok(())
    }

    async fn run_ask(&self, input: Arc<AskInput>) -> Result<Value, CallError> {
        // Under `subagent_join` the ask's turns are read after the worker's history as it stood before the ask.
        let join_seq = if self.join { latest_sequence(&self.app, &self.id) } else { None };
        let ask_after = last_assistant(&self.app, &self.id).map(|a| a.id);
        let cursor = Cursor { after_id: ask_after.clone(), after_seq: join_seq };
        let first_turn = user_texts(&self.app, &self.id).is_empty();
        let text = if first_turn {
            frame(&input.message, input.output.is_some(), self.join)
        } else if input.output.is_none() {
            input.message.clone()
        } else {
            follow_up_structured(&input.message)
        };
        let Some(output) = &input.output else {
            let last = self.drain_turn(&text).await?;
            if self.join {
                self.join_quiescence(&cursor, ask_after.as_deref()).await?;
                return Ok(joined_text(&self.app, &self.id, Some(&cursor)));
            }
            return Ok(Value::String(match last {
                Some(last) if Some(&last.id) != ask_after.as_ref() => assistant_text(&last),
                _ => String::new(),
            }));
        };
        if self.is_closing() {
            return Err(self.closed_error());
        }
        self.set_marker(Some(output), false);
        let result = async {
            self.drain_turn(&text).await?;
            if self.join {
                self.join_quiescence(&cursor, ask_after.as_deref()).await?;
            }
            if let Some(value) = recorded_output(&self.app, &self.id, output, ask_after.as_deref()) {
                return Ok(value);
            }
            self.drain_turn(REMINDER).await?;
            if self.join {
                self.join_quiescence(&cursor, ask_after.as_deref()).await?;
            }
            recorded_output(&self.app, &self.id, output, ask_after.as_deref()).ok_or_else(|| {
                fail(format!("The agent finished without returning a result that matches the schema (session {}).", self.id))
            })
        }
        .await;
        if !self.is_closing() {
            self.set_marker(None, false);
        }
        result
    }

    fn list_jobs(&self) -> Value {
        let jobs: Vec<Value> = self
            .app
            .jobs
            .background_jobs()
            .into_iter()
            .filter(|job| job.session_id() == self.id && job.status == oc_tools::host::JobStatus::Running)
            .filter_map(|job| match &job.recovery {
                oc_tools::host::JobRecovery::Shell { command, .. } => Some(json!({
                    "id": job.id,
                    "kind": "shell",
                    "title": job.title.clone().unwrap_or_else(|| command.clone()),
                    "command": command,
                    "status": "running",
                    "startedAt": job.started,
                })),
                oc_tools::host::JobRecovery::Codemode { .. } => Some(json!({
                    "id": job.id,
                    "kind": "codemode",
                    "title": job.title.clone().unwrap_or_else(|| "Code Mode script".into()),
                    "status": "running",
                    "startedAt": job.started,
                })),
                _ => None,
            })
            .collect();
        Value::Array(jobs)
    }

    fn check_open(&self) -> Result<(), CallError> {
        let state = self.state.lock();
        if state.closing.is_some() {
            return Err(self.closed_error());
        }
        if let Some(dead) = &state.dead {
            return Err(dead.clone());
        }
        Ok(())
    }

    /// `ask`: queued now, in the order the script calls it.
    fn ask(&self, input: AskInput) -> BoxFuture<'static, Result<Value, CallError>> {
        if let Err(e) = self.check_open() {
            return Box::pin(async move { Err(e) });
        }
        let (done, rx) = oneshot::channel();
        let epoch = self.state.lock().epoch;
        let _ = self.tx.send(Command::Ask { epoch, input, done });
        let closed = self.closed_error();
        Box::pin(async move { rx.await.unwrap_or(Err(closed)) })
    }

    fn jobs(&self) -> Result<Value, CallError> {
        self.check_open()?;
        Ok(self.list_jobs())
    }

    /// `stop`: cancels the turn in progress and the asks queued before it; the handle stays open.
    fn stop(&self) -> BoxFuture<'static, Result<(), CallError>> {
        if let Err(e) = self.check_open() {
            return Box::pin(async move { Err(e) });
        }
        let (done, rx) = oneshot::channel();
        {
            let mut state = self.state.lock();
            state.epoch += 1;
            if let Some(active) = &state.active {
                active.cancel();
            }
        }
        let _ = self.tx.send(Command::Stop { done });
        let closed = self.closed_error();
        Box::pin(async move { rx.await.unwrap_or(Err(closed)) })
    }

    /// `close`: refuses new asks, cancels what is running or queued, and stops everything the worker owns.
    pub fn close(self: &Arc<Self>) -> BoxFuture<'static, ()> {
        let worker = self.clone();
        let existing = {
            let mut state = self.state.lock();
            match &state.closing {
                Some(closing) => Some(closing.clone()),
                None => {
                    let (finished_tx, finished) = watch::channel(false);
                    state.closing = Some(finished);
                    state.epoch += 1;
                    if let Some(active) = &state.active {
                        active.cancel();
                    }
                    drop(state);
                    release_worker(&self.id);
                    mark_stopping(&self.id);
                    let (done, handled) = oneshot::channel();
                    let _ = self.tx.send(Command::Close { done });
                    let mut exited = self.exited.clone();
                    return Box::pin(async move {
                        let ran = tokio::select! {
                            r = handled => r.is_ok(),
                            _ = exited.wait_for(|e| *e) => false,
                        };
                        if !ran {
                            worker.on_close().await;
                        }
                        unmark_stopping(&worker.id);
                        let _ = finished_tx.send(true);
                    });
                }
            }
        };
        Box::pin(async move {
            if let Some(mut closing) = existing {
                let _ = closing.wait_for(|f| *f).await;
            }
        })
    }
}

/// The handle `agent.start()` resolves with: `id`, `ask`, `jobs`, `stop` and `close`.
fn handle(worker: Arc<Worker>, limits: Arc<Limits>) -> HostValue {
    let ask = {
        let worker = worker.clone();
        HostFn::new("ask", 0, move |args| {
            let parsed = parse_input("handle.ask", &ASK_OPTIONS, args.first(), args.get(1))
                .and_then(|(prompt, options)| parse_output("handle.ask", options.get("schema")).map(|output| (prompt, options, output)));
            let (prompt, options, output) = match parsed {
                Ok(parsed) => parsed,
                Err(message) => return HostCall::Ready(Err(type_error(message))),
            };
            if let Some(message) = limits.not_started("agent") {
                return HostCall::Ready(Err(error(message)));
            }
            let retries = options.get("retries").and_then(Value::as_u64).unwrap_or(0) as u32;
            let pending = worker.ask(AskInput { message: prompt, output, retries });
            let limits = limits.clone();
            HostCall::Pending(Box::pin(async move {
                match pending.await {
                    Ok(value) => Ok(to_host(&value)),
                    Err(e) => {
                        limits.record(&e);
                        Err(error(e.message))
                    }
                }
            }))
        })
        .asynchronous()
        .into_value()
    };
    let jobs = {
        let worker = worker.clone();
        HostFn::new("jobs", 0, move |_| {
            let result = worker.jobs();
            HostCall::Pending(Box::pin(async move { result.map(|v| to_host(&v)).map_err(|e| error(e.message)) }))
        })
        .asynchronous()
        .into_value()
    };
    let stop = {
        let worker = worker.clone();
        HostFn::new("stop", 0, move |_| {
            let pending = worker.stop();
            HostCall::Pending(Box::pin(async move { pending.await.map(|()| HostValue::Undefined).map_err(|e| error(e.message)) }))
        })
        .asynchronous()
        .into_value()
    };
    let close = {
        let worker = worker.clone();
        HostFn::new("close", 0, move |_| {
            let pending = worker.close();
            HostCall::Pending(Box::pin(async move {
                pending.await;
                Ok(HostValue::Undefined)
            }))
        })
        .asynchronous()
        .into_value()
    };
    HostValue::Object(vec![
        ("id".into(), HostValue::String(worker.id.clone())),
        ("ask".into(), ask),
        ("jobs".into(), jobs),
        ("stop".into(), stop),
        ("close".into(), close),
    ])
}

// ------------------------------------------------------------------------------------------------------------------
// Arguments.

#[derive(Clone, Copy)]
enum Field {
    Text,
    Unknown,
    Retries,
}

const AGENT_OPTIONS: [(&str, Field); 5] =
    [("agent", Field::Text), ("model", Field::Text), ("label", Field::Text), ("schema", Field::Unknown), ("retries", Field::Retries)];
const START_OPTIONS: [(&str, Field); 3] = [("agent", Field::Text), ("model", Field::Text), ("label", Field::Text)];
const ASK_OPTIONS: [(&str, Field); 2] = [("schema", Field::Unknown), ("retries", Field::Retries)];
const LLM_OPTIONS: [(&str, Field); 5] =
    [("model", Field::Text), ("system", Field::Text), ("label", Field::Text), ("schema", Field::Unknown), ("retries", Field::Retries)];

struct AgentInput {
    prompt: String,
    agent: Option<String>,
    model: Option<String>,
    label: Option<String>,
    output: Option<Output>,
    retries: u32,
}

fn type_error(message: String) -> HostValue {
    HostValue::error("TypeError", message)
}

fn error(message: String) -> HostValue {
    HostValue::error("Error", message)
}

/// Options checked as upstream's `Schema.Struct` with `onExcessProperty: "error"`: every problem, each with its key.
fn parse_options(name: &str, fields: &[(&str, Field)], value: Option<&HostValue>) -> Result<Map<String, Value>, String> {
    let keys: Vec<&str> = fields.iter().map(|(k, _)| *k).collect();
    let invalid = |issues: Vec<String>| format!("{name}() options are invalid (valid options: {}): {}", keys.join(", "), issues.join("\n"));
    let entries = match value {
        None | Some(HostValue::Undefined) => return Ok(Map::new()),
        Some(HostValue::Object(entries)) => entries,
        Some(_) => return Err(invalid(vec!["Expected object".into()])),
    };
    let at = |key: &str| format!("\n  at [{}]", serde_json::to_string(key).unwrap_or_default());
    let mut out = Map::new();
    let mut issues = Vec::new();
    for (key, kind) in fields {
        let Some((_, value)) = entries.iter().find(|(k, _)| k == key) else { continue };
        match (kind, value) {
            (_, HostValue::Undefined) => {}
            (Field::Text, HostValue::String(s)) => {
                out.insert((*key).into(), Value::String(s.clone()));
            }
            (Field::Text, _) => issues.push(format!("Expected string | undefined{}", at(key))),
            (Field::Unknown, v) => {
                out.insert((*key).into(), oc_codemode::tool_runtime::host_to_json(v).ok().flatten().unwrap_or(Value::Null));
            }
            (Field::Retries, HostValue::Number(n)) => {
                let mut bad = false;
                if n.trunc() != *n || !n.is_finite() {
                    issues.push(format!("Expected an integer{}", at(key)));
                    bad = true;
                }
                if !(0.0..=3.0).contains(n) {
                    issues.push(format!("Expected a value between 0 and 3{}", at(key)));
                    bad = true;
                }
                if !bad {
                    out.insert((*key).into(), json!(*n as u64));
                }
            }
            (Field::Retries, _) => issues.push(format!("Expected number | undefined{}", at(key))),
        }
    }
    for (key, _) in entries {
        if !keys.contains(&key.as_str()) {
            issues.push(format!("Expected no excess property{}", at(key)));
        }
    }
    if issues.is_empty() { Ok(out) } else { Err(invalid(issues)) }
}

fn parse_input(name: &str, fields: &[(&str, Field)], prompt: Option<&HostValue>, options: Option<&HostValue>) -> Result<(String, Map<String, Value>), String> {
    let prompt = match prompt {
        Some(HostValue::String(s)) if !s.trim().is_empty() => s.clone(),
        _ => return Err(format!("{name}(prompt, options?) needs a non-empty prompt string.")),
    };
    Ok((prompt, parse_options(name, fields, options)?))
}

fn parse_output(name: &str, schema: Option<&Value>) -> Result<Option<Output>, String> {
    match schema {
        None => Ok(None),
        Some(schema) => schema::output(schema).map(Some).map_err(|e| format!("{name}(): {e}")),
    }
}

fn parse_agent(args: &[HostValue]) -> Result<AgentInput, String> {
    let (prompt, options) = parse_input("agent", &AGENT_OPTIONS, args.first(), args.get(1))?;
    let output = parse_output("agent", options.get("schema"))?;
    let text = |k: &str| options.get(k).and_then(Value::as_str).map(String::from);
    Ok(AgentInput {
        prompt,
        agent: text("agent"),
        model: text("model"),
        label: text("label"),
        output,
        retries: options.get("retries").and_then(Value::as_u64).unwrap_or(0) as u32,
    })
}

/// Where a durable `agent()` call's work begins: psychoscript queues a durable call and starts it at the script's next
/// host stop, so one the script never yields after creates no child (`agent.start` and `llm` start as called, as
/// ocd polls all host work). The work yields once first.
async fn started() {
    tokio::task::yield_now().await;
}

/// A JSON value as the program receives it.
pub fn to_host(value: &Value) -> HostValue {
    match value {
        Value::Null => HostValue::Null,
        Value::Bool(b) => HostValue::Bool(*b),
        Value::Number(n) => HostValue::Number(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => HostValue::String(s.clone()),
        Value::Array(items) => HostValue::Array(items.iter().map(to_host).collect()),
        Value::Object(map) => HostValue::Object(map.iter().map(|(k, v)| (k.clone(), to_host(v))).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(entries: &[(&str, HostValue)]) -> HostValue {
        HostValue::Object(entries.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
    }

    #[test]
    fn options_name_every_problem() {
        let e = parse_options("agent", &AGENT_OPTIONS, Some(&object(&[("shema", HostValue::Object(vec![]))]))).unwrap_err();
        assert_eq!(e, "agent() options are invalid (valid options: agent, model, label, schema, retries): Expected no excess property\n  at [\"shema\"]");
        let e = parse_options("agent", &AGENT_OPTIONS, Some(&object(&[("retries", HostValue::Number(4.0))]))).unwrap_err();
        assert!(e.ends_with("Expected a value between 0 and 3\n  at [\"retries\"]"), "{e}");
        let e = parse_options("agent.start", &START_OPTIONS, Some(&HostValue::Number(5.0))).unwrap_err();
        assert_eq!(e, "agent.start() options are invalid (valid options: agent, model, label): Expected object");
        let e = parse_options("llm", &LLM_OPTIONS, Some(&object(&[("system", HostValue::Number(3.0))]))).unwrap_err();
        assert!(e.ends_with("Expected string | undefined\n  at [\"system\"]"), "{e}");
        let e = parse_options("agent", &AGENT_OPTIONS, Some(&object(&[("a", HostValue::Number(1.0)), ("b", HostValue::Number(2.0))]))).unwrap_err();
        assert!(e.ends_with("Expected no excess property\n  at [\"a\"]\nExpected no excess property\n  at [\"b\"]"), "{e}");
        assert_eq!(parse_input("agent", &AGENT_OPTIONS, Some(&HostValue::str("  ")), None).unwrap_err(), "agent(prompt, options?) needs a non-empty prompt string.");
    }

    struct Allow;

    #[async_trait::async_trait]
    impl oc_tools::host::ToolHost for Allow {
        async fn ask_permission(&self, _request: oc_tools::host::PermissionRequest) -> Result<(), PermissionError> {
            Ok(())
        }
    }

    // codemode-agents-e2e.test.ts (2.6.4, #69434) "rejects structured_output inside execute or nested
    // context.tool.call": a script reaches the direct tools its request offers, but not this one.
    #[tokio::test]
    async fn structured_output_refuses_inside_execute() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext {
            codemode: false,
            parent_call_id: None,
            calls: None,
            session_id: "ses_so".into(),
            message_id: "msg_so".into(),
            call_id: "call-so".into(),
            agent: "build".into(),
            directory: dir.path().to_path_buf(),
            worktree: dir.path().to_path_buf(),
            project_id: "prj".into(),
            workspace_id: None,
            global: Arc::new(oc_util::Global::resolve()),
            cancel: CancellationToken::new(),
            stop: Default::default(),
            progress: Arc::new(|_| {}),
            config: Arc::new(oc_tools::tool::ToolConfig::default()),
            host: Arc::new(Allow),
        };
        let mut registry = oc_tools::Registry::new();
        registry.add(Arc::new(StructuredOutputTool { app: Weak::new(), schema: None })).unwrap();
        let snapshot = registry.snapshot(&[]);
        let code = "return await tools.structured_output({ ok: true }).catch((e) => e.message)";
        let result = crate::codemode::execute(&snapshot, json!({ "code": code }), ctx.clone()).await.unwrap();
        let message = "structured_output must be called directly, not inside execute.";
        assert_eq!(result.output.unwrap()["output"], json!(message));
        // A Code Mode tool's nested `tool.call` keeps the call a Code Mode call.
        let nested = ToolContext { codemode: true, parent_call_id: Some("call-so".into()), ..ctx };
        let error = StructuredOutputTool { app: Weak::new(), schema: None }.execute(json!({ "ok": true }), nested).await.unwrap_err();
        assert_eq!(error.message, message);
    }

    #[test]
    fn markers_tell_children_from_workers() {
        let meta = |v: Value| -> Metadata { serde_json::from_value(json!({ METADATA_KEY: v })).unwrap() };
        // Keyed strictly on `closed: true`, never on this process's open handles.
        assert!(!is_closed_worker("ses_a", Some(&meta(json!({"childID": "ses_a", "structured": false})))));
        assert!(is_closed_worker("ses_a", Some(&meta(json!({"childID": "ses_a", "structured": false, "closed": true})))));
        // A parent's inherited marker names another session.
        assert!(session_marker("ses_b", Some(&meta(json!({"childID": "ses_a", "structured": false})))).is_none());
        let session = |id: &str, parent: Option<&str>, marker: Value| SessionInfo {
            id: id.into(),
            parent_id: parent.map(String::from),
            metadata: Some(meta(marker)),
            ..serde_json::from_value(json!({
                "id": id, "projectID": "p", "cost": 0, "tokens": {"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                "time": {"created": 0, "updated": 0}, "location": {"directory": "/"}
            }))
            .unwrap()
        };
        assert!(!is_worker_session(&session("ses_c", Some("ses_p"), json!({"childID": "ses_c", "structured": false, "kind": "agent"}))));
        assert!(is_worker_session(&session("ses_c", Some("ses_p"), json!({"childID": "ses_c", "structured": false, "kind": "worker"}))));
        // An older marker without a kind behaves as a worker.
        assert!(is_worker_session(&session("ses_c", Some("ses_p"), json!({"childID": "ses_c", "structured": false}))));
        assert!(!is_worker_session(&session("ses_c", None, json!({"childID": "ses_c", "structured": false}))));
    }

    #[test]
    fn display_rows() {
        let start = display("agent.start", &[object(&[("label", HostValue::str("worker")), ("agent", HostValue::str("explore"))])]);
        assert_eq!(Value::Object(start), json!({"label": "worker", "agent": "explore"}));
        let long = "x".repeat(250);
        let row = display("agent", &[HostValue::str(long), object(&[("schema", HostValue::Object(vec![])), ("agent", HostValue::str("a"))])]);
        assert_eq!(row["prompt"].as_str().unwrap().chars().count(), 200);
        assert_eq!(row["schema"], json!(true));
        assert_eq!(row["agent"], json!("a"));
        let llm = display("llm", &[HostValue::str("p"), object(&[("agent", HostValue::str("a"))])]);
        assert_eq!(Value::Object(llm), json!({"prompt": "p"}));
    }

    #[tokio::test]
    async fn a_limit_stops_the_run_and_other_failures_retry() {
        let limits = Limits::default();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let flaky = || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { if n < 2 { Err(fail("boom")) } else { Ok(n) } }
        };
        assert_eq!(limits.gate("llm", 2, flaky).await, Ok(2));
        let limited = || async { Err::<(), _>(CallError { message: "rate limited".into(), limit: true }) };
        assert_eq!(limits.gate("agent", 3, limited).await.unwrap_err().message, "rate limited");
        let never = || async { Ok::<_, CallError>(()) };
        let refused = limits.gate("llm", 0, never).await.unwrap_err();
        assert_eq!(refused.message, "llm() was not started: an earlier call hit a limit (rate limited).");
        assert_eq!(limits.not_started("agent").unwrap(), "agent() was not started: an earlier call hit a limit (rate limited).");
    }

    #[test]
    fn titles_and_frames() {
        assert_eq!(title("  first line\nsecond"), "first line");
        let long = "y".repeat(61);
        assert_eq!(title(&long), format!("{}…", "y".repeat(59)));
        assert!(frame("do it", true, false).ends_with("Task:\ndo it"));
        assert!(frame("do it", false, false).contains("If asked for JSON, reply with only the JSON"));
        // codemode-agents-e2e.test.ts (2.6.4, #71470) "frame() wording keeps flag-off guidance and drops wait guidance".
        let wait = "- If a background script or shell command is running and your answer depends on it, wait for it before finishing instead of ending your turn early. Anything still running when the worker closes is stopped.\n";
        assert!(frame("do it", false, false).contains(wait));
        let joined = frame("do it", false, true);
        assert!(!joined.contains("wait for it before finishing") && !joined.contains("Anything still running when the worker closes is stopped"));
        assert_eq!(joined, frame("do it", false, false).replace(wait, ""));
        assert_eq!(frame("do it", true, true), frame("do it", true, false).replace(wait, ""));
    }

    /// `readInitial` (no `previous`) or `readUpdate`: the values stored after reading `source`, and the text rendered.
    fn read(source: Source, previous: Option<&Map<String, Value>>) -> (Map<String, Value>, String) {
        use crate::instructions as i;
        let hashes: Option<Map<String, Value>> =
            previous.map(|p| p.iter().map(|(k, v)| (k.clone(), Value::String(i::hash(v)))).collect());
        let admission = i::diff(std::slice::from_ref(&source), hashes.as_ref()).unwrap();
        let mut values = previous.cloned().unwrap_or_default();
        let mut delta = Vec::new();
        for (key, hash) in &admission.delta {
            let value = admission.blobs.iter().find(|(h, _)| Some(h.as_str()) == hash.as_str()).map(|(_, v)| v.clone());
            match &value {
                Some(v) => values.insert(key.clone(), v.clone()),
                None => values.remove(key),
            };
            delta.push((key.clone(), value));
        }
        let text = match previous {
            None => i::render_initial(std::slice::from_ref(&source), &values),
            Some(previous) => i::render_update(std::slice::from_ref(&source), previous, &delta),
        };
        (values, text)
    }

    // instructions.test.ts (2.4.6, #68998) "says agent() is gone when the guide drops to llm() only"
    #[test]
    fn says_agent_is_gone_when_the_guide_drops_to_llm_only() {
        let (full, text) = read(instruction_source(true, true), None);
        assert_eq!(text, GUIDE);
        let (_, dropped) = read(instruction_source(true, false), Some(&full));
        assert!(
            dropped.starts_with(
                "agent() and agent.start() are no longer available in Code Mode scripts; llm() still is.\n\n## llm() in Code Mode"
            ),
            "{dropped}"
        );
        assert_eq!(dropped, format!("{GUIDE_DROPPED}{LLM_ONLY_GUIDE}"));

        // Coming back from no guide at all, there was no agent() to take away.
        let (removed, text) = read(instruction_source(false, true), Some(&full));
        assert_eq!(text, REMOVED);
        let (llm_only, text) = read(instruction_source(true, false), Some(&removed));
        assert!(text.starts_with("## llm() in Code Mode"), "{text}");
        // Back to the full guide: just the guide.
        let (_, text) = read(instruction_source(true, true), Some(&llm_only));
        assert_eq!(text, GUIDE);
    }

    #[test]
    fn limits_stop_new_calls() {
        assert!(is_limit("provider.rate-limit") && is_limit("provider.quota") && is_limit("usage-limit"));
        assert!(!is_limit("provider.invalid-request"));
    }
}
