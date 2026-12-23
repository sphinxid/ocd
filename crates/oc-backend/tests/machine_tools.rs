//! The tools on a paired machine (`machines` on, 2.4.5): a mock model calls the file tools and the shell on `gpu:`
//! paths, which a stand-in worker on loopback serves from this host, and `/api/shell` runs a command in a machine's
//! cwd. Ported from upstream's `file-access.test.ts`, `tool-*-environment.test.ts` and `shell-remote.test.ts`, where
//! they can run here; nothing leaves 127.0.0.1.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::{Router, body::Body, response::Response, routing::post};
use common::*;
use oc_machine::identity::Key;
use oc_machine::join::{self, InviteReach};
use oc_machine::link::Fixed;
use oc_machine::worker::{self, UpdateAnswer, WsCarrier};
use parking_lot::Mutex;
use serde_json::{Value, json};

enum Turn {
    Tool(&'static str, Value),
    Text(&'static str),
}

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

type Script = Arc<Mutex<Vec<Turn>>>;

/// An OpenAI-compatible mock answering with the turns of its script, recording the request bodies.
async fn provider() -> (u16, Arc<Mutex<Vec<Value>>>, Script) {
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let script: Script = Arc::new(Mutex::new(Vec::new()));
    let scripted = script.clone();
    let recorded = bodies.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let is_title = body.0.to_string().contains("You name conversations");
            let turn = if is_title {
                None
            } else {
                recorded.lock().push(body.0.clone());
                let mut script = scripted.lock();
                Some(if script.is_empty() { Turn::Text("done") } else { script.remove(0) })
            };
            async move {
                let usage = json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15});
                match turn {
                    None => sse(&[
                        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":"Title"}}]}),
                        json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage}),
                    ]),
                    Some(Turn::Tool(name, args)) => sse(&[
                        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":name,"arguments":args.to_string()}}]}}]}),
                        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":usage}),
                    ]),
                    Some(Turn::Text(text)) => sse(&[
                        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
                        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage}),
                    ]),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, bodies, script)
}

struct Setup {
    h: Harness,
    /// The server's base URL (`http://127.0.0.1:<port>`).
    #[cfg_attr(not(unix), allow(dead_code))]
    base: String,
    bodies: Arc<Mutex<Vec<Value>>>,
    script: Script,
    /// The machine's directory: a plain folder on this host, served by the stand-in worker.
    remote: std::path::PathBuf,
    worker: tokio::task::JoinHandle<()>,
    /// Every message the server sent the stand-in worker, in order.
    received: Arc<Mutex<Vec<Value>>>,
}

/// A backend with the session runner, `machines` on, a mock provider, every permission allowed, and a stand-in worker
/// linked as `gpu` over the server's WebSocket.
async fn setup() -> Setup {
    setup_with(json!({ "*": "allow" }), true).await
}

async fn setup_with(permission: Value, machines: bool) -> Setup {
    let (port, bodies, script) = provider().await;
    // SAFETY: tests only ever set this to the same value.
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let root = tempfile::tempdir().unwrap();
    let root_path = oc_util::fs::canonicalize(root.path()).unwrap();
    let cwd = root_path.join("work");
    let remote = root_path.join("remote");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&remote).unwrap();
    let global = global(&root_path);
    if machines {
        std::fs::write(global.config.join("opencode.json"), r#"{"experimental":{"machines":true}}"#).unwrap();
    }
    let config = json!({
        "model": "mock/m1",
        "permission": permission,
        "providers": {"mock": {
            "name": "Mock",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
            "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
        }}
    });
    std::fs::write(cwd.join("opencode.json"), config.to_string()).unwrap();
    let db = oc_storage::Database::memory().unwrap();
    let app = oc_core::app::App::new(global, db, "1.2.3");
    let services = oc_core::services::default_services(&app);
    let runner = oc_core::runner::Engine::new(app.clone(), &services);
    let opts = oc_server::ServerOptions { cwd: Some(cwd.display().to_string()), version: "1.2.3".into(), ready: true, ..Default::default() };
    let (router, _) = oc_backend::router(app.clone(), Some(runner), &opts).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let served = router.clone();
    tokio::spawn(async move { axum::serve(listener, served).await.unwrap() });
    let engine = oc_backend::Engine::new(app.clone());
    let h = Harness { app, engine, router, root, cwd };
    let received: Arc<Mutex<Vec<Value>>> = Arc::default();
    let worker = if machines { link(&h, &base, "gpu", 9, &remote, received.clone()).await } else { tokio::spawn(async {}) };
    Setup { h, base, bodies, script, remote, worker, received }
}

/// Pairs and links a stand-in worker as `name`, whose home is `home`.
async fn link(h: &Harness, base: &str, name: &str, seed: u8, home: &std::path::Path, received: Arc<Mutex<Vec<Value>>>) -> tokio::task::JoinHandle<()> {
    let machines = h.app.machines();
    let _ = machines.add(name).await;
    let invite = join::decode(&machines.invite(name, &[InviteReach::Url(base.into())], true).await.unwrap()).unwrap();
    let url = format!("{}/api/experimental/machine/link", base.replacen("http://", "ws://", 1));
    let carrier = WsCarrier::connect(&url).await.unwrap();
    let key = Key::from_seed(&[seed; 32]);
    let link = worker::connect(carrier, &invite.home, &key, Some(&invite.secret), &Fixed::default()).await.expect("linked");
    let task = tokio::spawn(worker::serve_recording(link, worker::hello(&home.display().to_string(), &format!("{name}-1")), UpdateAnswer::default(), received));
    for _ in 0..2400 {
        if h.app.machines().list().iter().any(|m| m["id"] == name && m["status"]["type"] == "online") {
            return task;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{name} never came online");
}

impl Setup {
    /// What the model answers, turn by turn.
    fn script(&self, turns: Vec<Turn>) {
        *self.script.lock() = turns;
    }

    /// A path on the machine, as the model writes it, with the machine's own separators (the stand-in worker runs on
    /// this host, so a Windows host has a Windows machine).
    fn on(&self, relative: &str) -> String {
        let path = relative.split('/').filter(|part| !part.is_empty()).fold(self.remote.clone(), |path, part| path.join(part));
        oc_machine::path::format("gpu", &path.display().to_string())
    }

    async fn session(&self) -> String {
        let r = self.h.post("/api/session", json!({})).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        r.json()["data"]["id"].as_str().unwrap().to_string()
    }

    /// Prompts the session and waits until it is idle.
    async fn run(&self, session: &str, text: &str) {
        let asked = self.bodies.lock().len();
        let r = self.h.post(&format!("/api/session/{session}/prompt"), json!({ "text": text })).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        // The run has started once the coordinator knows it or the model was asked; then it is waited out.
        for _ in 0..6000 {
            if self.h.app.coordinator().is_active(session) || self.bodies.lock().len() > asked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::timeout(Duration::from_secs(120), self.h.app.coordinator().await_idle(session)).await.unwrap();
    }

    /// The tool results the model was sent, in order.
    fn results(&self) -> Vec<String> {
        let bodies = self.bodies.lock();
        let last = bodies.last().cloned().unwrap_or(Value::Null);
        last["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["role"] == "tool")
            .map(|m| match &m["content"] {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect()
    }

    /// Whether a tool result carries `message`: the results are JSON, so the message is compared as JSON text.
    fn failed_with(result: &str, message: &str) -> bool {
        result.contains(&format!("\"message\":{}", serde_json::to_string(message).unwrap()))
    }

    /// The synthetic messages of a session.
    fn synthetics(&self, session: &str) -> Vec<Value> {
        self.h
            .app
            .db
            .session_messages(session)
            .unwrap()
            .into_iter()
            .filter_map(|(_, m)| match m {
                oc_schema::Message::Synthetic { text, metadata, .. } => Some(json!({ "text": text, "metadata": metadata })),
                _ => None,
            })
            .collect()
    }
}

#[tokio::test]
async fn the_file_tools_work_on_a_machine_path() {
    let s = setup().await;
    std::fs::create_dir_all(s.remote.join("sub")).unwrap();
    std::fs::write(s.remote.join("sub").join("AGENTS.md"), "Remote rules.\n").unwrap();
    std::fs::write(s.remote.join("sub").join("notes.txt"), "one\ntwo\n").unwrap();
    s.script(vec![
        Turn::Tool("write", json!({ "path": s.on("made/a.txt"), "content": "hello\nworld\n" })),
        Turn::Tool("edit", json!({ "path": s.on("made/a.txt"), "oldString": "hello", "newString": "goodbye" })),
        Turn::Tool("read", json!({ "path": s.on("made/a.txt") })),
        Turn::Tool("read", json!({ "path": s.on("sub/notes.txt") })),
        Turn::Tool("read", json!({ "path": s.on("sub") })),
        Turn::Tool("glob", json!({ "pattern": "*.txt", "path": s.on("") })),
        Turn::Tool("grep", json!({ "pattern": "one", "path": s.on("") })),
        Turn::Tool("read", json!({ "path": "nowhere:/x" })),
        Turn::Text("done"),
    ]);
    let session = s.session().await;
    s.run(&session, "work on gpu").await;

    // The worker wrote the file on the machine (this host), its parent folder included, and the edit changed it.
    assert_eq!(std::fs::read_to_string(s.remote.join("made").join("a.txt")).unwrap(), "goodbye\nworld\n");
    let results = s.results();
    assert_eq!(results.len(), 8, "{results:#?}");
    assert!(results[2].contains("1: goodbye") && results[2].contains("2: world"), "{}", results[2]);
    assert!(results[3].contains("1: one"), "{}", results[3]);
    // A directory on the machine is listed.
    assert!(results[4].contains("notes.txt") && results[4].contains("AGENTS.md"), "{}", results[4]);
    // The machine has no rg: search says so.
    assert!(results[5].contains("Search is not available on gpu yet."), "{}", results[5]);
    assert!(results[6].contains("Search is not available on gpu yet."), "{}", results[6]);
    // With the flag on, a prefix that names no machine fails the read, and says why after the tool's own message. A
    // deliberate difference: 2.6.4's session keeps only "Unable to read nowhere:/x".
    assert!(Setup::failed_with(&results[7], "Unable to read nowhere:/x: No machine named \"nowhere\"."), "{}", results[7]);

    // Reading inside a machine folder with an AGENTS.md loads it, named by its machine path.
    let agents = s.on("sub/AGENTS.md");
    let synthetics = s.synthetics(&session);
    let loaded = synthetics
        .iter()
        .find(|m| m["metadata"]["instruction"]["paths"] == json!([agents]))
        .unwrap_or_else(|| panic!("the machine's AGENTS.md was loaded as {agents}: {synthetics:#?}"));
    assert_eq!(loaded["text"], format!("Instructions from: {agents}\nRemote rules.\n"));
    // Only once, however often the folder is read.
    assert_eq!(synthetics.iter().filter(|m| m["metadata"]["instruction"]["paths"] == json!([agents])).count(), 1);
}

#[tokio::test]
async fn a_relative_or_offline_machine_path_says_why() {
    let s = setup().await;
    s.script(vec![
        Turn::Tool("read", json!({ "path": "gpu:relative.txt" })),
        Turn::Tool("write", json!({ "path": s.on("x.txt"), "content": "x" })),
        Turn::Text("done"),
    ]);
    // The worker goes away: the machine is still paired, and offline.
    s.worker.abort();
    for _ in 0..2400 {
        if s.h.app.machines().list().iter().any(|m| m["id"] == "gpu" && m["status"]["type"] == "offline") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let session = s.session().await;
    s.run(&session, "go").await;
    let results = s.results();
    assert_eq!(results.len(), 2, "{results:#?}");
    // A relative machine path and an offline machine fail the read and the write, and each says why after the tool's
    // own message (2.6.4's session keeps only the tool's message). A prefixed path must be absolute on its machine (or
    // start with ~/), as the machine's own rules write one: the stand-in worker runs on this host.
    let example = if cfg!(windows) { "gpu:C:\\…" } else { "gpu:/…" };
    let not_absolute = format!("Machine paths are absolute or start with ~/: write {example} or gpu:~/… (for a local folder with that name, start with ./)");
    assert!(Setup::failed_with(&results[0], &format!("Unable to read gpu:relative.txt: {not_absolute}")), "{}", results[0]);
    let offline = format!("Unable to write {}: gpu is offline, command not sent", s.on("x.txt"));
    assert!(Setup::failed_with(&results[1], &offline), "{}", results[1]);
    assert!(!s.remote.join("x.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn the_shell_runs_on_the_machine_its_workdir_names() {
    let s = setup().await;
    s.script(vec![
        Turn::Tool("shell", json!({ "command": "pwd; echo from-the-machine; echo $OPENCODE", "workdir": s.on("") })),
        Turn::Tool("shell", json!({ "command": "true", "workdir": s.on("missing") })),
        Turn::Text("done"),
    ]);
    let session = s.session().await;
    s.run(&session, "run there").await;
    let results = s.results();
    assert_eq!(results.len(), 2, "{results:#?}");
    assert!(results[0].contains(&s.remote.display().to_string()), "{}", results[0]);
    assert!(results[0].contains("from-the-machine"), "{}", results[0]);
    // The command sees the variables the tool sets, not this server's environment.
    assert!(results[0].contains("\n1"), "{}", results[0]);
    // A missing working directory fails the command, and says why after the shell's own message.
    let missing = s.remote.join("missing").display().to_string();
    let message = format!("Unable to execute command: true: Working directory does not exist on gpu: {missing}");
    assert!(Setup::failed_with(&results[1], &message), "{}", results[1]);
    // The worker wrote the output under the machine's home cache.
    let cache = s.remote.join(".cache").join("opencode").join("shell");
    assert!(std::fs::read_dir(&cache).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".out")));
}

// A deliberate difference from 2.6.4, whose session keeps only the tool's own message: a tool that failed on a
// machine says why after it, so the session shows the reason. The error's type still comes from the cause.
#[tokio::test]
async fn a_tool_that_failed_on_a_machine_says_why() {
    let s = setup().await;
    std::fs::write(s.remote.join("a.txt"), "hello\n").unwrap();
    s.script(vec![
        Turn::Tool("shell", json!({ "command": "echo hi", "workdir": "nowhere:/x" })),
        Turn::Tool("shell", json!({ "command": "echo hi", "workdir": s.on("") })),
        Turn::Tool("edit", json!({ "path": s.on("a.txt"), "oldString": "hello", "newString": "bye" })),
        Turn::Tool("glob", json!({ "pattern": "*.txt", "path": s.on("") })),
        Turn::Text("done"),
    ]);
    // The worker goes away: the machine is still paired, and offline.
    s.worker.abort();
    for _ in 0..2400 {
        if s.h.app.machines().list().iter().any(|m| m["id"] == "gpu" && m["status"]["type"] == "offline") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let session = s.session().await;
    s.run(&session, "go").await;
    let results = s.results();
    assert_eq!(results.len(), 4, "{results:#?}");
    let unknown = "Unable to execute command: echo hi: No machine named \"nowhere\".";
    assert!(Setup::failed_with(&results[0], unknown), "{}", results[0]);
    let offline = "gpu is offline, command not sent";
    assert!(Setup::failed_with(&results[1], &format!("Unable to execute command: echo hi: {offline}")), "{}", results[1]);
    assert!(Setup::failed_with(&results[2], &format!("Unable to edit {}: {offline}", s.on("a.txt"))), "{}", results[2]);
    assert!(Setup::failed_with(&results[3], &format!("Unable to find files matching *.txt: {offline}")), "{}", results[3]);
    assert_eq!(std::fs::read_to_string(s.remote.join("a.txt")).unwrap(), "hello\n");
    // The session stores the same message, and the type from the cause.
    let parts = s.h.app.db.session_messages(&session).unwrap();
    let stored = serde_json::to_string(&parts.iter().map(|(_, m)| serde_json::to_value(m).unwrap()).collect::<Vec<_>>()).unwrap();
    assert!(stored.contains(&serde_json::to_string(unknown).unwrap()), "{stored}");
}

#[cfg(unix)]
#[tokio::test]
async fn api_shell_runs_a_command_in_a_machine_cwd() {
    let s = setup().await;
    let r = s.h.post("/api/shell", json!({ "command": "pwd; printf 'a\\nb\\n'", "cwd": s.on("") })).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    let info = r.json()["data"].clone();
    let id = info["id"].as_str().unwrap().to_string();
    let home_cache = s.remote.join(".cache").join("opencode").join("shell").join(format!("{id}.out"));
    assert_eq!(info["file"], oc_machine::path::format("gpu", &home_cache.display().to_string()));
    assert_eq!(info["cwd"], s.remote.display().to_string());
    let mut status = Value::Null;
    for _ in 0..2400 {
        status = s.h.get(&format!("/api/shell/{id}")).await.json()["data"].clone();
        if status["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!((status["status"].clone(), status["exit"].clone()), (json!("exited"), json!(0)), "{status}");
    let output = s.h.get(&format!("/api/shell/{id}/output")).await.json()["data"].clone();
    assert_eq!(output["output"], format!("{}\na\nb\n", s.remote.display()));
    // Removing the command deletes its file on the machine.
    let r = s.h.req_in(None, "DELETE", &format!("/api/shell/{id}"), None).await;
    assert!(r.status.is_success(), "{}", r.status);
    for _ in 0..2400 {
        if !home_cache.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!home_cache.exists());

    // An unknown or offline machine answers 503 `{service: "shell"}`.
    let r = s.h.post("/api/shell", json!({ "command": "true", "cwd": "gpu:relative" })).await;
    assert_eq!(r.status, 503, "{:?}", String::from_utf8_lossy(&r.body));
    assert!(r.json().to_string().contains("shell"));
    assert!(s.h.app.machines().remove("gpu").await);
    let _ = s.base.clone();
}

/// The system prompt of the request the model was sent `n`th (from 0).
fn system_of(body: &Value) -> String {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "system" || m["role"] == "user")
        .map(|m| match &m["content"] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn cd_moves_the_session_onto_a_machine_from_the_next_step() {
    let s = setup().await;
    std::fs::write(s.remote.join("AGENTS.md"), "Machine folder rules.\n").unwrap();
    std::fs::write(s.remote.join("notes.txt"), "remote notes\n").unwrap();
    let to = s.on("");
    let cd = format!("return await tools.cd({{ path: {} }})", serde_json::to_string(&to).unwrap());
    s.script(vec![
        Turn::Tool("execute", json!({ "code": cd })),
        // A relative path now resolves on the machine.
        Turn::Tool("read", json!({ "path": "notes.txt" })),
        Turn::Tool("execute", json!({ "code": "return await tools.cd({ path: null })" })),
        Turn::Tool("execute", json!({ "code": "return await tools.cd({ path: \"   \" })" })),
        Turn::Text("done"),
    ]);
    let session = s.session().await;
    s.run(&session, "go to the machine").await;
    let results = s.results();
    assert_eq!(results.len(), 4, "{results:#?}");
    // Code Mode returns the tool's structured output.
    assert!(results[0].contains(&format!("\"cwd\":{}", serde_json::to_string(&to).unwrap())) && results[0].contains("\"environment\":\"gpu\""), "{}", results[0]);
    assert!(results[1].contains("1: remote notes"), "{}", results[1]);
    assert!(results[2].contains("\"cwd\":null"), "{}", results[2]);
    assert!(results[3].contains("Working directory path must not be empty."), "{}", results[3]);

    // The step after the cd told the model where it is now, and loaded the machine folder's AGENTS.md.
    let bodies = s.bodies.lock().clone();
    let after_cd = system_of(&bodies[1]);
    // A change reaches the model as a system update, whose text is escaped.
    assert!(after_cd.contains(&format!("<system-update>\nThe environment you are running in is now:\n&lt;env&gt;\n  Working directory: {to}\n  Machine: gpu\n  Commands and relative paths run on gpu, not on this server.\n&lt;/env&gt;")), "{after_cd}");
    assert!(after_cd.contains(&format!("Instructions from: {}\nMachine folder rules.", s.on("AGENTS.md"))), "{after_cd}");
    assert!(after_cd.contains("Other machines are available: gpu."), "{after_cd}");
    // Once reset, the working directory instructions no longer apply.
    let after_reset = system_of(&bodies[3]);
    assert!(after_reset.contains("The previous working directory instructions no longer apply."), "{after_reset}");
    // The session's public metadata never shows where the cwd is kept.
    let info = s.h.get(&format!("/api/session/{session}")).await.json();
    assert!(!info.to_string().contains("$opencode_experimental_cwd"), "{info}");
}

#[cfg(unix)]
#[tokio::test]
async fn the_shell_runs_in_a_machine_cwd_by_default() {
    let s = setup().await;
    let cd = format!("return await tools.cd({{ path: {} }})", serde_json::to_string(&s.on("")).unwrap());
    s.script(vec![Turn::Tool("execute", json!({ "code": cd })), Turn::Tool("shell", json!({ "command": "pwd" })), Turn::Text("done")]);
    let session = s.session().await;
    s.run(&session, "where").await;
    let results = s.results();
    assert!(results[1].contains(&s.remote.display().to_string()), "{}", results[1]);
}

#[tokio::test]
async fn copies_and_moves_a_file_between_this_server_and_a_machine() {
    let s = setup().await;
    std::fs::write(s.h.cwd.join("local.txt"), "payload\n").unwrap();
    std::fs::write(s.remote.join("there.bin"), vec![7u8; 5 * 1024 * 1024 + 3]).unwrap();
    let call = |tool: &str, from: &str, to: &str| {
        json!({ "code": format!("return await tools.machine.{tool}({{ from: {}, to: {} }})", serde_json::to_string(from).unwrap(), serde_json::to_string(to).unwrap()) })
    };
    let here = s.h.cwd.join("back.bin").display().to_string();
    s.script(vec![
        Turn::Tool("execute", call("copy", "local.txt", &s.on("copied.txt"))),
        Turn::Tool("execute", call("move", &s.on("there.bin"), &here)),
        Turn::Tool("execute", call("copy", "local.txt", "other.txt")),
        Turn::Tool("execute", call("copy", "local.txt", &s.on("missing/dir/x.txt"))),
        Turn::Tool("execute", json!({ "code": "return await tools.machine.list({})" })),
        Turn::Text("done"),
    ]);
    let session = s.session().await;
    s.run(&session, "transfer").await;
    let results = s.results();
    assert_eq!(results.len(), 5, "{results:#?}");
    assert_eq!(std::fs::read_to_string(s.remote.join("copied.txt")).unwrap(), "payload\n");
    assert!(results[0].contains("copied.txt"), "{}", results[0]);
    // The move streamed more than one chunk through this server and removed the source.
    assert_eq!(std::fs::read(&here).unwrap().len(), 5 * 1024 * 1024 + 3);
    assert!(!s.remote.join("there.bin").exists());
    assert!(results[2].contains("At least one path must be on a machine, such as `gpu:~/file`."), "{}", results[2]);
    assert!(results[3].contains("Destination directory for gpu:"), "{}", results[3]);
    assert!(results[3].contains("does not exist."), "{}", results[3]);
    assert!(results[4].contains("\"gpu\"") && results[4].contains("online"), "{}", results[4]);
    // No temporary file is left next to the destinations.
    let leftovers = |dir: &std::path::Path| std::fs::read_dir(dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with(".opencode-copy-")).count();
    assert_eq!(leftovers(&s.remote) + leftovers(&s.h.cwd), 0);
}

#[tokio::test]
async fn without_the_flag_there_is_no_cd_and_a_machine_path_is_a_plain_path() {
    let s = setup_with(json!({ "*": "allow" }), false).await;
    s.script(vec![Turn::Tool("write", json!({ "path": "gpu:/x.txt", "content": "plain" })), Turn::Text("done")]);
    let session = s.session().await;
    s.run(&session, "go").await;
    let first = s.bodies.lock()[0].to_string();
    assert!(!first.contains("Change this session's working directory") && !first.contains("machine_list"), "{first}");
    assert!(!first.contains("Other machines are available"));
    // `gpu:/x.txt` is a relative path in the project here, as it always was.
    let written = s.h.cwd.join("gpu:").join("x.txt");
    if cfg!(unix) {
        assert_eq!(std::fs::read_to_string(written).unwrap(), "plain");
    }
}

/// file-access.test.ts "skips remote stat RPCs when resolving inside a paired machine's working directory" and
/// environments.test.ts "routes explicit local:/ paths back to the host from a foreign cwd and refuses non-rooted
/// prefixes": with a cwd on the machine, a path inside it needs no external approval, one outside it is the machine's
/// `gpu:/dir/*`, and `local:` names this server again.
#[cfg(unix)]
#[tokio::test]
async fn a_machine_cwd_is_the_boundary_for_external_directories() {
    let s = setup_with(json!({ "*": "allow" }), true).await;
    let app = s.remote.join("app");
    std::fs::create_dir_all(app.join("sub")).unwrap();
    std::fs::create_dir_all(s.remote.join("outside")).unwrap();
    std::fs::write(app.join("inside.txt"), "inside\n").unwrap();
    std::fs::write(s.remote.join("outside").join("o.txt"), "outside\n").unwrap();
    std::fs::write(s.h.cwd.join("l.txt"), "local\n").unwrap();
    // Only the machine's app folder may be entered; nothing else outside the project.
    let config_path = s.h.cwd.join("opencode.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["permission"] = json!({ "*": "allow", "external_directory": { "*": "deny", format!("{}/*", s.on("app")): "allow" } });
    std::fs::write(&config_path, config.to_string()).unwrap();
    let cd = format!("return await tools.cd({{ path: {} }})", serde_json::to_string(&s.on("app")).unwrap());
    let local = format!("local:{}", s.h.cwd.join("l.txt").display());
    s.script(vec![
        Turn::Tool("execute", json!({ "code": cd })),
        Turn::Tool("read", json!({ "path": "inside.txt" })),
        Turn::Tool("read", json!({ "path": s.on("app/sub") })),
        Turn::Tool("read", json!({ "path": s.on("outside/o.txt") })),
        Turn::Tool("read", json!({ "path": local })),
        Turn::Tool("write", json!({ "path": "new.txt", "content": "made in the cwd\n" })),
        Turn::Text("done"),
    ]);
    let session = s.session().await;
    s.run(&session, "go").await;
    let results = s.results();
    assert_eq!(results.len(), 6, "{results:#?}");
    assert!(results[0].contains("\"environment\":\"gpu\""), "{}", results[0]);
    assert!(results[1].contains("1: inside"), "{}", results[1]);
    assert!(!results[2].contains("denied"), "{}", results[2]);
    assert!(results[3].contains("external_directory"), "{}", results[3]);
    assert!(results[4].contains("1: local"), "{}", results[4]);
    // A relative write lands in the machine cwd.
    assert_eq!(std::fs::read_to_string(app.join("new.txt")).unwrap(), "made in the cwd\n");
}

/// The file calls the server sent the stand-in worker since `from`: `(call, path)`.
fn fs_calls(s: &Setup, from: usize) -> Vec<(String, String)> {
    s.received.lock()[from..]
        .iter()
        .filter(|m| m["type"] == "fs")
        .map(|m| (m["call"].as_str().unwrap_or_default().to_string(), m["path"].as_str().unwrap_or_default().to_string()))
        .collect()
}

// 2.5.1 (#69227, `machine-path.test.ts`): a paired machine's worker checks the working directory as it starts the
// command, so the happy path asks the machine nothing about it first.
#[cfg(unix)]
#[tokio::test]
async fn skips_the_upfront_stat_on_a_remote_shell_happy_path() {
    let s = setup().await;
    std::fs::create_dir_all(s.remote.join("work")).unwrap();
    s.script(vec![Turn::Tool("shell", json!({ "command": "true", "workdir": s.on("work") })), Turn::Text("done")]);
    let session = s.session().await;
    let before = s.received.lock().len();
    s.run(&session, "run there").await;
    let results = s.results();
    assert_eq!(results.len(), 1, "{results:#?}");
    assert!(!results[0].contains("Unable to execute command"), "{}", results[0]);
    let work = s.remote.join("work").display().to_string();
    assert!(s.received.lock()[before..].iter().any(|m| m["type"] == "start" && m["cwd"] == work.as_str()));
    let stats: Vec<_> = fs_calls(&s, before).into_iter().filter(|(call, path)| call == "stat" && *path == work).collect();
    assert_eq!(stats, Vec::<(String, String)>::new());
}

// 2.5.1 (#69227, `machine-path.test.ts`): once the worker refused the start, the server asks the machine what is
// wrong with the working directory, and says so.
#[cfg(unix)]
#[tokio::test]
async fn reports_a_non_directory_remote_working_directory_when_the_start_fails() {
    let s = setup().await;
    std::fs::write(s.remote.join("not-a-dir"), "hello").unwrap();
    s.script(vec![
        Turn::Tool("shell", json!({ "command": "pwd", "workdir": s.on("not-a-dir") })),
        Turn::Tool("shell", json!({ "command": "pwd", "workdir": s.on("no/such/dir") })),
        Turn::Text("done"),
    ]);
    let session = s.session().await;
    let before = s.received.lock().len();
    s.run(&session, "run there").await;
    let results = s.results();
    assert_eq!(results.len(), 2, "{results:#?}");
    // Both fail the command, and say why after the shell's own message.
    let file = s.remote.join("not-a-dir").display().to_string();
    let missing = s.remote.join("no").join("such").join("dir").display().to_string();
    let not_a_dir = format!("Unable to execute command: pwd: Working directory is not a directory: {file}");
    assert!(Setup::failed_with(&results[0], &not_a_dir), "{}", results[0]);
    let absent = format!("Unable to execute command: pwd: Working directory does not exist on gpu: {missing}");
    assert!(Setup::failed_with(&results[1], &absent), "{}", results[1]);
    // Each start went out first, then the stat that explains it; nothing ran.
    let order: Vec<String> = s.received.lock()[before..]
        .iter()
        .filter(|m| m["type"] == "start" || (m["type"] == "fs" && m["call"] == "stat" && (m["path"] == file.as_str() || m["path"] == missing.as_str())))
        .map(|m| format!("{} {}", m["type"].as_str().unwrap(), m["cwd"].as_str().or(m["path"].as_str()).unwrap()))
        .collect();
    assert_eq!(order, [format!("start {file}"), format!("fs {file}"), format!("start {missing}"), format!("fs {missing}")]);
    assert!(!s.remote.join(".cache").join("opencode").join("shell").exists() || std::fs::read_dir(s.remote.join(".cache").join("opencode").join("shell")).unwrap().next().is_none());
}

// 2.5.1 (#69227, `tool-machine.test.ts`): a copy from a machine reads ahead, three reads of at most 1 MiB in flight,
// each written as it arrives: a write, then appends, none over 1 MiB. An empty file is one empty write.
#[tokio::test]
async fn a_copy_from_a_machine_reads_ahead_in_chunks_of_at_most_one_mib() {
    let s = setup().await;
    let payload: Vec<u8> = (0..4 * 1024 * 1024 + 100u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(s.remote.join("big.bin"), &payload).unwrap();
    std::fs::write(s.remote.join("empty.bin"), b"").unwrap();
    let call = |from: &str, to: &str| {
        json!({ "code": format!("return await tools.machine.copy({{ from: {}, to: {} }})", serde_json::to_string(from).unwrap(), serde_json::to_string(to).unwrap()) })
    };
    let out = s.h.cwd.join("out.bin");
    let empty = s.h.cwd.join("empty.bin");
    s.script(vec![
        Turn::Tool("execute", call(&s.on("big.bin"), &out.display().to_string())),
        Turn::Tool("execute", call(&s.on("empty.bin"), &empty.display().to_string())),
        Turn::Text("done"),
    ]);
    let session = s.session().await;
    let before = s.received.lock().len();
    s.run(&session, "transfer").await;
    assert_eq!(s.results().len(), 2, "{:#?}", s.results());
    assert_eq!(std::fs::read(&out).unwrap(), payload);
    assert_eq!(std::fs::read(&empty).unwrap(), b"");
    let big = s.remote.join("big.bin").display().to_string();
    let reads: Vec<(u64, u64)> = s.received.lock()[before..]
        .iter()
        .filter(|m| m["type"] == "fs" && m["call"] == "read" && m["path"] == big.as_str() && m["range"]["length"].as_u64() != Some(0))
        .map(|m| (m["range"]["offset"].as_u64().unwrap(), m["range"]["length"].as_u64().unwrap()))
        .collect();
    const K: u64 = 1024;
    // The first read alone, then doubling up to 1 MiB, so three fit in 3 MiB; reads go on until one comes back short.
    assert_eq!(reads[..4], [(0, 256 * K), (256 * K, 512 * K), (768 * K, 1024 * K), (1792 * K, 1024 * K)]);
    assert!(reads.iter().all(|(_, length)| *length <= 1024 * K), "{reads:?}");
    let mut next = 0;
    for (offset, length) in &reads {
        assert_eq!(*offset, next, "{reads:?}");
        next += length;
    }
    assert!(next >= payload.len() as u64, "{reads:?}");
    let leftovers = std::fs::read_dir(&s.h.cwd).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with(".opencode-copy-")).count();
    assert_eq!(leftovers, 0);
}
