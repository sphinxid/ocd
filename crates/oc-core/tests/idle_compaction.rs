//! Idle compaction (`idle_compaction`, opt-in only, 2.6.4 #71266 #71375): upstream's `session-compaction.test.ts` idle
//! cases and `session-runner.test.ts` "idle compaction keeps the next prompt separate", against an OpenAI-compatible
//! mock. Upstream moves a test clock; here the compaction clock (`Engine::idle`) is moved forward instead, and the step
//! times and message times are read from the same wall clock. One test function: the cases share one engine (the XDG
//! environment is process-wide), each on its own session.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Body, response::Response, routing::post, Router};
use oc_core::runner::{Engine, Loaded};
use oc_core::session::PromptInput;
use oc_core::step::CacheWindow;
use oc_core::{app::App, inbox::Scope, session::CreateInput};
use oc_schema::types::LocationRef;
use oc_schema::Message;
use parking_lot::Mutex;
use serde_json::{json, Value};

const SUMMARY: &str = "## Objective\n- manual summary";
const MINUTE: i64 = 60_000;

#[derive(Default)]
struct Mock {
    /// Summary requests.
    summaries: Vec<Value>,
    /// The session's own requests.
    primaries: Vec<Value>,
    /// The usage the next primary reply reports, beside its prompt size.
    usage: Value,
}

fn sse(chunks: Vec<Value>) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

fn reply(id: &str, text: &str, usage: Value) -> Response {
    sse(vec![
        json!({"id": id, "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}]}),
        json!({"id": id, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": usage}),
    ])
}

fn msg(v: Value) -> Message {
    serde_json::from_value(v).unwrap()
}

fn text_user(text: &str, created: i64) -> Message {
    msg(json!({"type": "user", "id": oc_schema::id::message(), "time": {"created": created}, "text": text}))
}

fn measured(text: &str, input: u64, created: i64) -> Message {
    msg(json!({
        "type": "assistant", "id": oc_schema::id::message(), "agent": "build",
        "model": {"id": "m1", "providerID": "mock"},
        "content": [{"type": "text", "text": text}],
        "tokens": {"input": input, "output": 100, "reasoning": 0, "cache": {"read": 0, "write": 0}},
        "time": {"created": created, "completed": created + 1}
    }))
}

/// Writes `messages` as the session's stored history, as projection would.
fn store(app: &App, session: &str, messages: &[Message]) {
    for message in messages {
        let mut data = serde_json::to_value(message).unwrap();
        let object = data.as_object_mut().unwrap();
        let id = object.remove("id").unwrap();
        let kind = object.remove("type").unwrap();
        let seq = app.db.session_seq(session).unwrap() + 1;
        app.db
            .with(|c| {
                c.execute(
                    "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?, ?, ?, ?, 0, 0, ?)",
                    rusqlite::params![id.as_str().unwrap(), session, kind.as_str().unwrap(), seq, data.to_string()],
                )?;
                oc_storage::projector::reserve_seq(c, session, seq)
            })
            .unwrap();
    }
}

fn stored(app: &App, session: &str) -> Vec<Message> {
    oc_core::history::load(&app.db, session, oc_core::history::Boundary::Latest).unwrap()
}

fn types(messages: &[Message]) -> Vec<&'static str> {
    messages
        .iter()
        .map(|m| match m {
            Message::User { .. } => "user",
            Message::Assistant(_) => "assistant",
            Message::Compaction(_) => "compaction",
            _ => "other",
        })
        .collect()
}

struct Harness {
    app: Arc<App>,
    engine: Arc<Engine>,
    mock: Arc<Mutex<Mock>>,
}

/// One idle session: two exchanges, the latest response measured at `input` tokens `age` minutes ago on a model whose
/// cache lives an hour, so the timer is due a minute from now.
struct Fixture {
    context: Loaded,
    age: i64,
    now: i64,
}

impl Harness {
    async fn session(&self, project: &std::path::Path) -> String {
        let s = self
            .app
            .sessions
            .create(CreateInput {
                location: Some(LocationRef { directory: project.display().to_string(), workspace_id: None }),
                title: Some("Idle".into()),
                agent: Some("build".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        s.id
    }

    async fn fixture(&self, project: &std::path::Path, input: u64, age: i64) -> Fixture {
        self.mock.lock().summaries.clear();
        let id = self.session(project).await;
        let now = self.engine.idle.now();
        let messages = vec![
            text_user("First question", now - (age + 2) * MINUTE),
            measured("First answer", 80_000, now - (age + 1) * MINUTE),
            text_user("Latest question", now - (age + 1) * MINUTE),
            measured("Latest answer", input, now - age * MINUTE),
        ];
        store(&self.app, &id, &messages);
        let selected = self.engine.select(&id).await.unwrap();
        oc_core::instruction_state::prepare(&self.app.bus, &selected.sources, &id).unwrap();
        let mut context = self.engine.load(selected).await.unwrap();
        context.messages = messages;
        context.resolved.cache = Some(serde_json::from_value(json!({"ttl": "1h"})).unwrap());
        Fixture { context, age, now }
    }

    async fn prepare(&self, f: &Fixture, context: &Loaded, ttl: Option<&'static str>) {
        let started = (f.now - f.age * MINUTE) as u64;
        self.engine.precompute_with(context, false, Some(CacheWindow { started, ttl })).await.unwrap();
    }

    /// `compaction.resume(sessionID, load)`.
    async fn resume(&self, context: &Loaded) -> bool {
        self.engine.idle_ready(&context.sel.session.id) && self.engine.resume_idle(context).await.unwrap()
    }

    fn summaries(&self) -> usize {
        self.mock.lock().summaries.len()
    }

    /// Moves the compaction clock and lets due timers run.
    async fn advance(&self, ms: i64) {
        self.engine.idle.advance(ms);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    async fn wait_for_summaries(&self, count: usize, session: &str) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.summaries() < count || self.engine.precompute_running(session) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the summary request");
    }

    async fn prompt(&self, session: &str, text: &str) {
        self.app.sessions.prompt(session, PromptInput { text: text.into(), ..Default::default() }).await.unwrap();
        self.app.coordinator().wake(session, Scope::Input);
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(30), self.app.coordinator().await_idle(session)).await.unwrap();
    }
}

struct NoStore;
#[async_trait::async_trait]
impl oc_tools::websearch::WebSearchStore for NoStore {
    async fn kv_get(&self, _: &str) -> Option<Value> {
        None
    }
    async fn kv_set(&self, _: &str, _: Value) {}
    async fn kv_remove(&self, _: &str) {}
    async fn api_key(&self, _: &str) -> Option<String> {
        None
    }
}

fn write_config(dir: &std::path::Path, port: u16, extra: Value) {
    std::fs::create_dir_all(dir).unwrap();
    let mut config = json!({
        "model": "mock/m1",
        "providers": {"mock": {
            "name": "Mock",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
            "models": {"m1": {"name": "Mock One", "limit": {"context": 1_000_000, "output": 32000}}}
        }}
    });
    for (k, v) in extra.as_object().unwrap() {
        config[k] = v.clone();
    }
    std::fs::write(dir.join("opencode.json"), config.to_string()).unwrap();
}

fn never() -> futures::future::BoxFuture<'static, Result<String, String>> {
    Box::pin(futures::future::pending())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_compaction() {
    Box::pin(scenarios()).await
}

#[inline(never)]
fn case<'a, F: Future<Output = ()> + Send + 'a>(build: impl FnOnce() -> F) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
    Box::pin(build())
}

async fn scenarios() {
    let root = std::env::temp_dir().join(format!("oc-idle-compaction-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        unsafe { std::env::set_var(k, root.join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.join("home"));
        std::env::remove_var("OPENCODE_FLAGS");
    }
    let mock = Arc::new(Mutex::new(Mock::default()));
    let state = mock.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let state = state.clone();
            async move {
                let raw = body.0.to_string();
                let mut m = state.lock();
                if raw.contains("You name conversations") {
                    return reply("t", "Title", json!({"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}));
                }
                if raw.contains("You MUST summarize the conversation above") || raw.contains("Update the existing checkpoint") {
                    m.summaries.push(body.0.clone());
                    return reply("s", SUMMARY, json!({"prompt_tokens": 15, "completion_tokens": 6, "total_tokens": 21}));
                }
                m.primaries.push(body.0.clone());
                let n = m.primaries.len();
                let usage = m.usage.clone();
                reply("c", &format!("answer {n}"), usage)
            }
        }),
    );
    let router = router.layer(axum::extract::DefaultBodyLimit::disable());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    // `idle`: the flag on; `plain`: off (it is opt-in only, so `all` would not turn it on either).
    let idle = root.join("idle");
    let plain = root.join("plain");
    write_config(&idle, port, json!({"experimental": {"idle_compaction": true}}));
    write_config(&plain, port, json!({"experimental": {"all_flags": false}}));

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.6.4");
    let services = oc_tools::tools::Services {
        formatter: Arc::new(oc_tools::formatter::Formatter::new()),
        ripgrep: Arc::new(oc_tools::ripgrep::Ripgrep::new(app.global.bin.clone(), reqwest::Client::new())),
        shell: oc_tools::shell::service::ShellService::new(app.global.data.clone(), None),
        websearch: Arc::new(oc_tools::websearch::WebSearch::new(Arc::new(NoStore), reqwest::Client::new())),
        http: reqwest::Client::new(),
    };
    let engine = Engine::new(app.clone(), &services);
    engine.install();
    let h = Harness { app, engine, mock };
    let (h, idle, plain) = (&h, &idle, &plain);

    // ---- writes at 54 minutes and uses the summary only on a cold resume
    case(move || async move {
        let f = h.fixture(idle, 200_000, 53).await;
        let id = f.context.sel.session.id.clone();
        h.prepare(&f, &f.context, None).await;
        assert!(h.engine.idle.armed(&id));
        h.advance(50_000).await;
        assert_eq!(h.summaries(), 0);
        h.advance(10_000).await;
        h.wait_for_summaries(1, &id).await;
        assert!(matches!(stored(&h.app, &id).last(), Some(Message::Assistant(_))));
        // Not cold yet: the cache lives until 60 minutes.
        assert!(!h.resume(&f.context).await);
        h.advance(6 * MINUTE).await;
        assert!(h.resume(&f.context).await);
        assert_eq!(h.summaries(), 1);
        let context = stored(&h.app, &id);
        let [Message::Compaction(compaction)] = context.as_slice() else { panic!("{context:?}") };
        let oc_schema::message::CompactionStatus::Completed { summary, .. } = &compaction.status else { panic!("{compaction:?}") };
        assert_eq!(summary, SUMMARY);
        assert_eq!(
            compaction.metadata.as_ref().and_then(|m| m.get("recent")),
            Some(&json!("[User]: Latest question\n\n[Assistant]: Latest answer"))
        );
    })
    .await;

    // ---- times an unknown lifetime from inactivity, not the start of a long request
    case(move || async move {
        let f = h.fixture(idle, 200_000, 53).await;
        let id = f.context.sel.session.id.clone();
        let mut unknown = f.context.clone();
        unknown.resolved.cache = None;
        h.prepare(&f, &unknown, None).await;
        h.advance(53 * MINUTE).await;
        assert_eq!(h.summaries(), 0);
        h.advance(MINUTE).await;
        h.wait_for_summaries(1, &id).await;
    })
    .await;

    // ---- cancels the pending request on activity
    case(move || async move {
        let f = h.fixture(idle, 200_000, 53).await;
        h.prepare(&f, &f.context, None).await;
        h.advance(30_000).await;
        assert!(!h.resume(&f.context).await);
        assert!(!h.engine.idle.armed(&f.context.sel.session.id));
        h.advance(MINUTE).await;
        assert_eq!(h.summaries(), 0);
    })
    .await;

    // ---- skips prompts below 200k input tokens
    case(move || async move {
        let f = h.fixture(idle, 199_999, 53).await;
        h.prepare(&f, &f.context, None).await;
        assert!(!h.engine.idle.armed(&f.context.sel.session.id));
        h.advance(2 * MINUTE).await;
        assert_eq!(h.summaries(), 0);
    })
    .await;

    // ---- skips five-minute caches
    case(move || async move {
        let f = h.fixture(idle, 200_000, 0).await;
        let mut short = f.context.clone();
        short.resolved.cache = Some(serde_json::from_value(json!({"ttl": "5m"})).unwrap());
        h.prepare(&f, &short, None).await;
        assert!(!h.engine.idle.armed(&f.context.sel.session.id));
        h.advance(5 * MINUTE).await;
        assert_eq!(h.summaries(), 0);
    })
    .await;

    // ---- respects reported five-minute writes over a configured hour
    case(move || async move {
        let f = h.fixture(idle, 200_000, 53).await;
        h.prepare(&f, &f.context, Some("5m")).await;
        assert!(!h.engine.idle.armed(&f.context.sel.session.id));
        h.advance(2 * MINUTE).await;
        assert_eq!(h.summaries(), 0);
    })
    .await;

    // ---- skips a timer while a descendant has outstanding work
    case(move || async move {
        let f = h.fixture(idle, 200_000, 53).await;
        let id = f.context.sel.session.id.clone();
        h.prepare(&f, &f.context, None).await;
        let child = h
            .app
            .sessions
            .create(CreateInput {
                location: Some(LocationRef { directory: idle.display().to_string(), workspace_id: None }),
                parent_id: Some(id.clone()),
                agent: Some("build".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let recovery = oc_tools::host::JobRecovery::Shell { session_id: child.id.clone(), shell_id: "sh_idle_busy".into(), command: "sleep 9".into(), persistent: None };
        h.app.jobs.start("sh_idle_busy".into(), "shell".into(), None, Some(recovery), never());
        h.app.jobs.background("sh_idle_busy");
        h.advance(2 * MINUTE).await;
        assert_eq!(h.summaries(), 0);
        h.app.jobs.cancel("sh_idle_busy");
    })
    .await;

    // ---- leaves a ready summary unused while background work is running
    case(move || async move {
        let f = h.fixture(idle, 200_000, 53).await;
        let id = f.context.sel.session.id.clone();
        h.prepare(&f, &f.context, None).await;
        h.advance(2 * MINUTE).await;
        h.wait_for_summaries(1, &id).await;
        let recovery = oc_tools::host::JobRecovery::Shell { session_id: id.clone(), shell_id: "sh_resume_busy".into(), command: "sleep 9".into(), persistent: None };
        h.app.jobs.start("sh_resume_busy".into(), "shell".into(), None, Some(recovery), never());
        h.app.jobs.background("sh_resume_busy");
        h.advance(5 * MINUTE).await;
        assert!(!h.resume(&f.context).await);
        h.app.jobs.cancel("sh_resume_busy");
    })
    .await;

    // ---- requires the experimental flag
    case(move || async move {
        let f = h.fixture(plain, 200_000, 53).await;
        h.prepare(&f, &f.context, None).await;
        assert!(!h.engine.idle.armed(&f.context.sel.session.id));
        h.advance(2 * MINUTE).await;
        assert_eq!(h.summaries(), 0);
    })
    .await;

    // ---- rechecks background compaction when the timer fires
    case(move || async move {
        let recheck = root_dir(idle).join("recheck");
        write_config(&recheck, port, json!({"experimental": {"idle_compaction": true}}));
        let f = h.fixture(&recheck, 200_000, 53).await;
        h.prepare(&f, &f.context, None).await;
        assert!(h.engine.idle.armed(&f.context.sel.session.id));
        write_config(&recheck, port, json!({"experimental": {"idle_compaction": true}, "compaction": {"background": false}}));
        h.engine.reload_location(&recheck.display().to_string()).await.unwrap();
        h.advance(2 * MINUTE).await;
        assert_eq!(h.summaries(), 0);
    })
    .await;

    // ---- reuses a near-limit summary and leaves a warm resume alone
    case(move || async move {
        let f = h.fixture(idle, 805_000, 53).await;
        let id = f.context.sel.session.id.clone();
        h.prepare(&f, &f.context, None).await;
        h.wait_for_summaries(1, &id).await;
        h.advance(MINUTE).await;
        assert!(!h.resume(&f.context).await);
        assert_eq!(h.summaries(), 1);
        h.advance(5 * MINUTE).await;
        // Not ready yet: the cache lives until 60 minutes.
        assert!(!h.resume(&f.context).await);
        h.advance(MINUTE).await;
        assert!(h.resume(&f.context).await);
        assert_eq!(h.summaries(), 1);
    })
    .await;

    // ---- the runner: idle compaction keeps the next prompt separate
    for (source, prepare, minutes, usage) in [
        ("DeepSeek", 54, 60, json!({"prompt_cache_hit_tokens": 200_000, "prompt_cache_miss_tokens": 10_000})),
        ("Anthropic", 54, 60, json!({"cache_creation": {"ephemeral_1h_input_tokens": 200_000, "ephemeral_5m_input_tokens": 0}})),
        ("OpenAI", 27, 30, json!({"prompt_tokens_details": {"cache_write_tokens_details": {"ttl_30m_tokens": 200_000, "ttl_12h_tokens": 0}}})),
        ("OpenAI", 648, 720, json!({"prompt_tokens_details": {"cache_write_tokens_details": {"ttl_30m_tokens": 0, "ttl_12h_tokens": 200_000}}})),
    ] {
        case(move || async move {
            {
                let mut m = h.mock.lock();
                m.summaries.clear();
                m.primaries.clear();
                let mut reported = json!({"prompt_tokens": 210_000, "completion_tokens": 10, "total_tokens": 210_010});
                for (k, v) in usage.as_object().unwrap() {
                    reported[k] = v.clone();
                }
                m.usage = reported;
            }
            let id = h.session(idle).await;
            h.prompt(&id, "Start work").await;
            assert_eq!(h.mock.lock().primaries.len(), 1, "{source} {minutes}m");
            h.mock.lock().usage = json!({"prompt_tokens": 20, "completion_tokens": 5, "total_tokens": 25});
            // Every step reads the same wall clock as the compaction clock, give or take the time the turn took.
            h.advance((prepare - 1) * MINUTE).await;
            assert_eq!(h.summaries(), 0, "{source} {minutes}m");
            h.advance(MINUTE + 5_000).await;
            h.wait_for_summaries(1, &id).await;
            assert!(!types(&stored(&h.app, &id)).contains(&"compaction"), "{source} {minutes}m");
            h.advance((minutes - prepare) * MINUTE).await;
            h.prompt(&id, "Follow-up").await;
            let primaries = h.mock.lock().primaries.clone();
            assert_eq!(primaries.len(), 2, "{source} {minutes}m");
            let last = primaries[1]["messages"].as_array().unwrap().last().unwrap().clone();
            let text = last["content"].as_str().map(str::to_string).unwrap_or_else(|| last["content"][0]["text"].as_str().unwrap_or_default().to_string());
            assert!(text.ends_with("Follow-up"), "{source} {minutes}m: {last}");
            // Upstream's scenario resumes the runner without an execution, so it records no `idle` message.
            let messages: Vec<_> = stored(&h.app, &id).into_iter().filter(|m| !matches!(m, Message::Idle { .. })).collect();
            assert_eq!(types(&messages), ["compaction", "user", "assistant"], "{source} {minutes}m");
        })
        .await;
    }
    let _ = std::fs::remove_dir_all(&root);
}

fn root_dir(project: &std::path::Path) -> std::path::PathBuf {
    project.parent().unwrap().to_path_buf()
}
