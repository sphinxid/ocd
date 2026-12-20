//! `Generate.image` retry safety (`core/test/generate.test.ts` "queued image retry safety", 2.6.4 #70299): a queued
//! route is retried only while its submit never got past the first request, so a paid background job is never
//! submitted twice; inline routes keep retrying transient failures. Every provider is a local mock.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use oc_core::{app::App, runner::Engine};
use parking_lot::Mutex;
use serde_json::{json, Value};

// Minimal valid 1x1 PNG.
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

#[derive(Default)]
struct Calls {
    submits: usize,
    polls: usize,
}

type Shared = Arc<Mutex<Calls>>;

fn global(root: &std::path::Path) -> oc_util::Global {
    let g = |p: &str| {
        let d = root.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    oc_util::Global {
        home: g("home"),
        data: g("data"),
        cache: g("cache"),
        config: g("config"),
        state: g("state"),
        tmp: g("tmp"),
        bin: g("bin"),
        log: g("log"),
        repos: g("repos"),
    }
}

struct Harness {
    engine: Arc<Engine>,
    directory: String,
    _app: Arc<App>,
    _root: tempfile::TempDir,
}

async fn harness(router: Router) -> Harness {
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let path = oc_util::fs::canonicalize(root.path()).unwrap();
    let g = global(&path);
    let config = json!({ "providers": {
        "queued": {
            "name": "Queued",
            "package": "@opencode/ai/providers/google/interactions-images",
            "settings": { "baseURL": format!("{base}/v1beta"), "apiKey": "fixture" },
            "models": { "gemini-nano-banana-3": { "name": "Banana", "type": "image" } },
        },
        "inline": {
            "name": "Inline",
            "package": "@opencode/ai/providers/openai/images",
            "settings": { "baseURL": format!("{base}/v1"), "apiKey": "fixture" },
            "models": { "gpt-image-1-mini": { "name": "Mini", "type": "image" } },
        },
    } });
    std::fs::write(g.config.join("opencode.json"), config.to_string()).unwrap();
    let directory = g.config.display().to_string();
    let app = App::new(g, oc_storage::Database::memory().unwrap(), "1.2.3");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    Harness { engine, directory, _app: app, _root: root }
}

fn overloaded() -> axum::response::Response {
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": { "message": "Overloaded" } }))).into_response()
}

fn request(provider: &str, id: &str) -> Value {
    json!({ "model": { "providerID": provider, "id": id }, "prompt": "A lighthouse" })
}

// "retries a queued image initial submit that failed with 503 before being accepted"
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_a_queued_image_initial_submit_that_failed_before_being_accepted() {
    let calls: Shared = Default::default();
    let router = Router::new()
        .route(
            "/v1beta/interactions",
            post(|State(c): State<Shared>| async move {
                let mut c = c.lock();
                c.submits += 1;
                if c.submits == 1 {
                    return overloaded();
                }
                Json(json!({ "id": "int_ok", "status": "in_progress" })).into_response()
            }),
        )
        .route(
            "/v1beta/interactions/{id}",
            get(|State(c): State<Shared>| async move {
                c.lock().polls += 1;
                Json(json!({
                    "id": "int_ok",
                    "status": "completed",
                    "steps": [{ "type": "model_output", "content": [{ "type": "image", "mime_type": "image/png", "data": PNG_B64 }] }],
                }))
            }),
        )
        .with_state(calls.clone());
    let h = harness(router).await;
    let result = h.engine.generate_image(&h.directory, &request("queued", "gemini-nano-banana-3")).await.unwrap();
    assert_eq!(calls.lock().submits, 2);
    assert_eq!(result["images"].as_array().unwrap().len(), 1);
    assert_eq!(result["images"][0]["mime"], json!("image/png"));
}

// "does not resubmit a queued image job when a later status poll fails": the job fails with a retryable reason (a
// rate limit) after the submit was accepted, and the generation ends after one submit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn does_not_resubmit_a_queued_image_job_when_a_later_status_poll_fails() {
    let calls: Shared = Default::default();
    let router = Router::new()
        .route(
            "/v1beta/interactions",
            post(|State(c): State<Shared>| async move {
                let mut c = c.lock();
                c.submits += 1;
                Json(json!({ "id": format!("int_{}", c.submits), "status": "in_progress" }))
            }),
        )
        .route(
            "/v1beta/interactions/{id}",
            get(|State(c): State<Shared>| async move {
                c.lock().polls += 1;
                Json(json!({ "id": "int_1", "status": "failed", "errors": [{ "code": "RESOURCE_EXHAUSTED", "message": "Slow down." }] }))
            }),
        )
        .with_state(calls.clone());
    let h = harness(router).await;
    let error = h.engine.generate_image(&h.directory, &request("queued", "gemini-nano-banana-3")).await.unwrap_err();
    assert!(error.to_string().contains("RESOURCE_EXHAUSTED"), "{error}");
    let calls = calls.lock();
    assert_eq!(calls.submits, 1);
    assert!(calls.polls >= 1);
}

// "continues retrying transient 503 failures on inline image routes"
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continues_retrying_transient_failures_on_inline_image_routes() {
    let calls: Shared = Default::default();
    let router = Router::new()
        .route(
            "/v1/images/generations",
            post(|State(c): State<Shared>| async move {
                let mut c = c.lock();
                c.submits += 1;
                if c.submits == 1 {
                    return overloaded();
                }
                Json(json!({ "data": [{ "b64_json": PNG_B64 }], "output_format": "png" })).into_response()
            }),
        )
        .with_state(calls.clone());
    let h = harness(router).await;
    let result = h.engine.generate_image(&h.directory, &request("inline", "gpt-image-1-mini")).await.unwrap();
    assert_eq!(calls.lock().submits, 2);
    assert_eq!(result["images"].as_array().unwrap().len(), 1);
}
