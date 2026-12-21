//! OpenAI Persistent mode end to end (2.6.4, #70452 #70814 #70824): a session on the `openai` provider's
//! `gpt-6.3-astra` with its `persistent` variant gets the `<persistent_mode>` instruction and the deadline and time
//! reminders as developer messages ahead of its prompt; switched off, the instruction's removal and the notice that the
//! budget no longer applies. Against a mock of the Responses API on loopback.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::{Router, body::Body, response::Response, routing::post};
use common::*;
use parking_lot::Mutex;
use serde_json::{Value, json};

fn events(text: &str, n: usize) -> Response {
    let id = format!("resp_{n}");
    let item = format!("msg_{n}");
    let done = json!({"id": item, "type": "message", "role": "assistant", "status": "completed",
                      "content": [{"type": "output_text", "text": text, "annotations": []}]});
    let usage = json!({"input_tokens": 10, "output_tokens": 5, "total_tokens": 15,
                       "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}});
    let chunks = [
        json!({"type": "response.created", "response": {"id": id, "object": "response", "created_at": 0, "model": "gpt-6.3-astra", "status": "in_progress", "output": []}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": item, "type": "message", "role": "assistant", "content": [], "status": "in_progress"}}),
        json!({"type": "response.output_text.delta", "item_id": item, "output_index": 0, "content_index": 0, "delta": text}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": done}),
        json!({"type": "response.completed", "response": {"id": id, "object": "response", "created_at": 0, "model": "gpt-6.3-astra", "status": "completed", "output": [done], "usage": usage}}),
    ];
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("event: {}\ndata: {c}\n\n", c["type"].as_str().unwrap()));
    }
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

/// A Responses mock: records every non-title request and answers with text.
async fn mock() -> (u16, Arc<Mutex<Vec<Value>>>) {
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = bodies.clone();
    let app = Router::new().route(
        "/v1/responses",
        post(move |body: axum::Json<Value>| {
            let title = body.0.to_string().contains("title generator") || body.0.to_string().contains("You name conversations");
            let n = if title {
                0
            } else {
                let mut all = recorded.lock();
                all.push(body.0.clone());
                all.len()
            };
            async move { events(if title { "Title" } else { "Done." }, n) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, bodies)
}

async fn setup(port: u16) -> Harness {
    // SAFETY: tests only ever set this to the same value.
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let root = tempfile::tempdir().unwrap();
    let root_path = oc_util::fs::canonicalize(root.path()).unwrap();
    let cwd = root_path.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let config = json!({
        "model": "openai/gpt-6.3-astra",
        "providers": {"openai": {"settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test", "transport": "http"}}}
    });
    std::fs::write(cwd.join("opencode.json"), config.to_string()).unwrap();
    let db = oc_storage::Database::memory().unwrap();
    let app = oc_core::app::App::new(global(&root_path), db, "1.2.3");
    let services = oc_core::services::default_services(&app);
    let runner = oc_core::runner::Engine::new(app.clone(), &services);
    let opts = oc_server::ServerOptions { cwd: Some(cwd.display().to_string()), version: "1.2.3".into(), ready: true, ..Default::default() };
    let (router, _) = oc_backend::router(app.clone(), Some(runner), &opts).unwrap();
    let engine = oc_backend::Engine::new(app.clone());
    let h = Harness { app, engine, router, root, cwd };
    assert_eq!(h.get("/api/location").await.status, 200);
    h.app.plugins.await_activation(&h.dir()).await;
    h
}

impl Harness {
    async fn select(&self, session: &str, variant: &str) {
        let r = self
            .post(&format!("/api/session/{session}/model"), json!({ "model": { "providerID": "openai", "id": "gpt-6.3-astra", "variant": variant } }))
            .await;
        assert!(r.status.is_success(), "{:?}", String::from_utf8_lossy(&r.body));
    }

    async fn run(&self, session: &str, text: &str) {
        let r = self.post(&format!("/api/session/{session}/prompt"), json!({ "text": text })).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(60), self.app.coordinator().await_idle(session)).await.unwrap();
    }
}

/// Each `input` item's role and text.
fn items(body: &Value) -> Vec<(String, String)> {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let text = match &item["content"] {
                Value::String(s) => s.clone(),
                Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(""),
                _ => String::new(),
            };
            (item["role"].as_str().unwrap_or_default().to_string(), text)
        })
        .collect()
}

fn position(items: &[(String, String)], f: impl Fn(&(String, String)) -> bool) -> usize {
    items.iter().position(f).unwrap_or_else(|| panic!("not found in {items:#?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn persistent_mode_reaches_the_model_on_and_off() {
    let (port, bodies) = mock().await;
    let h = setup(port).await;
    let session = h.session().await;
    h.select(&session, "persistent").await;
    h.run(&session, "Start the task.").await;

    let entries = h.get(&format!("/api/experimental/session/{session}/instructions/entries")).await.json();
    assert_eq!(entries["data"][0]["key"], "openai.persistent-mode", "{entries}");
    let first = bodies.lock()[0].clone();
    assert!(first.to_string().contains("<context key=\\\"openai.persistent-mode\\\">\\n<persistent_mode>\\nPersistent mode is active"), "{first}");
    let list = items(&first);
    let budget = position(&list, |(_, t)| t.starts_with("<developer_instructions># Instructions\n"));
    let clock = position(&list, |(_, t)| t.starts_with("<current_time_reminder>It is "));
    let prompt = position(&list, |(_, t)| t == "Start the task.");
    assert!(budget < clock && clock < prompt, "{list:#?}");
    assert_eq!(list[budget].0, "developer");
    assert_eq!(list[clock].0, "developer");
    assert_eq!(list[prompt].0, "user");
    assert!(list[budget].1.contains("The task deadline is "), "{}", list[budget].1);

    h.select(&session, "high").await;
    h.run(&session, "Keep going.").await;
    let entries = h.get(&format!("/api/experimental/session/{session}/instructions/entries")).await.json();
    assert_eq!(entries["data"], json!([]), "{entries}");
    let second = bodies.lock().last().unwrap().clone();
    let list = items(&second);
    let removed = position(&list, |(_, t)| t.contains("The context under \"openai.persistent-mode\" no longer applies. Disregard it."));
    let off = position(&list, |(_, t)| t == "The previous reasoning budget and deadline no longer apply.");
    let prompt = position(&list, |(_, t)| t == "Keep going.");
    assert!(off < prompt && removed < prompt, "{list:#?}");
    assert_eq!(list[off].0, "developer");
    // The earlier reminders replay as developer text too, and no new deadline or time is told.
    assert_eq!(list.iter().filter(|(_, t)| t.starts_with("<current_time_reminder>")).count(), 1, "{list:#?}");

    // The reminders are hidden synthetic messages with their state.
    let messages = h.get(&format!("/api/session/{session}/message")).await.json();
    let synthetic: Vec<&Value> = messages["data"].as_array().unwrap().iter().filter(|m| m["type"] == "synthetic").collect();
    assert_eq!(synthetic.len(), 3, "{messages}");
    for message in &synthetic {
        assert!(message["metadata"]["openai.persistent-reminder"]["clock"].is_number(), "{message}");
    }
}
