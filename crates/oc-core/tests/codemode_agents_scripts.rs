//! `codemode_agents` with `full_codemode` (2.4.6, #68385, #68401): an `agent()` wait lets its child take its own
//! background scripts' notices before reading the reply (`durable-tool-restart.test.ts` "waits for a resumed agent()
//! child's own background job before reading its reply", without the restart: ocd resumes no scripts, and the
//! child's turn ends while its script still runs all the same).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{body::Body, http::HeaderMap, response::Response, routing::post, Router};
use oc_core::{app::App, inbox::Scope, runner::Engine, session::{CreateInput, PromptInput}};
use oc_schema::message::{AssistantContent, ToolState};
use oc_schema::types::LocationRef;
use oc_schema::Message;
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

fn tool_call(id: &str, name: &str, args: Value) -> Vec<Value> {
    vec![
        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":""}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":args.to_string()}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
    ]
}

fn text(text: &str) -> Vec<Value> {
    vec![
        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
    ]
}

/// A Code Mode tool that waits for a release (upstream's `fake_slow`), counting the runs dropped before it.
struct Hold {
    waits: Arc<AtomicUsize>,
    cancels: Arc<AtomicUsize>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl Tool for Hold {
    fn name(&self) -> &str {
        "hold"
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { codemode: true, ..ToolOptions::default() }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new("hold", "Wait for release", json!({"type": "object", "properties": {}}))
    }
    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        struct Cancelled(Arc<AtomicUsize>, bool);
        impl Drop for Cancelled {
            fn drop(&mut self) {
                if self.1 {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        let mut guard = Cancelled(self.cancels.clone(), true);
        self.waits.fetch_add(1, Ordering::SeqCst);
        self.release.acquire().await.unwrap().forget();
        guard.1 = false;
        Ok(ToolResult::text("held"))
    }
}

fn completed_text(app: &App, session: &str, call: &str) -> String {
    let part = app.db.session_messages(session).unwrap().into_iter().find_map(|(_, m)| match m {
        Message::Assistant(a) => a.content.into_iter().find(|p| matches!(p, AssistantContent::Tool { id, .. } if id == call)),
        _ => None,
    });
    match part {
        Some(AssistantContent::Tool { state: ToolState::Completed { content, .. }, .. }) => content
            .iter()
            .filter_map(|c| match c {
                oc_schema::ToolContent::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("not completed: {other:?}"),
    }
}

fn assistant_texts(app: &App, session: &str) -> Vec<String> {
    app.db
        .session_messages(session)
        .unwrap()
        .into_iter()
        .flat_map(|(_, m)| match m {
            Message::Assistant(a) => a
                .content
                .into_iter()
                .filter_map(|p| match p {
                    AssistantContent::Text { text, .. } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect()
}

fn children(app: &App, parent: &str) -> Vec<String> {
    app.db
        .with(|c| {
            let mut s = c.prepare("SELECT id FROM session_v2 WHERE parent_id = ? ORDER BY id")?;
            s.query_map([parent], |r| r.get(0))?.collect()
        })
        .unwrap()
}

async fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while !check() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn agent_waits_for_its_childs_own_background_script() {
    let root = std::env::temp_dir().join(format!("oc-codemode-agents-scripts-{}", std::process::id()));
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

    let child_turns = Arc::new(AtomicUsize::new(0));
    let parent_turns = Arc::new(AtomicUsize::new(0));
    let requests: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let (c, p, r) = (child_turns.clone(), parent_turns.clone(), requests.clone());
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, body: axum::Json<Value>| {
            let (child_turns, parent_turns, requests) = (c.clone(), p.clone(), r.clone());
            async move {
                let body = body.0;
                if body.to_string().contains("You name conversations") {
                    return sse(&text("Title"));
                }
                let session = headers.get("x-opencode-session-id").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                requests.lock().push((session, body.clone()));
                if body.to_string().contains("You are a subagent started by a Code Mode script") {
                    return match child_turns.fetch_add(1, Ordering::SeqCst) {
                        0 => sse(&tool_call(
                            "call-child-execute",
                            "execute",
                            json!({ "code": "return await tools.hold({})", "background": true }),
                        )),
                        // The turn ends while its own script still waits on the hold.
                        1 => sse(&text("Still running")),
                        _ => sse(&text("child-final")),
                    };
                }
                match parent_turns.fetch_add(1, Ordering::SeqCst) {
                    0 => sse(&tool_call(
                        "call-execute",
                        "execute",
                        json!({ "code": "return await agent(\"Check the draft\", { agent: \"general\" })" }),
                    )),
                    _ => sse(&text("Done")),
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
        "permission": {"subagent": "allow"},
        "experimental": {"full_codemode": true, "codemode_agents": true}
    });
    std::fs::write(dir.join("opencode.json"), config.to_string()).unwrap();

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.4.6");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();
    let waits = Arc::new(AtomicUsize::new(0));
    let cancels = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    engine.extra_tools.lock().push(Arc::new(Hold { waits: waits.clone(), cancels: cancels.clone(), release: release.clone() }));

    let session = app
        .sessions
        .create(CreateInput {
            location: Some(LocationRef { directory: dir.display().to_string(), workspace_id: None }),
            ..Default::default()
        })
        .await
        .unwrap();
    app.sessions.prompt(&session.id, PromptInput { text: "run it".into(), ..Default::default() }).await.unwrap();
    app.coordinator().wake(&session.id, Scope::Input);

    // The child's own script has started and waits on the hold; its turn then ends with the interim text.
    wait_until("the child's script", || waits.load(Ordering::SeqCst) == 1).await;
    let child = children(&app, &session.id).into_iter().next().expect("agent() started no child");
    wait_until("the child's interim turn", || assistant_texts(&app, &child).iter().any(|t| t == "Still running")).await;
    tokio::time::timeout(Duration::from_secs(120), app.coordinator().await_idle(&child)).await.unwrap();
    // Without waiting for the child's script the wait would read the interim turn and close the child here,
    // cancelling the script that is still running.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(cancels.load(Ordering::SeqCst), 0, "the child's script was cancelled");
    assert!(app.coordinator().is_active(&session.id), "the parent's script has already finished");

    release.add_permits(1);
    wait_until("the parent's reply", || parent_turns.load(Ordering::SeqCst) >= 2).await;
    tokio::time::timeout(Duration::from_secs(120), app.coordinator().await_idle(&session.id)).await.unwrap();
    // The parent reads the child's final turn, not the interim text it ended while its script still ran.
    let out = completed_text(&app, &session.id, "call-execute");
    assert!(out.contains("child-final"), "{out}");
    assert!(!out.contains("Still running"), "{out}");
    assert_eq!(cancels.load(Ordering::SeqCst), 0);
    assert_eq!(child_turns.load(Ordering::SeqCst), 3);
    // The child took its script's notice on its last turn, and is closed.
    let last_child = requests.lock().iter().rev().find(|(s, _)| *s == child).map(|(_, b)| b.to_string()).unwrap();
    assert!(last_child.contains("held"), "{last_child}");
    let marker = app.sessions.get(&child).unwrap().metadata.and_then(|m| m.get("codemodeAgent").cloned());
    assert_eq!(marker, Some(json!({"childID": child, "structured": false, "closed": true})));

    let _ = std::fs::remove_dir_all(&root);
}
