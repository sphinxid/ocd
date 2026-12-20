//! `session.generate` with `files` and `skills` (2.6.4, #71141; session-generate.test.ts): attachments and skills go
//! into the one-shot request as a prompt's would, an unknown skill is a 400 on `skills` and an attachment that only
//! a tool could read a 400 on `files`, both before any request. Against an OpenAI-compatible mock provider.

mod common;

use std::sync::Arc;

use axum::{Router, body::Body, response::Response, routing::post};
use common::*;
use parking_lot::Mutex;
use serde_json::{Value, json};

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

/// The text parts of the last user message of a captured Chat Completions request.
fn last_user(request: &Value) -> Vec<Value> {
    let message = request["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").cloned().unwrap();
    match &message["content"] {
        Value::String(text) => vec![json!({ "type": "text", "text": text })],
        Value::Array(parts) => parts.clone(),
        other => panic!("{other}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generate_takes_files_and_skills() {
    let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = requests.clone();
    let mock = Router::new().route(
        "/v1/chat/completions",
        post(move |axum::Json(body): axum::Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().push(body);
                sse(&[
                    json!({"id": "r", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Transient answer"}}]}),
                    json!({"id": "r", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}}),
                ])
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

    let root = tempfile::tempdir().unwrap();
    let root_path = oc_util::fs::canonicalize(root.path()).unwrap();
    let cwd = root_path.join("work");
    std::fs::create_dir_all(cwd.join(".opencode/skills/review")).unwrap();
    std::fs::write(
        cwd.join(".opencode/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Review code.\n---\nCheck for duplicate branches.\n",
    )
    .unwrap();
    std::fs::write(
        cwd.join("opencode.json"),
        json!({
            "model": "mock/m1",
            "providers": {"mock": {
                "name": "Mock",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
                "models": {"m1": {"name": "Mock One", "limit": {"context": 200000, "output": 32000}}}
            }}
        })
        .to_string(),
    )
    .unwrap();
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let app = oc_core::app::App::new(global(&root_path), oc_storage::Database::memory().unwrap(), "1.2.3");
    let runner = oc_core::runner::Engine::new(app.clone(), &oc_core::services::default_services(&app));
    runner.install();
    let engine = oc_backend::Engine::with_runner(runner.clone());
    let opts = oc_server::ServerOptions { cwd: Some(cwd.display().to_string()), version: "1.2.3".into(), ready: true, ..Default::default() };
    let (router, _) = oc_server::router(engine.clone() as Arc<dyn oc_server::Backend>, &opts).unwrap();
    let h = Harness { app, engine, router, root, cwd };
    let id = h.session().await;
    // What a session's first prompt records; generation previews the instructions against it.
    let selected = runner.select(&id).await.unwrap();
    oc_core::instruction_state::prepare(&h.app.bus, &selected.sources, &id).unwrap();
    let generate = |body: Value| {
        let h = &h;
        let id = id.clone();
        async move { h.post(&format!("/api/session/{id}/generate"), body).await }
    };

    // A text file and an image go along with the prompt.
    let r = generate(json!({
        "prompt": "Summarize privately",
        "files": [{ "name": "note.txt", "uri": "data:text/plain,hello" }, { "name": "shot.png", "uri": PNG }],
    }))
    .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["data"]["text"], "Transient answer");
    let parts = last_user(&requests.lock()[0]);
    let texts: Vec<&str> = parts.iter().filter(|p| p["type"] == "text").map(|p| p["text"].as_str().unwrap()).collect();
    assert_eq!(texts, ["Summarize privately", "\n\nAttached file: note.txt\n\nhello"]);
    assert_eq!(parts.last().unwrap()["type"], "image_url", "{parts:?}");
    assert!(parts.last().unwrap()["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));

    // A selected skill's text goes first; an unknown one fails before any request.
    let skills = h.get("/api/skill").await.json();
    let skill = skills["data"].as_array().unwrap().iter().find(|s| s["name"] == "review").expect("the review skill")["id"].clone();
    let r = generate(json!({ "prompt": "Review this", "skills": [{ "id": skill }] })).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    // Text-only content reaches Chat Completions as one string: the skill's content, then the prompt.
    let parts = last_user(&requests.lock()[1]);
    let text = parts.iter().map(|p| p["text"].as_str().unwrap()).collect::<String>();
    assert!(text.starts_with("<skill_content name=\"review\">"), "{text}");
    assert!(text.contains("Check for duplicate branches."), "{text}");
    assert!(text.ends_with("</skill_content>Review this"), "{text}");
    let r = generate(json!({ "prompt": "Review this", "skills": [{ "id": "missing" }] })).await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json(), json!({ "_tag": "InvalidRequestError", "message": "Skill not found: missing", "field": "skills" }));
    assert_eq!(requests.lock().len(), 2);

    // A file the model could only read through a tool is refused rather than left out.
    let r = generate(json!({
        "prompt": "What is inside?",
        "files": [{ "name": "archive.zip", "uri": "data:application/zip;base64,UEsDBAAA" }],
    }))
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(
        r.json(),
        json!({ "_tag": "InvalidRequestError",
                "message": "Cannot include archive.zip in a one-shot answer (application/zip).", "field": "files" })
    );
    assert_eq!(requests.lock().len(), 2);
}
