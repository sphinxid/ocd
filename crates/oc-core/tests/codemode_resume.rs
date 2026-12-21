//! Resume by replay after a planned handoff (S16, ocd's stand-in for 2.4.6's suspend and resume;
//! `execute-durable.test.ts`, `durable-tool-restart.test.ts`). A handoff saves a running full script; the next server
//! re-runs it from the start with its journaled calls answered from the journal (no repeated side effects), its
//! draws pinned, and an idempotent call that was in flight run again. The call is settled as still running, and the
//! result arrives as a `<background-result kind="codemode">` notice. A script that can't be saved (a call not safe to
//! repeat still running) keeps going and is reported interrupted, and a re-run that goes another way is lost. The
//! next server is a newer version, which still resumes the saved runs (2.6.4, #71308).
//!
//! The restart is played in one process: a second `App` on the same database stands for the next server, while the
//! first keeps its parked job, as a process that has not exited yet would.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{body::Body, response::Response, routing::post, Router};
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

#[derive(Default)]
struct Mock {
    turns: Mutex<VecDeque<Vec<Value>>>,
    requests: Mutex<Vec<Value>>,
}

/// A Code Mode tool with a side effect: every call is recorded, and none may be repeated.
struct Effect {
    name: &'static str,
    calls: Arc<Mutex<Vec<Value>>>,
    /// Waits for a release before it answers.
    hold: Option<Arc<tokio::sync::Semaphore>>,
    idempotent: bool,
    started: tokio::sync::mpsc::UnboundedSender<&'static str>,
}

#[async_trait]
impl Tool for Effect {
    fn name(&self) -> &str {
        self.name
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { codemode: true, idempotent: self.idempotent, ..ToolOptions::default() }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new(self.name, "A test tool", json!({"type": "object", "properties": {}}))
    }
    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let n = {
            let mut calls = self.calls.lock();
            calls.push(input);
            calls.len()
        };
        let _ = self.started.send(self.name);
        if let Some(hold) = &self.hold {
            hold.acquire().await.unwrap().forget();
        }
        Ok(ToolResult::text(format!("{}#{n}", self.name)))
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

fn completed_text(state: Option<ToolState>) -> String {
    match state {
        Some(ToolState::Completed { content, .. }) => content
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

fn run_of(state: Option<ToolState>) -> String {
    match state {
        Some(ToolState::Running { data: Some(data), .. }) => data["runID"].as_str().unwrap().to_string(),
        other => panic!("not running with a run: {other:?}"),
    }
}

/// The session's Code Mode notices, in its history or still in its inbox.
fn notices(app: &App, session: &str) -> Vec<String> {
    let mut out: Vec<String> = app
        .db
        .session_messages(session)
        .unwrap()
        .into_iter()
        .filter_map(|(_, m)| match m {
            Message::Synthetic { text, .. } if text.starts_with("<background-result kind=\"codemode\"") => Some(text),
            _ => None,
        })
        .collect();
    for (_, kind, payload, ..) in app.db.session_inbox(session).unwrap() {
        let text = payload["text"].as_str().unwrap_or_default().to_string();
        if kind == "synthetic" && text.starts_with("<background-result kind=\"codemode\"") {
            out.push(text);
        }
    }
    out
}

async fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !check() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saved_script_resumes_by_replay_after_a_restart() {
    let root = std::env::temp_dir().join(format!("oc-codemode-resume-{}", std::process::id()));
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

    let mock = Arc::new(Mock::default());
    let m = mock.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let m = m.clone();
            async move {
                if body.0.to_string().contains("You name conversations") {
                    return sse(&text("Title"));
                }
                m.requests.lock().push(body.0.clone());
                let turn = m.turns.lock().pop_front().unwrap_or_else(|| text("Out of turns."));
                sse(&turn)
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
        "experimental": { "full_codemode": true }
    });
    std::fs::write(dir.join("opencode.json"), config.to_string()).unwrap();
    // A project with the Code Mode REPL too.
    let repl_dir = root.join("repl");
    std::fs::create_dir_all(&repl_dir).unwrap();
    let mut repl_config = config.clone();
    repl_config["experimental"]["codemode_repl"] = json!(true);
    std::fs::write(repl_dir.join("opencode.json"), repl_config.to_string()).unwrap();

    // The tools, shared by both servers as a real service's would be.
    let effects = Arc::new(Mutex::new(Vec::new()));
    let reads = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let read_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let write_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    let tools = || -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(Effect { name: "effect", calls: effects.clone(), hold: None, idempotent: false, started: started_tx.clone() }),
            Arc::new(Effect { name: "slowread", calls: reads.clone(), hold: Some(read_gate.clone()), idempotent: true, started: started_tx.clone() }),
            Arc::new(Effect { name: "slowwrite", calls: writes.clone(), hold: Some(write_gate.clone()), idempotent: false, started: started_tx.clone() }),
        ]
    };

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    // The next server is a newer version: a saved run's fingerprint names its format, not the version that saved
    // it, so a run suspended by one version resumes in the next (2.6.4, #71308).
    let app = App::new(global, db, "1.0.0");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();
    engine.extra_tools.lock().extend(tools());
    let session_in = |dir: &std::path::Path| {
        let app = app.clone();
        let directory = dir.display().to_string();
        async move {
            app.sessions
                .create(CreateInput { location: Some(LocationRef { directory, workspace_id: None }), ..Default::default() })
                .await
                .unwrap()
                .id
        }
    };
    let session = || session_in(&dir);
    let prompt = |id: String| {
        let app = app.clone();
        async move {
            app.sessions.prompt(&id, PromptInput { text: "Run the script".into(), ..Default::default() }).await.unwrap();
            app.coordinator().wake(&id, Scope::Input);
        }
    };

    // A foreground script: a side effect, a draw, then an idempotent read that is still running at the handoff.
    let code = "const r = Math.random()\nconst a = await tools.effect({ r })\nconst b = await tools.slowread({})\nreturn JSON.stringify([a, b, r, Date.now() > 0])";
    let saved = session().await;
    mock.turns.lock().push_back(tool_call("call_saved", "execute", json!({ "code": code })));
    prompt(saved.clone()).await;
    for expected in ["effect", "slowread"] {
        let name = tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("the tool started").unwrap();
        assert_eq!(name, expected);
    }
    let run = run_of(tool_state(&app, &saved, "call_saved"));

    // A script whose call isn't safe to repeat is still running: its save is refused, and it keeps going.
    let refused = session().await;
    mock.turns.lock().push_back(tool_call("call_refused", "execute", json!({ "code": "return await tools.slowwrite({})" })));
    prompt(refused.clone()).await;
    let name = tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("slowwrite started").unwrap();
    assert_eq!(name, "slowwrite");
    let refused_run = run_of(tool_state(&app, &refused, "call_refused"));

    // A REPL cell waiting on the read, after an earlier cell declared a binding and a closure on `globalThis`.
    let cell = session_in(&repl_dir).await;
    mock.turns.lock().extend([
        tool_call("call_first", "execute", json!({ "code": "let base = 40\nglobalThis.twice = () => base * 2\nreturn base" })),
        tool_call("call_cell", "execute", json!({ "code": "const b = await tools.slowread({})\nreturn base + globalThis.twice() + b.length" })),
    ]);
    prompt(cell.clone()).await;
    let name = tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("the cell's read started").unwrap();
    assert_eq!(name, "slowread");
    assert_eq!(completed_text(tool_state(&app, &cell, "call_first")), "40");
    let cell_run = run_of(tool_state(&app, &cell, "call_cell"));

    // The planned handoff (`suspendAll`): the first run is saved and stops here, its job parked and its call still
    // running; the second keeps going.
    assert!(oc_core::codemode_runs::suspend_all().await);
    assert!(oc_core::codemode_runs::saved_run(&run));
    assert!(!oc_core::codemode_runs::saved_run(&refused_run));
    assert!(oc_core::codemode_runs::saved_run(&cell_run));
    assert!(oc_core::codemode_runs::is_live(&refused_run));
    let store = oc_core::codemode_snapshots::Store::new(&app.global.cache);
    let file = store.read(&run).expect("the saved run");
    assert_eq!(file.header.fingerprint, oc_core::codemode_runs::fingerprint());
    assert_eq!(file.header.session_id, saved);
    let state: oc_core::codemode_runs::State = serde_json::from_value(file.header.state.clone()).unwrap();
    assert_eq!(state.input["code"], json!(code));
    // The side effect is journaled; the read in flight isn't, and runs again.
    assert_eq!(state.journal.entries.len(), 1, "{:?}", state.journal.entries);
    assert_eq!(state.journal.before.len(), 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(matches!(tool_state(&app, &saved, "call_saved"), Some(ToolState::Running { .. })));
    assert!(store.read(&refused_run).is_none());

    // This server stops its saved runs as a handoff leaves them: their jobs parked, the cell's interpreter left
    // behind. Both servers share this process's REPLs and run registry, which separate processes never do, so the
    // next one starts once this one is done.
    wait_until("the first server to stop its saved runs", || {
        oc_core::codemode_runs::parked(&run) && oc_core::codemode_runs::parked(&cell_run) && !oc_core::codemode_repl::global().knows(&cell)
    })
    .await;

    // The next server boots on the same database; this one's runs end with it.
    oc_core::codemode_runs::forget_saved();
    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let next = App::new(global, db, "2.0.0");
    let engine2 = Engine::new(next.clone(), &oc_core::services::default_services(&next));
    engine2.install();
    engine2.extra_tools.lock().extend(tools());
    // The read runs again and answers at once; each session's continued turn and the notice's wake take a turn.
    read_gate.add_permits(2);
    mock.turns.lock().extend([text("Waiting for the script."), text("Waiting."), text("Got the result."), text("Noted.")]);
    engine2.resume_suspended().await.unwrap();

    // The resumed call is settled as still running, and the result arrives as a notice.
    assert_eq!(completed_text(tool_state(&next, &saved, "call_saved")), format!("Script {run} is still running; its result will arrive in this session."));
    wait_until("the resumed script's notice", || !notices(&next, &saved).is_empty()).await;
    let notice = notices(&next, &saved).remove(0);
    assert!(notice.starts_with(&format!("<background-result kind=\"codemode\" id=\"{run}\" state=\"completed\">")), "{notice}");
    // The effect ran once, with the draw the result reports; the read ran twice.
    let effects = effects.lock().clone();
    assert_eq!(effects.len(), 1, "{effects:?}");
    let r = effects[0]["r"].as_f64().unwrap();
    let body = notice.lines().nth(1).unwrap();
    let result: Value = serde_json::from_str(body).unwrap_or_else(|_| panic!("{notice}"));
    assert_eq!(result[0], json!("effect#1"));
    assert!(result[1].as_str().is_some_and(|read| read.starts_with("slowread#")), "{result}");
    assert_eq!(result[2], json!(r));
    assert_eq!(result[3], json!(true));
    // The cell resumed on the saved REPL state: its binding and closure are there.
    assert_eq!(completed_text(tool_state(&next, &cell, "call_cell")), format!("Script {cell_run} is still running; its result will arrive in this session."));
    wait_until("the resumed cell's notice", || !notices(&next, &cell).is_empty()).await;
    assert_eq!(
        notices(&next, &cell)[0],
        format!("<background-result kind=\"codemode\" id=\"{cell_run}\" state=\"completed\">\n130\n</background-result>")
    );
    // Each read in flight ran again; nothing else did.
    assert_eq!(reads.lock().len(), 4);
    // The saved run is spent.
    assert!(store.read(&run).is_none());

    // The refused script is reported interrupted by the next server, and its call failed.
    wait_until("the refused script's notice", || !notices(&next, &refused).is_empty()).await;
    assert_eq!(
        notices(&next, &refused)[0],
        format!("<background-result kind=\"codemode\" id=\"{refused_run}\" state=\"cancelled\">\nInterrupted by server restart.\n</background-result>")
    );
    // (The previous server shares this process, so the next one's cancel of the run reaches it too, and either may
    // fail the call first.)
    match tool_state(&next, &refused, "call_refused") {
        Some(ToolState::Error { error, .. }) => {
            assert!(["Interrupted by server restart.", "Tool execution interrupted"].contains(&error.message.as_str()), "{error:?}")
        }
        other => panic!("not failed: {other:?}"),
    }
    assert_eq!(writes.lock().len(), 1);
    write_gate.add_permits(8);

    std::fs::remove_dir_all(&root).ok();
}
