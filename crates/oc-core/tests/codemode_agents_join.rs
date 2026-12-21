//! `codemode_agents` under `subagent_join` (2.6.4, #71470; opt-in in a release): an `agent()` wait and a worker's
//! `ask()` join the work their child owns (background shell, Code Mode, image, video and subagent jobs, pending
//! prompts in its subtree and active descendants) before reading anything, with no round cap; the reply is the final
//! text of every turn since the attempt's task prompt or since the ask; a persistent shell is not waited for and is
//! stopped on close or by `stop()`; a failed turn rejects at once; a retry reads only its own attempt; the task drops
//! the "wait for background work" line. `codemode-agents-e2e.test.ts` "subagent_join", against an OpenAI-compatible
//! mock provider. One test function: the scenarios share one engine (the XDG environment is process-wide), each on
//! its own sessions.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::{body::Body, response::Response, routing::post, Router};
use oc_core::job::StartInput;
use oc_core::{app::App, inbox::Scope, runner::Engine, session::{CreateInput, PromptInput}};
use oc_schema::message::{AssistantContent, ToolState};
use oc_schema::types::LocationRef;
use oc_schema::Message;
use oc_tools::host::{JobRecovery, JobStatus};
use oc_tools::tool::{DefinitionContext, ToolOptions};
use oc_tools::{Tool, ToolContext, ToolDefinition, ToolError, ToolResult};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify, Semaphore};

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

fn tool_call(id: &str, name: &str, args: &Value) -> Response {
    sse(&[
        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
    ])
}

fn text(text: &str) -> Response {
    sse(&[
        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
    ])
}

/// A text and a tool call in one step: narration before a call (`narrationThenTool`).
fn narrated(t: &str, id: &str, name: &str, args: &Value) -> Response {
    sse(&[
        json!({"id":"n","choices":[{"index":0,"delta":{"role":"assistant","content":t}}]}),
        json!({"id":"n","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]}}]}),
        json!({"id":"n","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
    ])
}

fn failure(message: &str) -> Response {
    let error = json!({"error": {"message": message, "type": "invalid_request_error"}});
    Response::builder().status(400).header("content-type", "application/json").body(Body::from(error.to_string())).unwrap()
}

/// One scripted model reply.
enum Step {
    Text(String),
    Tool(String, &'static str, Value),
    Narrated(String, String, &'static str, Value),
    Fail(String),
    /// Signals the notify, then never answers (until the request is dropped).
    Hang(Arc<Notify>),
}

fn t(s: &str) -> Step {
    Step::Text(s.into())
}

fn call(id: &str, name: &'static str, args: Value) -> Step {
    Step::Tool(id.into(), name, args)
}

/// The replies each model (one per agent) gives, in order; every request is recorded by model.
#[derive(Default)]
struct Script {
    steps: Mutex<HashMap<String, VecDeque<Step>>>,
    requests: Mutex<Vec<(String, String)>>,
}

impl Script {
    fn set(&self, model: &str, steps: Vec<Step>) {
        self.steps.lock().insert(model.into(), steps.into());
    }

    fn requests(&self, model: &str) -> Vec<String> {
        self.requests.lock().iter().filter(|(m, _)| m == model).map(|(_, b)| b.clone()).collect()
    }

    fn any(&self, needle: &str) -> bool {
        self.requests.lock().iter().any(|(_, b)| b.contains(needle))
    }
}

/// A test background job (`registerBackgroundTools`' `BackgroundJob`).
#[derive(Clone)]
struct Job {
    id: String,
    session_id: String,
    notification_id: String,
    release: Arc<Notify>,
    kind: String,
    command: String,
}

/// What the test tools share with a scenario.
struct Background {
    started: Mutex<Option<mpsc::UnboundedSender<Job>>>,
    /// The jobs of the `rounder` agent, whose scenario runs beside the others.
    rounds: Mutex<Option<mpsc::UnboundedSender<Job>>>,
    ready: Mutex<Arc<Semaphore>>,
    checkpoint: Mutex<Arc<Semaphore>>,
    count: AtomicUsize,
}

impl Default for Background {
    fn default() -> Self {
        Background {
            started: Mutex::new(None),
            rounds: Mutex::new(None),
            ready: Mutex::new(Arc::new(Semaphore::new(0))),
            checkpoint: Mutex::new(Arc::new(Semaphore::new(0))),
            count: AtomicUsize::new(0),
        }
    }
}

/// `bg_job`: starts a background job of the given kind owned by the calling session, running until released.
struct BgJob(Weak<App>, Arc<Background>);

#[async_trait]
impl Tool for BgJob {
    fn name(&self) -> &str {
        "bg_job"
    }
    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new(
            "bg_job",
            "Starts a test background job",
            json!({"type": "object", "properties": {"kind": {"type": "string"}, "persistent": {"type": "boolean"}, "command": {"type": "string"}}, "required": ["kind"]}),
        )
    }
    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let app = self.0.upgrade().ok_or_else(|| ToolError::new("gone"))?;
        let kind = input["kind"].as_str().unwrap_or("shell").to_string();
        let command = input["command"].as_str().unwrap_or("sleep 60").to_string();
        let persistent = kind == "shell" && input["persistent"] == json!(true);
        let session = ctx.session_id.clone();
        let nested = if kind == "subagent" {
            let child = app
                .sessions
                .create(CreateInput { parent_id: Some(session.clone()), title: Some("nested test".into()), agent: Some("reviewer".into()), ..Default::default() })
                .await
                .map_err(|e| ToolError::new(e.to_string()))?;
            Some(child.id)
        } else {
            None
        };
        let serial = self.1.count.fetch_add(1, Ordering::SeqCst) + 1;
        let id = nested.clone().unwrap_or_else(|| format!("{kind}_{serial}_{}", oc_schema::id::message()));
        let recovery = match kind.as_str() {
            "shell" => JobRecovery::Shell { session_id: session.clone(), shell_id: id.clone(), command: command.clone(), persistent: persistent.then_some(true) },
            "codemode" => JobRecovery::Codemode { session_id: session.clone(), job_id: id.clone() },
            "image" => JobRecovery::Image { session_id: session.clone(), path: "/tmp/out.png".into(), model: "test/image".into() },
            "video" => JobRecovery::Video { session_id: session.clone(), path: "/tmp/out.mp4".into(), video_id: id.clone() },
            _ => JobRecovery::Subagent {
                parent_session_id: session.clone(),
                child_session_id: id.clone(),
                agent: "reviewer".into(),
                description: "nested test".into(),
                outstanding: None,
                after_seq: None,
            },
        };
        let notification_id = oc_schema::id::message();
        let release = Arc::new(Notify::new());
        let gate = release.clone();
        app.jobs.start_input(StartInput {
            id: id.clone(),
            kind: kind.clone(),
            title: Some(command.clone()),
            metadata_session: Some(session.clone()),
            recovery: Some(recovery),
            notification_id: Some(notification_id.clone()),
            background: true,
            run: Box::pin(async move {
                gate.notified().await;
                Ok("done".to_string())
            }),
        });
        let job = Job { id: id.clone(), session_id: session, notification_id, release, kind: kind.clone(), command };
        if ctx.agent == ROUNDER {
            if let Some(rounds) = self.1.rounds.lock().as_ref() {
                let _ = rounds.send(job);
            }
        } else {
            if let Some(started) = self.1.started.lock().as_ref() {
                let _ = started.send(job);
            }
            self.1.ready.lock().add_permits(1000);
        }
        Ok(ToolResult::text(format!("Started background {kind}: {id}")))
    }
}

/// `wait_bg` (a background job has started) and `wait_checkpoint` (the test released the checkpoint).
struct Wait(&'static str, Arc<Background>);

#[async_trait]
impl Tool for Wait {
    fn name(&self) -> &str {
        self.0
    }
    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new(self.0, "Waits for the test", json!({"type": "object", "properties": {}}))
    }
    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let gate = if self.0 == "wait_bg" { self.1.ready.lock().clone() } else { self.1.checkpoint.lock().clone() };
        let _permit = gate.acquire().await.map_err(|e| ToolError::new(e.to_string()))?;
        Ok(ToolResult::text(if self.0 == "wait_bg" { "started" } else { "checkpoint" }))
    }
}

/// A tool that runs a closure with the calling context.
type Seed = Box<dyn Fn(Arc<App>, ToolContext) -> futures::future::BoxFuture<'static, String> + Send + Sync>;

struct Custom(&'static str, Weak<App>, Seed);

#[async_trait]
impl Tool for Custom {
    fn name(&self) -> &str {
        self.0
    }
    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new(self.0, "A test tool", json!({"type": "object", "properties": {}}))
    }
    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let app = self.1.upgrade().ok_or_else(|| ToolError::new("gone"))?;
        Ok(ToolResult::text((self.2)(app, ctx).await))
    }
}

#[derive(Clone)]
struct Harness {
    app: Arc<App>,
    engine: Arc<Engine>,
    join: std::path::PathBuf,
    plain: std::path::PathBuf,
    script: Arc<Script>,
    codes: Arc<Mutex<HashMap<String, String>>>,
    bg: Arc<Background>,
}

impl Harness {
    /// A fresh scenario's background tools: the jobs it starts, in order.
    fn background(&self) -> mpsc::UnboundedReceiver<Job> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.bg.started.lock() = Some(tx);
        *self.bg.ready.lock() = Arc::new(Semaphore::new(0));
        *self.bg.checkpoint.lock() = Arc::new(Semaphore::new(0));
        rx
    }

    fn checkpoint(&self) {
        self.bg.checkpoint.lock().add_permits(1000);
    }

    /// Runs `code` in a new session of the project (`h.run`), returning what the script returned.
    fn run(&self, word: &str, code: &str, join: bool) -> tokio::task::JoinHandle<String> {
        self.codes.lock().insert(word.to_string(), code.to_string());
        let (app, word) = (self.app.clone(), word.to_string());
        let directory = if join { &self.join } else { &self.plain }.display().to_string();
        tokio::spawn(async move {
            let session = app
                .sessions
                .create(CreateInput { location: Some(LocationRef { directory, workspace_id: None }), ..Default::default() })
                .await
                .unwrap()
                .id;
            app.sessions.prompt(&session, PromptInput { text: format!("RUN {word}"), ..Default::default() }).await.unwrap();
            app.coordinator().wake(&session, Scope::Input);
            let call = format!("call_{word}");
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if let Some(out) = completed(&app, &session, &call) {
                    return out;
                }
            }
        })
    }

    async fn idle(&self, session: &str) {
        tokio::time::sleep(Duration::from_millis(30)).await;
        tokio::time::timeout(Duration::from_secs(120), self.app.coordinator().await_idle(session)).await.expect("session went idle");
    }

    /// `finishBackground`: releases the job, waits for it, admits its notice (one that tells an open worker not to
    /// resume for shell and Code Mode jobs, as their own notices do) and acknowledges it.
    async fn finish(&self, job: &Job) {
        job.release.notify_one();
        tokio::time::timeout(Duration::from_secs(60), self.app.jobs.wait(&job.id)).await.expect("the job ended");
        let source = match job.kind.as_str() {
            "subagent" => "subagent",
            "codemode" => "codemode",
            _ => "shell",
        };
        let resume = !(matches!(job.kind.as_str(), "shell" | "codemode") && oc_core::codemode_agents::is_open_worker(&job.session_id));
        let metadata: oc_schema::Metadata = serde_json::from_value(json!({"source": source})).unwrap();
        self.app
            .sessions
            .synthetic(
                &job.session_id,
                Some(job.notification_id.clone()),
                format!("Background {} finished: {}", job.kind, job.command),
                Some(job.command.clone()),
                Some(metadata),
                None,
            )
            .await
            .unwrap();
        if resume {
            self.app.coordinator().wake(&job.session_id, Scope::Input);
        }
        self.app.jobs.complete_background(&job.notification_id);
    }
}

fn completed(app: &App, session: &str, call: &str) -> Option<String> {
    let part = app.db.session_messages(session).ok()?.into_iter().find_map(|(_, m)| match m {
        Message::Assistant(a) => a.content.into_iter().find(|p| matches!(p, AssistantContent::Tool { id, .. } if id == call)),
        _ => None,
    });
    match part {
        Some(AssistantContent::Tool { state: ToolState::Completed { content, .. }, .. }) => Some(
            content
                .iter()
                .filter_map(|c| match c {
                    oc_schema::ToolContent::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Some(AssistantContent::Tool { state: ToolState::Error { error, .. }, .. }) => Some(format!("ERROR: {}", error.message)),
        _ => None,
    }
}

async fn take(rx: &mut mpsc::UnboundedReceiver<Job>) -> Job {
    tokio::time::timeout(Duration::from_secs(120), rx.recv()).await.expect("a background job started").unwrap()
}

async fn join(run: tokio::task::JoinHandle<String>) -> String {
    tokio::time::timeout(Duration::from_secs(120), run).await.expect("the script ended").unwrap()
}

/// `assertStillRunning`: the script has not ended a moment later.
async fn still_running(run: &tokio::task::JoinHandle<String>) {
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!run.is_finished(), "the script ended before its child's work did");
}

/// No job of the session is listed any more.
fn none_listed(app: &App, session: &str) -> bool {
    app.jobs.background_jobs().iter().all(|job| job.session_id() != session)
}

fn parse(out: &str) -> Value {
    serde_json::from_str(out).unwrap_or_else(|_| panic!("not JSON: {out}"))
}

const REMINDER: &str = "You ended without calling structured_output";
/// The agent of the long notice-rounds scenario, which runs beside the others.
const ROUNDER: &str = "rounder";
const BUGS: &str = r#"{ type: "object", properties: { bugs: { type: "array", items: { type: "string" } } }, required: ["bugs"], additionalProperties: false }"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codemode_agents_join_owned_work() {
    let root = std::env::temp_dir().join(format!("oc-codemode-agents-join-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        unsafe { std::env::set_var(k, root.join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.join("home"));
        std::env::set_var("OPENCODE_DISABLE_FILEWATCHER", "1");
        std::env::remove_var("OPENCODE_FLAGS");
    }

    let script = Arc::new(Script::default());
    let codes: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    let (s, c) = (script.clone(), codes.clone());
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let (script, codes) = (s.clone(), c.clone());
            async move {
                let body = body.0;
                let raw = body.to_string();
                if raw.contains("You name conversations") {
                    return text("Title");
                }
                let model = body["model"].as_str().unwrap_or_default().to_string();
                script.requests.lock().push((model.clone(), raw.clone()));
                if model == "m1" {
                    // A main session: run the named script, then finish.
                    let last = body["messages"].as_array().and_then(|m| m.last()).cloned().unwrap_or(Value::Null);
                    if last["role"] == "tool" {
                        return text("done");
                    }
                    // The longest name that matches: one scenario's name can start another's.
                    let found = codes
                        .lock()
                        .iter()
                        .filter(|(word, _)| raw.contains(&format!("RUN {word}")))
                        .max_by_key(|(word, _)| word.len())
                        .map(|(w, c)| (w.clone(), c.clone()));
                    return match found {
                        Some((word, code)) => tool_call(&format!("call_{word}"), "execute", &json!({ "code": code })),
                        None => text("idle"),
                    };
                }
                let step = script.steps.lock().get_mut(&model).and_then(VecDeque::pop_front);
                match step {
                    None => text("unexpected request"),
                    Some(Step::Text(t)) => text(&t),
                    Some(Step::Tool(id, name, args)) => tool_call(&id, name, &args),
                    Some(Step::Narrated(t, id, name, args)) => narrated(&t, &id, name, &args),
                    Some(Step::Fail(message)) => failure(&message),
                    Some(Step::Hang(started)) => {
                        started.notify_one();
                        tokio::time::sleep(Duration::from_secs(600)).await;
                        text("late")
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let agents = ["reviewer", "reviewerA", "reviewerB", "descendant", "stopping", "active", ROUNDER];
    let project = |name: &str, join: bool| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let mut models = json!({"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}});
        let mut configured = json!({});
        for agent in agents {
            models[agent] = json!({"name": agent, "limit": {"context": 100000, "output": 4096}});
            configured[agent] = json!({"mode": "subagent", "model": format!("mock/{agent}")});
        }
        let mut experimental = json!({"codemode_agents": true, "full_codemode": false});
        if join {
            experimental["subagent_join"] = json!(true);
        }
        let config = json!({
            "model": "mock/m1",
            "providers": {"mock": {
                "name": "Mock",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
                "models": models
            }},
            "agents": configured,
            "permissions": [{"action": "*", "resource": "*", "effect": "allow"}],
            "experimental": experimental
        });
        std::fs::write(dir.join("opencode.json"), config.to_string()).unwrap();
        dir.canonicalize().unwrap()
    };
    let join_dir = project("join", true);
    let plain_dir = project("plain", false);

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.6.4");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();
    let bg = Arc::new(Background::default());
    engine.extra_tools.lock().push(Arc::new(BgJob(Arc::downgrade(&app), bg.clone())));
    engine.extra_tools.lock().push(Arc::new(Wait("wait_bg", bg.clone())));
    engine.extra_tools.lock().push(Arc::new(Wait("wait_checkpoint", bg.clone())));
    let h = Harness { app: app.clone(), engine: engine.clone(), join: join_dir, plain: plain_dir, script: script.clone(), codes, bg };
    let _ = &h.engine;

    // ---- "agent() completes more than 100 background notice rounds under subagent_join". Each round takes a few
    // seconds, so this one runs beside the scenarios below, with an agent and jobs of its own.
    let (tx, mut rounds_started) = mpsc::unbounded_channel();
    *h.bg.rounds.lock() = Some(tx);
    let rounds = 105;
    let mut steps = Vec::new();
    for round in 0..rounds {
        steps.push(call(&format!("call-bg-{round}"), "bg_job", json!({"kind": "shell"})));
        steps.push(t(&format!("round {round}")));
    }
    steps.push(t("final"));
    h.script.set(ROUNDER, steps);
    let rounds_run = {
        let h = h.clone();
        tokio::spawn(async move {
            let run = h.run("rounds", &format!(r#"return await agent("Do work", {{ agent: "{ROUNDER}" }})"#), true);
            for _ in 0..rounds {
                let job = take(&mut rounds_started).await;
                h.idle(&job.session_id).await;
                h.finish(&job).await;
            }
            join(run).await
        })
    };

    // ---- "agent() joins owned <kind> work and returns every turn's final message", for each kind of job.
    for kind in ["shell", "codemode", "image", "video", "subagent"] {
        let mut started = h.background();
        h.script.set("reviewer", vec![call("call-bg", "bg_job", json!({"kind": kind})), t("Turn 1 done"), t("Turn 2 done")]);
        let run = h.run(&format!("joins_{kind}"), r#"return await agent("Do work", { agent: "reviewer" })"#, true);
        let job = take(&mut started).await;
        h.idle(&job.session_id).await;
        still_running(&run).await;
        h.finish(&job).await;
        assert_eq!(join(run).await, "Turn 1 done\n\nTurn 2 done", "{kind}");
    }

    // ---- "agent() does not join a persistent shell and stops it on close".
    let mut started = h.background();
    h.script.set("reviewer", vec![call("call-bg", "bg_job", json!({"kind": "shell", "persistent": true})), t("Server running")]);
    let out = join(h.run("persistent", r#"return await agent("Start server", { agent: "reviewer" })"#, true)).await;
    assert_eq!(out, "Server running");
    let job = take(&mut started).await;
    assert!(h.app.jobs.get(&job.id).is_none_or(|j| j.status != JobStatus::Running), "the persistent shell still runs");
    assert!(none_listed(&h.app, &job.session_id));

    // ---- "agent() joins before checking structured_output or sending the reminder".
    let mut started = h.background();
    h.script.set(
        "reviewer",
        vec![call("call-bg", "bg_job", json!({"kind": "shell"})), t("Working on it"), call("call-out", "structured_output", json!({"bugs": ["off by one"]}))],
    );
    let before = h.script.requests.lock().len();
    let run = h.run("structured", &format!(r#"return JSON.stringify(await agent("Find bugs", {{ agent: "reviewer", schema: {BUGS} }}))"#), true);
    let job = take(&mut started).await;
    h.idle(&job.session_id).await;
    still_running(&run).await;
    let reminded = |from: usize| h.script.requests.lock()[from..].iter().any(|(_, b)| b.contains(REMINDER));
    assert!(!reminded(before));
    h.finish(&job).await;
    assert_eq!(parse(&join(run).await), json!({"bugs": ["off by one"]}));
    assert!(!reminded(before));

    // ---- "worker.ask() drains a resume:false <kind> notice and pins each ask's text cursor".
    for kind in ["shell", "codemode"] {
        let mut started = h.background();
        h.script.set(
            "reviewer",
            vec![call("call-bg", "bg_job", json!({"kind": kind})), t("Worker turn 1"), t("Worker follow-up"), t("Worker second ask")],
        );
        let from = h.script.requests("reviewer").len();
        let run = h.run(
            &format!("worker_{kind}"),
            r#"const w = await agent.start({ agent: "reviewer" })
const first = await w.ask("Start background")
const second = await w.ask("Follow up")
await w.close()
return JSON.stringify({ id: w.id, first, second })"#,
            true,
        );
        let job = take(&mut started).await;
        assert!(oc_core::codemode_agents::is_open_worker(&job.session_id));
        h.idle(&job.session_id).await;
        still_running(&run).await;
        h.finish(&job).await;
        let parsed = parse(&join(run).await);
        assert_eq!(parsed["first"], json!("Worker turn 1\n\nWorker follow-up"), "{kind}");
        assert_eq!(parsed["second"], json!("Worker second ask"), "{kind}");
        let requests = h.script.requests("reviewer");
        assert!(requests[from].contains("Start background"));
        assert!(!requests[from].contains("wait for it before finishing"));
    }

    // ---- "worker.ask() joins before structured reminder and does not scold a running shell".
    let mut started = h.background();
    h.script.set("reviewer", vec![call("call-bg", "bg_job", json!({"kind": "shell"})), t("Working on it"), call("call-out", "structured_output", json!({"n": 1}))]);
    let before = h.script.requests.lock().len();
    let run = h.run(
        "worker_structured",
        r#"const w = await agent.start({ agent: "reviewer" })
const value = await w.ask("Return n", { schema: { type: "object", properties: { n: { type: "integer" } }, required: ["n"], additionalProperties: false } })
await w.close()
return JSON.stringify(value)"#,
        true,
    );
    let job = take(&mut started).await;
    h.idle(&job.session_id).await;
    still_running(&run).await;
    assert!(!reminded(before));
    h.finish(&job).await;
    assert_eq!(parse(&join(run).await), json!({"n": 1}));
    assert!(!reminded(before));

    // ---- "worker.stop() stops leftover background work so the next ask is clean".
    let mut started = h.background();
    h.script.set("reviewer", vec![call("call-bg", "bg_job", json!({"kind": "shell"})), t("Holding turn"), t("Fresh answer")]);
    let run = h.run(
        "worker_stop",
        r#"const w = await agent.start({ agent: "reviewer" })
const first = w.ask("Run background").then(() => "finished", (e) => e.message)
await tools.wait_bg({})
await tools.wait_checkpoint({})
await w.stop()
const jobs = await w.jobs()
const next = await w.ask("Fresh")
await w.close()
return JSON.stringify({ first: await first, jobs, next })"#,
        true,
    );
    let job = take(&mut started).await;
    h.idle(&job.session_id).await;
    h.checkpoint();
    let parsed = parse(&join(run).await);
    assert!(parsed["first"].as_str().unwrap().contains("was stopped"), "{parsed}");
    assert_eq!(parsed["jobs"], json!([]));
    assert_eq!(parsed["next"], json!("Fresh answer"));
    assert!(none_listed(&h.app, &job.session_id));

    // ---- "worker.stop() stops a persistent shell left by an earlier ask".
    let mut started = h.background();
    h.script.set("reviewer", vec![call("call-bg", "bg_job", json!({"kind": "shell", "persistent": true})), t("Persistent started"), t("Fresh answer")]);
    let out = join(h.run(
        "worker_stop_persistent",
        r#"const w = await agent.start({ agent: "reviewer" })
const first = await w.ask("Start persistent")
const before = (await w.jobs()).length
await w.stop()
const after = (await w.jobs()).length
const next = await w.ask("Fresh")
await w.close()
return JSON.stringify({ first, before, after, next })"#,
        true,
    ))
    .await;
    assert_eq!(parse(&out), json!({"first": "Persistent started", "before": 1, "after": 0, "next": "Fresh answer"}));
    assert!(none_listed(&h.app, &take(&mut started).await.session_id));

    // ---- "frame() wording keeps flag-off guidance and drops wait guidance with subagent_join=<join>".
    for join_flag in [false, true] {
        h.script.set("reviewer", vec![t("ok")]);
        let from = h.script.requests("reviewer").len();
        let out = join(h.run(&format!("frame_{join_flag}"), r#"return await agent("Frame check", { agent: "reviewer" })"#, join_flag)).await;
        assert_eq!(out, "ok");
        let prompt = h.script.requests("reviewer")[from].clone();
        assert!(prompt.contains("Frame check"));
        if join_flag {
            assert!(!prompt.contains("wait for it before finishing"));
            assert!(!prompt.contains("Anything still running when the worker closes is stopped"));
        } else {
            assert!(prompt.contains("wait for it before finishing instead of ending your turn early. Anything still running when the worker closes is stopped."));
        }
    }

    // ---- "agent() omits intermediate narration that shares a step with a tool call".
    let mut started = h.background();
    h.script.set(
        "reviewer",
        vec![
            Step::Narrated("Let me start a job...".into(), "call-bg".into(), "bg_job", json!({"kind": "shell"})),
            t("Turn 1 done"),
            t("Turn 2 done"),
        ],
    );
    let run = h.run("narration", r#"return await agent("Do work", { agent: "reviewer" })"#, true);
    let job = take(&mut started).await;
    h.idle(&job.session_id).await;
    still_running(&run).await;
    h.finish(&job).await;
    let out = join(run).await;
    assert_eq!(out, "Turn 1 done\n\nTurn 2 done");
    assert!(!out.contains("Let me start a job..."));

    // ---- "agent() fails immediately when Turn 1 errors while its background job is still running".
    let mut started = h.background();
    h.script.set("reviewer", vec![call("call-bg", "bg_job", json!({"kind": "shell"})), Step::Fail("provider exploded".into())]);
    let run = h.run("turn1_fails", r#"return await agent("Do work", { agent: "reviewer" }).then(() => "no error", (error) => error.message)"#, true);
    let _job = take(&mut started).await;
    let out = join(run).await;
    assert!(out.contains("provider exploded"), "{out}");

    // ---- "worker.ask() propagates a failed background-woken Turn 2 instead of returning Turn 1 text".
    let mut started = h.background();
    h.script.set("reviewer", vec![call("call-bg", "bg_job", json!({"kind": "image"})), t("Worker turn 1"), Step::Fail("Quota exhausted".into())]);
    let run = h.run(
        "worker_turn2_fails",
        r#"const w = await agent.start({ agent: "reviewer" })
const first = await w.ask("Start background").then((value) => ({ ok: true, value }), (error) => ({ ok: false, message: error.message }))
await w.close()
return JSON.stringify(first)"#,
        true,
    );
    let job = take(&mut started).await;
    assert!(oc_core::codemode_agents::is_open_worker(&job.session_id));
    h.idle(&job.session_id).await;
    still_running(&run).await;
    h.finish(&job).await;
    let parsed = parse(&join(run).await);
    assert_eq!(parsed["ok"], json!(false), "{parsed}");
    let message = parsed["message"].as_str().unwrap();
    assert!(message.contains("Quota exhausted") && !message.contains("Worker turn 1"), "{message}");

    // ---- "agent() propagates a failed background-woken turn after the schema reminder".
    let mut started = h.background();
    h.script.set(
        "reviewer",
        vec![t("I forgot"), call("call-bg", "bg_job", json!({"kind": "shell"})), t("Reminder forgot"), Step::Fail("Quota exhausted".into())],
    );
    let run = h.run(
        "reminder_turn_fails",
        &format!(
            r#"return JSON.stringify(await agent("Find bugs", {{ agent: "reviewer", schema: {BUGS} }}).then((value) => ({{ ok: true, value }}), (error) => ({{ ok: false, message: error.message }})))"#
        ),
        true,
    );
    let job = take(&mut started).await;
    h.idle(&job.session_id).await;
    still_running(&run).await;
    h.finish(&job).await;
    let parsed = parse(&join(run).await);
    assert_eq!(parsed["ok"], json!(false), "{parsed}");
    let message = parsed["message"].as_str().unwrap();
    assert!(message.contains("Quota exhausted") && !message.contains("finished without returning a result"), "{message}");

    // ---- "interrupting one agent() during Turn 2 rejects and closes only it while its sibling finishes".
    let mut started = h.background();
    let turn2 = Arc::new(Notify::new());
    h.script.set("reviewerA", vec![call("call-bg", "bg_job", json!({"kind": "shell"})), t("A interim"), Step::Hang(turn2.clone())]);
    h.script.set("reviewerB", vec![call("call-wait", "wait_checkpoint", json!({})), t("B done")]);
    let run = h.run(
        "interrupt_turn2",
        r#"const settled = await Promise.allSettled([agent("A", { agent: "reviewerA" }), agent("B", { agent: "reviewerB" })])
return JSON.stringify({ results: settled.map((result) => result.status === "fulfilled" ? { status: result.status, value: result.value } : { status: result.status, message: result.reason.message }) })"#,
        true,
    );
    let job = take(&mut started).await;
    let child_a = job.session_id.clone();
    h.idle(&child_a).await;
    h.finish(&job).await;
    tokio::time::timeout(Duration::from_secs(60), turn2.notified()).await.expect("A's second turn started");
    assert!(h.app.stop_execution(&child_a, oc_core::coordinator::Reason::User).await);
    h.checkpoint();
    let parsed = parse(&join(run).await);
    assert_eq!(parsed["results"][0]["status"], json!("rejected"), "{parsed}");
    assert!(parsed["results"][0]["message"].as_str().unwrap().contains("interrupted"), "{parsed}");
    assert_eq!(parsed["results"][1], json!({"status": "fulfilled", "value": "B done"}));
    let closed = h.app.sessions.get(&child_a).unwrap();
    assert!(oc_core::codemode_agents::is_closed_worker(&child_a, closed.metadata.as_ref()));

    // ---- "retried agent() after a failed Turn 2 omits the earlier attempt's text".
    let mut started = h.background();
    h.script.set(
        "reviewer",
        vec![call("call-bg", "bg_job", json!({"kind": "shell"})), t("Attempt 1 interim"), Step::Fail("provider exploded".into()), t("Attempt 2 answer")],
    );
    let run = h.run("retry_text", r#"return await agent("Do work", { agent: "reviewer", retries: 1 })"#, true);
    let job = take(&mut started).await;
    h.idle(&job.session_id).await;
    h.finish(&job).await;
    let out = join(run).await;
    assert_eq!(out, "Attempt 2 answer");

    // ---- "retried agent() after a failed Turn 2 does not reuse the earlier attempt's structured_output".
    let mut started = h.background();
    h.script.set(
        "reviewer",
        vec![
            call("call-bg", "bg_job", json!({"kind": "shell"})),
            call("call-out-1", "structured_output", json!({"bugs": ["attempt-1"]})),
            Step::Fail("provider exploded".into()),
            t("Attempt 2 forgot"),
            call("call-out-2", "structured_output", json!({"bugs": ["attempt-2"]})),
        ],
    );
    let from = h.script.requests("reviewer").len();
    let run = h.run(
        "retry_structured",
        &format!(r#"return JSON.stringify(await agent("Find bugs", {{ agent: "reviewer", retries: 1, schema: {BUGS} }}))"#),
        true,
    );
    let job = take(&mut started).await;
    h.idle(&job.session_id).await;
    still_running(&run).await;
    h.finish(&job).await;
    assert_eq!(parse(&join(run).await), json!({"bugs": ["attempt-2"]}));
    assert!(h.script.requests("reviewer")[from..].iter().any(|b| b.contains(REMINDER)));

    // Seeds an agent()-marked descendant of the calling session with a notice that does not wake it.
    async fn seed_descendant(app: &App, parent: &str, agent: &str, title: &str) -> String {
        let id = oc_schema::id::session();
        let metadata: oc_schema::Metadata =
            serde_json::from_value(json!({"codemodeAgent": {"childID": id, "kind": "agent", "structured": false}})).unwrap();
        app.sessions
            .create(CreateInput {
                id: Some(id.clone()),
                parent_id: Some(parent.into()),
                title: Some(title.into()),
                agent: Some(agent.into()),
                metadata: Some(metadata),
                ..Default::default()
            })
            .await
            .unwrap();
        id
    }
    let messages = |id: &str| -> Vec<Message> { app.db.session_messages(id).unwrap().into_iter().map(|(_, m)| m).collect() };
    let said = |id: &str, t: &str| {
        messages(id).iter().any(|m| matches!(m, Message::Assistant(a) if a.content.iter().any(|p| matches!(p, AssistantContent::Text { text, .. } if text == t))))
    };

    // ---- "agent() resumes an idle descendant with a pending resume:false notice before returning".
    let descendant: Arc<Mutex<Option<String>>> = Arc::default();
    let held = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    {
        let descendant = descendant.clone();
        engine.extra_tools.lock().push(Arc::new(Custom(
            "seed_idle_descendant",
            Arc::downgrade(&app),
            Box::new(move |app, ctx| {
                let descendant = descendant.clone();
                Box::pin(async move {
                    let id = seed_descendant(&app, &ctx.session_id, "descendant", "idle descendant").await;
                    app.sessions.synthetic(&id, None, "Pending descendant notice".into(), Some("Pending descendant notice".into()), None, None).await.unwrap();
                    *descendant.lock() = Some(id);
                    "seeded".to_string()
                })
            }),
        )));
        let (held, release) = (held.clone(), release.clone());
        engine.extra_tools.lock().push(Arc::new(Custom(
            "hold_descendant",
            Arc::downgrade(&app),
            Box::new(move |_, _| {
                let (held, release) = (held.clone(), release.clone());
                Box::pin(async move {
                    held.notify_one();
                    release.acquire().await.unwrap().forget();
                    "released".to_string()
                })
            }),
        )));
    }
    h.script.set("reviewer", vec![call("call-seed", "seed_idle_descendant", json!({})), t("child done")]);
    h.script.set("descendant", vec![call("call-hold", "hold_descendant", json!({})), t("descendant drained")]);
    let from = h.script.requests("descendant").len();
    let run = h.run("idle_descendant", r#"return await agent("Do work", { agent: "reviewer" })"#, true);
    tokio::time::timeout(Duration::from_secs(60), held.notified()).await.expect("the descendant's turn started");
    still_running(&run).await;
    release.add_permits(1);
    assert_eq!(join(run).await, "child done");
    let id = descendant.lock().clone().unwrap();
    assert!(oc_core::inbox::list(&app.bus, &id).unwrap().is_empty());
    let requests = h.script.requests("descendant");
    assert_eq!(requests.len() - from, 2, "{requests:#?}");
    assert!(requests[from].contains("Pending descendant notice"));
    assert!(requests[from + 1].contains("released"));
    assert!(said(&id, "descendant drained"));

    // ---- "agent() settles without spinning when an idle descendant's resume fails before promoting its inbox": the
    // descendant's folder is gone, so its run fails before delivering anything; the wait skips it from then on.
    let unresumable: Arc<Mutex<Option<String>>> = Arc::default();
    {
        let unresumable = unresumable.clone();
        let gone = root.join("gone").display().to_string();
        engine.extra_tools.lock().push(Arc::new(Custom(
            "seed_unresumable_descendant",
            Arc::downgrade(&app),
            Box::new(move |app, ctx| {
                let (unresumable, gone) = (unresumable.clone(), gone.clone());
                Box::pin(async move {
                    let id = seed_descendant(&app, &ctx.session_id, "descendant", "unresumable descendant").await;
                    app.db.with(|c| c.execute("UPDATE session_v2 SET directory = ?1 WHERE id = ?2", [&gone, &id])).unwrap();
                    app.sessions.synthetic(&id, None, "Pending descendant notice".into(), Some("Pending descendant notice".into()), None, None).await.unwrap();
                    *unresumable.lock() = Some(id);
                    "seeded".to_string()
                })
            }),
        )));
    }
    h.script.set("reviewer", vec![call("call-seed", "seed_unresumable_descendant", json!({})), t("child done")]);
    let from = h.script.requests("descendant").len();
    let out = join(h.run("unresumable_descendant", r#"return await agent("Do work", { agent: "reviewer" })"#, true)).await;
    assert_eq!(out, "child done");
    assert!(unresumable.lock().is_some());
    assert_eq!(h.script.requests("descendant").len(), from);

    // ---- "agent() skips a stopping descendant's pending inbox and waits for an active descendant".
    let stopping: Arc<Mutex<Option<String>>> = Arc::default();
    let active: Arc<Mutex<Option<String>>> = Arc::default();
    let active_started = Arc::new(Notify::new());
    let active_release = Arc::new(Semaphore::new(0));
    {
        let (stopping, active, seeded) = (stopping.clone(), active.clone(), active_started.clone());
        engine.extra_tools.lock().push(Arc::new(Custom(
            "seed_stopping_and_active",
            Arc::downgrade(&app),
            Box::new(move |app, ctx| {
                let (stopping, active, active_started) = (stopping.clone(), active.clone(), seeded.clone());
                Box::pin(async move {
                    let stopping_id = seed_descendant(&app, &ctx.session_id, "stopping", "stopping descendant").await;
                    let active_id = seed_descendant(&app, &ctx.session_id, "active", "active descendant").await;
                    *stopping.lock() = Some(stopping_id.clone());
                    *active.lock() = Some(active_id.clone());
                    oc_core::codemode_agents::mark_stopping(&stopping_id);
                    app.sessions
                        .synthetic(&stopping_id, None, "Pending stopping notice".into(), Some("Pending stopping notice".into()), None, None)
                        .await
                        .unwrap();
                    app.sessions.prompt(&active_id, PromptInput { text: "Work".into(), ..Default::default() }).await.unwrap();
                    app.coordinator().wake(&active_id, Scope::Input);
                    active_started.notified().await;
                    "seeded".to_string()
                })
            }),
        )));
        let (active_started, active_release) = (active_started.clone(), active_release.clone());
        engine.extra_tools.lock().push(Arc::new(Custom(
            "hold_active_descendant",
            Arc::downgrade(&app),
            Box::new(move |_, _| {
                let (active_started, active_release) = (active_started.clone(), active_release.clone());
                Box::pin(async move {
                    active_started.notify_one();
                    active_release.acquire().await.unwrap().forget();
                    "released".to_string()
                })
            }),
        )));
    }
    h.script.set("reviewer", vec![call("call-seed", "seed_stopping_and_active", json!({})), t("child done")]);
    h.script.set("active", vec![call("call-hold", "hold_active_descendant", json!({})), t("active done")]);
    let run = h.run("stopping_and_active", r#"return await agent("Do work", { agent: "reviewer" })"#, true);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while active.lock().is_none() || h.script.requests("active").is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "the active descendant never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    still_running(&run).await;
    let stopping_id = stopping.lock().clone().unwrap();
    assert_eq!(oc_core::inbox::list(&app.bus, &stopping_id).unwrap().len(), 1);
    assert!(h.script.requests("stopping").is_empty());
    active_release.add_permits(1);
    let out = join(run).await;
    oc_core::codemode_agents::unmark_stopping(&stopping_id);
    assert_eq!(out, "child done");
    assert!(h.script.requests("stopping").is_empty());
    assert_eq!(h.script.requests("active").len(), 2);
    assert!(said(&active.lock().clone().unwrap(), "active done"));

    let out = tokio::time::timeout(Duration::from_secs(1800), rounds_run).await.expect("the rounds ended").unwrap();
    assert!(out.contains("round 104"), "{out}");
    assert!(out.ends_with("final"), "{out}");

    let _ = h.script.any("");
    let _ = std::fs::remove_dir_all(&root);
}
