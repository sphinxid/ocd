//! `subagent_join` (2.6.4, #71445, #71464, #71864; opt-in in a release): held subagent reports, persistent shells,
//! and the cancel tool on a held child, against an OpenAI-compatible mock provider. `subagent-report.test.ts`,
//! `subagent-completion.test.ts`, `session-store.test.ts`, `subagent-join-restart.test.ts`, `tool-cancel.test.ts`,
//! `tool-subagent.test.ts` and `subagent-idle-e2e.test.ts`. One test function: the scenarios share one engine (the
//! XDG environment is process-wide), each on its own sessions.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{body::Body, response::Response, routing::post, Router};
use oc_core::job::{StartInput, StartOptions};
use oc_core::{app::App, inbox::Scope, runner::Engine, session::{CreateInput, PromptInput}};
use oc_schema::event::Delivery;
use oc_schema::types::LocationRef;
use oc_schema::Message;
use oc_tools::host::{JobRecovery, JobStatus, PermissionError, PermissionRequest, ToolHost};
use oc_tools::tool::ToolConfig;
use oc_tools::ToolContext;
use parking_lot::Mutex;
use serde_json::{json, Value};

enum Reply {
    Text(String),
    Tool(&'static str, Value),
    /// Wait for the notify, then answer with text.
    Gated(Arc<tokio::sync::Notify>, String),
    /// Wait for the notify, then call the tool.
    GatedTool(Arc<tokio::sync::Notify>, &'static str, Value),
}

/// A request as the responder sees it: whether it is a subagent's (its history holds the subagent prefix), the last
/// message (JSON) and the whole body.
struct Request {
    child: bool,
    last: String,
    raw: String,
}

type Responder = Box<dyn FnMut(&Request) -> Reply + Send>;

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

fn text(t: &str) -> Response {
    sse(&[
        json!({"id": "r", "choices": [{"index": 0, "delta": {"role": "assistant", "content": t}}]}),
        json!({"id": "r", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
    ])
}

fn tool(name: &str, args: &Value, n: usize) -> Response {
    sse(&[
        json!({"id": "r", "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": format!("call_{n}"), "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}}]}),
        json!({"id": "r", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ])
}

struct Harness {
    app: Arc<App>,
    engine: Arc<Engine>,
    project: std::path::PathBuf,
    responder: Arc<Mutex<Responder>>,
}

/// The `<subagent>` notices delivered to a session: (message id, text, metadata).
type Report = (String, String, Value);

impl Harness {
    fn respond(&self, f: impl FnMut(&Request) -> Reply + Send + 'static) {
        *self.responder.lock() = Box::new(f);
    }

    async fn session(&self, title: &str, parent: Option<&str>) -> String {
        let location = parent.is_none().then(|| LocationRef { directory: self.project.display().to_string(), workspace_id: None });
        self.app
            .sessions
            .create(CreateInput {
                location,
                parent_id: parent.map(str::to_string),
                title: Some(title.into()),
                agent: Some(if parent.is_some() { "general" } else { "build" }.into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .id
    }

    async fn prompt(&self, session: &str, text: &str) {
        self.app.sessions.prompt(session, PromptInput { text: text.into(), ..Default::default() }).await.unwrap();
        self.app.coordinator().wake(session, Scope::Input);
    }

    async fn idle(&self, session: &str) {
        tokio::time::sleep(Duration::from_millis(30)).await;
        tokio::time::timeout(Duration::from_secs(30), self.app.coordinator().await_idle(session)).await.expect("session went idle");
    }

    fn messages(&self, session: &str) -> Vec<Message> {
        self.app.db.session_messages(session).unwrap().into_iter().map(|(_, m)| m).collect()
    }

    fn reports(&self, session: &str) -> Vec<Report> {
        self.app
            .db
            .session_messages(session)
            .unwrap()
            .into_iter()
            .filter_map(|(_, m)| match m {
                Message::Synthetic { id, text, metadata, .. } => {
                    let metadata = serde_json::to_value(metadata).unwrap_or(Value::Null);
                    (metadata["source"] == "subagent").then_some((id, text, metadata))
                }
                _ => None,
            })
            .collect()
    }

    /// `waitForReports`: at least `count` reports delivered, then the session idle.
    async fn wait_reports(&self, session: &str, count: usize) -> Vec<Report> {
        for _ in 0..1500 {
            if self.reports(session).len() >= count {
                self.idle(session).await;
                return self.reports(session);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{session}: expected {count} reports, got {:#?}", self.reports(session));
    }

    fn child_of(&self, parent: &str) -> String {
        self.app.db.with(|c| c.query_row("SELECT id FROM session_v2 WHERE parent_id = ? ORDER BY time_created DESC LIMIT 1", [parent], |r| r.get(0))).unwrap()
    }

    fn job_rows(&self, session: &str) -> Vec<(String, String)> {
        self.app
            .db
            .with(|c| {
                let mut s = c.prepare("SELECT notification_id, status FROM job WHERE session_id = ?1 OR child_session_id = ?1")?;
                let r = s.query_map([session], |r| Ok((r.get(0)?, r.get(1)?)))?.collect();
                r
            })
            .unwrap()
    }

    fn suspended(&self, session: &str) -> bool {
        self.app.db.with(|c| c.query_row("SELECT time_suspended IS NOT NULL FROM session_v2 WHERE id = ?", [session], |r| r.get(0))).unwrap()
    }
}

/// The parent's usual script: launch on its prompt, acknowledge the launch and every report.
fn parent(req: &Request, launch: &Value) -> Reply {
    if req.last.contains(r#"<background-result kind=\"subagent\" "#) || req.last.contains("\"tool\"") {
        return Reply::Text("parent ack".into());
    }
    Reply::Tool("subagent", launch.clone())
}

fn launch(description: &str, prompt: &str) -> Value {
    json!({"agent": "general", "description": description, "prompt": prompt})
}

/// A background command that runs until `release` exists, in the shell the tool picks (`compat`): PowerShell, as on
/// Windows by default (upstream's test assumes it there), or a POSIX shell.
fn wait_command(app: &App, release: &std::path::Path) -> String {
    use oc_tools::shell::select;
    if select::ps(&select::resolve(select::Priority::Compat, None, Some(&app.global.bin))) {
        format!("while (!(Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 25 }}; Write-Output done", release.display())
    } else {
        format!("while [ ! -e '{}' ]; do sleep 0.025; done; printf done", release.display())
    }
}

/// Creates the release files when dropped, so a failure while a background command still waits for one ends the test
/// rather than hanging it: dropping the runtime waits for the blocking task reading that command's output.
struct ReleaseOnDrop(Vec<std::path::PathBuf>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::write(path, "go");
        }
    }
}


const PREFIX: &str = "You are a subagent spawned by another session.\n";

/// A text and a tool call in one step: narration before a call.
fn narrated(t: &str, name: &str, args: &Value, n: usize) -> Response {
    sse(&[
        json!({"id": "r", "choices": [{"index": 0, "delta": {"role": "assistant", "content": t}}]}),
        json!({"id": "r", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": format!("call_{n}"), "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}}]}),
        json!({"id": "r", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ])
}

fn subagent(parent: &str, child: &str, description: &str) -> JobRecovery {
    JobRecovery::Subagent { parent_session_id: parent.into(), child_session_id: child.into(), agent: "general".into(), description: description.into(), outstanding: None, after_seq: None }
}

/// A background job owned by `session` that runs until cancelled.
fn owned(h: &Harness, id: &str, session: &str, persistent: bool) {
    h.app.jobs.start_input(StartInput {
        id: id.into(),
        kind: "shell".into(),
        title: Some("bun test".into()),
        metadata_session: Some(session.into()),
        recovery: Some(JobRecovery::Shell { session_id: session.into(), shell_id: id.into(), command: "bun test".into(), persistent: persistent.then_some(true) }),
        notification_id: None,
        background: true,
        run: Box::pin(futures::future::pending()),
    });
}

/// A child of `parent` with its task admitted, not yet run.
async fn child_with_task(h: &Harness, parent: &str, title: &str) -> String {
    let child = h.session(title, Some(parent)).await;
    h.app.sessions.prompt(&child, PromptInput { text: format!("{PREFIX}{title}"), ..Default::default() }).await.unwrap();
    child
}

/// Answers the child's turns in order, and acknowledges every report in the parent.
fn turns(h: &Harness, answers: &[&'static str]) {
    let answers = Arc::new(Mutex::new(answers.iter().rev().copied().collect::<Vec<_>>()));
    h.respond(move |req| if req.child { Reply::Text(answers.lock().pop().unwrap_or("extra").into()) } else { Reply::Text("parent ack".into()) });
}

fn body(child: &str, state: &str, description: &str, text: &str) -> String {
    format!("<background-result kind=\"subagent\" sessionID=\"{child}\" state=\"{state}\" description=\"{description}\">\n{text}\n</background-result>")
}

async fn settled(h: &Harness, id: &str) {
    for _ in 0..1500 {
        if h.app.jobs.get(id).is_none_or(|job| job.status != JobStatus::Running) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{id} still running");
}

/// Nothing arrives in `session` for a while.
async fn quiet(h: &Harness, session: &str) {
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.reports(session).is_empty(), "{:#?}", h.reports(session));
}

struct NoHost;

#[async_trait]
impl ToolHost for NoHost {
    async fn ask_permission(&self, _request: PermissionRequest) -> Result<(), PermissionError> {
        Ok(())
    }
}

fn tool_context(h: &Harness, session: &str) -> ToolContext {
    ToolContext {
        codemode: false,
        parent_call_id: None,
        calls: None,
        session_id: session.into(),
        message_id: "msg_cancel".into(),
        call_id: "call_cancel".into(),
        agent: "build".into(),
        directory: h.project.clone(),
        worktree: h.project.clone(),
        project_id: "prj".into(),
        workspace_id: None,
        global: Arc::new(oc_util::Global::resolve()),
        cancel: tokio_util::sync::CancellationToken::new(),
        stop: Default::default(),
        progress: Arc::new(|_| {}),
        config: Arc::new(ToolConfig { subagent_join: true, ..Default::default() }),
        host: Arc::new(NoHost),
    }
}

/// subagent-completion.test.ts (2.6.4, #71464).
#[test]
fn joins_texts_and_hides_outstanding_under_join() {
    let message = |text: &str| -> Message {
        serde_json::from_value(json!({
            "id": "msg_a", "type": "assistant", "agent": "build",
            "model": {"id": "m", "providerID": "p"},
            "content": [{"type": "text", "text": text}],
            "time": {"created": 1, "completed": 2}
        }))
        .unwrap()
    };
    assert_eq!(oc_core::job::subagent_texts(&[message("Turn one"), message("Turn two")]), "Turn one\n\nTurn two");
    assert_eq!(oc_core::job::subagent_texts(&[]), oc_core::job::NO_TEXT);
    assert_eq!(oc_core::job::subagent_texts(&[message("")]), oc_core::job::NO_TEXT);

    let JobRecovery::Subagent { parent_session_id, child_session_id, agent, description, .. } = subagent("ses_p", "ses_c", "Audit") else { unreachable!() };
    let recovery = JobRecovery::Subagent {
        parent_session_id,
        child_session_id,
        agent,
        description,
        outstanding: Some(vec![json!({"kind": "shell", "sessionID": "ses_c", "shellID": "sh_1", "command": "sleep 9"})]),
        after_seq: None,
    };
    let shown = oc_core::job::subagent_notice(JobStatus::Completed, Some("done".into()), None, None, &recovery).unwrap();
    assert!(shown.text.contains("state=\"running\"") && shown.text.contains("Background work still running:"));
    let joined = oc_core::job::subagent_notice_with(JobStatus::Completed, Some("done".into()), None, None, &recovery, true).unwrap();
    assert_eq!(joined.text, body("ses_c", "completed", "Audit", "done"));
}

/// subagent-report.test.ts "reports a failed turn immediately through the isolated failed-turn branch point".
#[test]
fn only_a_succeeded_turn_holds() {
    use oc_core::subagent_report::{should_hold, Outcome};
    assert!(should_hold(&Outcome::Succeeded));
    assert!(!should_hold(&Outcome::Failed("x".into())));
    assert!(!should_hold(&Outcome::Interrupted));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_join() {
    let root = std::env::temp_dir().join(format!("oc-subjoin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        unsafe { std::env::set_var(k, root.join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.join("home"));
        std::env::set_var("OPENCODE_DISABLE_FILEWATCHER", "1");
    }

    let responder: Arc<Mutex<Responder>> = Arc::new(Mutex::new(Box::new(|_: &Request| Reply::Text("idle".into()))));
    let mock = responder.clone();
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let (mock, counter) = (mock.clone(), counter.clone());
            async move {
                let raw = body.0.to_string();
                if raw.contains("You name conversations") {
                    return text("Title");
                }
                let last = body.0["messages"].as_array().and_then(|m| m.last()).cloned().unwrap_or(Value::Null).to_string();
                let req = Request { child: raw.contains("You are a subagent spawned by another session."), last, raw };
                let reply = (mock.lock())(&req);
                let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                match reply {
                    Reply::Text(t) => text(&t),
                    Reply::Tool(name, args) => tool(name, &args, n),
                    // Here a gated text is the narration of a tool call.
                    Reply::Gated(_, t) => narrated(&t, "glob", &json!({"pattern": "*.md"}), n),
                    Reply::GatedTool(gate, name, args) => {
                        gate.notified().await;
                        tool(name, &args, n)
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    std::fs::write(
        project.join("opencode.json"),
        json!({
            "model": "mock/m1",
            "experimental": {"subagent_depth": 2, "subagent_join": true},
            "permissions": [{"action": "*", "resource": "*", "effect": "allow"}],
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

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.6.4");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();
    let h = Harness { app, engine, project: project.clone(), responder };

    // ---- tool-subagent.test.ts "subagent_join wording simplifies idle wording while leaving flag-off unchanged"
    let p = h.session("Parent", None).await;
    let args = launch("check things", "look around");
    h.respond(move |req| if req.child { Reply::Text("child done".into()) } else { parent(req, &args) });
    h.prompt(&p, "start").await;
    let reports = h.wait_reports(&p, 1).await;
    let child = h.child_of(&p);
    let msgs = h.messages(&p);
    let Message::Assistant(first) = &msgs[1] else { panic!("{msgs:#?}") };
    let oc_schema::message::AssistantContent::Tool { state: oc_schema::message::ToolState::Completed { content, .. }, .. } = &first.content[0] else {
        panic!("{:?}", first.content)
    };
    let launched = serde_json::to_value(content).unwrap()[0]["text"].as_str().unwrap().to_string();
    assert!(
        launched.starts_with(&format!("The subagent is working in the background (sessionID: {child}). You will receive a <background-result kind=\"subagent\"> message when it goes idle.\n")),
        "{launched}"
    );
    assert_eq!(reports[0].1, body(&child, "completed", "check things", "child done"));
    h.idle(&child).await;
    settled(&h, &child).await;
    assert!(h.app.jobs.pending_background().is_empty());

    // ---- subagent-report.test.ts "holds while non-persistent owned work runs, then delivers one terminal multi-turn
    // report"
    let p = h.session("Parent", None).await;
    let child = child_with_task(&h, &p, "Child audit").await;
    owned(&h, "sh_join_owned", &child, false);
    turns(&h, &["Turn one final", "Turn two final"]);
    oc_core::job::start_subagent(&h.app, subagent(&p, &child, "Child audit"), None, false);
    h.idle(&child).await;
    quiet(&h, &p).await;
    assert_eq!(h.app.jobs.get(&child).map(|job| job.status), Some(JobStatus::Running));
    assert!(!h.suspended(&child));
    assert_eq!(h.job_rows(&p), [(h.app.jobs.get(&child).unwrap().notification_id.unwrap(), "running".to_string())]);
    // A later turn while still blocked stays pinned to the original cursor.
    h.prompt(&child, "keep going").await;
    h.idle(&child).await;
    quiet(&h, &p).await;
    assert_eq!(h.app.jobs.get(&child).map(|job| job.status), Some(JobStatus::Running));
    // A quiet cancel of the blocking job rechecks the held report.
    assert!(h.app.jobs.cancel_quiet("sh_join_owned"));
    let reports = h.wait_reports(&p, 1).await;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].1, body(&child, "completed", "Child audit", "Turn one final\n\nTurn two final"));
    assert_eq!(reports[0].2["state"], "completed");
    settled(&h, &child).await;
    assert!(h.app.jobs.get(&child).is_none_or(|job| job.status == JobStatus::Completed));
    assert!(h.app.jobs.pending_background().is_empty());

    // ---- "reports immediately when only persistent shells are running"
    let p = h.session("Parent", None).await;
    let child = child_with_task(&h, &p, "Persistent only").await;
    owned(&h, "sh_join_persistent", &child, true);
    turns(&h, &["Persistent turn done"]);
    oc_core::job::start_subagent(&h.app, subagent(&p, &child, "Persistent only"), None, false);
    let reports = h.wait_reports(&p, 1).await;
    assert_eq!(reports[0].1, body(&child, "completed", "Persistent only", "Persistent turn done"));
    settled(&h, &child).await;
    assert_eq!(h.app.jobs.get("sh_join_persistent").map(|job| job.status), Some(JobStatus::Running));
    assert!(h.app.jobs.cancel_quiet("sh_join_persistent"));
    assert!(h.app.jobs.pending_background().is_empty());

    // ---- tool-shell.test.ts "exposes persistent on the direct shell, implies background and ignores an explicit
    // timeout", through a child's own call: the shell runs on past its timeout, listed and recovered as persistent, and
    // the child's report doesn't wait for it
    let release = root.join("release-persistent");
    let _release = ReleaseOnDrop(vec![release.clone()]);
    let command = wait_command(&h.app, &release);
    let p = h.session("Parent", None).await;
    let child = child_with_task(&h, &p, "Serve").await;
    let cmd = command.clone();
    h.respond(move |req| {
        if !req.child {
            Reply::Text("parent ack".into())
        } else if req.last.contains("\"tool\"") {
            Reply::Text("Server started.".into())
        } else {
            Reply::Tool("shell", json!({"command": cmd, "persistent": true, "timeout": 50, "description": "Serve"}))
        }
    });
    oc_core::job::start_subagent(&h.app, subagent(&p, &child, "Serve"), None, false);
    let reports = h.wait_reports(&p, 1).await;
    assert_eq!(reports[0].1, body(&child, "completed", "Serve", "Server started."));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let listed: Vec<Value> = h.app.jobs.background_jobs().iter().map(|job| job.to_value()).filter(|job| job["sessionID"] == json!(child)).collect();
    assert_eq!(listed.len(), 1, "{listed:#?}");
    assert_eq!((listed[0]["kind"].clone(), listed[0]["status"].clone(), listed[0]["persistent"].clone()), (json!("shell"), json!("running"), json!(true)));
    let shell_job = listed[0]["id"].as_str().unwrap().to_string();
    let row = h.app.jobs.pending_background().into_iter().find(|row| row["id"] == json!(shell_job)).unwrap();
    assert_eq!(row["recovery"]["persistent"], json!(true));
    assert!(h.app.jobs.cancel_quiet(&shell_job));
    std::fs::write(&release, "go").unwrap();
    settled(&h, &child).await;

    // ---- "cancelling an idle held subagent via Job.cancel stops its work and settles the cancelled report"
    let p = h.session("Parent", None).await;
    let child = child_with_task(&h, &p, "Cancel held").await;
    owned(&h, "sh_join_cancel", &child, false);
    turns(&h, &["Will be held"]);
    oc_core::job::start_subagent(&h.app, subagent(&p, &child, "Cancel held"), None, false);
    h.idle(&child).await;
    quiet(&h, &p).await;
    assert_eq!(h.app.jobs.cancel(&child).map(|job| job.status), Some(JobStatus::Cancelled));
    let reports = h.wait_reports(&p, 1).await;
    assert_eq!(reports[0].1, body(&child, "cancelled", "Cancel held", "Subagent cancelled"));
    settled(&h, "sh_join_cancel").await;
    assert!(h.app.jobs.get("sh_join_cancel").is_none_or(|job| job.status != JobStatus::Running));
    for _ in 0..500 {
        if h.app.jobs.pending_background().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(h.app.jobs.pending_background().is_empty(), "{:#?}", h.app.jobs.pending_background());
    assert!(!h.suspended(&child));

    // ---- "teardown cancel of a held grandchild unblocks its held ancestor"
    let p = h.session("Parent", None).await;
    let child = child_with_task(&h, &p, "Ancestor").await;
    let grandchild = h.session("Grandchild", Some(&child)).await;
    h.app.jobs.start_input(StartInput {
        id: grandchild.clone(),
        kind: "subagent".into(),
        title: Some("Grandchild".into()),
        metadata_session: None,
        recovery: Some(subagent(&child, &grandchild, "Grandchild")),
        notification_id: None,
        background: true,
        run: Box::pin(futures::future::pending()),
    });
    turns(&h, &["Ancestor answer"]);
    oc_core::job::start_subagent(&h.app, subagent(&p, &child, "Ancestor"), None, false);
    h.idle(&child).await;
    quiet(&h, &p).await;
    h.app.jobs.cancel_session(&grandchild);
    let reports = h.wait_reports(&p, 1).await;
    assert_eq!(reports[0].1, body(&child, "completed", "Ancestor", "Ancestor answer"));
    settled(&h, &child).await;
    assert!(h.app.jobs.get(&grandchild).is_none());

    // ---- "excludes intermediate tool-calling narration from the joined report"
    let p = h.session("Parent", None).await;
    let child = child_with_task(&h, &p, "Narrated child").await;
    let step = Arc::new(Mutex::new(0));
    let s = step.clone();
    h.respond(move |req| {
        if !req.child {
            return Reply::Text("parent ack".into());
        }
        let mut step = s.lock();
        *step += 1;
        if *step == 1 { Reply::Gated(Arc::default(), "Let me inspect the files first.".into()) } else { Reply::Text("The inspection found no issues.".into()) }
    });
    oc_core::job::start_subagent(&h.app, subagent(&p, &child, "Narrated child"), None, false);
    let reports = h.wait_reports(&p, 1).await;
    assert_eq!(reports[0].1, body(&child, "completed", "Narrated child", "The inspection found no issues."));
    settled(&h, &child).await;

    // ---- "blocks a root report on a pending notice in a grandchild subtree and releases it when removed", through
    // `Session.cancelInbox` (subagent-idle-e2e.test.ts, #71864)
    let p = h.session("Parent", None).await;
    let child = child_with_task(&h, &p, "Nested inbox").await;
    let grandchild = h.session("Grandchild", Some(&child)).await;
    let pending = oc_schema::id::message();
    oc_core::inbox::admit(&h.app.bus, &h.app.sessions.locks, &grandchild, &pending, "user", json!({"text": "nested pending prompt"}), Delivery::Queue)
        .await
        .unwrap();
    turns(&h, &["Nested child done"]);
    oc_core::job::start_subagent(&h.app, subagent(&p, &child, "Nested inbox"), None, false);
    h.idle(&child).await;
    quiet(&h, &p).await;
    assert_eq!(h.app.jobs.get(&child).map(|job| job.status), Some(JobStatus::Running));
    h.app.cancel_inbox(&grandchild, &pending).await.unwrap();
    let reports = h.wait_reports(&p, 1).await;
    assert_eq!(reports[0].1, body(&child, "completed", "Nested inbox", "Nested child done"));
    settled(&h, &child).await;

    // ---- a direct child (no job) holds on its owned work and reports through a held job of its own: "persists a
    // running job row with afterSeq when a mode-none hold defers work"
    let p = h.session("Parent", None).await;
    let child = h.session("Direct held", Some(&p)).await;
    owned(&h, "sh_join_direct", &child, false);
    turns(&h, &["Direct answer"]);
    h.prompt(&child, &format!("{PREFIX}direct work")).await;
    h.idle(&child).await;
    quiet(&h, &p).await;
    let row = h.app.jobs.pending_background().into_iter().find(|row| row["id"] == json!(child)).expect("a held row");
    assert_eq!(row["status"], "running");
    assert!(row["recovery"]["afterSeq"].as_i64().is_some(), "{row:#}");
    assert!(h.app.jobs.cancel_quiet("sh_join_direct"));
    let reports = h.wait_reports(&p, 1).await;
    assert_eq!(reports[0].0, row["notificationID"].as_str().unwrap());
    assert_eq!(reports[0].1, body(&child, "completed", "Direct held", "Direct answer"));
    settled(&h, &child).await;

    // ---- tool-cancel.test.ts "cancels an idle held subagent through stopTree even without active execution"
    let cancel = oc_core::cancel_tool::CancelTool::new(&h.app);
    let p = h.session("Parent", None).await;
    let child = h.session("Held child", Some(&p)).await;
    let jobs = h.app.jobs.clone();
    let id = child.clone();
    h.app.jobs.start_full(
        StartInput {
            id: child.clone(),
            kind: "subagent".into(),
            title: Some("Held child".into()),
            metadata_session: None,
            recovery: Some(subagent(&p, &child, "Held child")),
            notification_id: None,
            background: true,
            run: Box::pin(async move {
                jobs.await_held(&id).await;
                Ok(String::new())
            }),
        },
        StartOptions { held: true, cancel: None },
    );
    let output = cancel.execute(json!({"ids": [child]}), tool_context(&h, &p)).await.unwrap();
    assert_eq!(output.output, Some(json!(format!("Cancelled {child}."))));
    assert!(h.app.jobs.get(&child).is_none_or(|job| job.status != JobStatus::Running));

    // ---- "treats a pending notice in a grandchild subtree as busy and stops the tree"
    let p = h.session("Parent", None).await;
    let child = h.session("Idle child", Some(&p)).await;
    let grandchild = h.session("Grandchild", Some(&child)).await;
    let pending = oc_schema::id::message();
    oc_core::inbox::admit(&h.app.bus, &h.app.sessions.locks, &grandchild, &pending, "user", json!({"text": "pending notice"}), Delivery::Queue)
        .await
        .unwrap();
    let output = cancel.execute(json!({"ids": [child]}), tool_context(&h, &p)).await.unwrap();
    assert_eq!(output.output, Some(json!(format!("Cancelled {child}."))));
    assert!(oc_core::inbox::list(&h.app.bus, &grandchild).unwrap().is_empty());
    // Without the flag the same idle child is nobody's running work.
    let p = h.session("Parent", None).await;
    let child = h.session("Idle child", Some(&p)).await;
    let grandchild = h.session("Grandchild", Some(&child)).await;
    oc_core::inbox::admit(&h.app.bus, &h.app.sessions.locks, &grandchild, &oc_schema::id::message(), "user", json!({"text": "pending"}), Delivery::Queue)
        .await
        .unwrap();
    let mut off = tool_context(&h, &p);
    off.config = Arc::new(ToolConfig::default());
    let output = cancel.execute(json!({"ids": [child]}), off).await.unwrap();
    assert_eq!(output.output, Some(json!(format!("No running background work with id {child}."))));

    // ---- subagent-join-restart.test.ts
    restart_cases(&h).await;

    std::fs::remove_dir_all(&root).ok();
}

fn insert_row(app: &App, nid: &str, recovery: &JobRecovery, status: &str) {
    let JobRecovery::Subagent { parent_session_id, child_session_id, description, .. } = recovery else { unreachable!() };
    app.db
        .with(|c| {
            c.execute(
                "INSERT INTO job (notification_id, id, session_id, child_session_id, kind, title, status, output, error, recovery, time_created, time_updated) VALUES (?1, ?2, ?3, ?2, 'subagent', ?4, ?5, NULL, NULL, ?6, 1, 1)",
                rusqlite::params![nid, child_session_id, parent_session_id, description, status, serde_json::to_string(recovery).unwrap()],
            )
        })
        .unwrap();
}

async fn restart_cases(h: &Harness) {
    // "rehydrates an unclaimed held subagent with its notificationID and reports once": the child's turn settled
    // before the restart (its claim released) while its row still runs. Its report covers the turns after the row's
    // cursor.
    let p = h.session("Parent", None).await;
    let child = h.session("Rehydrated", Some(&p)).await;
    turns(h, &["Before the cursor", "Held answer"]);
    h.prompt(&child, &format!("{PREFIX}first")).await;
    let before = h.wait_reports(&p, 1).await;
    assert_eq!(before[0].1, body(&child, "completed", "Rehydrated", "Before the cursor"));
    let cursor: i64 = h.app.db.with(|c| c.query_row("SELECT max(seq) FROM session_message WHERE session_id = ?", [&child], |r| r.get(0))).unwrap();
    // A turn whose report the restart lost: it is read again from the cursor.
    h.prompt(&child, &format!("{PREFIX}second")).await;
    h.wait_reports(&p, 2).await;
    h.idle(&child).await;
    let JobRecovery::Subagent { parent_session_id, child_session_id, agent, description, .. } = subagent(&p, &child, "Rehydrated") else { unreachable!() };
    let recovery = JobRecovery::Subagent { parent_session_id, child_session_id, agent, description, outstanding: None, after_seq: Some(cursor) };
    insert_row(&h.app, "msg_held_row", &recovery, "running");
    turns(h, &[]);
    h.engine.resume_suspended().await.unwrap();
    let reports = h.wait_reports(&p, 3).await;
    assert_eq!(reports.len(), 3);
    assert_eq!(reports[2].0, "msg_held_row");
    assert_eq!(reports[2].1, body(&child, "completed", "Rehydrated", "Held answer"));
    settled(h, &child).await;
    for _ in 0..500 {
        if h.job_rows(&p).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(h.job_rows(&p).is_empty());
    assert!(!h.suspended(&child));

    // "wakes a held subagent when its inbox already has pending work instead of reporting"
    let p = h.session("Parent", None).await;
    let child = h.session("Woken", Some(&p)).await;
    insert_row(&h.app, "msg_woken_row", &subagent(&p, &child, "Woken"), "running");
    h.app.sessions.prompt(&child, PromptInput { text: format!("{PREFIX}pending work"), ..Default::default() }).await.unwrap();
    turns(h, &["Woken answer"]);
    h.engine.resume_suspended().await.unwrap();
    let reports = h.wait_reports(&p, 1).await;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].0, "msg_woken_row");
    assert_eq!(reports[0].1, body(&child, "completed", "Woken", "Woken answer"));
    settled(h, &child).await;
}
