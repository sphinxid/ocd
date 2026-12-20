//! Plan mode as agent instructions (2.4.3, #63669, session-runner.test.ts "agent instructions"): the plan agent's
//! text is in the system prompt of a session that starts in it, an update before the next prompt when the session
//! switches to or from it, and never a synthetic reminder message.

use std::sync::Arc;
use std::time::Duration;

use axum::{body::Body, response::Response, routing::post, Router};
use oc_core::{app::App, inbox::Scope, runner::Engine, session::{CreateInput, PromptInput}};
use oc_schema::types::LocationRef;
use serde_json::{json, Value};

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

/// The texts of a request's messages, with their roles, after the system prompt.
fn conversation(body: &Value) -> Vec<(String, String)> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .skip(1)
        .map(|m| {
            let text = match &m["content"] {
                Value::String(s) => s.clone(),
                Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(""),
                _ => String::new(),
            };
            (m["role"].as_str().unwrap_or_default().to_string(), text)
        })
        .collect()
}

fn system(body: &Value) -> String {
    let first = &body["messages"][0];
    assert_eq!(first["role"], "system");
    match &first["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(""),
        _ => String::new(),
    }
}

#[tokio::test]
async fn plan_mode_is_sent_as_agent_instructions() {
    let root = std::env::temp_dir().join(format!("oc-plan-instructions-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        unsafe { std::env::set_var(k, root.join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.join("home"));
    }

    let bodies = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
    let recorded = bodies.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let title = body.0.to_string().contains("You name conversations");
            if !title {
                recorded.lock().push(body.0.clone());
            }
            async move {
                sse(&[
                    json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","content":if title { "Title" } else { "ok" }}}]}),
                    json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}),
                ])
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::fs::write(
        project.join("opencode.json"),
        json!({
            "model": "mock/m1",
            "providers": {"mock": {
                "name": "Mock",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
                "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
            }}
        })
        .to_string(),
    )
    .unwrap();

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.4.3");
    let services = oc_tools::tools::Services {
        formatter: Arc::new(oc_tools::formatter::Formatter::new()),
        ripgrep: Arc::new(oc_tools::ripgrep::Ripgrep::new(app.global.bin.clone(), reqwest::Client::new())),
        shell: oc_tools::shell::service::ShellService::new(app.global.data.clone(), None),
        websearch: Arc::new(oc_tools::websearch::WebSearch::new(Arc::new(NoStore), reqwest::Client::new())),
        http: reqwest::Client::new(),
    };
    let engine = Engine::new(app.clone(), &services);
    engine.install();

    let location = || Some(LocationRef { directory: project.display().to_string(), workspace_id: None });
    let run = |session: String, text: &'static str| {
        let app = app.clone();
        let bodies = bodies.clone();
        async move {
            let before = bodies.lock().len();
            app.sessions.prompt(&session, PromptInput { text: text.into(), ..Default::default() }).await.unwrap();
            app.coordinator().wake(&session, Scope::Input);
            tokio::time::timeout(Duration::from_secs(20), async {
                while bodies.lock().len() == before {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("a model request");
            tokio::time::timeout(Duration::from_secs(20), app.coordinator().await_idle(&session)).await.unwrap();
            bodies.lock().last().cloned().unwrap()
        }
    };
    let selected = oc_core::agent::plan_selected(&app.global.home);
    let unselected = oc_core::agent::PLAN_UNSELECTED;

    // "puts a starting agent's instructions in the system prompt"
    let started = app.sessions.create(CreateInput { location: location(), agent: Some("plan".into()), ..Default::default() }).await.unwrap();
    let first = run(started.id.clone(), "First").await;
    // The `core/agent` source comes last among the instructions, after the environment and its temporary directory.
    let prompt = system(&first);
    assert!(prompt.contains(&format!("</env>\n\nPrefer {} over generic", app.global.tmp.display())), "{prompt}");
    assert!(prompt.contains(&format!("approved for external access.\n\n{selected}")), "{prompt}");
    // plan.test.ts (2.6.4, #71301)
    assert!(selected.contains("use the `question` tool when available"));
    assert!(!selected.contains("directly in the conversation"));
    assert_eq!(conversation(&first), [("user".to_string(), "First".to_string())]);

    // "adds instructions before the next prompt when switching in, keeping the system prompt"
    let switched = app.sessions.create(CreateInput { location: location(), ..Default::default() }).await.unwrap();
    let first = run(switched.id.clone(), "First").await;
    assert!(!system(&first).contains("Plan mode"));
    app.sessions.switch_agent(&switched.id, "plan").unwrap();
    let second = run(switched.id.clone(), "Second").await;
    assert_eq!(system(&second), system(&first));
    let texts: Vec<String> = conversation(&second).into_iter().map(|(_, text)| text).collect();
    assert_eq!(texts.first().map(String::as_str), Some("First"));
    assert_eq!(texts.last().map(String::as_str), Some("Second"));
    assert_eq!(texts.iter().filter(|t| t.contains(&selected)).count(), 1, "{texts:#?}");

    // "withdraws instructions when switching to an agent without any"
    app.sessions.switch_agent(&switched.id, "build").unwrap();
    let third = run(switched.id.clone(), "Third").await;
    assert_eq!(system(&third), system(&first));
    let texts: Vec<String> = conversation(&third).into_iter().map(|(_, text)| text).collect();
    assert_eq!(texts.iter().filter(|t| t.contains(unselected)).count(), 1, "{texts:#?}");

    // "sends nothing when switching away and back before the next step"
    app.sessions.switch_agent(&switched.id, "plan").unwrap();
    app.sessions.switch_agent(&switched.id, "build").unwrap();
    let fourth = run(switched.id.clone(), "Fourth").await;
    assert_eq!(conversation(&fourth).len(), conversation(&third).len() + 2, "{:#?}", conversation(&fourth));

    // No synthetic reminder messages are stored.
    for session in [&started.id, &switched.id] {
        let messages = app.db.session_messages(session).unwrap();
        assert!(messages.iter().all(|(_, m)| m.kind() != "synthetic"), "{messages:#?}");
    }
    std::fs::remove_dir_all(&root).ok();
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
