//! What a handoff may save of a running script's `fetch` calls (S16, `execute-durable.test.ts` 2.4.6): a GET or HEAD
//! in flight is left out and sent again when the run is re-run; a request of any other method in flight refuses the
//! save; a response whose body can still deliver data (unread, or a reader not at its end) refuses it, while one read
//! to the end, or whose body failed to parse as JSON, doesn't. A re-run answers each exchange it journaled from the
//! journal, sending nothing again, and reaches the same result.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Body, response::Response, routing::any, Router};
use futures::future::BoxFuture;
use oc_codemode::codemode::{CodeMode, ExecResult, ExecutionLimits};
use oc_codemode::host::{Host, Json, ToolCallError};
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use oc_core::codemode_journal::{JournalClient, Journal};
use serde_json::json;

/// `tools.wait()` blocks until the test lets it go; it stands for any later point of the script.
struct WaitHost {
    gate: Arc<tokio::sync::Semaphore>,
    entered: tokio::sync::mpsc::UnboundedSender<()>,
}

impl Host for WaitHost {
    fn call(&self, _path: &str, _input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        let (gate, entered) = (self.gate.clone(), self.entered.clone());
        Box::pin(async move {
            let _ = entered.send(());
            gate.acquire().await.unwrap().forget();
            Ok(Some(json!("waited")))
        })
    }
}

struct Server {
    port: u16,
    hits: Arc<AtomicUsize>,
    /// The first `/slow` request is held until this many permits.
    slow: Arc<tokio::sync::Semaphore>,
}

async fn server() -> Server {
    let hits = Arc::new(AtomicUsize::new(0));
    let slow = Arc::new(tokio::sync::Semaphore::new(0));
    let slow_hits = Arc::new(AtomicUsize::new(0));
    let (h, s, sh) = (hits.clone(), slow.clone(), slow_hits.clone());
    let router = Router::new().route(
        "/{name}",
        any(move |axum::extract::Path(name): axum::extract::Path<String>| {
            let (h, s, sh) = (h.clone(), s.clone(), sh.clone());
            async move {
                let n = h.fetch_add(1, Ordering::SeqCst) + 1;
                if name == "slow" && sh.fetch_add(1, Ordering::SeqCst) == 0 {
                    s.acquire().await.unwrap().forget();
                }
                let body = if name == "bad" { "{not json".to_string() } else { format!("{name}#{n}") };
                Response::builder().header("content-type", "text/plain").body(Body::from(body)).unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Server { port, hits, slow }
}

fn runtime(journal: &Arc<Journal>, host: Arc<dyn Host>) -> CodeMode {
    let client: Arc<dyn oc_codemode::host::HttpClient> =
        Arc::new(JournalClient { inner: Arc::new(oc_codemode::web::ReqwestClient::manual()), journal: journal.clone() });
    let tools = vec![ToolEntry::Tool(ToolDef::new("wait", "Wait", json!({})).with_output(json!({})))];
    CodeMode::new(tools, host, vec![oc_codemode::web::extension(client)], ExecutionLimits::default())
        .unwrap()
        .with_recorder(journal.recorder.clone())
}

/// Runs `code` to its end, which mustn't take long.
async fn run(runtime: CodeMode, code: &str) -> ExecResult {
    tokio::time::timeout(Duration::from_secs(60), runtime.execute(code)).await.expect("the run ended")
}

fn value(result: ExecResult) -> Json {
    match result {
        ExecResult::Success { value, .. } => value,
        ExecResult::Failure { error, .. } => panic!("{error:?}"),
    }
}

/// Runs `code` until `tools.wait()` (or the server's held `/slow`) is reached, then asks the journal for a save.
async fn save_at_wait(server: &Server, code: &str, at_slow: bool) -> (Result<oc_core::codemode_journal::Saved, String>, Arc<tokio::sync::Semaphore>) {
    let journal = Journal::new();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let runtime = runtime(&journal, Arc::new(WaitHost { gate: gate.clone(), entered: entered_tx }));
    let code = code.replace("$BASE", &format!("http://127.0.0.1:{}", server.port));
    let hits = server.hits.load(Ordering::SeqCst);
    let run = tokio::spawn(async move { runtime.execute(&code).await });
    if at_slow {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while server.hits.load(Ordering::SeqCst) == hits {
            assert!(tokio::time::Instant::now() < deadline, "the request never arrived");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    } else {
        tokio::time::timeout(Duration::from_secs(30), entered.recv()).await.expect("the script reached its wait").unwrap();
    }
    let saved = journal.freeze();
    run.abort();
    (saved, gate)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_get_in_flight_is_sent_again_when_the_run_is_re_run() {
    let server = server().await;
    let code = "const a = await (await fetch(\"$BASE/first\")).text()\nconst b = await (await fetch(\"$BASE/slow\")).text()\nreturn [a, b]";
    let (saved, _) = save_at_wait(&server, code, true).await;
    let saved = saved.expect("a GET in flight doesn't refuse the save");
    assert_eq!(saved.entries.len(), 1, "only the finished exchange is journaled: {:?}", saved.entries);
    assert_eq!(server.hits.load(Ordering::SeqCst), 2);
    server.slow.add_permits(1);
    // The re-run sends `/first` no more, and `/slow` again.
    let journal = Journal::resume(saved);
    let runtime = runtime(&journal, Arc::new(WaitHost { gate: Arc::new(tokio::sync::Semaphore::new(0)), entered: tokio::sync::mpsc::unbounded_channel().0 }));
    let code = code.replace("$BASE", &format!("http://127.0.0.1:{}", server.port));
    assert_eq!(value(run(runtime, &code).await), json!(["first#1", "slow#3"]));
    assert_eq!(server.hits.load(Ordering::SeqCst), 3);
    journal.check_spent();
    assert!(journal.diverged().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_head_in_flight_is_sent_again_and_a_post_refuses_the_save() {
    let server = server().await;
    let (saved, _) = save_at_wait(&server, "await fetch(\"$BASE/slow\", { method: \"HEAD\" })\nreturn 1", true).await;
    assert!(saved.is_ok(), "{saved:?}");
    server.slow.add_permits(1);
    let server = self::server().await;
    let (saved, _) = save_at_wait(&server, "await fetch(\"$BASE/slow\", { method: \"post\", body: \"x\" })\nreturn 1", true).await;
    assert_eq!(saved.unwrap_err(), format!("The run can't be suspended while POST http://127.0.0.1:{}/slow is running.", server.port));
    server.slow.add_permits(1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_body_refuses_the_save_and_a_spent_one_does_not() {
    let server = server().await;
    let live = format!("The run can't be suspended while it holds a response from http://127.0.0.1:{}/data whose body is still live.", server.port);
    // An unconsumed response, and a reader the script still holds, refuse the save.
    for code in [
        "const r = await fetch(\"$BASE/data\")\nawait tools.wait()\nreturn r.status",
        "const r = await fetch(\"$BASE/data\")\nconst reader = r.body.getReader()\nawait reader.read()\nawait tools.wait()\nreturn 1",
    ] {
        let (saved, _) = save_at_wait(&server, code, false).await;
        assert_eq!(saved.unwrap_err(), live, "{code}");
    }
    // A body read to its end, by `text()` or by a reader, and one whose JSON failed to parse, don't.
    for code in [
        "const r = await fetch(\"$BASE/data\")\nawait r.text()\nawait tools.wait()\nreturn 1",
        "const r = await fetch(\"$BASE/data\")\nconst reader = r.body.getReader()\nwhile (!(await reader.read()).done) {}\nawait tools.wait()\nreturn 1",
        "const r = await fetch(\"$BASE/bad\")\ntry { await r.json() } catch {}\nawait tools.wait()\nreturn 1",
    ] {
        let (saved, _) = save_at_wait(&server, code, false).await;
        assert!(saved.is_ok(), "{code}: {saved:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_re_run_draws_the_same_clock_and_random_values_and_a_different_script_diverges() {
    let server = server().await;
    // The URL carries the draws: a re-run that drew others would ask for an exchange the journal doesn't hold.
    let code = "const t = Date.now()\nconst r = Math.random()\nconst u = crypto.randomUUID()\nconst a = await (await fetch(`$BASE/first?${t}-${r}-${u}`)).text()\nawait tools.wait()\nreturn [a, Date.now() >= t]";
    let (saved, _) = save_at_wait(&server, code, false).await;
    let saved = saved.unwrap();
    assert_eq!(saved.entries.len(), 1);
    let gate = Arc::new(tokio::sync::Semaphore::new(1));
    let host = || Arc::new(WaitHost { gate: gate.clone(), entered: tokio::sync::mpsc::unbounded_channel().0 });
    let journal = Journal::resume(saved.clone());
    let base = format!("http://127.0.0.1:{}", server.port);
    assert_eq!(value(run(runtime(&journal, host()), &code.replace("$BASE", &base)).await), json!(["first#1", true]));
    journal.check_spent();
    assert!(journal.diverged().is_none(), "{:?}", journal.diverged());
    assert_eq!(server.hits.load(Ordering::SeqCst), 1, "the journaled exchange isn't sent again");

    // Another script on the same journal leaves its exchange unspent: the re-run went another way.
    gate.add_permits(1);
    let journal = Journal::resume(saved);
    let other = "await (await fetch(\"$BASE/second\")).text()\nawait tools.wait()\nreturn 1".replace("$BASE", &base);
    let _ = run(runtime(&journal, host()), &other).await;
    journal.check_spent();
    assert!(journal.diverged().is_some());
}
