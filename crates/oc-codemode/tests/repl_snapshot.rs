//! Session snapshots (`codemode_repl`) beyond the recorded corpus: the build check, and what a restore cannot carry
//! over (ocd saves values, not its interpreter's suspended frames, so these are documented differences).

use std::sync::Arc;

use futures::future::BoxFuture;
use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::{Host, HttpClient, HttpRequest, HttpResponse, Json, ToolCallError};
use oc_codemode::session::{CellOptions, SessionOptions, build_id};
use serde_json::json;

struct NoTools;

impl Host for NoTools {
    fn call(&self, _path: &str, _input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        Box::pin(async { Ok(None) })
    }
}

struct Mock;

impl HttpClient for Mock {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse, String>> {
        Box::pin(async move {
            Ok(HttpResponse {
                url: request.url.clone(),
                status: 200,
                status_text: "OK".into(),
                redirected: false,
                headers: vec![("Content-Type".into(), "text/plain".into())],
                body: b"body".to_vec(),
            })
        })
    }
}

fn runtime() -> CodeMode {
    let extensions = vec![oc_codemode::web::extension(Arc::new(Mock))];
    CodeMode::new(Vec::new(), Arc::new(NoTools), extensions, ExecutionLimits::default()).unwrap()
}

async fn value(session: &oc_codemode::session::Session, code: &str) -> serde_json::Value {
    session.eval(code, CellOptions::default()).await.to_json()
}

#[tokio::test(flavor = "current_thread")]
async fn snapshots_from_another_build_or_not_json_are_refused() {
    let runtime = runtime();
    let session = runtime.session(SessionOptions::default());
    value(&session, "let kept = 1").await;
    let saved = session.save(None).await.unwrap();
    let text = String::from_utf8(saved.clone()).unwrap();
    assert!(text.contains(build_id()));

    let other = text.replace(build_id(), "ocd-codemode 0.0.0+session-0");
    let error = runtime.restore_session(other.as_bytes(), SessionOptions::default()).err().unwrap();
    assert_eq!(
        error.0,
        format!(
            "This state was saved by another ocd build (ocd-codemode 0.0.0+session-0); this runtime is {}, so it can't resume it.",
            build_id()
        )
    );
    let error = runtime.restore_session(b"\xff not json", SessionOptions::default()).err().unwrap();
    assert!(error.0.starts_with("Invalid snapshot: the bytes are not UTF-8 JSON ("), "{}", error.0);

    let restored = runtime.restore_session(&saved, SessionOptions::default()).unwrap();
    assert_eq!(value(&restored, "kept").await["value"], json!(1));
}

#[tokio::test(flavor = "current_thread")]
async fn a_held_fetch_response_is_lost() {
    let runtime = runtime();
    let session = runtime.session(SessionOptions::default());
    let held = value(&session, "const res = await fetch('https://example.test/a'); res.status").await;
    assert_eq!(held["value"], json!(200));
    let saved = session.save(None).await.unwrap();
    let restored = runtime.restore_session(&saved, SessionOptions::default()).unwrap();
    let after = value(&restored, "let r; try { await res.text() } catch (e) { r = [e.name, e.message] } [res.status, res.url, r]").await;
    assert_eq!(
        after["value"],
        json!([
            200,
            "https://example.test/a",
            ["TypeError", "The function text came from the host and was lost when the run was suspended; get it again after resuming."]
        ])
    );
    // A new request works as before.
    let fresh = value(&restored, "await (await fetch('https://example.test/b')).text()").await;
    assert_eq!(fresh["value"], json!("body"));
}

#[tokio::test(flavor = "current_thread")]
async fn suspended_generators_and_pending_promises_are_lost() {
    let runtime = runtime();
    let session = runtime.session(SessionOptions::default());
    value(&session, "function* g() { yield 1; yield 2 } const it = g(); it.next(); const pending = new Promise(() => {}); const done = Promise.resolve('d')").await;
    let saved = session.save(None).await.unwrap();
    let restored = runtime.restore_session(&saved, SessionOptions::default()).unwrap();
    let after = value(
        &restored,
        "let r; try { it.next() } catch (e) { r = e.name } [r, [...g()], await Promise.race([pending, done]), typeof pending.then]",
    )
    .await;
    assert_eq!(after["value"], json!(["TypeError", [1, 2], "d", "function"]));
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_without_a_store_cannot_unload_and_an_idle_one_saves() {
    let runtime = runtime();
    let session = runtime.session(SessionOptions::default());
    assert_eq!(
        session.unload(None).await.err().unwrap().0,
        "The session has no store configured for unloading bindings."
    );
    let saved = session.save(Some(10)).await.err().unwrap();
    assert!(saved.0.starts_with("The session's state takes "), "{}", saved.0);
    assert!(saved.0.ends_with(" bytes, more than the 10-byte limit, so it couldn't be saved."), "{}", saved.0);
}
