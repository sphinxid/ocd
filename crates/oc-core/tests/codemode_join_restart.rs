//! Join scripts after a restart (2.6.4, #71470; `subagent-join-restart.test.ts` "registers its job before the
//! resumed script waits", in ocd's terms): under `subagent_join` a script resumed by replay starts only once the
//! surviving subagent jobs are rehydrated, so its first live call already sees a held child's job as work its session
//! owns. ocd resumes no script while an `agent()` call runs (`codemode_journal`), so no `agent()` child is kept across
//! a restart and the held row here is a plain subagent's.
//!
//! The restart is played in one process: a second `App` on the same database stands for the next server.

use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::{body::Body, response::Response, routing::post, Router};
use oc_core::{app::App, inbox::Scope, runner::Engine, session::{CreateInput, PromptInput}};
use oc_schema::message::{AssistantContent, ToolState};
use oc_schema::types::LocationRef;
use oc_schema::Message;
use oc_tools::host::JobRecovery;
use oc_tools::tool::{DefinitionContext, ToolOptions};
use oc_tools::{Tool, ToolContext, ToolDefinition, ToolError, ToolResult};
use parking_lot::Mutex;
use serde_json::{json, Value};

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

fn text(text: &str) -> Response {
    sse(&[
        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
    ])
}

fn tool_call(id: &str, name: &str, args: Value) -> Response {
    sse(&[
        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
    ])
}

/// An idempotent Code Mode tool that records the unacknowledged background jobs its server knows when it runs, and
/// waits for a release.
struct Probe {
    app: Mutex<Weak<App>>,
    seen: Arc<Mutex<Vec<Vec<String>>>>,
    hold: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl Tool for Probe {
    fn name(&self) -> &str {
        "probe"
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { codemode: true, idempotent: true, ..ToolOptions::default() }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new("probe", "A test tool", json!({"type": "object", "properties": {}}))
    }
    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let app = self.app.lock().upgrade().ok_or_else(|| ToolError::new("gone"))?;
        let ids: Vec<String> = app.jobs.unacknowledged_background().into_iter().map(|(id, _)| id).collect();
        self.seen.lock().push(ids);
        self.hold.acquire().await.unwrap().forget();
        Ok(ToolResult::text("probed"))
    }
}

fn tool_state(app: &App, session: &str, call: &str) -> Option<ToolState> {
    app.db.session_messages(session).unwrap().into_iter().find_map(|(_, m)| match m {
        Message::Assistant(a) => a.content.into_iter().find_map(|p| match p {
            AssistantContent::Tool { id, state, .. } if id == call => Some(state),
            _ => None,
        }),
        _ => None,
    })
}

fn run_of(state: Option<ToolState>) -> String {
    match state {
        Some(ToolState::Running { data: Some(data), .. }) => data["runID"].as_str().unwrap().to_string(),
        other => panic!("not running with a run: {other:?}"),
    }
}

async fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !check() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resumed_join_script_starts_after_held_subagents_are_rehydrated() {
    let root = std::env::temp_dir().join(format!("oc-codemode-join-restart-{}", std::process::id()));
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

    // The parent runs the script; the held child's own prompt keeps it busy (its turn never answers) so its job stays
    // unacknowledged.
    let parent_turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let p = parent_turns.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let p = p.clone();
            async move {
                let raw = body.0.to_string();
                if raw.contains("You name conversations") {
                    return text("Title");
                }
                if raw.contains("CHILD TASK") {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    return text("late");
                }
                match p.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => tool_call("call_script", "execute", json!({ "code": "return await tools.probe({})" })),
                    _ => text("Waiting."),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let dir = root.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    let config = json!({
        "model": "mock/m1",
        "providers": {"mock": {
            "name": "Mock",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
            "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
        }},
        "permissions": [{"action": "*", "resource": "*", "effect": "allow"}],
        "experimental": { "full_codemode": true, "subagent_join": true }
    });
    std::fs::write(dir.join("opencode.json"), config.to_string()).unwrap();

    let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    let probe = Arc::new(Probe { app: Mutex::new(Weak::new()), seen: seen.clone(), hold: hold.clone() });

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.6.4");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();
    *probe.app.lock() = Arc::downgrade(&app);
    engine.extra_tools.lock().push(probe.clone());

    let session = app
        .sessions
        .create(CreateInput { location: Some(LocationRef { directory: dir.display().to_string(), workspace_id: None }), ..Default::default() })
        .await
        .unwrap()
        .id;
    // A subagent of the parent whose running row the previous server left behind, unclaimed: the next server holds
    // it. Its own prompt waits in its inbox.
    let child = app
        .sessions
        .create(CreateInput { parent_id: Some(session.clone()), title: Some("held child".into()), agent: Some("general".into()), ..Default::default() })
        .await
        .unwrap()
        .id;
    app.sessions.prompt(&child, PromptInput { text: "CHILD TASK".into(), ..Default::default() }).await.unwrap();
    let recovery = JobRecovery::Subagent {
        parent_session_id: session.clone(),
        child_session_id: child.clone(),
        agent: "general".into(),
        description: "held child".into(),
        outstanding: None,
        after_seq: None,
    };
    app.db
        .with(|c| {
            c.execute(
                "INSERT INTO job (notification_id, id, session_id, child_session_id, kind, title, status, output, error, recovery, time_created, time_updated) VALUES (?1, ?2, ?3, ?2, 'subagent', 'held child', 'running', NULL, NULL, ?4, 1, 1)",
                rusqlite::params![oc_schema::id::message(), child, session, serde_json::to_string(&recovery).unwrap()],
            )
        })
        .unwrap();

    // The script waits in the idempotent probe at the handoff: its run is saved and parked.
    app.sessions.prompt(&session, PromptInput { text: "Run the script".into(), ..Default::default() }).await.unwrap();
    app.coordinator().wake(&session, Scope::Input);
    wait_until("the probe", || seen.lock().len() == 1).await;
    let run = run_of(tool_state(&app, &session, "call_script"));
    assert!(oc_core::codemode_runs::suspend_all().await);
    assert!(oc_core::codemode_runs::saved_run(&run));
    wait_until("the saved run to park", || oc_core::codemode_runs::parked(&run)).await;

    // The next server boots on the same database.
    oc_core::codemode_runs::forget_saved();
    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let next = App::new(global, db, "2.6.4");
    let engine2 = Engine::new(next.clone(), &oc_core::services::default_services(&next));
    engine2.install();
    *probe.app.lock() = Arc::downgrade(&next);
    engine2.extra_tools.lock().push(probe.clone());
    engine2.resume_suspended().await.unwrap();

    // The resumed script's probe runs again, live, and by then the held child's job is registered.
    wait_until("the resumed probe", || seen.lock().len() == 2).await;
    let ids = seen.lock()[1].clone();
    assert!(ids.contains(&child), "{ids:?}");
    assert!(next.jobs.get(&child).is_some());
    // The call is settled as moved to the background job of its run.
    assert!(matches!(tool_state(&next, &session, "call_script"), Some(ToolState::Completed { .. })));

    hold.add_permits(8);
    let _ = next.stop_execution(&child, oc_core::coordinator::Reason::User).await;
    std::fs::remove_dir_all(&root).ok();
}
