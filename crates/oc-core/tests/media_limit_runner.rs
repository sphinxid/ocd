//! session-runner.test.ts (opencode 2.4.6, #68824): a provider's media-count rejection teaches the route a cap and
//! the step is resent with older media trimmed; a payload-too-large error trims media by size, then compacts like a
//! context overflow once no media is left; a compaction rejected for its media is resent as text. Against a scripted
//! Anthropic-compatible mock on 127.0.0.1; each case uses its own model, so the learned route caps stay apart.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use axum::{Router, body::Body, http::StatusCode, response::Response, routing::post};
use oc_core::{
    app::App,
    inbox::Scope,
    runner::Engine,
    session::{CreateInput, PromptInput},
};
use oc_schema::message::CompactionStatus;
use oc_schema::types::{AttachmentSource, FileAttachment, LocationRef, ModelRef};
use oc_schema::Message;
use parking_lot::Mutex;
use serde_json::{Value, json};

const IMAGE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

enum Reply {
    Stream(Vec<Value>),
    Error(u16, Value),
}

fn stream(events: &[Value]) -> Response {
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

fn text(t: &str) -> Reply {
    Reply::Stream(vec![
        json!({"type": "message_start", "message": {"id": "msg", "usage": {"input_tokens": 5}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": t}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ])
}

fn error(status: u16, message: &str) -> Reply {
    Reply::Error(status, json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}}))
}

fn count_images(body: &Value) -> usize {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|p| p["type"] == "image")
        .count()
}

fn image() -> FileAttachment {
    FileAttachment {
        data: IMAGE.into(),
        mime: "image/png".into(),
        source: AttachmentSource::Inline,
        name: None,
        description: None,
        mention: None,
    }
}

struct Harness {
    app: Arc<App>,
    project: std::path::PathBuf,
    script: Arc<Mutex<VecDeque<Reply>>>,
    /// Every main request, with the model it named.
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Harness {
    async fn session(&self, model: &str) -> String {
        let session = self
            .app
            .sessions
            .create(CreateInput {
                location: Some(LocationRef { directory: self.project.display().to_string(), workspace_id: None }),
                model: Some(ModelRef { id: model.into(), provider_id: "gateway".into(), variant: None }),
                ..Default::default()
            })
            .await
            .unwrap()
            .id;
        session
    }

    async fn prompt(&self, session: &str, text: &str, files: Vec<FileAttachment>) {
        let files = (!files.is_empty()).then_some(files);
        self.app.sessions.prompt(session, PromptInput { text: text.into(), files, ..Default::default() }).await.unwrap();
        self.settle(session).await;
    }

    async fn settle(&self, session: &str) {
        self.app.coordinator().wake(session, Scope::Input);
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(60), self.app.coordinator().await_idle(session)).await.unwrap();
    }

    fn requests(&self, model: &str) -> Vec<Value> {
        self.requests.lock().iter().filter(|r| r["model"] == model).cloned().collect()
    }

    fn messages(&self, session: &str) -> Vec<Message> {
        self.app.db.session_messages(session).unwrap().into_iter().map(|(_, m)| m).collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovers_sessions_from_media_count_and_payload_too_large_errors() {
    let root = std::env::temp_dir().join(format!("oc-media-limit-{}", std::process::id()));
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
    let script: Arc<Mutex<VecDeque<Reply>>> = Arc::default();
    let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (s2, r2) = (script.clone(), requests.clone());
    let mock = Router::new().route(
        "/v1/messages",
        post(move |body: axum::Json<Value>| {
            let reply = if body.0.to_string().contains("You name conversations") {
                text("Title")
            } else {
                r2.lock().push(body.0.clone());
                s2.lock().pop_front().unwrap_or_else(|| text("unscripted"))
            };
            async move {
                match reply {
                    Reply::Stream(events) => stream(&events),
                    Reply::Error(status, body) => Response::builder()
                        .status(StatusCode::from_u16(status).unwrap())
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let model = |context: u64, output: u64| json!({"name": "Mock", "limit": {"context": context, "output": output}, "capabilities": {"input": ["text", "image"]}});
    std::fs::write(
        project.join("opencode.json"),
        json!({
            "model": "gateway/cf-capped-images",
            "small_model": "gateway/cf-capped-images",
            "providers": {"gateway": {
                "name": "Gateway",
                "package": "@opencode/ai/providers/anthropic",
                "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
                "models": {
                    "cf-capped-images": model(200_000, 8_000),
                    "cf-text-only": model(200_000, 8_000),
                    "byte-capped": model(200_000, 8_000),
                    "compact-media-limit": model(1_000_000, 32_000),
                }
            }}
        })
        .to_string(),
    )
    .unwrap();

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.4.6");
    let services = oc_tools::tools::Services {
        formatter: Arc::new(oc_tools::formatter::Formatter::new()),
        ripgrep: Arc::new(oc_tools::ripgrep::Ripgrep::new(app.global.bin.clone(), reqwest::Client::new())),
        shell: oc_tools::shell::service::ShellService::new(app.global.data.clone(), None),
        websearch: Arc::new(oc_tools::websearch::WebSearch::new(Arc::new(NoStore), reqwest::Client::new())),
        http: reqwest::Client::new(),
    };
    let engine = Engine::new(app.clone(), &services);
    engine.install();
    let h = Harness { app: app.clone(), project: project.clone(), script: script.clone(), requests: requests.clone() };

    // ---- learns a per-route image cap and retries after media-limit without changing history
    let session = h.session("cf-capped-images").await;
    h.script.lock().extend([
        text("Answer 1"),
        text("Answer 2"),
        text("Answer 3"),
        error(400, "Invalid data for image - reason too many images in request (max 4)"),
        text("Answer 4 recovered"),
        text("Answer 5 cached"),
    ]);
    for turn in 1..=4 {
        let files = if turn == 4 { vec![image(), image()] } else { vec![image()] };
        h.prompt(&session, &format!("Turn {turn}"), files).await;
    }
    // One more image lands at 4 kept (no more than the learned trigger of 4) without another 400.
    h.prompt(&session, "Turn 5", vec![image()]).await;
    // Attempt 4 sent 5 images, rejected (max 4), trimmed to the target of 3; turn 5 sends 4.
    let sent: Vec<usize> = h.requests("cf-capped-images").iter().map(count_images).collect();
    assert_eq!(sent, [1, 2, 3, 5, 3, 4]);
    // The stored history keeps all 6 user images.
    let stored: usize = h
        .messages(&session)
        .iter()
        .map(|m| match m {
            Message::User { files, .. } => files.as_ref().map_or(0, Vec::len),
            _ => 0,
        })
        .sum();
    assert_eq!(stored, 6);

    // ---- does not retry media-limit when the request holds no matching media
    let session = h.session("cf-text-only").await;
    h.script.lock().extend([error(400, "Invalid data for image - reason too many images in request (max 32)")]);
    h.prompt(&session, "Plain text mentioning images", vec![]).await;
    assert_eq!(h.requests("cf-text-only").len(), 1);
    assert!(h.script.lock().is_empty());

    // ---- trims older media on payload-too-large, then compacts once no media remains
    let session = h.session("byte-capped").await;
    h.script.lock().extend([
        text("Answer 1"),
        text("Answer 2"),
        text("Answer 3"),
        error(413, "Request Entity Too Large"),
        text("Answer 4 after trim"),
    ]);
    for turn in 1..=4 {
        h.prompt(&session, &format!("Turn {turn}"), vec![image()]).await;
    }
    let sent: Vec<usize> = h.requests("byte-capped").iter().map(count_images).collect();
    assert_eq!(sent, [1, 2, 3, 4, 1]);
    h.script.lock().extend([
        error(413, "Request Entity Too Large"),
        error(413, "Request Entity Too Large"),
        text("## Objective\n- Compacted"),
        text("After compact"),
    ]);
    h.prompt(&session, &format!("Turn 5 {}", "x".repeat(4_000)), vec![]).await;
    assert!(h.script.lock().is_empty());
    assert!(h.messages(&session).iter().any(|m| matches!(m, Message::Compaction(_))), "{:#?}", h.messages(&session));

    // ---- a compaction rejected for its media is resent with the media as text
    let session = h.session("compact-media-limit").await;
    h.script.lock().extend([text("Answer 0")]);
    h.prompt(&session, "Request with image", vec![image()]).await;
    let before = h.requests("compact-media-limit").len();
    h.script.lock().extend([error(400, "Too many images in request: 35 > 30"), text("## Objective\n- Compacted text-only")]);
    let compaction = h.app.sessions.compact(&session, None).await.unwrap();
    h.settle(&session).await;
    let compact_requests = h.requests("compact-media-limit")[before..].to_vec();
    // The first attempt keeps the media for the prompt cache; the second omits it only after the media-limit error.
    assert_eq!(compact_requests.len(), 2, "{compact_requests:#?}");
    assert!(count_images(&compact_requests[0]) > 0);
    assert_eq!(count_images(&compact_requests[1]), 0);
    assert!(compact_requests[1].to_string().contains("[image/png omitted]"), "{:#}", compact_requests[1]);
    let id = compaction["id"].as_str().map(str::to_string).unwrap_or_default();
    let done = h.messages(&session).into_iter().any(|m| {
        matches!(&m, Message::Compaction(c) if matches!(c.status, CompactionStatus::Completed { .. })) && (id.is_empty() || m.id() == id)
    });
    assert!(done, "{:#?}", h.messages(&session));

    drop(engine);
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
