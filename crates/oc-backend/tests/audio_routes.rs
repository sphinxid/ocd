//! `POST /api/experimental/generate/speech` and `/generate/transcription` (2.6.4 `server/src/handlers/generate.ts`) and
//! the plugin context's `experimental.generate.transcription`: the audio streamed back with the format's media type
//! and `cache-control: no-store`, the transcript under `data`, and typed errors. Providers are local mocks.

mod common;

use std::sync::Arc;

use common::*;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A provider answering every request with OpenAI's speech SSE (the audio `ID3\x04\x05` in two deltas).
async fn speech_provider() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                // Read the head and the body its content-length names.
                loop {
                    let Ok(n) = socket.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buffer).to_lowercase();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        if buffer.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let events = [
                    json!({ "type": "speech.audio.delta", "audio": "SUQz" }),
                    json!({ "type": "speech.audio.delta", "audio": "BAU=" }),
                    json!({ "type": "speech.audio.done" }),
                ];
                let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    base
}

struct Routes {
    engine: Arc<oc_backend::Engine>,
    router: axum::Router,
    _tmp: tempfile::TempDir,
}

async fn routes() -> Routes {
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let base = speech_provider().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = oc_util::fs::canonicalize(tmp.path()).unwrap();
    let g = global(&root);
    let config = json!({ "providers": {
        "speak": { "name": "Speak", "package": "@opencode/ai/providers/openai/speech",
            "settings": { "baseURL": format!("{base}/v1"), "apiKey": "k" },
            "models": { "gpt-4o-mini-tts": { "name": "Mini TTS", "type": "speech" } } },
        "custom": { "name": "Custom", "package": "@opencode/ai/providers/openai-compatible",
            "settings": { "baseURL": "http://127.0.0.1:9/v1", "apiKey": "k" },
            "models": { "m": { "name": "M" } } },
    } });
    std::fs::write(g.config.join("opencode.json"), config.to_string()).unwrap();
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let app = oc_core::app::App::new(g, oc_storage::Database::memory().unwrap(), "1.2.3");
    let runner = oc_core::runner::Engine::new(app.clone(), &oc_core::services::default_services(&app));
    let engine = oc_backend::Engine::with_runner(runner);
    let opts = oc_server::ServerOptions { cwd: Some(cwd.display().to_string()), version: "1.2.3".into(), ready: true, ..Default::default() };
    let (router, _) = oc_server::router(engine.clone() as Arc<dyn oc_server::Backend>, &opts).unwrap();
    Routes { engine, router, _tmp: tmp }
}

impl Routes {
    async fn post(&self, path: &str, body: Value) -> (u16, axum::http::HeaderMap, Vec<u8>) {
        use tower::ServiceExt;
        let request = axum::http::Request::post(path).header("content-type", "application/json").body(axum::body::Body::from(body.to_string())).unwrap();
        let res = self.router.clone().oneshot(request).await.unwrap();
        let status = res.status().as_u16();
        let headers = res.headers().clone();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec();
        (status, headers, body)
    }

    async fn json(&self, path: &str, body: Value) -> (u16, Value) {
        let (status, _, body) = self.post(path, body).await;
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speech_streams_the_audio_with_its_media_type_and_no_caching() {
    let r = routes().await;
    let (status, headers, body) = r
        .post("/api/experimental/generate/speech", json!({ "model": { "providerID": "speak", "id": "gpt-4o-mini-tts" }, "text": "Hola", "voice": "coral" }))
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(headers.get("content-type").unwrap(), "audio/mpeg");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert_eq!(body, b"ID3\x04\x05");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speech_and_transcription_report_typed_model_errors() {
    let r = routes().await;
    let unknown = json!({ "_tag": "ModelNotFoundError", "providerID": "nope", "modelID": "x", "message": "Model not found: nope/x" });
    let audio = json!({ "data": "AAAA", "mime": "audio/wav" });
    assert_eq!(
        r.json("/api/experimental/generate/speech", json!({ "model": { "providerID": "nope", "id": "x" }, "text": "Hi" })).await,
        (404, unknown.clone())
    );
    assert_eq!(
        r.json("/api/experimental/generate/transcription", json!({ "model": { "providerID": "nope", "id": "x" }, "audio": audio })).await,
        (404, unknown)
    );
    assert_eq!(
        r.json("/api/experimental/generate/speech", json!({ "model": { "providerID": "custom", "id": "m" }, "text": "Hi" })).await,
        (
            422,
            json!({ "_tag": "UnsupportedModelError", "providerID": "custom", "modelID": "m", "capability": "speech",
                    "message": "custom/m is a chat model, not a speech model" })
        )
    );
    assert_eq!(
        r.json("/api/experimental/generate/transcription", json!({ "model": { "providerID": "custom", "id": "m" }, "audio": audio })).await,
        (
            422,
            json!({ "_tag": "UnsupportedModelError", "providerID": "custom", "modelID": "m", "capability": "transcription",
                    "message": "custom/m is a chat model without audio input, not a transcription model" })
        )
    );
    let (status, body) = r
        .json("/api/experimental/generate/transcription", json!({ "model": { "providerID": "custom", "id": "m" }, "audio": { "data": "", "mime": "audio/wav" } }))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body, json!({ "_tag": "InvalidRequestError", "message": "Audio data must not be empty", "field": "audio" }));
}

/// `ctx.experimental.generate.transcription`: a plugin's call runs in process and fails with the service's tag.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugins_transcribe_through_the_generate_service() {
    use oc_plugin::PluginApi;
    let r = routes().await;
    let api = oc_backend::plugins::BackendApi::new(&r.engine, r.router.clone());
    let directory = r.engine.app.global.config.display().to_string();
    let request = oc_plugin::ApiRequest {
        location: oc_plugin::LocationRef::new(directory),
        plugin: Some("test.transcription".into()),
        method: "generate.transcription".into(),
        input: json!({ "model": { "providerID": "custom", "id": "m" }, "audio": { "data": "AAAA", "mime": "text/plain" } }),
    };
    let error = api.call(request).await.unwrap_err();
    assert_eq!(error.name.as_deref(), Some("Generate.InvalidRequestError"));
    assert_eq!(
        error.data,
        Some(json!({ "_tag": "Generate.InvalidRequestError", "field": "audio.mime", "message": "Audio mime must be an audio media type" }))
    );
}
