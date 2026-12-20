//! The Code Mode REPL in a session (`codemode_repl` with `full_codemode`, 2.4.6): `execute` calls share top-level
//! bindings, the execute description says so, the empty-REPL notice comes before a step once the REPL lost its
//! state, and a fork, a revert and a removal carry, drop and delete the saved state. Without the flag nothing changes.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Body, response::Response, routing::post, Router};
use oc_core::{app::App, inbox::Scope, runner::Engine, session::{CreateInput, PromptInput}};
use oc_schema::event::SessionEvent;
use oc_schema::message::{AssistantContent, ToolState};
use oc_schema::types::{LocationRef, Revert};
use oc_schema::Message;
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

fn execute(id: &str, code: &str) -> Vec<Value> {
    let args = json!({ "code": code }).to_string();
    vec![
        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":"execute","arguments":""}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":args}}]}}]}),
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

fn output(app: &App, session: &str, call: &str) -> String {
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
        other => panic!("not completed: {other:?} in {:?}", app.db.session_messages(session).unwrap()),
    }
}

fn notices(app: &App, session: &str) -> usize {
    app.db
        .session_messages(session)
        .unwrap()
        .into_iter()
        .filter(|(_, m)| {
            matches!(m, Message::Synthetic { metadata: Some(metadata), text, description, .. }
                if metadata.get("notice") == Some(&json!("repl-reset"))
                    && text == oc_core::codemode_repl::EMPTY_NOTICE
                    && description.as_deref() == Some("Code Mode REPL reset"))
        })
        .count()
}

fn saved(app: &App, session: &str) -> Option<oc_storage::codemode_repl::Row> {
    app.db.with(|c| oc_storage::codemode_repl::row(c, session)).unwrap()
}

async fn idle(app: &App, session: &str) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(60), app.coordinator().await_idle(session)).await.unwrap();
}

fn execute_description(request: &Value) -> String {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|t| t["function"]["name"] == "execute")
        .map(|t| t["function"]["description"].as_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repl_in_a_session() {
    let root = std::env::temp_dir().join(format!("oc-codemode-repl-{}", std::process::id()));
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
    let project = |name: &str, experimental: Value| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let config = json!({
            "model": "mock/m1",
            "experimental": experimental,
            "providers": {"mock": {
                "name": "Mock",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
                "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
            }}
        });
        std::fs::write(dir.join("opencode.json"), config.to_string()).unwrap();
        dir
    };
    let on = project("on", json!({ "full_codemode": true, "codemode_repl": true }));
    // The REPL needs full Code Mode. Since 2.5.1 it is no longer opt-in only, so `all_flags` turns it on (with
    // full Code Mode) and a flag's own `false` still wins.
    let full_only = project("full", json!({ "full_codemode": true, "all_flags": true, "codemode_repl": false, "machines": false }));
    let all_flags = project(
        "allflags",
        json!({ "all_flags": true, "machines": false, "home_memory": false, "console_watches": false, "sqlite_fts": false, "project_overlay": false }),
    );
    let repl_only = project("replonly", json!({ "codemode_repl": true }));

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.4.6");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();
    let session = |dir: &std::path::Path| {
        let app = app.clone();
        let directory = dir.display().to_string();
        async move {
            app.sessions
                .create(CreateInput { location: Some(LocationRef { directory, workspace_id: None }), ..Default::default() })
                .await
                .unwrap()
        }
    };
    let prompt = |id: String, turns: Vec<Vec<Value>>| {
        let app = app.clone();
        let mock = mock.clone();
        async move {
            mock.turns.lock().extend(turns);
            app.sessions.prompt(&id, PromptInput { text: "go".into(), ..Default::default() }).await.unwrap();
            app.coordinator().wake(&id, Scope::Input);
            idle(&app, &id).await;
        }
    };

    // The flag applies only with full Code Mode.
    for (dir, repl) in [(&on, true), (&full_only, false), (&all_flags, true), (&repl_only, false)] {
        let s = session(dir).await;
        let selected = engine.select(&s.id).await.unwrap();
        assert_eq!(selected.snapshot.repl, repl, "{}", dir.display());
        let description = oc_core::codemode::execute_definition(&selected.snapshot).map(|d| d.description).unwrap_or_default();
        assert_eq!(description.contains(oc_codemode::execute_tool::REPL_LINE), repl, "{description}");
        assert_eq!(description.contains("Each call is a fresh program"), !repl, "{description}");
    }

    // Top-level bindings persist across execute calls, and the description the model gets says so.
    let s1 = session(&on).await;
    prompt(s1.id.clone(), vec![execute("call_1", "const x = 41; let note = 'kept'; x"), text("Defined.")]).await;
    assert!(output(&app, &s1.id, "call_1").contains("41"), "{}", output(&app, &s1.id, "call_1"));
    assert!(execute_description(&mock.requests.lock()[0]).contains(oc_codemode::execute_tool::REPL_LINE));
    prompt(s1.id.clone(), vec![execute("call_2", "const x = 1; [x, note]"), text("Redeclared.")]).await;
    let second = output(&app, &s1.id, "call_2");
    assert!(second.contains("1") && second.contains("kept"), "{second}");
    let row = saved(&app, &s1.id).expect("the REPL state is saved");
    assert!(row.visible_seq > 0);
    assert_eq!(row.mode_and_build().0.as_deref(), Some("full:plain"));
    assert_eq!(notices(&app, &s1.id), 0);

    // A fork through the latest message shares the state.
    let s2 = app.sessions.fork(&s1.id, None).unwrap();
    assert!(saved(&app, &s2.id).is_some());
    // 2.6.4 (#70429): every cell gets the calling session's `sessionID`, the fork's own here.
    prompt(s2.id.clone(), vec![execute("call_3", "[x * 2, note, sessionID]"), text("Forked.")]).await;
    let forked = output(&app, &s2.id, "call_3");
    assert!(forked.contains("2") && forked.contains(&format!("\"{}\"", s2.id)), "{forked}");

    // A revert to before the first call drops the fork's state; the parent keeps its own.
    let first_user = app
        .db
        .session_messages(&s2.id)
        .unwrap()
        .into_iter()
        .find_map(|(_, m)| matches!(m, Message::User { .. }).then(|| m.id().to_string()))
        .unwrap();
    app.bus
        .commit_one(SessionEvent::RevertStaged {
            session_id: s2.id.clone(),
            revert: Revert { message_id: first_user, part_id: None, snapshot: None, files: None },
        })
        .unwrap();
    app.sessions.revert_commit_now(&s2.id).unwrap();
    assert!(saved(&app, &s2.id).is_none());
    assert!(saved(&app, &s1.id).is_some());

    // Once the REPL lost its state (a row another build saved), the next step gets the notice, once.
    oc_core::codemode_repl::global().forget(&s1.id);
    app.db
        .with(|c| c.execute("UPDATE codemode_repl_session SET metadata = '{\"mode\":\"full:plain\",\"build\":\"other\"}' WHERE session_id = ?", [&s1.id]))
        .unwrap();
    let before = mock.requests.lock().len();
    prompt(s1.id.clone(), vec![execute("call_4", "const y = typeof x; y"), text("Empty.")]).await;
    assert_eq!(notices(&app, &s1.id), 1);
    assert!(mock.requests.lock()[before].to_string().contains("The Code Mode REPL is empty"));
    assert!(output(&app, &s1.id, "call_4").contains("undefined"), "{}", output(&app, &s1.id, "call_4"));
    prompt(s1.id.clone(), vec![text("Still fine.")]).await;
    assert_eq!(notices(&app, &s1.id), 1, "the REPL has state again");

    // Closing a subagent child (`agent()` close) forgets its REPL interpreter; its saved state stays.
    let child = app
        .sessions
        .create(CreateInput {
            location: Some(LocationRef { directory: on.display().to_string(), workspace_id: None }),
            parent_id: Some(s1.id.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(engine.select(&child.id).await.unwrap().snapshot.subagent);
    prompt(child.id.clone(), vec![execute("call_child", "const inChild = 3; inChild"), text("Child.")]).await;
    assert!(output(&app, &child.id, "call_child").contains("3"), "{}", output(&app, &child.id, "call_child"));
    assert!(oc_core::codemode_repl::global().is_warm(&child.id));
    oc_core::codemode_agents::close_agent(&app, &child.id).await;
    assert!(!oc_core::codemode_repl::global().is_warm(&child.id));
    assert!(saved(&app, &child.id).is_some());

    // Removing the session deletes its saved state.
    assert!(saved(&app, &s1.id).is_some());
    app.sessions.remove(&s1.id).unwrap();
    assert!(saved(&app, &s1.id).is_none());
    assert!(!oc_core::codemode_repl::global().is_warm(&s1.id));
    let _ = std::fs::remove_dir_all(&root);
}
