//! Server plugins end to end: the real Bun sidecar runs oc-plugin's fixture plugins against the
//! backend (HTTP API) and the session runner (mock OpenAI-compatible provider).
//!
//! Bun: `OCD_BUN_PATH`, else `OCD_TEST_BUN`, else `$OCD_SCRATCH/bun144/bun-linux-x64/bun`; the tests
//! are skipped (with a message) when none exists.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::{Router, body::Body, response::Response, routing::post};
use common::*;
use parking_lot::Mutex;
use serde_json::{Value, json};

/// bun 1.4.4 in the dev scratch folder (`$OCD_SCRATCH/bun144/bun-linux-x64/bun`), when `OCD_SCRATCH` is set.
fn scratch_bun() -> Option<PathBuf> {
    std::env::var_os("OCD_SCRATCH").map(|dir| PathBuf::from(dir).join("bun144/bun-linux-x64/bun"))
}

fn bun() -> Option<PathBuf> {
    static BUN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BUN.get_or_init(|| {
        let path = std::env::var_os("OCD_BUN_PATH")
            .or_else(|| std::env::var_os("OCD_TEST_BUN"))
            .map(PathBuf::from)
            .or_else(|| scratch_bun().filter(|p| p.exists()))?;
        // SAFETY: set once, before any sidecar is spawned, to the same value in every test.
        unsafe { std::env::set_var("OCD_BUN_PATH", &path) };
        Some(path)
    })
    .clone()
}

macro_rules! require_bun {
    () => {
        if bun().is_none() {
            eprintln!("skipping: set OCD_BUN_PATH or OCD_TEST_BUN to a bun 1.4.4 binary");
            return;
        }
    };
}

fn fixture(name: &str) -> String {
    oc_util::fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../oc-plugin/tests/fixtures").join(name)).unwrap().display().to_string()
}

/// One scripted model turn.
#[derive(Clone)]
enum Turn {
    Tool(&'static str, Value),
    Text(&'static str),
}

struct Mock {
    port: u16,
    bodies: Arc<Mutex<Vec<Value>>>,
}

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

async fn mock(turns: Vec<Turn>) -> Mock {
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let script = Arc::new(Mutex::new(turns));
    let recorded = bodies.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let is_title = body.0.to_string().contains("You name conversations");
            let turn = if is_title {
                None
            } else {
                recorded.lock().push(body.0.clone());
                let mut script = script.lock();
                Some(if script.is_empty() { Turn::Text("done") } else { script.remove(0) })
            };
            async move {
                let usage = json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15});
                match turn {
                    None => sse(&[
                        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":"Plugin test"}}]}),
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
    Mock { port, bodies }
}

struct Setup {
    h: Harness,
    mock: Mock,
    /// Every event since before the location booted.
    events: Mutex<tokio::sync::broadcast::Receiver<oc_core::bus::Event>>,
}

impl Setup {
    /// The `*.updated` catalog notifications (not `project.updated`) published until the `n`th `plugin.updated`
    /// since the last call.
    async fn updates_until_plugin_updated(&self, n: usize) -> Vec<String> {
        let mut seen = Vec::new();
        let mut plugins = 0;
        let found = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let next = self.events.lock().try_recv();
                match next {
                    Ok(e) => {
                        if e.kind.ends_with(".updated") && e.kind != "project.updated" {
                            seen.push(e.kind.clone());
                        }
                        if e.kind == "plugin.updated" {
                            plugins += 1;
                            if plugins == n {
                                return;
                            }
                        }
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await;
        assert!(found.is_ok(), "{n} plugin.updated not seen: {seen:?}");
        seen
    }

    /// The `*.updated` notifications published so far.
    fn updates(&self) -> Vec<String> {
        let mut events = self.events.lock();
        let mut seen = Vec::new();
        while let Ok(e) = events.try_recv() {
            if e.kind.ends_with(".updated") && e.kind != "project.updated" {
                seen.push(e.kind.clone());
            }
        }
        seen
    }

    /// The tool names offered in the `n`th model request.
    fn tools(&self, n: usize) -> Vec<Value> {
        self.mock.bodies.lock().get(n).and_then(|b| b["tools"].as_array().cloned()).unwrap_or_default()
    }

    /// Prompts the session and waits until it is idle.
    async fn run(&self, session: &str, text: &str) {
        let r = self.h.post(&format!("/api/session/{session}/prompt"), json!({ "text": text })).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(60), self.h.app.coordinator().await_idle(session)).await.unwrap();
    }

    fn messages(&self, session: &str) -> Vec<Value> {
        self.h.app.db.session_messages(session).unwrap().into_iter().map(|(_, m)| serde_json::to_value(m).unwrap()).collect()
    }

    async fn shutdown(&self) {
        self.h.app.plugins.shutdown().await;
    }
}

/// A backend with the session runner, a mock provider and `plugins` configured at the location.
async fn setup(plugins: Value, turns: Vec<Turn>) -> Setup {
    setup_with(plugins, turns, json!({})).await
}

/// [`setup`] with `extra` top-level config keys.
async fn setup_with(plugins: Value, turns: Vec<Turn>, extra: Value) -> Setup {
    setup_global(plugins, turns, extra, None).await
}

/// [`setup_with`], with `global` written as the global config (`<config>/opencode.json`) first.
async fn setup_global(plugins: Value, turns: Vec<Turn>, extra: Value, global_config: Option<Value>) -> Setup {
    let mock = mock(turns).await;
    // SAFETY: tests only ever set this to the same value.
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let root = tempfile::tempdir().unwrap();
    let root_path = oc_util::fs::canonicalize(root.path()).unwrap();
    if let Some(config) = global_config {
        let dir = root_path.join("config");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("opencode.json"), config.to_string()).unwrap();
    }
    let cwd = root_path.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut config = json!({
        "model": "mock/m1",
        "plugins": plugins,
        "providers": {"mock": {
            "name": "Mock",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("http://127.0.0.1:{}/v1", mock.port), "apiKey": "test"},
            "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
        }}
    });
    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
        // Providers join the mock one.
        if key == "providers" {
            for (id, provider) in value.as_object().cloned().unwrap_or_default() {
                config["providers"][id] = provider;
            }
            continue;
        }
        config[key] = value;
    }
    std::fs::write(cwd.join("opencode.json"), config.to_string()).unwrap();
    let db = oc_storage::Database::memory().unwrap();
    let app = oc_core::app::App::new(global(&root_path), db, "1.2.3");
    let services = oc_core::services::default_services(&app);
    let runner = oc_core::runner::Engine::new(app.clone(), &services);
    let opts = oc_server::ServerOptions { cwd: Some(cwd.display().to_string()), version: "1.2.3".into(), ready: true, ..Default::default() };
    let (router, _) = oc_backend::router(app.clone(), Some(runner), &opts).unwrap();
    let engine = oc_backend::Engine::new(app.clone());
    let h = Harness { app, engine, router, root, cwd };
    // Boot the location and wait for its plugins.
    let events = Mutex::new(h.app.bus.subscribe());
    let r = h.get("/api/location").await;
    assert_eq!(r.status, 200);
    h.app.plugins.await_activation(&h.dir()).await;
    Setup { h, mock, events }
}

fn kv_key(plugin: &str, key: &str) -> String {
    format!("{}{key}", oc_plugin::storage::namespace(plugin))
}

#[tokio::test]
async fn plugin_tool_offered_and_runs_with_before_hook() {
    require_bun!();
    let s = setup(
        json!([{ "package": fixture("promise-plugin"), "options": { "suffix": "!" } }]),
        vec![Turn::Tool("echo", json!({ "text": "hi" })), Turn::Text("echoed")],
    )
    .await;
    assert!(s.h.app.plugins.host().is_some_and(|h| h.is_running()));

    // plugin.list: built-ins (pre), the local plugin, built-ins (post).
    let list = s.h.get("/api/plugin").await.json();
    let ids: Vec<&str> = list["data"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    let at = ids.iter().position(|i| *i == "fixture.promise").expect("plugin listed");
    assert_eq!(ids[at - 1], "opencode.warming");
    assert_eq!(ids[at + 1], "opencode.config.instruction");
    assert_eq!(list["data"][at]["source"]["type"], "local");
    assert!(list["data"][at]["source"]["path"].as_str().unwrap().starts_with(&fixture("promise-plugin")));
    assert_eq!(list["data"][at]["state"], json!({ "status": "active" }));

    // The command from the plugin appears.
    let commands = s.h.get("/api/command").await.json();
    assert!(commands["data"].as_array().unwrap().iter().any(|c| c["name"] == "hello" && c["description"] == "Say hello"), "{commands}");

    let session = s.h.session().await;
    s.run(&session, "echo please").await;

    // The plugin tool was offered to the model (direct: `codemode: false`), the native `read`
    // carries the plugin's description edit.
    let tools = s.tools(0);
    let echo = tools.iter().find(|t| t["function"]["name"] == "echo").expect("echo offered");
    assert_eq!(echo["function"]["description"], "Echo text!");
    assert_eq!(echo["function"]["parameters"]["required"], json!(["text"]));
    let read = tools.iter().find(|t| t["function"]["name"] == "read").expect("read offered");
    assert!(read["function"]["description"].as_str().unwrap().ends_with(" (wrapped)"));

    // It ran in the sidecar, with the input rewritten by `tool.execute.before`.
    let messages = s.messages(&session);
    let tool = messages.iter().flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).find(|c| c["type"] == "tool").expect("tool call");
    assert_eq!(tool["name"], "echo");
    assert_eq!(tool["state"]["status"], "completed", "{tool}");
    assert_eq!(tool["state"]["content"], json!([{ "type": "text", "text": "echo: [hi]" }]));
    assert_eq!(tool["state"]["metadata"]["session"], json!(session));
    let second = s.mock.bodies.lock()[1].to_string();
    assert!(second.contains("echo: [hi]"), "{second}");

    // A plugin command runs in the sidecar and can use the API and storage.
    let r = s.h.post(&format!("/api/session/{session}/command"), json!({ "name": "hello", "text": "" })).await;
    assert_eq!(r.status, 204, "{:?}", String::from_utf8_lossy(&r.body));
    let stored = s.h.app.db.kv_get(&kv_key("fixture.promise", "hello")).unwrap().expect("stored by command");
    assert_eq!(stored["sessionID"], json!(session));
    assert!(stored["agents"].as_u64().unwrap() > 0);

    // Closing the location runs the plugin's cleanup (storage persists in the kv table).
    let r = s.h.req("DELETE", "/api/debug/location", None).await;
    assert_eq!(r.status, 204);
    assert_eq!(s.h.app.db.kv_get(&kv_key("fixture.promise", "cleanup")).unwrap(), Some(json!(true)));
    s.shutdown().await;
}

// promise-tool.test.ts (143807327): a Promise tool that throws fails only its call, with the thrown message
// and, for a Tool.Error, its metadata.
#[tokio::test]
async fn promise_tool_throws_become_tool_failures() {
    require_bun!();
    let s = setup(
        json!([{ "package": fixture("throwing-tools") }]),
        vec![Turn::Tool("plain", json!({})), Turn::Tool("typed", json!({})), Turn::Text("done")],
    )
    .await;
    let session = s.h.session().await;
    s.run(&session, "throw please").await;
    let messages = s.messages(&session);
    let tools: Vec<Value> = messages.iter().flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).filter(|c| c["type"] == "tool").collect();
    let state = |name: &str| tools.iter().find(|t| t["name"] == name).map(|t| t["state"].clone()).unwrap_or_else(|| panic!("{name}: {tools:?}"));
    let plain = state("plain");
    assert_eq!(plain["status"], "error", "{plain}");
    assert_eq!(plain["error"]["message"], "plain failure");
    // The adapter attaches the thrown Error to its Tool.Error, so the session error is `unknown` (toSessionError).
    assert_eq!(plain["error"]["type"], "unknown");
    let typed = state("typed");
    assert_eq!(typed["status"], "error", "{typed}");
    assert_eq!(typed["error"]["message"], "typed failure");
    assert_eq!(typed["error"]["type"], "tool.execution");
    assert_eq!(typed["metadata"]["code"], 7, "{typed}");
    // The run went on to the final answer.
    assert_eq!(s.mock.bodies.lock().len(), 3);
    s.shutdown().await;
}

impl Setup {
    /// Prompts the session, answers each permission request it raises with the next of `replies`
    /// (`{decision, message?}` bodies), then waits until it is idle.
    async fn run_answering(&self, session: &str, text: &str, replies: Vec<Value>) {
        let r = self.h.post(&format!("/api/session/{session}/prompt"), json!({ "text": text })).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        for reply in replies {
            let id = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let list = self.h.get(&format!("/api/session/{session}/permission")).await.json();
                    if let Some(id) = list["data"][0]["id"].as_str() {
                        return id.to_string();
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("permission request");
            let r = self.h.post(&format!("/api/session/{session}/permission/{id}/reply"), reply).await;
            assert_eq!(r.status, 204, "{:?}", String::from_utf8_lossy(&r.body));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(60), self.h.app.coordinator().await_idle(session)).await.unwrap();
    }
}

// permission-assert.test.ts, session-list.test.ts and promise-tool.test.ts (143807327): a Promise plugin asserts
// permissions (a deny rule and feedback fail the call, a plain rejection rethrown by the tool stays a decline
// that ends the step), lists sessions with cursors, reaches `credential.activate`, and a decline from a native
// tool it wraps and rethrows stays a decline too.
#[tokio::test]
async fn promise_plugin_asserts_permissions_and_rethrown_declines_stay_declines() {
    require_bun!();
    let s = setup_with(
        json!([{ "package": fixture("assert-plugin") }]),
        vec![
            Turn::Tool("deploy", json!({ "target": "blocked" })),
            Turn::Tool("deploy", json!({ "target": "prod" })),
            Turn::Tool("sessions", json!({})),
            Turn::Tool("activate", json!({ "credentialID": "cred_fixture_first" })),
            Turn::Tool("deploy", json!({ "target": "prod" })),
            // The second prompt: reading a .env file asks first.
            Turn::Tool("read", json!({ "path": "secret.env" })),
        ],
        json!({ "permissions": [
            { "action": "deploy", "resource": "*", "effect": "ask" },
            { "action": "deploy", "resource": "blocked", "effect": "deny" },
        ] }),
    )
    .await;
    let other = s.h.session().await;
    let session = s.h.session().await;
    // plugin.test.ts "activates a saved credential through the context": the second credential is active first.
    for (id, key) in [("cred_fixture_first", "first"), ("cred_fixture_second", "second")] {
        let body = json!({ "id": id, "integrationID": "activate-fixture", "value": { "type": "key", "key": key } });
        assert_eq!(s.h.post("/api/credential", body).await.status, 200);
    }
    let active = |list: Value| -> Vec<String> {
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["integrationID"] == "activate-fixture" && c["active"] == true)
            .map(|c| c["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(active(s.h.get("/api/credential").await.json()), vec!["cred_fixture_second"]);
    s.run_answering(
        &session,
        "deploy",
        vec![json!({ "decision": "reject", "message": "Use staging" }), json!({ "decision": "reject" })],
    )
    .await;
    let tools: Vec<Value> = s
        .messages(&session)
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter(|c| c["type"] == "tool")
        .collect();
    assert_eq!(tools.len(), 5, "{tools:?}");
    assert_eq!(tools[0]["state"]["status"], "error", "{}", tools[0]);
    assert_eq!(tools[0]["state"]["error"], json!({ "type": "permission.rejected", "message": "Permission denied: deploy" }));
    assert_eq!(tools[1]["state"]["error"], json!({ "type": "permission.rejected", "message": "Use staging" }));
    assert_eq!(tools[2]["state"]["status"], "completed", "{}", tools[2]);
    let listed: Value = serde_json::from_str(tools[2]["state"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let mut ids: Vec<String> = listed["ids"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    ids.sort();
    let mut expected = vec![other.clone(), session.clone()];
    expected.sort();
    assert_eq!(ids, expected, "{listed}");
    assert_eq!(listed["invalid"], "rejected");
    // Like upstream's `Credential.activate`, activating an unknown credential is a no-op.
    assert_eq!(listed["activate"], "resolved");
    assert_eq!(tools[3]["state"]["status"], "completed", "{}", tools[3]);
    assert_eq!(active(s.h.get("/api/credential").await.json()), vec!["cred_fixture_first"]);
    // The rethrown plain rejection is a decline: the step ends without another model request.
    assert_eq!(tools[4]["state"]["status"], "error", "{}", tools[4]);
    assert_eq!(tools[4]["state"]["error"]["message"], "The user declined this tool call");
    assert_eq!(s.mock.bodies.lock().len(), 5);

    // A native tool the plugin wraps declines through the wrapper too.
    std::fs::write(s.h.cwd.join("secret.env"), "TOKEN=secret").unwrap();
    let before = s.mock.bodies.lock().len();
    s.run_answering(&session, "read the env file", vec![json!({ "decision": "reject" })]).await;
    let read = s
        .messages(&session)
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .rfind(|c| c["type"] == "tool" && c["name"] == "read")
        .expect("read call");
    assert_eq!(read["state"]["status"], "error", "{read}");
    assert_eq!(read["state"]["error"]["message"], "The user declined this tool call");
    assert_eq!(s.mock.bodies.lock().len(), before + 1);
    s.shutdown().await;
}

#[tokio::test]
async fn effect_plugin_agents_skills_and_rejecting_hook() {
    require_bun!();
    let s = setup(json!([fixture("effect-plugin")]), vec![Turn::Tool("forbidden", json!({})), Turn::Text("ok")]).await;

    let agents = s.h.get("/api/agent").await.json();
    let list = agents["data"].as_array().unwrap();
    let ids: Vec<&str> = list.iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"reviewer"), "{ids:?}");
    assert!(!ids.contains(&"plan"), "{ids:?}");
    let build = list.iter().find(|a| a["id"] == "build").unwrap();
    assert_eq!(build["description"], "Build things (from effect plugin)");
    let reviewer = list.iter().find(|a| a["id"] == "reviewer").unwrap();
    assert_eq!(reviewer["mode"], "subagent");
    // The browser plugin (`post`) still applies to the plugin's agent: its tools' and skill's denies come last.
    let rules = reviewer["permissions"].as_array().unwrap();
    assert_eq!(
        rules[rules.len() - 2..],
        [json!({ "action": "browser", "resource": "*", "effect": "deny" }), json!({ "action": "skill", "resource": "browser", "effect": "deny" })]
    );

    // The browser skill follows the plugins' skills (`opencode.browser` is a `post` plugin).
    let skills = s.h.get("/api/skill").await.json();
    let ids: Vec<&str> = skills["data"].as_array().unwrap().iter().map(|k| k["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["opencode", "report", "fixture-skill", "browser"], "{skills}");
    let browser = &skills["data"][3];
    assert_eq!(browser["name"], "Browser");
    assert_eq!(browser["path"], "skill://browser/SKILL.md");
    assert!(browser["content"].as_str().unwrap().starts_with("# In-app browser\n\nThe browser tools drive"));

    // `tool.execute.before` failing with a Tool.Error rejects the call before it runs.
    let session = s.h.session().await;
    s.run(&session, "try the forbidden tool").await;
    let messages = s.messages(&session);
    let tool = messages.iter().flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).find(|c| c["type"] == "tool").expect("tool call");
    assert_eq!(tool["name"], "forbidden");
    assert_eq!(tool["state"]["status"], "error", "{tool}");
    assert_eq!(tool["state"]["error"]["message"], "forbidden by fixture");
    assert_eq!(tool["state"]["metadata"], json!({ "reason": "test" }));
    s.shutdown().await;
}

#[tokio::test]
async fn permission_evaluate_and_session_hooks() {
    require_bun!();
    let s = setup(
        json!([fixture("permission-plugin")]),
        vec![
            Turn::Tool("read", json!({ "path": "allowed.env" })),
            Turn::Tool("read", json!({ "path": "blocked.env" })),
            Turn::Tool("glob", json!({ "pattern": "*.env" })),
            Turn::Text("done"),
        ],
    )
    .await;
    std::fs::write(s.h.cwd.join("allowed.env"), "SECRET=1\n").unwrap();
    std::fs::write(s.h.cwd.join("blocked.env"), "SECRET=2\n").unwrap();
    let session = s.h.session().await;
    let r = s.h.post(&format!("/api/session/{session}/prompt"), json!({ "text": "read the env files" })).await;
    assert_eq!(r.status, 200);
    let admitted = r.json();
    // `session.prompt` rewrote the text before admission.
    assert_eq!(admitted["data"]["payload"]["text"], "read the env files [prompt hook]", "{admitted}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(60), s.h.app.coordinator().await_idle(&session)).await.unwrap();

    let messages = s.messages(&session);
    let tools: Vec<Value> = messages.iter().flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).filter(|c| c["type"] == "tool").collect();
    assert_eq!(tools.len(), 3, "{messages:#?}");
    // `.env` reads ask by default; the hook allowed one (no permission request) and denied the other.
    assert_eq!(tools[0]["state"]["status"], "completed", "{}", tools[0]);
    assert!(tools[0]["state"]["content"].to_string().contains("SECRET=1"));
    assert_eq!(tools[1]["state"]["status"], "error", "{}", tools[1]);
    assert_eq!(tools[1]["state"]["error"]["message"], "blocked by fixture");
    // `tool.execute.after` replaced the glob result.
    assert_eq!(tools[2]["state"]["content"], json!([{ "type": "text", "text": "glob result replaced" }]));
    // `session.context` added a system part to every primary request.
    let first = s.mock.bodies.lock()[0].to_string();
    assert!(first.contains("context hook was here"), "{first}");
    s.shutdown().await;
}

/// 2.3.0: request hooks read a stored message's metadata, which never reaches the provider (session-runner.test.ts
/// #63590); a plugin's `fork` hook runs on every fork, and one that throws still returns the saved fork with its
/// notice (instances.test.ts #63235). The fixture's setup returns a hooks object, which is not a cleanup (#63548).
#[tokio::test]
async fn request_metadata_and_fork_hook() {
    require_bun!();
    let s = setup(json!([fixture("fork-metadata-plugin")]), vec![Turn::Text("done")]).await;
    let session = s.h.session().await;
    s.run(&session, "check the canary").await;
    let body = s.mock.bodies.lock()[0].clone();
    let last = body["messages"].as_array().unwrap().last().unwrap().clone();
    // The hook put the canary before the prompt's text (Chat Completions joins a user message's text parts).
    assert_eq!(last["content"], json!("CANARY-TOKENcheck the canary"), "{body}");
    assert!(!body.to_string().contains("\"metadata\""), "{body}");

    let r = s.h.post(&format!("/api/session/{session}/fork"), json!({})).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    let fork = r.json()["data"]["id"].as_str().unwrap().to_string();
    assert_eq!(s.h.app.db.kv_get(&kv_key("fixture.fork-metadata", "forks")).unwrap(), Some(json!([fork])));
    let inbox = s.h.get(&format!("/api/session/{fork}/inbox")).await.json()["data"].clone();
    assert_eq!(inbox[0]["id"], json!(format!("msg_fork_notice_{fork}")), "{inbox}");
    let got = s.h.get(&format!("/api/session/{fork}")).await.json()["data"].clone();
    assert_eq!(got["fork"]["sessionID"], json!(session));
    s.shutdown().await;
}

/// 2.4.6 (#68836, #68531): a window a `session.compaction` hook supplies replays on the session's model even when the
/// compaction agent runs on another one, the hook's tokens are billed, and no model call is made for it.
#[tokio::test]
async fn a_compaction_hook_window_replays_on_the_session_model() {
    require_bun!();
    // The compaction agent runs on another provider's model, which is never called.
    let s = setup_with(
        json!([fixture("compaction-window-plugin")]),
        vec![Turn::Text("first answer"), Turn::Text("second answer")],
        json!({
            "agents": {"compaction": {"model": "other/m2"}},
            "providers": {"other": {
                "name": "Other",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": "http://127.0.0.1:9/v1", "apiKey": "test"},
                "models": {"m2": {"name": "Other Two", "limit": {"context": 100000, "output": 4096}}}
            }}
        }),
    )
    .await;
    let session = s.h.session().await;
    s.run(&session, "old conversation").await;
    assert_eq!(s.mock.bodies.lock().len(), 1);
    let r = s.h.post(&format!("/api/session/{session}/compact"), json!({})).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(60), s.h.app.coordinator().await_idle(&session)).await.unwrap();
    // The hook answered: the model was not asked to summarize.
    assert_eq!(s.mock.bodies.lock().len(), 1);
    s.run(&session, "next question").await;
    let bodies = s.mock.bodies.lock().clone();
    assert_eq!(bodies.len(), 2);
    let sent = bodies[1]["messages"].to_string();
    assert_eq!(bodies[1]["model"], "m1");
    assert!(sent.contains("hooked window"), "{sent}");
    assert!(!sent.contains("old conversation"), "{sent}");
    assert!(!sent.contains("hooked summary"), "{sent}");
    s.shutdown().await;
}

#[tokio::test]
async fn storage_events_and_rpc() {
    require_bun!();
    let s = setup(json!([fixture("storage-events")]), vec![]).await;
    assert_eq!(s.h.app.db.kv_get(&kv_key("fixture.storage", "boots")).unwrap(), Some(json!({ "count": 1 })));
    assert_eq!(s.h.app.db.kv_get(&kv_key("fixture.storage", "scanned")).unwrap(), Some(json!(["prefix/a", "prefix/b"])));

    // rpc.call through the HTTP endpoint.
    let r = s.h.post("/api/rpc/fixture.echo/ping", json!({ "input": { "text": "hey" } })).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json(), json!({ "output": { "text": "pong: hey" } }));
    let r = s.h.post("/api/rpc/fixture.echo/ping", json!({ "input": { "text": "no" } })).await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json(), json!({ "_tag": "RpcError", "type": "refused", "message": "Refusing to ping", "data": { "why": "said no" } }));
    let r = s.h.post("/api/rpc/fixture.echo/nope", json!({})).await;
    assert_eq!(r.json(), json!({ "_tag": "RpcError", "type": "rpc.method_not_found", "message": "Unknown RPC method: fixture.echo.nope" }));
    let r = s.h.post("/api/rpc/missing/ping", json!({})).await;
    assert_eq!(r.json(), json!({ "_tag": "RpcError", "type": "rpc.unavailable", "message": "RPC is unavailable: missing" }));

    // `ctx.event.subscribe()` receives bus events: the RPC's own event and a session event.
    let session = s.h.session().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let pong = s.h.app.db.kv_get(&kv_key("fixture.storage", "event:rpc.fixture.echo.pong")).unwrap();
        let created = s.h.app.db.kv_get(&kv_key("fixture.storage", "event:session.created")).unwrap();
        if let (Some(pong), Some(created)) = (pong, created) {
            assert_eq!(pong, json!({ "text": "hey" }));
            assert_eq!(created["sessionID"], json!(session));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "events not delivered");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Storage persists across activations: a reload boots the plugin again.
    let r = s.h.req("DELETE", "/api/debug/location", None).await;
    assert_eq!(r.status, 204);
    s.h.get("/api/location").await;
    s.h.app.plugins.await_activation(&s.h.dir()).await;
    assert_eq!(s.h.app.db.kv_get(&kv_key("fixture.storage", "boots")).unwrap(), Some(json!({ "count": 2 })));
    s.shutdown().await;
}

/// A transform that throws disables its plugin (`State.group`). The domain whose rebuild failed announced the value
/// built without the plugin, so its refresh changes nothing (`State.changes`): only the plugin's other domains and
/// the inventory are announced again. Recorded from the 2.2.2 binary (plugin_inventory).
#[tokio::test]
async fn failing_transform_announces_only_changed_domains() {
    require_bun!();
    let s = setup(json!([fixture("bad-transform")]), vec![]).await;
    let boot = s.updates_until_plugin_updated(1).await;
    assert_eq!(
        boot,
        [
            "integration.updated",
            "provider.updated",
            "model.updated",
            "agent.updated",
            "command.updated",
            "skill.updated",
            "artifact.updated",
            "websearch.updated",
            "reference.updated",
            "plugin.updated"
        ]
    );
    // Reading the lists runs the throwing skill transform if the boot rebuild has not yet.
    for path in ["/api/command", "/api/skill", "/api/plugin"] {
        assert_eq!(s.h.get(path).await.status, 200);
    }
    let after = s.updates_until_plugin_updated(1).await;
    assert_eq!(after, ["command.updated", "plugin.updated"]);
    let plugins = s.h.get("/api/plugin").await.json();
    let bad = plugins["data"].as_array().unwrap().iter().find(|p| p["id"] == "fixture.bad").unwrap().clone();
    assert_eq!(bad["state"]["status"], "failed", "{bad}");
    let commands = s.h.get("/api/command").await.json();
    assert!(!commands["data"].to_string().contains("bad-first"), "{commands}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(s.updates(), Vec::<String>::new());
    s.shutdown().await;
}

#[tokio::test]
async fn no_sidecar_without_plugins() {
    let s = setup(json!(["-opencode.browser"]), vec![]).await;
    assert!(!s.h.app.plugins.host().is_some_and(|h| h.is_running()));
    let list = s.h.get("/api/plugin").await.json();
    let ids: Vec<&str> = list["data"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 115); // 2.6.4 adds the second context-caps plugin, Persistent reminders, the Kimi prompt, Perplexity web search, Kong, gateway discovery, the cross-session tools, `wait`, Portkey and Bifrost; 2.6.7 removes `wait` and the environment secrets.
    assert!(!ids.contains(&"opencode.browser"));
    // The browser deny is gone with its plugin.
    let agents = s.h.get("/api/agent").await.json();
    let build = agents["data"].as_array().unwrap().iter().find(|a| a["id"] == "build").unwrap().clone();
    assert!(!build["permissions"].to_string().contains("browser"));
    // So is its skill.
    let skills = s.h.get("/api/skill").await.json();
    assert!(!skills["data"].as_array().unwrap().iter().any(|k| k["id"] == "browser"), "{skills}");
    s.shutdown().await;
}

#[tokio::test]
async fn catalog_integration_websearch_and_codemode_tools() {
    require_bun!();
    let s = setup(
        json!([fixture("catalog-plugin")]),
        vec![Turn::Tool("execute", json!({ "code": "return await tools.shout({ text: 'hi' })" })), Turn::Text("shouted")],
    )
    .await;
    let d = s.h.dir();
    // provider/model transforms run between the internal provider plugins and the configured ones.
    let providers = s.h.get("/api/provider").await.json();
    assert!(providers["data"].as_array().unwrap().iter().any(|p| p["id"] == "fixture-provider" && p["name"] == "Fixture Provider"), "{providers}");
    let models = s.h.get("/api/model").await.json();
    let list = models["data"].as_array().unwrap();
    assert!(list.iter().any(|m| m["providerID"] == "opencode" && m["id"] == "big-pickle" && m["name"] == "Big Pickle (renamed)"), "{models}");
    assert!(list.iter().any(|m| m["providerID"] == "fixture-provider" && m["id"] == "fixture-model"), "{models}");
    // integration transform.
    let integration = s.h.get("/api/integration/fixture-integration").await;
    assert_eq!(integration.status, 200, "{:?}", String::from_utf8_lossy(&integration.body));
    let integration = integration.json();
    assert_eq!(integration["data"]["name"], "Fixture Integration");
    assert_eq!(integration["data"]["methods"][0]["type"], "key");
    // websearch transform: the plugin provider is listed and queried through its handle.
    let search = s.h.get("/api/websearch/provider").await.json();
    assert!(search["data"].to_string().contains("fixture-search"), "{search}");
    let r = s.h.post("/api/websearch", json!({ "query": "rust", "providerID": "fixture-search" })).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["data"]["results"][0]["url"], "https://example.com/rust");
    let _ = d;

    // Plugin-registered integrations and web search providers belong to the plugin's location
    // (upstream `Integration` and `WebSearch` are location nodes): another location has neither.
    let other = oc_util::fs::canonicalize(s.h.root.path()).unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("opencode.json"), "{}").unwrap();
    let other = other.display().to_string();
    let at = Some(other.as_str());
    let r = s.h.req_in(at, "GET", "/api/integration/fixture-integration", None).await;
    assert_eq!(r.status, 404, "{:?}", String::from_utf8_lossy(&r.body));
    let search = s.h.req_in(at, "GET", "/api/websearch/provider", None).await.json();
    assert_eq!(search["location"]["directory"], other);
    assert!(!search["data"].to_string().contains("fixture-search"), "{search}");
    assert!(search["data"].to_string().contains("exa"), "{search}");
    let r = s.h.req_in(at, "POST", "/api/websearch", Some(json!({ "query": "rust", "providerID": "fixture-search" }))).await;
    assert_eq!(r.status, 400, "{:?}", String::from_utf8_lossy(&r.body));
    // ... and the plugin's location still has both.
    let search = s.h.get("/api/websearch/provider").await.json();
    assert!(search["data"].to_string().contains("fixture-search"), "{search}");
    assert_eq!(s.h.get("/api/integration/fixture-integration").await.status, 200);

    // A Code Mode tool from a plugin, called inside `execute`: `tool.execute.before` applies to the
    // nested call too.
    let session = s.h.session().await;
    s.run(&session, "shout").await;
    let messages = s.messages(&session);
    let tool = messages.iter().flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).find(|c| c["type"] == "tool").expect("tool call");
    assert_eq!(tool["name"], "execute");
    assert_eq!(tool["state"]["status"], "completed", "{tool}");
    assert!(tool["state"]["content"].to_string().contains("HI!"), "{tool}");
    s.shutdown().await;
}

#[tokio::test]
async fn provider_reload_rebuilds_the_cached_catalog() {
    require_bun!();
    let s = setup(json!([fixture("reload-plugin")]), vec![]).await;
    let names = |providers: &Value| -> Vec<String> {
        providers["data"].as_array().unwrap().iter().filter(|p| p["id"] == "reload-provider").map(|p| p["name"].as_str().unwrap().to_string()).collect()
    };
    let providers = s.h.get("/api/provider").await.json();
    assert_eq!(names(&providers), ["Reload Provider 0"], "{providers}");
    // The location's catalog is cached; `ctx.provider.reload()` invalidates it, so the next request
    // sees the plugin's new transform result.
    for round in 1..=3 {
        let r = s.h.post("/api/rpc/fixture.reload/bump", json!({ "input": {} })).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        assert_eq!(r.json(), json!({ "output": { "round": round } }));
        let providers = s.h.get("/api/provider").await.json();
        assert_eq!(names(&providers), [format!("Reload Provider {round}")], "{providers}");
        let models = s.h.get("/api/model").await.json();
        let ids: Vec<&str> = models["data"].as_array().unwrap().iter().filter(|m| m["providerID"] == "reload-provider").map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, [format!("model-{round}")], "{models}");
    }
    s.shutdown().await;
}

#[tokio::test]
async fn local_plugin_hot_reload() {
    require_bun!();
    if oc_config::discovery::filewatcher_disabled() {
        eprintln!("skipping: file watching is disabled");
        return;
    }
    let source = |name: &str| {
        format!(
            "import {{ Plugin }} from \"@opencode/plugin\"\nexport default Plugin.define({{ id: \"fixture.reload\", setup: async (ctx) => {{ await ctx.command.transform((e) => {{ e.add({{ name: \"{name}\", execute: async () => {{}} }}) }}) }} }})\n"
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let plugin = oc_util::fs::canonicalize(dir.path()).unwrap().join("reload");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("index.ts"), source("before")).unwrap();
    let s = setup(json!([plugin.display().to_string()]), vec![]).await;
    let names = |v: Value| v["data"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert!(names(s.h.get("/api/command").await.json()).contains(&"before".to_string()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(plugin.join("index.ts"), source("after")).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let list = names(s.h.get("/api/command").await.json());
        if list.contains(&"after".to_string()) && !list.contains(&"before".to_string()) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "plugin was not reloaded: {list:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    s.shutdown().await;
}

/// plugin.test.ts (2.6.7): `plugin.gui` serves an active local plugin's Psychoscript `plugin.toml` descriptor with the
/// options its server entry gets and an opaque revision; `include=files` adds the folder's files under a revision of
/// their own, which a matching `revision` leaves out, and a file over 2 MiB answers `filesError` instead. Editing only
/// `plugin.toml`, or a GUI script in the folder, changes the revision and announces `plugin.updated` without
/// restarting the server entry.
#[tokio::test]
async fn local_plugin_gui_manifest_is_served_and_reloads_alone() {
    require_bun!();
    let dir = tempfile::tempdir().unwrap();
    let plugin = oc_util::fs::canonicalize(dir.path()).unwrap().join("gui");
    std::fs::create_dir_all(&plugin).unwrap();
    let starts = plugin.join("starts");
    std::fs::write(
        plugin.join("index.ts"),
        format!(
            "import {{ appendFileSync }} from \"node:fs\"\nexport default {{ id: \"fixture.gui\", setup() {{ appendFileSync({}, \"x\") }} }}\n",
            serde_json::to_string(&starts.display().to_string()).unwrap()
        ),
    )
    .unwrap();
    let manifest = "id = \"fixture-gui\"\nname = \"Fixture GUI\"\nversion = \"0.1.0\"\ncontract = \"1.19\"\n";
    std::fs::write(plugin.join("plugin.toml"), manifest).unwrap();
    let s = setup(json!([{ "package": plugin.display().to_string(), "options": { "token": "secret" } }]), vec![]).await;
    let list = s.h.get("/api/plugin").await.json();
    let entry = list["data"].as_array().unwrap().iter().find(|p| p["id"] == "fixture.gui").cloned().unwrap();
    assert_eq!(entry["features"], json!({ "server": true, "gui": true }));
    let served = s.h.get("/api/plugin/gui?id=fixture.gui").await;
    assert_eq!(served.status, 200, "{}", String::from_utf8_lossy(&served.body));
    let bundle = served.json()["data"].clone();
    assert_eq!(bundle["directory"], plugin.display().to_string());
    assert_eq!(bundle["manifest"], plugin.join("plugin.toml").display().to_string());
    // The GUI gets the options its server entry gets; windows get the revision, so it is opaque.
    assert_eq!(bundle["options"], json!({ "token": "secret" }));
    let revision = bundle["revision"].as_str().unwrap().to_string();
    assert!(revision.len() == 64 && revision.chars().all(|c| c.is_ascii_hexdigit()), "{revision}");
    assert!(bundle.get("files").is_none(), "{bundle}");
    let with_files = s.h.get("/api/plugin/gui?id=fixture.gui&include=files").await.json()["data"].clone();
    let paths: Vec<&str> = with_files["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert!(paths.contains(&"plugin.toml"), "{paths:?}");
    assert_ne!(with_files["revision"], bundle["revision"]);
    let known = with_files["revision"].as_str().unwrap().to_string();
    let unchanged = s.h.get(&format!("/api/plugin/gui?id=fixture.gui&include=files&revision={known}")).await.json()["data"].clone();
    assert!(unchanged.get("files").is_none(), "{unchanged}");
    assert_eq!(unchanged["revision"], known.as_str());
    let oversized = plugin.join("huge.js");
    std::fs::write(&oversized, "x".repeat(2 * 1024 * 1024 + 1)).unwrap();
    let overflow = s.h.get("/api/plugin/gui?id=fixture.gui&include=files").await.json()["data"].clone();
    std::fs::remove_file(&oversized).unwrap();
    assert!(overflow.get("files").is_none(), "{overflow}");
    assert_eq!(overflow["filesError"], "plugin file exceeds 2 MiB limit");
    let missing = s.h.get("/api/plugin/gui?id=missing").await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.json()["message"], "No active plugin with a ./gui-experimental manifest: missing");
    assert_eq!(std::fs::read_to_string(&starts).unwrap(), "x");

    if oc_config::discovery::filewatcher_disabled() {
        eprintln!("skipping the reload: file watching is disabled");
        s.shutdown().await;
        return;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    while s.events.lock().try_recv().is_ok() {}
    std::fs::write(plugin.join("plugin.toml"), format!("{manifest}# edited\n")).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let now = s.h.get("/api/plugin/gui?id=fixture.gui").await.json()["data"]["revision"].clone();
        if now.as_str().is_some_and(|r| r != revision) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the GUI was not reloaded");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    s.updates_until_plugin_updated(1).await;
    assert_eq!(std::fs::read_to_string(&starts).unwrap(), "x");

    // Editing a GUI script inside the folder also bumps the revision and publishes plugin.updated without restarting
    // the server entry (2.6.7: the whole folder is watched).
    let after_manifest = s.h.get("/api/plugin/gui?id=fixture.gui").await.json()["data"]["revision"].clone();
    tokio::time::sleep(Duration::from_millis(200)).await;
    while s.events.lock().try_recv().is_ok() {}
    std::fs::write(plugin.join("init.js"), "// edited\n").unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let now = s.h.get("/api/plugin/gui?id=fixture.gui").await.json()["data"]["revision"].clone();
        if now != after_manifest {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the GUI script edit did not reload the GUI");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    s.updates_until_plugin_updated(1).await;
    assert_eq!(std::fs::read_to_string(&starts).unwrap(), "x");
    s.shutdown().await;
}

/// gui.ts (2.6.7): `include=files` returns the folder's kept UTF-8 files sorted by path (scripts, styles, JSON, HTML,
/// WGSL, `plugin.toml`, and SVG icons at most two folders below `icons/`; no `.d.ts`, no hidden, `node_modules` or
/// `target` folders, no file that isn't UTF-8, no link out of the folder) under the revision
/// `sha256(JSON.stringify([revision, files]))`. A folder of more than 512 such files, a file over 2 MiB or more than
/// 16 MiB in all answers `filesError` with the bundle's own revision and no files.
#[tokio::test]
async fn gui_files_are_filtered_sorted_and_capped() {
    require_bun!();
    let dir = tempfile::tempdir().unwrap();
    let root = oc_util::fs::canonicalize(dir.path()).unwrap();
    let manifest = "id = \"fixture-gui\"\nname = \"Fixture GUI\"\nversion = \"0.1.0\"\ncontract = \"1.19\"\n";
    let make = |name: &str| {
        let plugin = root.join(name);
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("index.ts"), format!("export default {{ id: \"fixture.{name}\", setup() {{}} }}\n")).unwrap();
        std::fs::write(plugin.join("plugin.toml"), manifest).unwrap();
        plugin
    };
    let write = |plugin: &Path, rel: &str, bytes: &[u8]| {
        let file = plugin.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    };
    let kept = make("kept");
    for rel in ["b/z.tsx", "a.jsx", "style.css", "page.html", "shader.wgsl", "data.json", "icons/a.svg", "icons/x/y.svg", "icons/x/y/z.svg", "Ä.js"] {
        write(&kept, rel, format!("// {rel}\n").as_bytes());
    }
    write(&kept, "quote.js", "export const s = \"\\\"\u{1}\u{7f}\u{2028}\"\n".as_bytes());
    for rel in ["README.md", "types.d.ts", "icons/x/y/z/w.svg", "logo.svg", ".hidden/a.js", "node_modules/m/index.js", "target/out.js", "sub/.cache/a.js", "sub/node_modules/a.js", "binary.js"] {
        write(&kept, rel, if rel == "binary.js" { b"\xff\xfe\x00" } else { b"x" });
    }
    std::fs::write(root.join("outside.js"), "outside").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("outside.js"), kept.join("escape.js")).unwrap();
        std::os::unix::fs::symlink(kept.join("a.jsx"), kept.join("alias.js")).unwrap();
        std::os::unix::fs::symlink(&kept, kept.join("b/loop")).unwrap();
    }
    let count = make("count");
    for i in 0..510 {
        write(&count, &format!("f/{i:03}.js"), b"1");
    }
    let size = make("size");
    write(&size, "big.js", &vec![b'x'; 2 * 1024 * 1024 + 1]);
    write(&size, "bin/big.png", &vec![b'x'; 3 * 1024 * 1024]);
    let total = make("total");
    for i in 0..9 {
        write(&total, &format!("chunk{i}.js"), &vec![b'x'; 1900 * 1024]);
    }
    let plugins: Vec<String> = [&kept, &count, &size, &total].iter().map(|p| p.display().to_string()).collect();
    let s = setup(json!(plugins), vec![]).await;

    let base = s.h.get("/api/plugin/gui?id=fixture.kept").await.json()["data"].clone();
    let served = s.h.get("/api/plugin/gui?id=fixture.kept&include=files").await;
    assert_eq!(served.status, 200, "{}", String::from_utf8_lossy(&served.body));
    let bundle = served.json()["data"].clone();
    let files = bundle["files"].as_array().unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f["path"].as_str().unwrap()).collect();
    let mut expected = vec!["a.jsx", "b/z.tsx", "data.json", "icons/a.svg", "icons/x/y.svg", "icons/x/y/z.svg", "index.ts", "page.html", "plugin.toml", "quote.js", "shader.wgsl", "style.css", "Ä.js"];
    if cfg!(unix) {
        expected.insert(1, "alias.js");
    }
    assert_eq!(paths, expected);
    assert_eq!(files[0], json!({ "path": "a.jsx", "content": "// a.jsx\n" }));
    // `JSON.stringify([revision, files])`, byte for byte.
    let listed: Vec<String> = files
        .iter()
        .map(|f| format!("{{\"path\":{},\"content\":{}}}", f["path"], serde_json::to_string(f["content"].as_str().unwrap()).unwrap()))
        .collect();
    let input = format!("[{},[{}]]", base["revision"], listed.join(","));
    assert_eq!(bundle["revision"], oc_util::hash::sha256(input).as_str());
    let other = s.h.get("/api/plugin/gui?id=fixture.kept&include=files&revision=stale").await.json()["data"].clone();
    assert_eq!(other["files"], bundle["files"]);
    let empty = s.h.get("/api/plugin/gui?id=fixture.kept&include=files&revision=").await.json()["data"].clone();
    assert_eq!(empty["files"], bundle["files"]);
    // `revision` without `include=files` is ignored.
    let plain = s.h.get(&format!("/api/plugin/gui?id=fixture.kept&revision={}", bundle["revision"].as_str().unwrap())).await.json()["data"].clone();
    assert_eq!(plain, base);

    let ok = s.h.get("/api/plugin/gui?id=fixture.count&include=files").await.json()["data"].clone();
    assert_eq!(ok["files"].as_array().unwrap().len(), 512);
    write(&count, "f/510.js", b"1");
    for (id, error) in [
        ("count", "plugin folder exceeds 512 file limit"),
        ("size", "plugin file exceeds 2 MiB limit"),
        ("total", "plugin folder exceeds 16 MiB total size limit"),
    ] {
        let base = s.h.get(&format!("/api/plugin/gui?id=fixture.{id}")).await.json()["data"].clone();
        let failed = s.h.get(&format!("/api/plugin/gui?id=fixture.{id}&include=files")).await.json()["data"].clone();
        assert_eq!(failed["filesError"], error, "{id}");
        assert!(failed.get("files").is_none(), "{id}");
        assert_eq!(failed["revision"], base["revision"], "{id}");
    }
    s.shutdown().await;
}

/// A configured local plugin folder is watched where it lives (`watchConfiguredSources`, 2.4.3 #66471 keeps its
/// `node_modules` and `.git` out): a `server.ts` added beside its `index.ts`, which no loaded module reads, reloads it
/// with the new entry point. The ignored folders are checked in `oc-core`'s `plugins` unit tests.
#[tokio::test]
async fn configured_plugin_folders_are_watched() {
    require_bun!();
    if oc_config::discovery::filewatcher_disabled() {
        eprintln!("skipping: file watching is disabled");
        return;
    }
    let source = |name: &str| {
        format!(
            "import {{ Plugin }} from \"@opencode/plugin\"\nexport default Plugin.define({{ id: \"fixture.tree\", setup: async (ctx) => {{ await ctx.command.transform((e) => {{ e.add({{ name: \"{name}\", execute: async () => {{}} }}) }}) }} }})\n"
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let plugin = oc_util::fs::canonicalize(dir.path()).unwrap().join("tree");
    std::fs::create_dir_all(plugin.join("node_modules")).unwrap();
    std::fs::write(plugin.join("index.ts"), source("before")).unwrap();
    let s = setup(json!([plugin.display().to_string()]), vec![]).await;
    let names = |v: Value| v["data"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert!(names(s.h.get("/api/command").await.json()).contains(&"before".to_string()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(plugin.join("server.ts"), source("after")).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let list = names(s.h.get("/api/command").await.json());
        if list.contains(&"after".to_string()) && !list.contains(&"before".to_string()) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "plugin was not reloaded: {list:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    s.shutdown().await;
}

#[tokio::test]
async fn vcs_and_worktree_transforms() {
    require_bun!();
    let s = setup(json!([fixture("vcs-plugin")]), vec![]).await;
    // The plugin's provider is selected (`default.set`) and serves every VCS endpoint.
    let info = s.h.get("/api/vcs").await.json();
    assert_eq!(info["data"], json!({ "provider": "fake", "branch": { "current": "fake:true:true", "default": "trunk" } }), "{info}");
    let branches = s.h.get("/api/vcs/branch?search=fe&limit=3").await.json();
    assert_eq!(branches["data"], json!(["trunk", "limit:3", "search:fe"]));
    let diff = s.h.get("/api/vcs/diff?mode=branch&base=main&context=5").await.json();
    assert_eq!(diff["data"][0]["patch"], "mode=branch base=main context=5 max=10000000");
    let failed = s.h.get("/api/vcs/diff?mode=committed").await;
    assert_eq!(failed.status, 503);
    assert_eq!(failed.json()["message"], "VCS provider could not produce a diff");
    let base = s.h.get("/api/vcs/base").await.json();
    assert_eq!(base["data"], json!({ "name": "trunk", "ref": "abc123", "source": "default" }));
    // `vcs.init` with a provider that has no `init`.
    let r = s.h.post("/api/vcs/init?provider=fake", json!({})).await;
    assert_eq!(r.status, 501, "{:?}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["providerID"], "fake");
    // The worktree strategy registry: git first, the plugin's strategy added and selected.
    let strategies = s.h.app.plugins.worktree_strategies(&s.h.dir()).await;
    assert_eq!(strategies.strategies.iter().map(|s| s.id().to_string()).collect::<Vec<_>>(), ["git", "fake"]);
    assert_eq!(strategies.selected, "fake");
    let root = s.h.root.path().join("wt-root");
    std::fs::create_dir_all(&root).unwrap();
    let listed = strategies.get("fake").unwrap().list(&root).await.unwrap();
    assert_eq!(listed[0].directory, root);
    let err = strategies.get("fake").unwrap().remove(&root, false).await.unwrap_err();
    assert_eq!(err, oc_core::worktree::StrategyError::Other("force required by fake".into()));
    s.shutdown().await;
}

/// Successive live changes of `plugins` (empty → plugins → other plugins → built-in removals only → empty →
/// plugins) each reactivate the location, and every list and RPC call keeps answering in between.
#[tokio::test]
async fn successive_live_plugin_changes() {
    require_bun!();
    if oc_config::discovery::filewatcher_disabled() {
        eprintln!("skipping: file watching is disabled");
        return;
    }
    let s = setup(json!([]), vec![]).await;
    let path = s.h.cwd.join("opencode.json");
    // Let the config watcher start.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let within = Duration::from_secs(10);
    let answer = |what: String, res: Result<Res, tokio::time::error::Elapsed>| res.unwrap_or_else(|_| panic!("{what} did not answer"));
    let (storage, promise) = (fixture("storage-events"), fixture("promise-plugin"));
    let steps: Vec<(Value, &[&str], &[&str])> = vec![
        (json!([storage]), &["fixture.storage", "opencode.goal"], &["fixture.promise"]),
        (json!([storage, promise]), &["fixture.storage", "fixture.promise"], &[]),
        (json!([promise, "-opencode.goal"]), &["fixture.promise"], &["fixture.storage", "opencode.goal"]),
        (json!(["-opencode.goal"]), &[], &["fixture.storage", "fixture.promise", "opencode.goal"]),
        (json!(["-opencode.goal", "-opencode.tool.read"]), &[], &["opencode.goal", "opencode.tool.read"]),
        (json!([]), &["opencode.goal", "opencode.tool.read"], &["fixture.storage", "fixture.promise"]),
        (json!([storage]), &["fixture.storage"], &["fixture.promise"]),
        (json!([promise]), &["fixture.promise"], &["fixture.storage"]),
    ];
    for (step, (plugins, present, absent)) in steps.into_iter().enumerate() {
        let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["plugins"] = plugins.clone();
        let mut rx = s.h.app.bus.subscribe();
        std::fs::write(&path, config.to_string()).unwrap();
        let updated = tokio::time::timeout(Duration::from_secs(15), async {
            while let Ok(e) = rx.recv().await {
                if e.kind == "config.updated" {
                    return;
                }
            }
        })
        .await;
        assert!(updated.is_ok(), "step {step}: no config.updated for {plugins}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let list = answer(format!("step {step}: plugin.list"), tokio::time::timeout(within, s.h.get("/api/plugin")).await);
            assert_eq!(list.status, 200, "step {step}");
            let ids: Vec<String> = list.json()["data"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap().to_string()).collect();
            if present.iter().all(|id| ids.iter().any(|i| i == id)) && absent.iter().all(|id| !ids.iter().any(|i| i == id)) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "step {step}: plugins {plugins} not activated: {ids:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let agents = answer(format!("step {step}: agent.list"), tokio::time::timeout(within, s.h.get("/api/agent")).await);
        assert_eq!(agents.status, 200, "step {step}: {:?}", String::from_utf8_lossy(&agents.body));
        let ping = s.h.post("/api/rpc/fixture.echo/ping", json!({ "input": { "text": "hey" } }));
        let rpc = answer(format!("step {step}: rpc"), tokio::time::timeout(within, ping).await);
        if present.contains(&"fixture.storage") {
            assert_eq!(rpc.json(), json!({ "output": { "text": "pong: hey" } }), "step {step}");
        } else {
            assert_eq!(rpc.json()["type"], "rpc.unavailable", "step {step}: {}", rpc.json());
        }
        let commands = answer(format!("step {step}: command.list"), tokio::time::timeout(within, s.h.get("/api/command")).await);
        let hello = commands.json()["data"].as_array().unwrap().iter().any(|c| c["name"] == "hello");
        assert_eq!(hello, present.contains(&"fixture.promise"), "step {step}: {}", commands.json());
    }
    s.shutdown().await;
}

/// `ctx.experimental.artifact.transform` from a Promise plugin with 2.4.6's definition (`core/test/artifact.test.ts`,
/// `server/test/artifact.test.ts`): a plugin's providers are listed with their audiences, named in
/// `artifact_create`'s description, become the default when it says so, and serve create/read/update/delete for the
/// tools and the routes with the receipt they returned; their failures map to 503.
#[tokio::test]
async fn plugin_artifact_providers_back_the_tools_and_routes() {
    require_bun!();
    let s = setup_with(
        json!([{ "package": fixture("artifact-plugin"), "options": { "default": "pages" } }]),
        vec![
            Turn::Tool("opencode_artifact_create", json!({ "title": "Flamegraph", "files": { "index.html": "<b>v1</b>", "assets/app.js": "1" } })),
            Turn::Tool("opencode_artifact_create", json!({ "title": "Broken", "files": { "a.txt": "a" }, "provider": "broken" })),
            Turn::Text("done"),
        ],
        json!({ "experimental": { "artifacts": true }, "permission": { "execute": "deny", "artifact_publish": "allow" } }),
    )
    .await;
    let providers = s.h.get("/api/experimental/artifacts/providers").await.json();
    assert_eq!(
        providers["data"],
        json!([
            { "id": "pages", "name": "Pages", "capabilities": ["static", "server-code"], "audiences": ["public"], "defaultAudience": "public", "default": true },
            { "id": "broken", "name": "Broken", "capabilities": ["static"], "audiences": ["public"], "defaultAudience": "public", "default": false },
            { "id": "local", "name": "Local", "capabilities": ["static"], "audiences": ["local"], "defaultAudience": "local", "default": false },
        ])
    );
    let session = s.h.session().await;
    s.run(&session, "publish").await;
    let tools = s.tools(0);
    let create = tools.iter().find(|t| t["function"]["name"] == "opencode_artifact_create").expect("artifact_create offered");
    let description = create["function"]["description"].as_str().unwrap();
    assert!(
        description.contains("Default provider (pages [static, server-code; public]): Artifacts are published to the Pages fixture.\nOther active providers (pass provider to override): broken [static; public], local [static; local]."),
        "{description}"
    );
    let messages = s.messages(&session);
    let results: Vec<Value> = messages
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter(|p| p["type"] == "tool")
        .map(|p| p["state"].clone())
        .collect();
    let published = results[0]["content"][0]["text"].as_str().unwrap();
    assert!(published.starts_with("Published Flamegraph (art_"), "{published}");
    assert!(published.contains(" via pages): https://pages.example/art_"), "{published}");
    assert!(published.ends_with(&format!("/index.html?files=index.html,assets/app.js&sizes=9,1&session={session}")), "{published}");
    assert_eq!(results[1]["error"]["message"], "Artifact provider broken failed: quota exceeded");

    let list = s.h.get("/api/experimental/artifacts").await.json();
    let id = list["data"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(list["data"][0]["visibility"], "public");
    // The live read passes back the receipt the create returned.
    let content = s.h.get(&format!("/api/experimental/artifacts/{id}")).await.json();
    assert_eq!(content["data"]["files"], json!({ "index.html": "<b>v1</b>", "assets/app.js": "1" }));
    assert_eq!((&content["data"]["omitted"], &content["data"]["source"]), (&json!({}), &json!("live")));
    let r = s.h.req("PATCH", &format!("/api/experimental/artifacts/{id}"), Some(json!({ "title": "keep url", "files": { "index.html": "v2" } }))).await;
    assert_eq!(r.json()["data"]["url"], list["data"][0]["url"]);
    let r = s.h.get(&format!("/api/experimental/artifacts/{id}/view/")).await;
    assert_eq!(
        r.json(),
        json!({
            "_tag": "InvalidRequestError",
            "message": format!("Artifact {id} is hosted by provider \"pages\", not the local server"),
            "kind": "artifact_invalid",
            "field": "artifactID",
        })
    );
    let r = s.h.post("/api/experimental/artifacts", json!({ "title": "B", "files": { "a": "b" }, "provider": "broken" })).await;
    assert_eq!(
        (r.status.as_u16(), r.json()),
        (503, json!({ "_tag": "ServiceUnavailableError", "message": "Artifact provider broken failed: quota exceeded", "service": "broken" }))
    );
    let r = s.h.req("DELETE", &format!("/api/experimental/artifacts/{id}"), None).await;
    assert_eq!(r.status, 204);
    assert_eq!(s.h.get(&format!("/api/experimental/artifacts/{id}")).await.json()["_tag"], "ArtifactNotFoundError");
    s.shutdown().await;
}

/// An Effect plugin's providers with 2.4.6's definition, through the routes: audiences and the default audience are
/// listed, the destination is pinned at create and the receipt passed back on every later call, a write-only
/// provider is read from the saved copy, a wildcard destination is refused, a plugin's `local` is ignored, and a
/// provider the plugin no longer offers is `ProviderNotFoundError` (`server/test/artifact.test.ts`).
#[tokio::test]
async fn effect_plugin_artifact_providers_pin_destinations_and_pass_receipts_back() {
    require_bun!();
    let s = setup_with(
        json!([{ "package": fixture("artifact-effect-plugin"), "options": { "default": "cloud" } }]),
        vec![Turn::Text("done")],
        json!({ "experimental": { "artifacts": true } }),
    )
    .await;
    let providers = s.h.get("/api/experimental/artifacts/providers").await.json();
    let summary: Vec<Value> = providers["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| json!([p["id"], p["name"], p["audiences"], p["defaultAudience"], p["default"]]))
        .collect();
    assert_eq!(
        summary,
        [
            json!(["cloud", "Cloud", ["public", "private"], "public", true]),
            json!(["bucket", "Bucket", ["private"], "private", false]),
            json!(["lan", "Lan", ["local"], "local", false]),
            // The plugin's own `local` is ignored.
            json!(["local", "Local", ["local"], "local", false]),
            json!(["wild", "Wild", ["public"], "public", false]),
        ]
    );

    let r = s
        .h
        .post(
            "/api/experimental/artifacts",
            json!({ "title": "App", "visibility": "private", "files": {
                "artifact.json": "{\"assets\":\"public\",\"spa\":true}",
                "public/index.html": "<div id=app></div>",
                "src/main.ts": "",
            } }),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.json());
    let info = r.json()["data"].clone();
    let id = info["id"].as_str().unwrap().to_string();
    assert_eq!((&info["provider"], &info["visibility"], &info["entry"]), (&json!("cloud"), &json!("private"), &json!("index.html")));
    let url = url::Url::parse(info["url"].as_str().unwrap()).unwrap();
    let sent: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(sent["visibility"], "private");
    assert_eq!(sent["destination"], "cloud:acct_1");
    assert_eq!(sent["assets"], "index.html:text/html; charset=utf-8:18");
    assert_eq!(sent["server"], "");
    assert_eq!(sent["manifest"], r#"{"assets":"public","spa":true,"bindings":[],"crons":[]}"#);
    assert_eq!(sent["receipt"], "none");

    // The live read and the update pass back the receipt the create returned; the audience stays.
    let content = s.h.get(&format!("/api/experimental/artifacts/{id}")).await.json();
    assert_eq!(content["data"]["source"], "live", "{content}");
    let mut keys: Vec<&String> = content["data"]["files"].as_object().unwrap().keys().collect();
    keys.sort();
    // Only what was published is saved: the source outside the assets folder isn't.
    assert_eq!(keys, ["artifact.json", "public/index.html"]);
    let r = s
        .h
        .req(
            "PATCH",
            &format!("/api/experimental/artifacts/{id}"),
            Some(json!({ "files": { "artifact.json": "{\"assets\":\"public\",\"spa\":true}", "public/index.html": "v2" } })),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.json());
    let url = url::Url::parse(r.json()["data"]["url"].as_str().unwrap()).unwrap();
    let sent: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!((sent["visibility"].as_str(), sent["receipt"].as_str()), ("private", r#"{"script":"self"}"#));

    // A write-only provider is read from the saved copy.
    let r = s.h.post("/api/experimental/artifacts", json!({ "title": "Doc", "provider": "bucket", "files": { "index.html": "<h1>Doc</h1>" } })).await;
    let doc = r.json()["data"]["id"].as_str().unwrap().to_string();
    let content = s.h.get(&format!("/api/experimental/artifacts/{doc}")).await.json();
    assert_eq!((&content["data"]["source"], &content["data"]["files"]), (&json!("snapshot"), &json!({ "index.html": "<h1>Doc</h1>" })));

    // A destination with a wildcard is refused before anything is published.
    let r = s.h.post("/api/experimental/artifacts", json!({ "title": "Wild", "provider": "wild", "files": { "index.html": "" } })).await;
    assert_eq!(
        (r.status.as_u16(), r.json()),
        (503, json!({ "_tag": "ServiceUnavailableError", "message": "Artifact provider wild failed: Destination wild:* must not contain * or ?", "service": "wild" }))
    );
    // An audience the provider doesn't serve names those that do.
    let r = s.h.post("/api/experimental/artifacts", json!({ "title": "Pub", "provider": "bucket", "visibility": "public", "files": { "index.html": "" } })).await;
    assert_eq!(r.status, 400, "{}", r.json());
    assert_eq!(
        r.json()["message"],
        "Provider bucket can't publish this artifact: it doesn't support public artifacts. Active providers that can: cloud, wild."
    );

    let r = s.h.req("DELETE", &format!("/api/experimental/artifacts/{id}"), None).await;
    assert_eq!(r.status, 204);
    s.shutdown().await;
}

/// The tool named `name` among a model request's tools.
fn offered<'a>(tools: &'a [Value], name: &str) -> Option<&'a Value> {
    tools.iter().find(|t| t["function"]["name"] == name)
}

/// Looks both plugin tools up by their exact paths, then runs the override tool.
const FOUND_AND_PWD: &str = "const a = await search(\"tools.shell_like\"); const b = await search(\"tools.plain_typed\"); \
    return [a, b, await tools.shell_like({ command: \"pwd\" })]";

/// opencode 2.4.1 (`core/test/plugin/promise-tool.test.ts`, "Promise tools infer codemode override schemas and pass
/// info and codemode to hooks"): a tool's `options.codemode` object gives Code Mode its own description and schemas,
/// the tool runs with `context.codemode` there, and `tool.execute.*` hooks get the called tool's `info` and
/// `codemode`. A top-level call to a Code Mode tool runs as a Code Mode call with no `info`, as upstream's snapshot
/// has none for it, and its before hook sees `codemode` (2.5.1). A `codemode` that is neither a boolean nor an object
/// is refused (`core/src/tool.ts` `register`).
#[tokio::test]
async fn plugin_tools_with_codemode_overrides_and_hook_info() {
    require_bun!();
    let s = setup(
        json!([fixture("v241-plugin")]),
        vec![
            Turn::Tool("execute", json!({ "code": FOUND_AND_PWD })),
            Turn::Text("ran"),
            Turn::Tool("shell_like", json!({ "command": "ls" })),
            Turn::Text("top level"),
            Turn::Tool("execute", json!({ "code": "return await tools.plain_typed({ count: 3 })" })),
            Turn::Text("counted"),
        ],
    )
    .await;
    let session = s.h.session().await;
    s.run(&session, "pwd").await;

    // Code Mode offers the override description and input; neither override tool nor the refused one is direct.
    let tools = s.tools(0);
    assert!(offered(&tools, "shell_like").is_none() && offered(&tools, "plain_typed").is_none(), "{tools:?}");
    assert!(offered(&tools, "bad_codemode").is_none(), "{tools:?}");
    assert!(offered(&tools, "execute").is_some(), "{tools:?}");
    // The Code Mode catalog (in the system prompt, JSON-escaped here) lists both top-level tools with the override
    // description and no signature (2.6.4, #68798); `search` gives the override schemas.
    let catalog = s.mock.bodies.lock()[0]["messages"].to_string();
    assert!(catalog.contains("- tools.shell_like // Code Mode shell") && catalog.contains("- tools.plain_typed // Unchanged plain tool"), "{catalog}");
    assert!(!catalog.contains("Direct shell") && !catalog.contains("bad_codemode"), "{catalog}");

    // Inside Code Mode the tool decodes with the override input and encodes the override output.
    let results = |session: &str| -> Vec<Value> {
        s.messages(session)
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter(|p| p["type"] == "tool")
            .map(|p| p["state"].clone())
            .collect()
    };
    let first = &results(&session)[0];
    assert_eq!(first["status"], "completed", "{first}");
    let text = first["content"][0]["text"].as_str().unwrap_or_default();
    let [shell_like, plain_typed, ran]: [Value; 3] = serde_json::from_str(text).expect("three results");
    assert_eq!(
        shell_like["items"],
        json!([{
            "path": "tools.shell_like",
            "description": "Code Mode shell",
            "signature": "tools.shell_like({\n  command: string,\n}): Promise<{\n  summary: string,\n}>",
        }]),
        "{text}"
    );
    assert_eq!(plain_typed["items"][0]["description"], "Unchanged plain tool", "{text}");
    assert_eq!(
        plain_typed["items"][0]["signature"],
        "tools.plain_typed({\n  count: number,\n}): Promise<string | null>",
        "{text}"
    );
    assert_eq!(ran, json!({ "summary": "pwd:none" }), "{text}");

    // The model calls it at the top level: it runs as a Code Mode call.
    s.run(&session, "ls").await;
    let second = &results(&session)[1];
    assert!(second["content"].to_string().contains(r#"{\"summary\":\"ls:none\"}"#), "{second}");

    // A tool without overrides behaves as before.
    s.run(&session, "count").await;
    let third = &results(&session)[2];
    assert!(third["content"].to_string().contains('3'), "{third}");

    let seen = s.h.app.db.kv_get(&kv_key("fixture.v241", "seen")).unwrap().expect("hooks recorded");
    assert_eq!(
        seen,
        json!([
            { "tool": "execute", "codemode": false, "info": "execute", "override": false },
            { "tool": "shell_like", "codemode": true, "info": "shell_like", "override": true },
            // 2.5.1 (#69414): the top-level call's before hook runs as a Code Mode call, still with no `info`.
            { "tool": "shell_like", "codemode": true, "info": null, "override": false },
            { "tool": "execute", "codemode": false, "info": "execute", "override": false },
            { "tool": "plain_typed", "codemode": true, "info": "plain_typed", "override": false },
        ])
    );
    s.shutdown().await;
}

/// opencode 2.5.1 (#69414, `core/test/plugin/tool-input-repair-integration.test.ts`, "repairs a top-level call to a
/// Code Mode tool against its Code Mode input schema", and the nested case before it): the built-in input repair
/// repairs a call to a Code Mode tool against the tool's Code Mode input, whose `detail` the direct input lacks,
/// whether the model calls it at the top level or a program does; the before hook sees `codemode` both times.
#[tokio::test]
async fn code_mode_calls_are_repaired_against_their_code_mode_input() {
    require_bun!();
    let input = json!({ "count": "3", "detail": "true", "extra": true });
    let s = setup(
        json!([fixture("codemode251-plugin")]),
        vec![
            Turn::Tool("inspect", input.clone()),
            Turn::Text("top level"),
            Turn::Tool("execute", json!({ "code": format!("return await tools.inspect({input})") })),
            Turn::Text("nested"),
        ],
    )
    .await;
    let session = s.h.session().await;
    s.run(&session, "top level").await;
    s.run(&session, "nested").await;
    let parts = tool_parts(&s, &session);
    assert_eq!(parts.len(), 2, "{parts:?}");
    for part in &parts {
        let texts: Vec<&str> =
            part["state"]["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
        assert!(texts.iter().any(|t| t.contains(r#"{"count":3,"detail":true}"#)), "{part}");
    }
    let seen = s.h.app.db.kv_get(&kv_key("fixture.codemode251", "seen")).unwrap().expect("hooks recorded");
    let repaired = json!({ "count": 3, "detail": true });
    assert_eq!(
        seen,
        json!([
            { "codemode": true, "info": null, "input": repaired },
            { "codemode": true, "info": "inspect", "input": repaired },
        ])
    );
    s.shutdown().await;
}

/// opencode 2.4.1 (`core/test/plugin/automation.test.ts`, "Promise plugins can create, list and delete
/// automations"): `ctx.experimental.automation` creates, lists by directory and deletes, and deleting a deleted
/// automation fails.
#[tokio::test]
async fn plugins_create_list_and_delete_automations() {
    require_bun!();
    let s = setup(json!([fixture("v241-plugin")]), vec![]).await;
    let session = s.h.session().await;
    let r = s.h.post(&format!("/api/session/{session}/command"), json!({ "name": "automate", "text": "" })).await;
    assert_eq!(r.status, 204, "{:?}", String::from_utf8_lossy(&r.body));
    let stored = s.h.app.db.kv_get(&kv_key("fixture.v241", "automation")).unwrap().expect("stored by the command");
    let created = &stored["created"];
    assert_eq!((created["name"].as_str(), created["status"].as_str()), (Some("promise inbox"), Some("active")), "{stored}");
    assert_eq!(created["trigger"]["cron"], "0 9 * * *");
    assert_eq!(created["action"], json!({ "type": "prompt", "prompt": "Check the balance now.", "to": { "session": session } }));
    let id = created["id"].clone();
    assert!(stored["listed"].as_array().unwrap().contains(&id), "{stored}");
    assert!(stored["again"].is_string(), "{stored}");
    assert!(!stored["after"].as_array().unwrap().contains(&id), "{stored}");
    let listed = s.h.get("/api/experimental/automation").await.json();
    assert_eq!(listed["data"], json!([]), "{listed}");
    s.shutdown().await;
}

/// opencode 2.4.1 (#64947, `core/test/integration.test.ts`, "revokes an OAuth credential before removing it, even
/// when revocation fails"): removing a credential calls its plugin sign-in method's `revoke` first; a failed revoke
/// is logged and the credential is removed anyway, and a key credential has nothing to revoke.
#[tokio::test]
async fn plugin_oauth_methods_revoke_credentials_on_removal() {
    require_bun!();
    let plugins = json!([fixture("v241-plugin")]);
    let s = setup_global(plugins.clone(), vec![], json!({}), Some(json!({ "plugins": plugins }))).await;
    // Removal goes through the global config location's integrations; boot it and wait for its plugins.
    let config = oc_util::fs::canonicalize(&s.h.root.path().join("config")).unwrap().display().to_string();
    assert_eq!(s.h.req_in(Some(&config), "GET", "/api/location", None).await.status, 200);
    s.h.app.plugins.await_activation(&config).await;
    let h = &s.h;
    let create = |value: Value| async move {
        let r = h.post("/api/credential", json!({ "integrationID": "fixture-oauth", "value": value })).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        r.json()["data"]["id"].as_str().unwrap().to_string()
    };
    let oauth = |refresh: &str| json!({ "type": "oauth", "methodID": "device", "access": "access", "refresh": refresh, "expires": 1 });
    let working = create(oauth("working")).await;
    let broken = create(oauth("broken")).await;
    let key = create(json!({ "type": "key", "key": "sk-test" })).await;
    for id in [&working, &broken, &key] {
        let r = s.h.req("DELETE", &format!("/api/credential/{id}"), None).await;
        assert_eq!(r.status.as_u16() / 100, 2, "{:?}", String::from_utf8_lossy(&r.body));
    }
    assert_eq!(s.h.app.db.kv_get(&kv_key("fixture.v241", "revoked")).unwrap(), Some(json!(["working", "broken"])));
    let left = s.h.get("/api/credential").await.json();
    assert!(!left.to_string().contains("fixture-oauth"), "{left}");
    s.shutdown().await;
}

/// A tool part's result: its text content read as JSON (the part stores no structured output).
fn part_output(part: &Value) -> Value {
    let text = part["state"]["content"][0]["text"].as_str().unwrap_or_default();
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
}

/// The tool parts of a session's messages, in order.
fn tool_parts(s: &Setup, session: &str) -> Vec<Value> {
    s.messages(session)
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter(|p| p["type"] == "tool")
        .collect()
}

/// opencode 2.4.3 (#66919, `core/test/tool-registry.test.ts`): a tool calls another through `context.tool.call` with
/// that tool's input checks and `execute` hooks, each nested call under an ID of its own; it reaches the tools the
/// request offers by registry ID or Code Mode path, and not one the agent's rules deny; a tool inside Code Mode calls
/// a direct tool.
#[tokio::test]
async fn plugin_tools_call_other_tools_through_the_context() {
    require_bun!();
    let s = setup_with(
        json!([fixture("v243-plugin")]),
        vec![
            Turn::Tool("outer", json!({ "text": "outer" })),
            Turn::Text("called"),
            Turn::Tool("reach", json!({})),
            Turn::Text("reached"),
            Turn::Tool("execute", json!({ "code": "return await tools.caller({})" })),
            Turn::Text("from a program"),
        ],
        json!({ "permission": { "secret": "deny" } }),
    )
    .await;
    let session = s.h.session().await;
    s.run(&session, "call echo").await;
    let first = &tool_parts(&s, &session)[0];
    assert_eq!(first["state"]["status"], "completed", "{first}");
    let output = &part_output(first);
    assert_eq!(output["result"], json!({ "text": "inner outer" }), "{first}");
    assert!(output["invalid"].as_str().unwrap().contains("text"), "{first}");
    assert_eq!(output["missing"], "No tool named \"nope\" is available to this call.");
    let before = s.h.app.db.kv_get(&kv_key("fixture.v243", "before")).unwrap().expect("hooks recorded");
    let before = before.as_array().unwrap();
    assert_eq!(before.iter().map(|e| e["tool"].clone()).collect::<Vec<_>>(), [json!("outer"), json!("echo"), json!("echo")]);
    // Each nested call gets an ID of its own, and its hook events name the called tool.
    let ids: std::collections::HashSet<_> = before.iter().map(|e| e["id"].to_string()).collect();
    assert_eq!(ids.len(), 3, "{before:?}");
    assert!(before.iter().all(|e| e["info"] == e["tool"]), "{before:?}");

    s.run(&session, "reach").await;
    let second = &tool_parts(&s, &session)[1];
    assert_eq!(
        part_output(second),
        json!([{ "text": "demo id" }, { "text": "demo path" }, "No tool named \"secret\" is available to this call."]),
        "{second}"
    );

    s.run(&session, "program").await;
    let third = &tool_parts(&s, &session)[2];
    assert_eq!(third["state"]["status"], "completed", "{third}");
    assert!(third["state"]["content"].to_string().contains(r#"{\"text\":\"from code mode\"}"#), "{third}");
    s.shutdown().await;
}

/// opencode 2.4.3 (#66919, `core/test/permission.test.ts` "shows a call nested two deep on the outermost call's
/// row"): a permission request of a call nested two deep through `context.tool.call` shows on the call the model
/// made, and the answer reaches the innermost call.
#[tokio::test]
async fn nested_tool_calls_ask_on_the_call_the_model_made() {
    require_bun!();
    let s = setup(json!([fixture("v243-plugin")]), vec![Turn::Tool("nest", json!({ "path": "secret.env" })), Turn::Text("read")]).await;
    std::fs::write(s.h.cwd.join("secret.env"), "SECRET=3\n").unwrap();
    let session = s.h.session().await;
    let r = s.h.post(&format!("/api/session/{session}/prompt"), json!({ "text": "read the secret" })).await;
    assert_eq!(r.status, 200);
    let request = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let list = s.h.get(&format!("/api/session/{session}/permission")).await.json();
            if let Some(request) = list["data"].as_array().and_then(|a| a.first()).cloned() {
                return request;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the read asks");
    assert_eq!(request["action"], "read", "{request}");
    // `call_1` is the mock provider's ID for the model's call.
    assert_eq!(request["source"]["id"], "call_1", "{request}");
    let id = request["id"].as_str().unwrap();
    let r = s.h.post(&format!("/api/session/{session}/permission/{id}/reply"), json!({ "decision": "once" })).await;
    assert_eq!(r.status, 204);
    tokio::time::timeout(Duration::from_secs(60), s.h.app.coordinator().await_idle(&session)).await.unwrap();
    let part = &tool_parts(&s, &session)[0];
    assert_eq!(part["state"]["status"], "completed", "{part}");
    assert!(part_output(part).as_str().unwrap().contains("SECRET=3"), "{part}");
    s.shutdown().await;
}

/// opencode 2.4.5 (`schema/src/agent.ts` `Info.default`, #67384): an agent a plugin adds no longer asks before a
/// versioned skill, as 2.4.3's default did; like the built-in agents it allows MCP skills without asking.
#[tokio::test]
async fn plugin_agents_allow_versioned_skills() {
    require_bun!();
    let s = setup(json!([fixture("v243-plugin")]), vec![]).await;
    let agents = s.h.get("/api/agent").await.json();
    let helper = agents["data"].as_array().unwrap().iter().find(|a| a["id"] == "helper").cloned().expect("helper agent");
    assert_eq!(helper["mode"], "subagent");
    let permissions = helper["permissions"].as_array().unwrap();
    assert_eq!(permissions[0], json!({ "action": "*", "resource": "*", "effect": "allow" }), "{helper}");
    assert_eq!(permissions[1], json!({ "action": "read", "resource": "*.env", "effect": "ask" }), "{helper}");
    assert!(!permissions.iter().any(|rule| rule["resource"] == "*@sha256:*"), "{helper}");
    s.shutdown().await;
}

/// opencode 2.4.3 (`core/test/plugin/automation.test.ts`): a Promise plugin's API call with an aborted signal
/// rejects before it starts, so the automation is kept (#65980); an automation with an empty target is refused and
/// not stored; one created for a session runs there.
#[tokio::test]
async fn promise_plugin_calls_honour_aborted_signals() {
    require_bun!();
    let s = setup(json!([fixture("v243-promise-plugin")]), vec![]).await;
    let session = s.h.session().await;
    let r = s.h.post(&format!("/api/session/{session}/command"), json!({ "name": "abort", "text": "" })).await;
    assert_eq!(r.status, 204, "{:?}", String::from_utf8_lossy(&r.body));
    let stored = s.h.app.db.kv_get(&kv_key("fixture.v243-promise", "abort")).unwrap().expect("stored by the command");
    assert_eq!(stored["rejected"], "AbortError", "{stored}");
    assert!(stored["invalid"].is_string(), "{stored}");
    assert_eq!(stored["listed"], json!(["kept inbox", "session inbox"]), "{stored}");
    s.shutdown().await;
}

/// A relay that keeps what would be posted: nothing reaches a real relay.
#[derive(Default)]
struct PushRelay {
    posts: Mutex<Vec<(String, Value)>>,
}

#[async_trait::async_trait]
impl oc_core::push::sender::Relay for PushRelay {
    async fn post(&self, url: &str, body: &Value) -> Option<u16> {
        self.posts.lock().push((url.to_string(), body.clone()));
        Some(202)
    }
}

/// [`setup`] with one engine behind both the routes and the plugin API, its push relay the local mock, so no other
/// engine's watcher can post anywhere.
async fn setup_push(plugins: Value, turns: Vec<Turn>, relay: Arc<PushRelay>) -> Setup {
    let mock = mock(turns).await;
    // SAFETY: tests only ever set this to the same value.
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let root = tempfile::tempdir().unwrap();
    let root_path = oc_util::fs::canonicalize(root.path()).unwrap();
    let cwd = root_path.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let config = json!({
        "model": "mock/m1",
        "plugins": plugins,
        "providers": {"mock": {
            "name": "Mock",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("http://127.0.0.1:{}/v1", mock.port), "apiKey": "test"},
            "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
        }}
    });
    std::fs::write(cwd.join("opencode.json"), config.to_string()).unwrap();
    let db = oc_storage::Database::memory().unwrap();
    let app = oc_core::app::App::new(global(&root_path), db, "1.2.3");
    let services = oc_core::services::default_services(&app);
    let runner = oc_core::runner::Engine::new(app.clone(), &services);
    runner.install();
    let engine = oc_backend::Engine::with_runner(runner);
    engine.push.sender.set_relay(relay);
    let opts = oc_server::ServerOptions { cwd: Some(cwd.display().to_string()), version: "1.2.3".into(), ready: true, ..Default::default() };
    oc_backend::plugins::install(&engine, &opts);
    let (router, _) = oc_server::router(engine.clone() as Arc<dyn oc_server::Backend>, &opts).unwrap();
    let h = Harness { app, engine, router, root, cwd };
    let events = Mutex::new(h.app.bus.subscribe());
    let r = h.get("/api/location").await;
    assert_eq!(r.status, 200);
    h.app.plugins.await_activation(&h.dir()).await;
    Setup { h, mock, events }
}

/// opencode 2.4.5 (`core/test/plugin/push-send.test.ts`, `push-watcher.test.ts`): a plugin sends a notification
/// through its location's `push.send` hooks, which edit only the title, body, attention and data; a missing session
/// fails; OpenCode's own notifications go through the same hooks. The relay is a local mock.
#[tokio::test]
async fn plugin_push_notifications_go_through_push_hooks() {
    require_bun!();
    use oc_core::push::crypto::{self, PhoneKey};
    const DEVICE: &str = "12345678-1234-1234-1234-123456789abc";
    let relay = Arc::new(PushRelay::default());
    let s = setup_push(json!([fixture("v245-plugin")]), vec![Turn::Tool("notify", json!({ "body": "hello" })), Turn::Text("sent")], relay.clone()).await;
    let session = s.h.post("/api/session", json!({ "title": "Fix the login bug" })).await.json()["data"]["id"].as_str().unwrap().to_string();
    let key = PhoneKey::generate();
    let register = json!({
        "callbackURL": "https://relay.example.com/v2/notify/sealed",
        "expiresAt": oc_schema::id::now_ms() + 86_400_000,
        "publicKey": key.public,
        "platform": "android",
        "name": "Pixel",
    });
    let registered = s.h.req("PUT", &format!("/api/experimental/push/device/{DEVICE}"), Some(register)).await;
    assert_eq!(registered.status, 200, "{:?}", String::from_utf8_lossy(&registered.body));
    let secret = key.secret(registered.json()["data"]["publicKey"].as_str().unwrap(), DEVICE).unwrap();
    s.run(&session, "notify me").await;

    let part = &tool_parts(&s, &session)[0];
    assert_eq!(part["state"]["status"], "completed", "{part}");
    assert_eq!(part_output(part)["missing"], "Session not found: ses_missing", "{part}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let opened = loop {
        let posts = relay.posts.lock().clone();
        let opened: Vec<Value> = posts
            .iter()
            .map(|(_, body)| serde_json::from_str(&crypto::open(&secret, DEVICE, body["box"].as_str().unwrap()).unwrap()).unwrap())
            .collect();
        if opened.iter().any(|m: &Value| m["type"] == "plugin") && opened.iter().any(|m: &Value| m["type"] == "turn") {
            break opened;
        }
        assert!(tokio::time::Instant::now() < deadline, "posts: {opened:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let plugin = opened.iter().find(|m| m["type"] == "plugin").unwrap();
    // The title defaults to the session's (which title generation may have replaced by then).
    assert_eq!((plugin["id"].as_str(), plugin["body"].as_str()), (Some("note"), Some("hello")), "{plugin}");
    assert!(plugin["title"].as_str().unwrap().starts_with("hooked "), "{plugin}");
    assert_eq!((plugin["attention"].as_bool(), plugin["data"]["hooked"].as_bool()), (Some(true), Some(true)), "{plugin}");
    // The finished turn went through the same hook.
    let turn = opened.iter().find(|m| m["type"] == "turn").unwrap();
    assert!(turn["title"].as_str().unwrap().starts_with("hooked "), "{turn}");
    assert_eq!(turn["id"], json!(session), "{turn}");
    let pushed = s.h.app.db.kv_get(&kv_key("fixture.v245", "pushed")).unwrap().expect("hook ran");
    assert!(pushed.as_array().unwrap().iter().any(|e| e["type"] == "plugin" && e["attention"] == true && !e["title"].as_str().unwrap().starts_with("hooked")), "{pushed}");
    s.shutdown().await;
}

/// opencode 2.4.5 (#67863, `core/test/plugin/host.test.ts`): `ctx.session.form` reaches the session's forms; a form of
/// another session is not found.
#[tokio::test]
async fn plugin_session_forms() {
    require_bun!();
    let s = setup(json!([fixture("v245-plugin")]), vec![Turn::Tool("forms", json!({})), Turn::Text("done")]).await;
    let session = s.h.session().await;
    s.run(&session, "forms").await;
    let part = &tool_parts(&s, &session)[0];
    assert_eq!(part["state"]["status"], "completed", "{part}");
    assert_eq!(
        part_output(part),
        json!({ "created": "Pick one", "listed": [true], "state": "pending", "after": "cancelled", "foreign": "refused" }),
        "{part}"
    );
    s.shutdown().await;
}

/// opencode 2.4.5 (`plugin/src/promise/adapter.ts`, #67460, #67461): a Promise plugin's `experimental.push` sends
/// through the location's `send` hooks, which it can also register; a hook's `skip` drops a notification, a missing
/// session fails, and the adapter refuses an ID that isn't a session's before the host sees it. The relay is a local
/// mock.
#[tokio::test]
async fn promise_plugin_push_notifications() {
    require_bun!();
    use oc_core::push::crypto::{self, PhoneKey};
    const DEVICE: &str = "12345678-1234-1234-1234-123456789abd";
    let relay = Arc::new(PushRelay::default());
    let s = setup_push(json!([fixture("v245-promise-plugin")]), vec![Turn::Tool("notify", json!({ "body": "hello" })), Turn::Text("sent")], relay.clone()).await;
    let session = s.h.post("/api/session", json!({ "title": "Fix the login bug" })).await.json()["data"]["id"].as_str().unwrap().to_string();
    let key = PhoneKey::generate();
    let register = json!({
        "callbackURL": "https://relay.example.com/v2/notify/sealed",
        "expiresAt": oc_schema::id::now_ms() + 86_400_000,
        "publicKey": key.public,
        "platform": "android",
        "name": "Pixel",
    });
    let registered = s.h.req("PUT", &format!("/api/experimental/push/device/{DEVICE}"), Some(register)).await;
    assert_eq!(registered.status, 200, "{:?}", String::from_utf8_lossy(&registered.body));
    let secret = key.secret(registered.json()["data"]["publicKey"].as_str().unwrap(), DEVICE).unwrap();
    s.run(&session, "notify me").await;

    let part = &tool_parts(&s, &session)[0];
    assert_eq!(part["state"]["status"], "completed", "{part}");
    assert_eq!(part_output(part), json!({ "missing": "Session not found: ses_missing", "invalid": "refused" }), "{part}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let opened = loop {
        let opened: Vec<Value> = relay
            .posts
            .lock()
            .iter()
            .filter_map(|(_, body)| body["box"].as_str().map(|sealed| serde_json::from_str(&crypto::open(&secret, DEVICE, sealed).unwrap()).unwrap()))
            .collect();
        if opened.iter().any(|m: &Value| m["type"] == "plugin") && opened.iter().any(|m: &Value| m["type"] == "turn") {
            break opened;
        }
        assert!(tokio::time::Instant::now() < deadline, "posts: {opened:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let plugin: Vec<&Value> = opened.iter().filter(|m| m["type"] == "plugin").collect();
    assert_eq!(plugin.len(), 1, "the dropped one was sent: {opened:?}");
    assert_eq!((plugin[0]["id"].as_str(), plugin[0]["body"].as_str()), (Some("note"), Some("hello")), "{}", plugin[0]);
    assert!(plugin[0]["title"].as_str().unwrap().starts_with("promised "), "{}", plugin[0]);
    assert_eq!((plugin[0]["attention"].as_bool(), plugin[0]["data"]["promised"].as_bool()), (Some(true), Some(true)), "{}", plugin[0]);
    let turn = opened.iter().find(|m| m["type"] == "turn").unwrap();
    assert!(turn["title"].as_str().unwrap().starts_with("promised "), "{turn}");
    let pushed = s.h.app.db.kv_get(&kv_key("fixture.v245-promise", "pushed")).unwrap().expect("hook ran");
    assert!(pushed.as_array().unwrap().iter().any(|e| e["type"] == "plugin" && e["body"] == "drop"), "{pushed}");
    s.shutdown().await;
}

/// opencode 2.4.5 (`plugin/src/promise/adapter.ts`, #67863): a Promise plugin's `session.form` reaches the session's
/// forms as the Effect API does; a form of another session is not found.
#[tokio::test]
async fn promise_plugin_session_forms() {
    require_bun!();
    let s = setup(json!([fixture("v245-promise-plugin")]), vec![Turn::Tool("forms", json!({})), Turn::Text("done")]).await;
    let session = s.h.session().await;
    s.run(&session, "forms").await;
    let part = &tool_parts(&s, &session)[0];
    assert_eq!(part["state"]["status"], "completed", "{part}");
    assert_eq!(
        part_output(part),
        json!({ "created": "Pick one", "listed": [true], "state": "pending", "after": "cancelled", "foreign": "refused" }),
        "{part}"
    );
    s.shutdown().await;
}

/// opencode 2.4.5 (#67635, `core/test/session-model-request-hooks.test.ts`): an `http.request` hook answers the model
/// request itself, so the provider is never called, and `http.response` still sees the answer.
#[tokio::test]
async fn http_request_hook_answers_without_sending() {
    require_bun!();
    let s = setup(json!([fixture("v245-plugin")]), vec![]).await;
    let session = s.h.session().await;
    s.run(&session, "answer locally").await;
    let text = s
        .messages(&session)
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter(|p| p["type"] == "text")
        .next_back()
        .expect("text");
    assert_eq!(text["text"], "answered by plugin", "{text}");
    assert!(s.mock.bodies.lock().iter().all(|b| !b.to_string().contains("answer locally")), "the provider was called");
    let response = s.h.app.db.kv_get(&kv_key("fixture.v245", "response")).unwrap().expect("http.response ran");
    assert_eq!(response["status"], 200);
    s.shutdown().await;
}
