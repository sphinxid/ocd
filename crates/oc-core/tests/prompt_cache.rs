//! Prompt-cache model (upstream 2.6.4 `packages/core/test/instructions/cache`: `README.md`, `harness.ts` and
//! `prompt-cache.tear.ts`).
//!
//! Prompt-cache stability is critical. A provider caches the prefix of each request, and any byte that changes inside
//! that prefix makes the next request pay for the whole prompt again. This test encodes the contract the instruction
//! system keeps with the cache, and it should rarely change. Loosening an invariant or adding an allowed rebuild needs a
//! deliberate decision and evidence that the change can't be avoided.
//!
//! # What it drives
//!
//! The real session runner ([`Engine`]), instruction sources and instruction state over one database, with a mock
//! OpenAI-compatible provider that records the body of each request it is sent. Seeded sequences of:
//!
//! - steps, including a turn whose tool call edits `AGENTS.md` between two model calls, and one whose tool call lets
//!   13 hours pass between them
//! - adding, removing, pinning, unpinning and redescribing Code Mode tools, top-level and namespaced
//! - attaching and detaching MCP servers, changing their instructions, and flapping a server between two steps
//! - `AGENTS.md` changes, agent switches (build, Plan, a configured `reviewer`), date rollover and hours passing
//! - session context entries, and OpenAI Persistent mode on and off with its reminders
//! - turning Code Mode off and on, compaction, forks, reverts
//! - process restarts (a new `App` and `Engine` over the same database) and registration-order changes
//!
//! # Invariants
//!
//! Checked on the provider request bytes after every step:
//!
//! 1. **prefix-stable**: each request resends the previous request's messages byte for byte and appends. Text appended
//!    to the last message already sent counts as appending, since providers cache a token prefix. A revert keeps the
//!    prefix up to the reverted prompt, and a fork's first request keeps its parent's up to the fork point.
//! 2. **view-equals-truth**: the baseline in the request plus the update notices in it, folded in order, equal a fresh
//!    read of every instruction source. A difference the source would render as nothing doesn't count.
//! 3. **no-op-silence**: a notice only names sources an action could have changed. A flap that ends before the next
//!    step and a registration reorder send nothing.
//! 4. No contradictions after a revert or fork: the fork and the reverted session are held to 2 and 3 like any other.
//! 5. **restart-determinism**: after a restart, 1 and 3 hold as if nothing happened.
//!
//! Persistent mode's reminders are held to: **reminders-bounded** (at most two per model call, plus one),
//! **reminders-off** (only the off notice while the entry is gone), **reminders-visible** (every Persistent request of
//! the main session carries a deadline and the time) and **reminders-renewed** (a turn that outlives half the budget
//! renews the deadline).
//!
//! # Allowed rebuilds
//!
//! Counted as `allowed-rebuild` events, never as failures:
//!
//! - **compaction**: the history before it becomes a summary and the instruction baseline is rendered fresh. A fork
//!   from before the parent's last compaction, and a revert past a session's last compaction, render a fresh
//!   baseline too: the state the copied or restored history was sent with is gone.
//! - **tool definitions**: the set of directly callable tools changed (Code Mode turned off or on, or an agent's
//!   permissions changing direct tools while Code Mode is off). Tool definitions come before everything else in a
//!   request, and the system prompt names the direct tools, so this can't keep the cache. The conversation after the
//!   system prompt is still checked.
//!
//! A deploy that changes how instructions render, and decoding a catalog stored in the legacy format, also rebuild the
//! baseline once. They aren't modeled here.
//!
//! # Differences from upstream
//!
//! - Time is the engine's session clock ([`oc_core::compaction::Idle::advance`]), which `core/date` and the reminders
//!   read, started at the next local noon. It also moves with the wall clock, so a step that finds the date changed
//!   since the session's last step counts `core/date` as changed whatever moved it.
//! - Code Mode tools and the `note` and `wait` tools are test tools ([`Engine::extra_tools`], the stand-in for a
//!   plugin's tool transform). MCP servers are a fake Streamable HTTP server on loopback, attached and detached
//!   through the location's configuration; a changed instruction is picked up by reconnecting.
//! - Code Mode is turned off by denying `execute` to the three agents in the configuration, then restarting.
//! - `reviewer` is a configured primary agent without instructions: agent instructions come only from plugins here,
//!   and this test runs no plugin host. Upstream's "plugin load order" (Plan before or after the built-in plugins)
//!   has no counterpart, since ocd's built-in plugins are native and run in a fixed order; the reorder still rotates
//!   the tool and MCP server registration order and restarts.
//! - Compaction succeeds here (the provider answers with a summary in the required template). Upstream's harness
//!   answers "ok", so each of its compactions fails and it never reaches a fork from before a compaction or a revert
//!   past one; those count as the compaction rebuild above, as 2.6.4's `projectFork` and `InstructionState.rewind`
//!   start them from the newest instructions.
//! - Persistent mode's instruction sync is off ([`Engine::persistent_sync_off`]) while its reminders stay on, as
//!   upstream's harness loads the Persistent plugin with a host that refuses the sync's writes: otherwise each prompt
//!   would sync the Persistent entry from the (non-Persistent) model and remove it. The OpenAI provider plugin stays
//!   disabled, as upstream's harness doesn't load it.
//!
//! # Running
//!
//! ```sh
//! cargo test -p oc-core --test prompt_cache                         # the fixed-seed budget CI runs
//! OCD_TEAR_SECONDS=600 cargo test -p oc-core --test prompt_cache    # ten minutes of seeds
//! cargo test -p oc-core --test prompt_cache -- --ignored            # the same ten minutes
//! OCD_TEAR_SEED=17 cargo test -p oc-core --test prompt_cache -- --nocapture  # replay seed 17, printing each action
//! ```
//!
//! The default run takes a fixed set of seeds that between them take every action; `OCD_TEAR_SEEDS=<n>` runs seeds 1
//! to n. A failure names its seed and the actions that led to it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::{body::Body, extract::State, response::Response, routing::post, Router};
use oc_core::{app::App, runner::Engine, session::{CreateInput, PromptInput}};
use oc_schema::event::SessionEvent;
use oc_schema::types::LocationRef;
use oc_schema::Message;
use oc_tools::tool::{DefinitionContext, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

// ------------------------------------------------------------------------------------------------ the world

const TOP_TOOLS: [&str; 2] = ["alpha", "beta"];
const NAMESPACED: [(&str, &str); 3] = [("files", "grep"), ("files", "glob"), ("web", "fetch")];
const SERVERS: [(&str, &[&str]); 2] = [("github", &["get_issue", "list_prs"]), ("slack", &["post"])];
const AGENTS: [&str; 3] = ["build", "plan", "reviewer"];
const MAX_STEPS: usize = 24;
/// The default budget: seeds that between them take every action, a fork from before a compaction among them, in
/// under a minute of a debug build. Upstream's `test:tear` runs 25 seeds, which a debug build here takes about four
/// minutes for.
const DEFAULT_SEEDS: [u64; 4] = [25, 33, 47, 48];
const HOUR: i64 = 60 * 60 * 1000;
const OFF: &str = "The previous reasoning budget and deadline no longer apply.";

/// A Code Mode tool a plugin registers, at the top level or under a namespace.
#[derive(Clone, Debug)]
struct CodeTool {
    name: String,
    namespace: Option<String>,
    pinned: bool,
    description: String,
}

#[derive(Clone, Debug)]
struct McpServer {
    instructions: String,
    tools: Vec<String>,
    /// Bumped on every reconnect, so the server lists its tools in a different order.
    generation: u32,
}

/// Everything outside the session that instruction sources read. The test owns it; the app reads it.
#[derive(Debug)]
struct World {
    tools: BTreeMap<String, CodeTool>,
    /// Registration order of the Code Mode tools and MCP servers.
    order: Vec<String>,
    mcp: BTreeMap<String, McpServer>,
    agents_md: Option<String>,
    code_mode: bool,
    /// Milliseconds added to the wall clock on the session clock.
    offset: i64,
}

// ------------------------------------------------------------------------------------------------ the fakes

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Step,
    Compaction,
}

#[derive(Clone, Debug)]
struct Recorded {
    kind: Kind,
    session: String,
    /// The provider request body.
    body: Value,
}

impl Recorded {
    fn messages(&self) -> &[Value] {
        self.body["messages"].as_array().map(Vec::as_slice).unwrap_or(&[])
    }
    fn tools(&self) -> Value {
        self.body.get("tools").cloned().unwrap_or(json!([]))
    }
}

/// The OpenAI-compatible provider: answers from a queue of turns (else a short text) and records each request.
#[derive(Default)]
struct Provider {
    turns: Mutex<VecDeque<Vec<Value>>>,
    pending: Mutex<Vec<Recorded>>,
    tag: Mutex<Option<(Kind, String)>>,
}

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

fn text_turn(text: &str) -> Vec<Value> {
    vec![
        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
    ]
}

fn tool_turn(id: &str, name: &str, args: Value) -> Vec<Value> {
    vec![
        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":""}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":args.to_string()}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
    ]
}

async fn provider(State(p): State<Arc<Provider>>, body: axum::Json<Value>) -> Response {
    if body.0.to_string().contains("You name conversations") {
        return sse(&text_turn("Title"));
    }
    if let Some((kind, session)) = p.tag.lock().clone() {
        p.pending.lock().push(Recorded { kind, session, body: body.0.clone() });
    }
    let turn = p.turns.lock().pop_front().unwrap_or_else(|| text_turn("ok"));
    sse(&turn)
}

/// The MCP servers: a legacy Streamable HTTP server per name, reading the current seed's world.
#[derive(Default)]
struct Mcp {
    seed: Mutex<Option<(u64, Arc<Mutex<World>>)>>,
}

async fn mcp(
    State(m): State<Arc<Mcp>>,
    axum::extract::Path((seed, server)): axum::extract::Path<(u64, String)>,
    body: String,
) -> Response {
    let message: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let Some(id) = message.get("id").cloned() else {
        return Response::builder().status(202).body(Body::empty()).unwrap();
    };
    let info = m.seed.lock().as_ref().filter(|(s, _)| *s == seed).and_then(|(_, world)| world.lock().mcp.get(&server).cloned());
    let result = match (message["method"].as_str().unwrap_or_default(), info) {
        ("initialize", Some(info)) => Some(json!({
            "protocolVersion": message["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": server, "version": "1.0.0"},
            "instructions": info.instructions,
        })),
        ("tools/list", Some(info)) => {
            // A reconnect may list the same tools in another order.
            let mut tools = info.tools.clone();
            if info.generation % 2 == 1 {
                tools.reverse();
            }
            let tools: Vec<Value> = tools
                .iter()
                .map(|name| json!({"name": name, "description": format!("{name} on {server}."), "inputSchema": {"type": "object", "properties": {}}}))
                .collect();
            Some(json!({ "tools": tools }))
        }
        ("ping", _) => Some(json!({})),
        _ => None,
    };
    let reply = match result {
        Some(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        None => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}),
    };
    Response::builder().status(200).header("content-type", "application/json").body(Body::from(reply.to_string())).unwrap()
}

struct Servers {
    provider: Arc<Provider>,
    provider_port: u16,
    mcp: Arc<Mcp>,
    mcp_port: u16,
}

async fn servers() -> Servers {
    let provider_state = Arc::new(Provider::default());
    let router = Router::new().route("/v1/chat/completions", post(provider)).with_state(provider_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mcp_state = Arc::new(Mcp::default());
    let router = Router::new()
        .route("/mcp/{seed}/{server}", post(mcp).get(|| async { axum::http::StatusCode::METHOD_NOT_ALLOWED }))
        .with_state(mcp_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Servers { provider: provider_state, provider_port, mcp: mcp_state, mcp_port }
}

// ------------------------------------------------------------------------------------------------ test tools

struct Registered(CodeTool);

#[async_trait]
impl Tool for Registered {
    fn name(&self) -> &str {
        &self.0.name
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { namespace: self.0.namespace.clone(), codemode: true, pinned: self.0.pinned, ..ToolOptions::default() }
    }
    fn definition(&self, _: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new(&self.0.name, &self.0.description, json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}))
    }
    async fn execute(&self, input: Value, _: ToolContext) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text(input["text"].as_str().unwrap_or_default()))
    }
}

/// A direct tool whose call edits AGENTS.md, so instructions change in the middle of a turn.
struct Note(Arc<Mutex<World>>, PathBuf);

#[async_trait]
impl Tool for Note {
    fn name(&self) -> &str {
        "note"
    }
    fn definition(&self, _: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new("note", "Write a note into AGENTS.md.", json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}))
    }
    async fn execute(&self, input: Value, _: ToolContext) -> Result<ToolResult, ToolError> {
        let text = input["text"].as_str().unwrap_or_default().to_string();
        self.0.lock().agents_md = Some(text.clone());
        std::fs::write(self.1.join("AGENTS.md"), &text).unwrap();
        Ok(ToolResult::text(text))
    }
}

/// A direct tool whose call lets hours pass, so the clock moves in the middle of a turn.
struct Wait(Arc<Mutex<World>>, Arc<Mutex<Weak<Engine>>>);

#[async_trait]
impl Tool for Wait {
    fn name(&self) -> &str {
        "wait"
    }
    fn definition(&self, _: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new("wait", "Wait some hours.", json!({"type": "object", "properties": {"hours": {"type": "number"}}, "required": ["hours"]}))
    }
    async fn execute(&self, input: Value, _: ToolContext) -> Result<ToolResult, ToolError> {
        let hours = input["hours"].as_i64().unwrap_or_default();
        self.0.lock().offset += hours * HOUR;
        if let Some(engine) = self.1.lock().upgrade() {
            engine.idle.advance(hours * HOUR);
        }
        Ok(ToolResult::text(hours.to_string()))
    }
}

// ------------------------------------------------------------------------------------------------ the app

fn global(root: &Path) -> oc_util::Global {
    let dir = |p: &str| {
        let d = root.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    oc_util::Global {
        home: dir("home"),
        data: dir("data"),
        cache: dir("cache"),
        config: dir("config"),
        state: dir("state"),
        tmp: dir("tmp"),
        bin: dir("bin"),
        log: dir("log"),
        repos: dir("repos"),
    }
}

/// The local date on the session clock, as `core/date` reads it.
fn date(now: i64) -> String {
    let at = chrono::DateTime::from_timestamp_millis(now).unwrap().with_timezone(&chrono::Local);
    oc_core::instructions::js_date_string(at)
}

type Issue = (&'static str, String);

/// One seed's app: the world, the database and the simulated process over it.
struct Harness<'s> {
    seed: u64,
    servers: &'s Servers,
    dir: PathBuf,
    project: PathBuf,
    world: Arc<Mutex<World>>,
    engine_slot: Arc<Mutex<Weak<Engine>>>,
    app: Arc<App>,
    engine: Arc<Engine>,
}

impl<'s> Harness<'s> {
    async fn open(seed: u64, servers: &'s Servers, dir: PathBuf) -> Harness<'s> {
        let _ = std::fs::remove_dir_all(&dir);
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        // Noon on the next day the wall clock reaches it, so a day's hours stay on one date.
        let wall = oc_schema::id::now_ms() as i64;
        let local = chrono::Local::now();
        let noon = local.date_naive().and_hms_opt(12, 0, 0).unwrap().and_local_timezone(chrono::Local).earliest().unwrap();
        let mut start = noon.timestamp_millis();
        if start < wall {
            start += 24 * HOUR;
        }
        let world = Arc::new(Mutex::new(World {
            tools: BTreeMap::new(),
            order: Vec::new(),
            mcp: BTreeMap::new(),
            agents_md: None,
            code_mode: true,
            offset: start - wall,
        }));
        *servers.mcp.seed.lock() = Some((seed, world.clone()));
        let engine_slot = Arc::new(Mutex::new(Weak::new()));
        let (app, engine) = Self::process(&dir, &world, &engine_slot);
        let h = Harness { seed, servers, dir, project, world, engine_slot, app, engine };
        h.configure();
        h.sync_tools();
        h
    }

    fn process(dir: &Path, world: &Arc<Mutex<World>>, slot: &Arc<Mutex<Weak<Engine>>>) -> (Arc<App>, Arc<Engine>) {
        let global = global(&dir.join("global"));
        let db = oc_storage::Database::open(&dir.join("opencode.db"), &global.data).unwrap();
        let app = App::new(global, db, "2.6.4");
        let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
        engine.persistent_sync_off.store(true, std::sync::atomic::Ordering::Relaxed);
        engine.install();
        engine.idle.advance(world.lock().offset);
        *slot.lock() = Arc::downgrade(&engine);
        (app, engine)
    }

    fn directory(&self) -> String {
        self.project.display().to_string()
    }

    fn now(&self) -> i64 {
        self.engine.idle.now()
    }

    /// Writes the location's configuration from the world.
    fn configure(&self) {
        let world = self.world.lock();
        let mut servers = Map::new();
        for name in world.order.iter().filter(|name| world.mcp.contains_key(*name)) {
            servers.insert(
                name.clone(),
                json!({
                    "type": "remote",
                    "url": format!("http://127.0.0.1:{}/mcp/{}/{name}", self.servers.mcp_port, self.seed),
                    "oauth": false,
                    "protocol": "legacy",
                }),
            );
        }
        let mut agents = Map::new();
        for agent in AGENTS {
            let mut config = json!({});
            if agent != "plan" {
                config["mode"] = json!("primary");
            }
            if !world.code_mode {
                config["permissions"] = json!([{"action": "execute", "resource": "*", "effect": "deny"}]);
            }
            agents.insert(agent.to_string(), config);
        }
        let config = json!({
            "model": "mock/m1",
            "plugins": ["-opencode.provider.openai"],
            "agents": agents,
            "mcp": {"servers": servers},
            "providers": {"mock": {
                "name": "Mock",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": format!("http://127.0.0.1:{}/v1", self.servers.provider_port), "apiKey": "test"},
                "models": {"m1": {"name": "Mock One", "limit": {"context": 200000, "output": 32000}}}
            }}
        });
        std::fs::write(self.project.join("opencode.json"), serde_json::to_string_pretty(&config).unwrap()).unwrap();
    }

    /// Applies the world's tools to the registry that holds a copy of them.
    fn sync_tools(&self) {
        let world = self.world.lock();
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(Note(self.world.clone(), self.project.clone())),
            Arc::new(Wait(self.world.clone(), self.engine_slot.clone())),
        ];
        for name in &world.order {
            if let Some(tool) = world.tools.get(name) {
                tools.push(Arc::new(Registered(tool.clone())));
            }
        }
        *self.engine.extra_tools.lock() = tools;
    }

    /// Reloads the location's configuration and waits for the connected servers.
    async fn reload(&self) {
        self.configure();
        let location = self.engine.reload_location(&self.directory()).await.unwrap();
        let manager = self.engine.mcp(&location).await;
        let names: Vec<String> = self.world.lock().mcp.keys().cloned().collect();
        for name in names {
            manager.wait_ready(&name).await.unwrap();
        }
    }

    async fn manager(&self) -> Arc<oc_mcp::manager::McpManager> {
        let location = self.engine.location(&self.directory()).await.unwrap();
        self.engine.mcp(&location).await
    }

    /// Stops this process and starts another over the same database, as a server restart does.
    async fn restart(&mut self) {
        self.manager().await.shutdown().await;
        self.configure();
        let (app, engine) = Self::process(&self.dir, &self.world, &self.engine_slot);
        self.app = app;
        self.engine = engine;
        self.sync_tools();
    }

    async fn create_session(&self) -> String {
        self.app
            .sessions
            .create(CreateInput { location: Some(LocationRef { directory: self.directory(), workspace_id: None }), ..Default::default() })
            .await
            .unwrap()
            .id
    }

    async fn run(&self, kind: Kind, session: &str) -> Result<(), String> {
        *self.servers.provider.tag.lock() = Some((kind, session.to_string()));
        let run = tokio::time::timeout(Duration::from_secs(120), self.app.coordinator().run(session)).await;
        *self.servers.provider.tag.lock() = None;
        // A compaction with nothing to summarize never asks for its summary: the next run starts from a clean queue.
        self.servers.provider.turns.lock().clear();
        run.map(|_| ()).map_err(|_| format!("the session {session} didn't go idle"))
    }

    /// Admits one prompt and runs the session until it goes idle, the first model call answered with `first`.
    async fn step(&self, session: &str, text: &str, first: Option<Vec<Value>>) -> Result<(), String> {
        self.sync_tools();
        if let Some(first) = first {
            self.servers.provider.turns.lock().push_back(first);
        }
        self.app.sessions.prompt(session, PromptInput { text: text.into(), ..Default::default() }).await.map_err(|e| e.to_string())?;
        self.run(Kind::Step, session).await
    }

    async fn compact(&self, session: &str) -> Result<(), String> {
        self.sync_tools();
        self.servers.provider.turns.lock().push_back(text_turn("## Objective\n- summary"));
        self.app.sessions.compact(session, None).await.map_err(|e| e.to_string())?;
        self.run(Kind::Compaction, session).await
    }

    /// Every request the provider saw since the last call.
    fn drain(&self) -> Vec<Recorded> {
        std::mem::take(&mut *self.servers.provider.pending.lock())
    }

    /// Where the session's instruction epoch starts: a compaction moves it.
    fn epoch(&self, session: &str) -> Option<i64> {
        oc_core::instruction_state::epoch_start(&self.app.db, session).unwrap()
    }

    fn messages(&self, session: &str) -> Vec<(i64, Message)> {
        self.app.db.session_messages(session).unwrap()
    }

    /// Instruction notices recorded for a session: (seq, text, delta).
    fn notices(&self, session: &str) -> Vec<(i64, String, Map<String, Value>)> {
        self.messages(session)
            .into_iter()
            .filter_map(|(seq, m)| match m {
                Message::System { metadata: Some(metadata), text, .. } if metadata.get("notice") == Some(&json!("instructions")) => {
                    let delta = metadata.get("instructionDelta").and_then(Value::as_object).cloned().unwrap_or_default();
                    Some((seq, text, delta))
                }
                _ => None,
            })
            .collect()
    }

    /// The Persistent mode reminders recorded for a session, oldest first.
    fn reminders(&self, session: &str) -> Vec<String> {
        self.messages(session)
            .into_iter()
            .filter_map(|(_, m)| match m {
                Message::Synthetic { metadata: Some(metadata), text, .. } if metadata.contains_key(oc_core::openai_persistent::REMINDER) => Some(text),
                _ => None,
            })
            .collect()
    }

    /// Whether Persistent mode's instruction entry is set on a session.
    fn persistent(&self, session: &str) -> bool {
        oc_core::instruction_entry::list(&self.app.db, session, false).unwrap().iter().any(|(key, _, _)| key == oc_core::openai_persistent::KEY)
    }

    fn entry(&self, session: &str, key: &str, value: Option<&str>) {
        match value {
            Some(value) => oc_core::instruction_entry::put(&self.app.db, session, key, &Value::String(value.into())).unwrap(),
            None => oc_core::instruction_entry::remove(&self.app.db, session, key).unwrap(),
        }
    }

    fn user_message(&self, session: &str, text: &str) -> String {
        self.messages(session)
            .into_iter()
            .find_map(|(_, m)| matches!(&m, Message::User { text: t, .. } if t == text).then(|| m.id().to_string()))
            .unwrap_or_else(|| panic!("no user message {text:?}"))
    }

    /// Forks before the user message holding `text`.
    fn fork(&self, session: &str, text: &str) -> String {
        let before = self.user_message(session, text);
        self.app.sessions.fork(session, Some(&before)).unwrap().id
    }

    /// Reverts to before the user message holding `text`, and commits it.
    fn revert(&self, session: &str, text: &str) {
        let to = self.user_message(session, text);
        let revert = oc_schema::types::Revert { message_id: to.clone(), part_id: None, snapshot: None, files: None };
        self.app.bus.commit_one(SessionEvent::RevertStaged { session_id: session.into(), revert }).unwrap();
        self.app.sessions.revert_commit_now(session).unwrap();
    }

    /// Compares what the model was shown in `request` with a fresh read of the session's instruction sources: the
    /// baseline it carries plus the update notices it carries, folded in order, against the truth now.
    async fn audit(&self, session: &str, request: &Recorded) -> Vec<Issue> {
        use rusqlite::OptionalExtension;
        let name = "view-equals-truth";
        let mut issues: Vec<Issue> = Vec::new();
        let selected = match self.engine.select(session).await {
            Ok(selected) => selected,
            Err(error) => return vec![(name, format!("no selection: {error}"))],
        };
        let state: Option<(i64, String)> = self
            .app
            .db
            .with(|c| {
                c.query_row("SELECT epoch_start, initial_values FROM instruction_state WHERE session_id = ?", [session], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
            })
            .unwrap();
        let Some((epoch_start, initial)) = state else { return vec![(name, "no instruction state after a step".into())] };
        let baseline = oc_core::instruction_state::initial(&self.app.bus, session, &selected.sources).unwrap();
        let system: Vec<String> = request.messages().iter().take_while(|m| m["role"] == "system").map(content).collect();
        if !baseline.is_empty() && !system.join("\n").contains(&baseline) {
            issues.push((name, "the request's baseline is not the stored epoch baseline".into()));
        }

        let notices: Vec<_> = self.notices(session).into_iter().filter(|(seq, _, _)| *seq >= epoch_start).collect();
        let shown = updates(request.messages());
        let mut folded: Map<String, Value> = serde_json::from_str(&initial).unwrap();
        let mut next = 0;
        for text in &shown {
            let Some(index) = notices.iter().enumerate().position(|(i, (_, t, _))| i >= next && t == text) else { continue };
            for (seq, _, _) in &notices[next..index] {
                issues.push((name, format!("notice at seq {seq} is not in the request")));
            }
            for (key, hash) in &notices[index].2 {
                if hash.as_str() == Some(oc_core::instructions::REMOVED) {
                    folded.shift_remove(key);
                } else {
                    folded.insert(key.clone(), hash.clone());
                }
            }
            next = index + 1;
        }
        for (seq, _, _) in &notices[next.min(notices.len())..] {
            issues.push((name, format!("notice at seq {seq} is not in the request")));
        }

        // A source may change without anything the model could see changing (an agent losing instructions while
        // still selected). Such a difference is not drift, so compare what the source would say about it.
        let blob = |hash: &str| -> Option<Value> {
            self.app
                .db
                .with(|c| c.query_row("SELECT value FROM instruction_blob WHERE hash = ?", [hash], |r| r.get::<_, Option<String>>(0)).optional())
                .unwrap()
                .flatten()
                .and_then(|v| serde_json::from_str(&v).ok())
        };
        for source in selected.sources.iter() {
            let truth = match &source.read {
                oc_core::instructions::Read::Unavailable => continue,
                oc_core::instructions::Read::Removed => None,
                oc_core::instructions::Read::Value(v) => Some(v),
            };
            let seen = folded.get(&source.key).and_then(Value::as_str);
            let same = match truth {
                None => seen.is_none(),
                Some(truth) => seen == Some(oc_core::instructions::hash(truth).as_str()),
            };
            if same {
                continue;
            }
            let before = seen.and_then(blob);
            let text = match (truth, &before) {
                (None, None) => None,
                (None, Some(before)) => (source.removed)(before),
                (Some(truth), None) => (source.initial)(truth),
                (Some(truth), Some(before)) => (source.changed)(before, truth),
            };
            if text.is_none_or(|t| t.is_empty()) {
                continue;
            }
            issues.push((
                name,
                format!(
                    "{}: the model holds {}, the source reads {}",
                    source.key,
                    seen.map_or("nothing".into(), |s| s[..8.min(s.len())].to_string()),
                    truth.map_or("nothing".into(), |t| oc_core::instructions::hash(t)[..8].to_string()),
                ),
            ));
        }
        for key in folded.keys() {
            if !selected.sources.iter().any(|s| &s.key == key) {
                issues.push((name, format!("{key}: the model holds a source that no longer exists")));
            }
        }
        issues
    }
}

fn content(m: &Value) -> String {
    match &m["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The `<system-update>` blocks the request carries, in order, as the text each wraps.
fn updates(messages: &[Value]) -> Vec<String> {
    const OPEN: &str = "<system-update>\n";
    const CLOSE: &str = "\n</system-update>";
    let mut out = Vec::new();
    for message in messages.iter().skip_while(|m| m["role"] == "system") {
        let mut rest = content(message);
        while let Some(start) = rest.find(OPEN) {
            let after = &rest[start + OPEN.len()..];
            let Some(end) = after.find(CLOSE) else { break };
            out.push(after[..end].replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&"));
            rest = after[end + CLOSE.len()..].to_string();
        }
    }
    out
}

/// The messages as one stream, in the order a provider reads them. Providers cache a token prefix, so text appended
/// to the last message already sent (two adjacent notices merged into one user message) keeps the cache, and the
/// comparison is on this stream rather than on whole messages.
fn flatten(messages: &[Value]) -> String {
    messages
        .iter()
        .map(|message| {
            let mut rest = message.as_object().cloned().unwrap_or_default();
            let role = rest.shift_remove("role").and_then(|r| r.as_str().map(str::to_string)).unwrap_or_default();
            let parts: Vec<String> = match rest.shift_remove("content") {
                Some(Value::String(s)) => vec![s],
                Some(Value::Array(parts)) => parts.iter().map(part).collect(),
                Some(other) => vec![other.to_string()],
                None => vec![Value::Null.to_string()],
            };
            format!("\u{0}{role}\u{1}{}\u{1}{}", Value::Object(rest), parts.join("\u{2}"))
        })
        .collect()
}

fn part(value: &Value) -> String {
    match value.get("text").and_then(Value::as_str) {
        Some(text) => format!("{}:{text}", value.get("type").and_then(Value::as_str).unwrap_or("undefined")),
        None => value.to_string(),
    }
}

fn common_prefix(left: &str, right: &str) -> usize {
    left.char_indices().zip(right.chars()).find(|((_, a), b)| a != b).map(|((i, _), _)| i).unwrap_or(left.len().min(right.len()))
}

/// The index of the request message that carries a user prompt.
fn index_of_prompt(request: &Recorded, prompt: &str) -> usize {
    let carries = |m: &Value| match &m["content"] {
        Value::String(s) => s == prompt || s.starts_with(&format!("{prompt}\n")),
        Value::Array(parts) => parts.iter().any(|p| p["text"].as_str() == Some(prompt)),
        _ => false,
    };
    request.messages().iter().position(|m| m["role"] == "user" && carries(m)).unwrap_or(request.messages().len())
}

fn snippet(s: &str, at: usize) -> String {
    let mut from = at.saturating_sub(80);
    while !s.is_char_boundary(from) {
        from -= 1;
    }
    let mut to = (at + 160).min(s.len());
    while !s.is_char_boundary(to) {
        to += 1;
    }
    format!("{:?}", &s[from..to])
}

// ------------------------------------------------------------------------------------------------ the model

#[derive(Clone, Debug)]
enum Act {
    Step { session: usize },
    NoteStep { session: usize },
    WaitStep { session: usize },
    Persistent { session: usize, on: bool },
    AddTool { tool: String, namespace: Option<String>, pinned: bool },
    RemoveTool { tool: String },
    Pin { tool: String, pinned: bool },
    DescribeTool { tool: String },
    AttachMcp { server: String },
    DetachMcp { server: String },
    McpInstructions { server: String },
    McpFlap { server: String },
    AgentsMd { content: Option<String> },
    Entry { session: usize, value: Option<String> },
    SwitchAgent { session: usize, agent: &'static str },
    NextDay,
    HoursPass,
    ToggleCodeMode,
    Compact { session: usize },
    Fork { session: usize, at: usize },
    Revert { session: usize, at: usize },
    Restart,
    ReorderPlugins,
}

/// What the test tracks per session; everything else it reads from the app.
struct Tracked {
    id: String,
    /// User prompts still in the session's history, in order.
    prompts: Vec<String>,
    /// The last step request the session sent.
    last: Option<Recorded>,
    /// Sources a world change since the last step may have changed.
    dirty: BTreeSet<String>,
    /// Why the next request may rebuild its prefix, and from which message on.
    rebuild: Option<(&'static str, usize)>,
    /// The next request may change its tool definitions: the set of directly callable tools changed.
    tools_changed: bool,
    /// A process restarted since the last step.
    restarted: bool,
    /// The parent's last request when this session was forked, and the prompt it was forked before, until its first
    /// step.
    forked_from: Option<(Option<Recorded>, String)>,
    /// The date on the session clock when the session last stepped.
    date: Option<String>,
    /// How many of `prompts` came before the session's last compaction, while it stands.
    compacted: Option<usize>,
}

impl Tracked {
    fn new(id: String, prompts: Vec<String>) -> Tracked {
        Tracked { id, prompts, last: None, dirty: BTreeSet::new(), rebuild: None, tools_changed: false, restarted: false, forked_from: None, date: None, compacted: None }
    }
}

struct Model<'s> {
    h: Harness<'s>,
    sessions: Vec<Tracked>,
    busts: BTreeMap<&'static str, usize>,
    prompts: usize,
    edits: usize,
    /// Prints what each step sent (a replay).
    verbose: bool,
}

impl<'s> Model<'s> {
    async fn open(seed: u64, servers: &'s Servers, dir: PathBuf) -> Model<'s> {
        let h = Harness::open(seed, servers, dir).await;
        let id = h.create_session().await;
        Model { h, sessions: vec![Tracked::new(id, Vec::new())], busts: BTreeMap::new(), prompts: 0, edits: 0, verbose: false }
    }

    fn touch(&mut self, keys: &[&str], tools: bool) {
        for session in &mut self.sessions {
            session.dirty.extend(keys.iter().map(|k| k.to_string()));
            if tools {
                session.tools_changed = true;
            }
        }
    }

    fn restarted(&mut self) {
        for session in &mut self.sessions {
            session.restarted = true;
        }
    }

    fn choices(&self) -> Vec<(Act, u32)> {
        let world = self.h.world.lock();
        let mut out = Vec::new();
        for (index, session) in self.sessions.iter().enumerate() {
            out.push((Act::Step { session: index }, if index == 0 { 24 } else { 8 }));
            out.push((Act::NoteStep { session: index }, 3));
            out.push((Act::WaitStep { session: index }, 3));
            out.push((Act::Persistent { session: index, on: true }, 3));
            out.push((Act::Persistent { session: index, on: false }, 1));
            if session.last.is_some() {
                out.push((Act::Compact { session: index }, 1));
            }
            for agent in AGENTS {
                out.push((Act::SwitchAgent { session: index, agent }, 1));
            }
            out.push((Act::Entry { session: index, value: Some(format!("Ticket {}.", self.edits % 3)) }, 1));
            out.push((Act::Entry { session: index, value: None }, 1));
            if session.prompts.len() > 1 && self.sessions.len() < 3 {
                let at = session.prompts.len() - 1;
                out.push((Act::Fork { session: index, at }, 1));
                out.push((Act::Revert { session: index, at }, 1));
            }
        }
        for name in TOP_TOOLS {
            if !world.tools.contains_key(name) {
                for pinned in [true, false] {
                    out.push((Act::AddTool { tool: name.into(), namespace: None, pinned }, 2));
                }
            }
        }
        for (namespace, name) in NAMESPACED {
            if !world.tools.contains_key(name) {
                for pinned in [true, false] {
                    out.push((Act::AddTool { tool: name.into(), namespace: Some(namespace.into()), pinned }, 2));
                }
            }
        }
        for tool in world.tools.values() {
            out.push((Act::RemoveTool { tool: tool.name.clone() }, 1));
            out.push((Act::Pin { tool: tool.name.clone(), pinned: !tool.pinned }, 2));
            out.push((Act::DescribeTool { tool: tool.name.clone() }, 1));
        }
        for (server, _) in SERVERS {
            if !world.mcp.contains_key(server) {
                out.push((Act::AttachMcp { server: server.into() }, 2));
            }
        }
        for (server, _) in SERVERS {
            if world.mcp.contains_key(server) {
                out.push((Act::DetachMcp { server: server.into() }, 1));
                out.push((Act::McpInstructions { server: server.into() }, 1));
                out.push((Act::McpFlap { server: server.into() }, 2));
            }
        }
        out.push((Act::AgentsMd { content: Some(format!("Follow rule {}.", self.edits + 1)) }, 2));
        if world.agents_md.is_some() {
            out.push((Act::AgentsMd { content: None }, 1));
        }
        out.push((Act::NextDay, 1));
        out.push((Act::HoursPass, 1));
        out.push((Act::ToggleCodeMode, 1));
        out.push((Act::Restart, 2));
        out.push((Act::ReorderPlugins, 1));
        out
    }

    fn advance(&self, ms: i64) {
        self.h.world.lock().offset += ms;
        self.h.engine.idle.advance(ms);
    }

    async fn act(&mut self, action: &Act) -> Result<Vec<Issue>, String> {
        let mut issues = Vec::new();
        let mut busts = Vec::new();
        match action {
            Act::Step { session: index } | Act::NoteStep { session: index } | Act::WaitStep { session: index } => {
                let index = *index;
                self.prompts += 1;
                let text = format!("prompt {}", self.prompts);
                let id = self.sessions[index].id.clone();
                let before = self.h.notices(&id).len();
                let reminders_before = self.h.reminders(&id).len();
                // The date may have moved with the wall clock, too.
                let today = date(self.h.now());
                if self.sessions[index].date.as_ref().is_some_and(|d| *d != today) {
                    self.sessions[index].dirty.insert("core/date".into());
                }
                let call = format!("call-{}", text.replace(' ', "-"));
                let first = match action {
                    Act::NoteStep { .. } => {
                        // The tool call edits AGENTS.md between the turn's two model calls.
                        self.touch(&["core/instructions"], false);
                        Some(tool_turn(&call, "note", json!({"text": format!("Noted in turn {}.", self.prompts)})))
                    }
                    Act::WaitStep { .. } => {
                        // Long enough between the turn's two model calls to renew a Persistent deadline, and maybe roll
                        // the date.
                        self.touch(&["core/date"], false);
                        Some(tool_turn(&call, "wait", json!({"hours": 13})))
                    }
                    _ => None,
                };
                self.h.step(&id, &text, first).await?;
                let session = &mut self.sessions[index];
                session.prompts.push(text);
                let requests: Vec<Recorded> = self.h.drain().into_iter().filter(|r| r.kind == Kind::Step && r.session == id).collect();
                for request in &requests {
                    let (found, rebuilt) = compare(session, request);
                    issues.extend(found);
                    busts.extend(rebuilt);
                    session.last = Some(request.clone());
                }
                if self.verbose {
                    eprintln!("  {} model calls; new notices:", requests.len());
                    for (seq, text, _) in self.h.notices(&id).into_iter().skip(before) {
                        eprintln!("    {seq}: {}", text.lines().next().unwrap_or_default());
                    }
                }
                for (_, text, delta) in self.h.notices(&id).into_iter().skip(before) {
                    let unexpected: Vec<&String> = delta.keys().filter(|key| !session.dirty.contains(*key)).collect();
                    if !unexpected.is_empty() {
                        issues.push((
                            if session.restarted { "restart-determinism" } else { "no-op-silence" },
                            format!(
                                "notice for {} after nothing they read changed: {}",
                                unexpected.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", "),
                                text.chars().take(200).collect::<String>()
                            ),
                        ));
                    }
                }
                if let Some(last) = requests.last() {
                    issues.extend(self.h.audit(&id, last).await);
                }
                let added: Vec<String> = self.h.reminders(&id).into_iter().skip(reminders_before).collect();
                issues.extend(self.check_reminders(index, &requests, &added, matches!(action, Act::WaitStep { .. })));
                let today = date(self.h.now());
                let session = &mut self.sessions[index];
                session.dirty.clear();
                session.tools_changed = false;
                session.restarted = false;
                session.rebuild = None;
                session.forked_from = None;
                session.date = Some(today);
            }
            Act::AddTool { tool, namespace, pinned } => {
                let code_mode = {
                    let mut world = self.h.world.lock();
                    world.tools.insert(
                        tool.clone(),
                        CodeTool { name: tool.clone(), namespace: namespace.clone(), pinned: *pinned, description: format!("The {tool} tool.") },
                    );
                    world.order.push(tool.clone());
                    world.code_mode
                };
                self.touch(&["core/codemode"], !code_mode);
            }
            Act::RemoveTool { tool } => {
                let code_mode = {
                    let mut world = self.h.world.lock();
                    world.tools.remove(tool);
                    world.order.retain(|name| name != tool);
                    world.code_mode
                };
                self.touch(&["core/codemode"], !code_mode);
            }
            Act::Pin { tool, pinned } => {
                self.h.world.lock().tools.get_mut(tool).unwrap().pinned = *pinned;
                self.touch(&["core/codemode"], false);
            }
            Act::DescribeTool { tool } => {
                self.edits += 1;
                let code_mode = {
                    let mut world = self.h.world.lock();
                    world.tools.get_mut(tool).unwrap().description = format!("The {tool} tool, revision {}.", self.edits);
                    world.code_mode
                };
                self.touch(&["core/codemode"], !code_mode);
            }
            Act::AttachMcp { server } => {
                let code_mode = {
                    let mut world = self.h.world.lock();
                    let tools = SERVERS.iter().find(|(name, _)| name == server).unwrap().1.iter().map(|t| t.to_string()).collect();
                    world.mcp.insert(server.clone(), McpServer { instructions: format!("Use {server} for {server} work."), tools, generation: 0 });
                    world.order.push(server.clone());
                    world.code_mode
                };
                self.h.reload().await;
                self.touch(&["core/codemode", "core/mcp-guidance"], !code_mode);
            }
            Act::DetachMcp { server } => {
                let code_mode = {
                    let mut world = self.h.world.lock();
                    world.mcp.remove(server);
                    world.order.retain(|name| name != server);
                    world.code_mode
                };
                self.h.reload().await;
                self.touch(&["core/codemode", "core/mcp-guidance"], !code_mode);
            }
            Act::McpInstructions { server } => {
                self.edits += 1;
                self.h.world.lock().mcp.get_mut(server).unwrap().instructions = format!("Use {server} carefully, revision {}.", self.edits);
                // The server gives its instructions as it connects.
                let manager = self.h.manager().await;
                manager.disconnect(server).await.map_err(|e| e.to_string())?;
                manager.connect(server).await.map_err(|e| e.to_string())?;
                self.touch(&["core/mcp-guidance"], false);
            }
            Act::McpFlap { server } => {
                // Disconnects and reconnects between two steps; no step sees it down.
                let manager = self.h.manager().await;
                manager.disconnect(server).await.map_err(|e| e.to_string())?;
                self.h.world.lock().mcp.get_mut(server).unwrap().generation += 1;
                manager.connect(server).await.map_err(|e| e.to_string())?;
            }
            Act::AgentsMd { content } => {
                let path = self.h.project.join("AGENTS.md");
                match content {
                    Some(content) => std::fs::write(&path, content).unwrap(),
                    None => std::fs::remove_file(&path).unwrap(),
                }
                self.h.world.lock().agents_md = content.clone();
                self.touch(&["core/instructions"], false);
            }
            Act::Entry { session, value } => {
                let session = &mut self.sessions[*session];
                self.h.entry(&session.id, "ticket", value.as_deref());
                session.dirty.insert("api/ticket".into());
            }
            Act::Persistent { session, on } => {
                let session = &mut self.sessions[*session];
                self.h.entry(&session.id, oc_core::openai_persistent::KEY, on.then_some("Persistent mode is active."));
                session.dirty.insert(format!("api/{}", oc_core::openai_persistent::KEY));
            }
            Act::SwitchAgent { session, agent } => {
                let code_mode = self.h.world.lock().code_mode;
                let session = &mut self.sessions[*session];
                self.h.app.sessions.switch_agent(&session.id, agent).map_err(|e| e.to_string())?;
                // Plan denies edit: a catalog update in Code Mode, a different set of direct tools without it.
                session.dirty.extend(["core/agent".to_string(), "core/codemode".to_string()]);
                if !code_mode {
                    session.tools_changed = true;
                }
            }
            Act::NextDay => {
                self.advance(24 * HOUR);
                self.touch(&["core/date"], false);
            }
            Act::HoursPass => {
                let before = date(self.h.now());
                self.advance(5 * HOUR);
                if date(self.h.now()) != before {
                    self.touch(&["core/date"], false);
                }
            }
            Act::ToggleCodeMode => {
                {
                    let mut world = self.h.world.lock();
                    world.code_mode = !world.code_mode;
                }
                // The agents' permissions change, which only takes effect when the configuration loads again.
                self.h.restart().await;
                self.touch(&["core/codemode", "core/mcp-guidance"], true);
                self.restarted();
            }
            Act::Compact { session } => {
                let id = self.sessions[*session].id.clone();
                let before = self.h.epoch(&id);
                self.h.compact(&id).await?;
                self.h.drain();
                // A compaction replaces the history before it with a summary: the one rebuild the contract allows.
                let tracked = &mut self.sessions[*session];
                tracked.rebuild = Some(("compaction", 0));
                if self.h.epoch(&id) != before {
                    tracked.compacted = Some(tracked.prompts.len());
                }
            }
            Act::Fork { session, at } => {
                let parent = &self.sessions[*session];
                let before = parent.prompts[*at].clone();
                let id = self.h.fork(&parent.id, &before);
                let mut child = Tracked::new(id.clone(), parent.prompts[..*at].to_vec());
                child.forked_from = Some((parent.last.clone(), before));
                // The fork starts from the parent's instructions at the boundary: updates the parent got after it may
                // be sent.
                let copied: BTreeSet<i64> = self.h.notices(&id).into_iter().map(|(seq, _, _)| seq).collect();
                for (seq, _, delta) in self.h.notices(&parent.id) {
                    if !copied.contains(&seq) {
                        child.dirty.extend(delta.keys().cloned());
                    }
                }
                child.dirty.extend(parent.dirty.iter().cloned());
                child.tools_changed = parent.tools_changed;
                child.date = parent.date.clone();
                // Before the parent's last compaction the parent's state at the boundary is gone, so the fork starts
                // from the newest instructions with the copied notices hidden (2.6.4 `projectFork`): its baseline is
                // rendered fresh, as after a compaction.
                match parent.compacted {
                    Some(n) if *at < n => child.rebuild = Some(("compaction", 0)),
                    compacted => child.compacted = compacted,
                }
                self.sessions.push(child);
            }
            Act::Revert { session, at } => {
                let tracked = &mut self.sessions[*session];
                let target = tracked.prompts[*at].clone();
                let notices = self.h.notices(&tracked.id);
                self.h.revert(&tracked.id, &target);
                let kept: BTreeSet<i64> = self.h.notices(&tracked.id).into_iter().map(|(seq, _, _)| seq).collect();
                // Updates the revert removed may be sent again; nothing else may.
                for (seq, _, delta) in notices {
                    if !kept.contains(&seq) {
                        tracked.dirty.extend(delta.keys().cloned());
                    }
                }
                tracked.prompts.truncate(*at);
                // A fork reverted before its first step resends less of its parent's history.
                if let Some((_, before)) = &mut tracked.forked_from {
                    *before = target.clone();
                }
                if let Some(last) = &tracked.last {
                    tracked.rebuild = Some(("revert", index_of_prompt(last, &target)));
                }
                // A revert past the last compaction brings back the history it summarized and drops the baseline it
                // started (`InstructionState.rewind`), so the next step renders a fresh one, as after a compaction.
                if tracked.compacted.is_some_and(|n| *at < n) {
                    tracked.compacted = None;
                    tracked.rebuild = Some(("compaction", 0));
                }
            }
            Act::Restart => {
                self.h.restart().await;
                self.restarted();
            }
            Act::ReorderPlugins => {
                {
                    let mut world = self.h.world.lock();
                    if !world.order.is_empty() {
                        world.order.rotate_left(1);
                    }
                }
                self.h.restart().await;
                self.restarted();
            }
        }
        for bust in busts {
            *self.busts.entry(bust).or_default() += 1;
        }
        Ok(issues)
    }

    /// Persistent mode's reminders: a bounded number per model call, a deadline and the time in every Persistent
    /// request of the main session, a renewal when a turn outlives half the budget, and only the off notice once it
    /// is off.
    fn check_reminders(&self, index: usize, requests: &[Recorded], added: &[String], waited: bool) -> Vec<Issue> {
        let mut issues: Vec<Issue> = Vec::new();
        if added.len() > 2 * requests.len() + 1 {
            issues.push(("reminders-bounded", format!("{} reminders for {} model calls: {added:?}", added.len(), requests.len())));
        }
        if !self.h.persistent(&self.sessions[index].id) {
            if added.iter().any(|text| text != OFF) {
                issues.push(("reminders-off", format!("reminders while Persistent is off: {added:?}")));
            }
            return issues;
        }
        // Forks are separate sessions held to the same rules; the main session is the one known to be a root.
        if index != 0 {
            return issues;
        }
        for request in requests {
            let sent = flatten(request.messages());
            if !sent.contains("The task deadline is") || !sent.contains("current_time_reminder") {
                issues.push(("reminders-visible", "a Persistent request has no deadline or time reminder".into()));
            }
        }
        if waited && !added.iter().any(|text| text.contains("This replaces the previous task deadline.")) {
            issues.push(("reminders-renewed", format!("no renewal after 13 hours: {added:?}")));
        }
        issues
    }
}

/// Checks that `request` resends the session's previous request byte for byte, except where a rebuild is allowed.
fn compare(session: &Tracked, request: &Recorded) -> (Vec<Issue>, Vec<&'static str>) {
    let mut issues: Vec<Issue> = Vec::new();
    let mut busts = Vec::new();
    let fork = session.forked_from.as_ref();
    let previous = match fork {
        Some((last, _)) => last.as_ref(),
        None => session.last.as_ref(),
    };
    let Some(previous) = previous else { return (issues, busts) };
    let keep = match (fork, session.rebuild) {
        (Some((_, before)), _) => index_of_prompt(previous, before),
        (None, Some((_, keep))) => keep,
        (None, None) => previous.messages().len(),
    };
    let name = if session.restarted { "restart-determinism" } else { "prefix-stable" };
    let label = if fork.is_some() { "the fork's first request" } else { "the next request" };
    let tools_changed = previous.tools() != request.tools();
    if tools_changed {
        if session.tools_changed {
            busts.push("tool definitions");
        } else {
            issues.push((name, format!("{label} changed the tool definitions")));
        }
    }
    // The system prompt names the direct tools, so it changes with them; the conversation after it may not.
    let from = |messages: &[Value]| {
        if tools_changed && session.tools_changed {
            messages.iter().position(|m| m["role"] != "system").unwrap_or(messages.len())
        } else {
            0
        }
    };
    let messages = previous.messages();
    let sent = flatten(&messages[from(messages).min(keep)..keep.min(messages.len())]);
    let next = flatten(&request.messages()[from(request.messages())..]);
    if !next.starts_with(&sent) {
        if session.rebuild.is_some_and(|(reason, _)| reason == "compaction") {
            busts.push("compaction");
        } else {
            let at = common_prefix(&sent, &next);
            issues.push((name, format!("{label} changed bytes already sent, at {at} of {}: {} -> {}", sent.len(), snippet(&sent, at), snippet(&next, at))));
        }
    }
    (issues, busts)
}

// ------------------------------------------------------------------------------------------------ seeds

/// SplitMix64: a small seeded generator, so a failure replays from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn pick(&mut self, choices: Vec<(Act, u32)>) -> Act {
        let total: u64 = choices.iter().map(|(_, w)| *w as u64).sum();
        let mut roll = self.next() % total;
        for (act, weight) in choices {
            if roll < weight as u64 {
                return act;
            }
            roll -= weight as u64;
        }
        unreachable!()
    }
}

/// Runs one seed; on a failure, the actions that led to it and what broke.
async fn run_seed(seed: u64, servers: &Servers, root: &Path, verbose: bool) -> Result<BTreeMap<&'static str, usize>, String> {
    let mut model = Model::open(seed, servers, root.join(format!("seed-{seed}"))).await;
    model.verbose = verbose;
    let mut rng = Rng(seed);
    let mut trace = Vec::new();
    for _ in 0..MAX_STEPS {
        let action = rng.pick(model.choices());
        if verbose {
            eprintln!("seed {seed}: {action:?}");
        }
        trace.push(format!("{action:?}"));
        let failed = |issues: String| format!("seed {seed} failed (replay with OCD_TEAR_SEED={seed}):\n  {}\n{issues}", trace.join("\n  "));
        let at = Instant::now();
        let issues = model.act(&action).await.map_err(&failed)?;
        if verbose {
            eprintln!("  {:.2?}", at.elapsed());
        }
        if !issues.is_empty() {
            return Err(failed(issues.iter().map(|(name, detail)| format!("{name}: {detail}")).collect::<Vec<_>>().join("\n")));
        }
    }
    model.h.manager().await.shutdown().await;
    *servers.mcp.seed.lock() = None;
    let dir = model.h.dir.clone();
    let busts = std::mem::take(&mut model.busts);
    drop(model);
    let _ = std::fs::remove_dir_all(dir);
    Ok(busts)
}

fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok())
}

async fn tear(seconds: Option<u64>) {
    // SAFETY: set before anything reads them; this binary's tests run one at a time (`LOCK`).
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_DISABLE_FILEWATCHER", "1");
        std::env::remove_var("OPENCODE_FLAGS");
    }
    let root = std::env::temp_dir().join(format!("oc-prompt-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let root = oc_util::fs::canonicalize(&root).unwrap();
    let servers = servers().await;
    let started = Instant::now();
    let (seeds, verbose): (Box<dyn Iterator<Item = u64>>, bool) = match env_u64("OCD_TEAR_SEED") {
        Some(seed) => (Box::new(std::iter::once(seed)), true),
        None => match seconds.or_else(|| env_u64("OCD_TEAR_SECONDS")) {
            Some(_) => (Box::new(1..), false),
            None => match env_u64("OCD_TEAR_SEEDS") {
                Some(n) => (Box::new(1..=n), false),
                None => (Box::new(DEFAULT_SEEDS.into_iter()), false),
            },
        },
    };
    let deadline = seconds.or_else(|| env_u64("OCD_TEAR_SECONDS")).filter(|_| env_u64("OCD_TEAR_SEED").is_none()).map(Duration::from_secs);
    let mut runs = 0;
    let mut busts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for seed in seeds {
        if deadline.is_some_and(|d| started.elapsed() >= d) {
            break;
        }
        match run_seed(seed, &servers, &root, verbose).await {
            Ok(counted) => {
                for (bust, n) in counted {
                    *busts.entry(bust).or_default() += n;
                }
            }
            Err(failure) => panic!("{failure}"),
        }
        runs += 1;
    }
    // Allowed rebuilds are counted, never failed.
    eprintln!("prompt-cache: {runs} seeds of {MAX_STEPS} actions in {:.1?}; allowed-rebuild {busts:?}", started.elapsed());
    let _ = std::fs::remove_dir_all(&root);
}

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instruction_updates_never_change_bytes_the_provider_already_cached() {
    let _guard = LOCK.lock().await;
    tear(None).await;
}

/// Upstream's `test:tear:long`: ten minutes of seeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "ten minutes of seeds; run with --ignored"]
async fn prompt_cache_long() {
    let _guard = LOCK.lock().await;
    tear(Some(env_u64("OCD_TEAR_SECONDS").unwrap_or(600))).await;
}
