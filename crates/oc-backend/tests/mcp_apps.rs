//! MCP Apps with `mcp_apps` (2.5.1 `packages/core/test/mcp/app.test.ts` and `server/test/mcp-route.test.ts`), end to
//! end: a backend with the session runner, a mock OpenAI-compatible provider and a stand-in MCP server on 127.0.0.1
//! that offers an MCP App (`chart` shows the `ui://fixture/chart` view, `refresh` is for that view alone). The client
//! declares the extension, the model never sees the app-only tool, results record the view as `metadata.mcpApp`
//! (Code Mode rows too), and the two routes read the view and call tools for it, asking as the model's calls do.

mod common;

#[path = "../../oc-mcp/tests/common/modern.rs"]
#[allow(dead_code)]
mod modern;

use std::sync::Arc;
use std::time::Duration;

use axum::{Router, body::Body, response::Response, routing::post};
use common::*;
use modern::{CHART_URI, Options};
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

/// An OpenAI-compatible mock that calls each `(tool, input)` in turn, then answers "done"; it records the bodies.
async fn provider(turns: Vec<(&'static str, Value)>) -> (u16, Arc<Mutex<Vec<Value>>>) {
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let script = Arc::new(Mutex::new(turns.into_iter().enumerate().collect::<Vec<_>>()));
    let recorded = bodies.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let title = body.0.to_string().contains("You name conversations");
            let turn = if title {
                None
            } else {
                recorded.lock().push(body.0.clone());
                let mut script = script.lock();
                Some((!script.is_empty()).then(|| script.remove(0)))
            };
            async move {
                let usage = json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15});
                let text = |text: &str| {
                    sse(&[
                        json!({"id": "c", "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}]}),
                        json!({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": usage}),
                    ])
                };
                match turn {
                    None => text("Title"),
                    Some(None) => text("done"),
                    Some(Some((index, (name, input)))) => sse(&[
                        json!({"id": "c", "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": format!("call_{index}"), "type": "function", "function": {"name": name, "arguments": input.to_string()}}]}}]}),
                        json!({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}], "usage": usage}),
                    ]),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, bodies)
}

struct Setup {
    h: Harness,
    server: modern::Http,
    bodies: Arc<Mutex<Vec<Value>>>,
    events: Mutex<tokio::sync::broadcast::Receiver<oc_core::bus::Event>>,
}

/// A Location whose `charts` server (the legacy era, as upstream's test serves it) offers an MCP App, with
/// `mcp_apps` as `apps` says and the server's tools through Code Mode as `codemode` says. `permission` is the config's.
async fn setup(apps: bool, codemode: bool, permission: Value, turns: Vec<(&'static str, Value)>) -> Setup {
    let (port, bodies) = provider(turns).await;
    let server = modern::serve_http(Options { legacy: true, apps: true, ..Default::default() }).await;
    // SAFETY: tests only ever set this to the same value.
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let root = tempfile::tempdir().unwrap();
    let root_path = oc_util::fs::canonicalize(root.path()).unwrap();
    let cwd = root_path.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let config = json!({
        "model": "mock/m1",
        "providers": {"mock": {
            "name": "Mock",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
            "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
        }},
        "mcp": {"servers": {"charts": {"type": "remote", "url": server.url, "oauth": false, "codemode": codemode}}},
        "experimental": {"mcp_apps": apps},
        "permission": permission,
    });
    std::fs::write(cwd.join("opencode.json"), config.to_string()).unwrap();
    let db = oc_storage::Database::memory().unwrap();
    let app = oc_core::app::App::new(global(&root_path), db, "1.2.3");
    let services = oc_core::services::default_services(&app);
    let runner = oc_core::runner::Engine::new(app.clone(), &services);
    let opts = oc_server::ServerOptions { cwd: Some(cwd.display().to_string()), version: "1.2.3".into(), ready: true, ..Default::default() };
    let (router, _) = oc_backend::router(app.clone(), Some(runner), &opts).unwrap();
    let engine = oc_backend::Engine::new(app.clone());
    let events = Mutex::new(app.bus.subscribe());
    let h = Harness { app, engine, router, root, cwd };
    let setup = Setup { h, server, bodies, events };
    setup.connected().await;
    setup
}

const SESSION_MISSING: &str = "ses_000000000000aaaaaaaaaaaaaa";

impl Setup {
    /// Waits until `charts` is connected.
    async fn connected(&self) {
        for _ in 0..2000 {
            let r = self.h.get("/api/mcp").await;
            if r.json()["data"].as_array().is_some_and(|s| s.iter().any(|s| s["name"] == "charts" && s["status"]["status"] == "connected")) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("charts never connected");
    }

    /// Prompts a new session and waits until it is idle; returns the session.
    async fn run(&self) -> String {
        let session = self.h.session().await;
        let r = self.h.post(&format!("/api/session/{session}/prompt"), json!({ "text": "chart it" })).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(60), self.h.app.coordinator().await_idle(&session)).await.unwrap();
        session
    }

    /// Each tool part's state, in order.
    async fn tools(&self, session: &str) -> Vec<Value> {
        let mut messages = self.h.get(&format!("/api/session/{session}/message")).await.json()["data"].as_array().unwrap().clone();
        messages.sort_by_key(|m| m["id"].as_str().unwrap().to_string());
        let mut out = vec![];
        for message in &messages {
            for part in message["content"].as_array().into_iter().flatten() {
                if part["type"] == "tool" {
                    out.push(part["state"].clone());
                }
            }
        }
        out
    }

    /// What the client declared in its handshake.
    fn capabilities(&self) -> Value {
        self.server.fake.state.lock().capabilities.clone().unwrap_or(Value::Null)
    }

    /// The tool names the model was offered in its first request.
    fn offered(&self) -> Vec<String> {
        let bodies = self.bodies.lock();
        bodies[0]["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect()
    }

    /// The names of the tools the server was asked to call.
    fn calls(&self) -> Vec<String> {
        self.server.fake.state.lock().tool_calls.iter().map(|c| c["name"].as_str().unwrap().to_string()).collect()
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = self.h.post(&format!("/api/experimental/mcp/{path}"), body).await;
        (r.status.as_u16(), r.json())
    }

    /// Sends `body` to `path` and answers the permission it asks with `decision` (and `message`); returns the answer
    /// and the request that was asked, if any.
    async fn asking(&self, path: &str, body: Value, decision: &str, message: Option<&str>) -> ((u16, Value), Option<Value>) {
        while self.events.lock().try_recv().is_ok() {}
        let request = self.post(path, body);
        tokio::pin!(request);
        let mut asked = None;
        loop {
            tokio::select! {
                answered = &mut request => return (answered, asked),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
            let events: Vec<_> = std::iter::from_fn(|| self.events.lock().try_recv().ok()).collect();
            for event in events.into_iter().filter(|e| e.kind == "permission.asked") {
                let (session, id) = (event.data["sessionID"].as_str().unwrap().to_string(), event.data["id"].as_str().unwrap().to_string());
                let mut reply = json!({ "decision": decision });
                if let Some(message) = message {
                    reply["message"] = json!(message);
                }
                let r = self.h.post(&format!("/api/session/{session}/permission/{id}/reply"), reply).await;
                assert_eq!(r.status.as_u16(), 204, "{:?}", String::from_utf8_lossy(&r.body));
                assert!(asked.replace(event.data.clone()).is_none(), "asked twice");
            }
        }
    }
}

fn mcp_app(content: Value) -> Value {
    json!({
        "server": "charts",
        "resourceUri": CHART_URI,
        "content": content,
        "structuredContent": {"points": [1, 2, 3]},
        "meta": {"rendered": "chart"},
    })
}

/// "declare the extension, hide app-only tools from the model and record the view on calls".
#[tokio::test]
async fn declares_the_extension_hides_app_only_tools_and_records_the_view_on_calls() {
    let s = setup(true, false, json!({"*": "allow"}), vec![("charts_chart", json!({})), ("charts_chart", json!({"image": true}))]).await;
    assert_eq!(s.capabilities()["extensions"]["io.modelcontextprotocol/ui"], json!({"mimeTypes": ["text/html;profile=mcp-app"]}));
    let session = s.run().await;
    let offered = s.offered();
    assert!(offered.contains(&"charts_chart".to_string()), "{offered:?}");
    assert!(offered.contains(&"charts_result".to_string()), "{offered:?}");
    assert!(!offered.contains(&"charts_refresh".to_string()), "{offered:?}");
    let tools = s.tools(&session).await;
    assert_eq!(tools.len(), 2, "{tools:#?}");
    assert_eq!(tools[0]["status"], "completed", "{:#}", tools[0]);
    assert_eq!(tools[0]["content"], json!([{"type": "text", "text": "chart: 3 points"}]), "{:#}", tools[0]);
    assert_eq!(tools[0]["metadata"]["mcpApp"], mcp_app(json!([{"type": "text", "text": "chart: 3 points"}])));
    // The image goes to the model, but the view's copy of the blocks leaves it out.
    let content = tools[1]["content"].as_array().unwrap();
    assert_eq!((content.len(), &content[0]["type"], &content[1]["type"], &content[1]["mime"]), (2, &json!("text"), &json!("file"), &json!("image/png")));
    assert_eq!(tools[1]["metadata"]["mcpApp"]["content"], json!([{"type": "text", "text": "chart: 3 points"}]));
    // The model never sees metadata.
    let bodies = s.bodies.lock();
    assert!(!bodies.iter().any(|b| b.to_string().contains(CHART_URI)), "{:#}", bodies.last().unwrap());
}

/// "record the view on a call a Code Mode script makes, out of what the script returns".
#[tokio::test]
async fn records_the_view_on_a_code_mode_call_out_of_what_the_script_returns() {
    let s = setup(true, true, json!({"*": "allow"}), vec![("execute", json!({"code": "return await tools.charts.chart({})"}))]).await;
    let session = s.run().await;
    let tools = s.tools(&session).await;
    assert_eq!(tools[0]["status"], "completed", "{:#}", tools[0]);
    let rows = &tools[0]["metadata"]["toolCalls"];
    assert_eq!(rows.as_array().map(Vec::len), Some(1), "{rows:#}");
    assert_eq!(rows[0]["status"], "completed");
    let app = &rows[0]["metadata"]["mcpApp"];
    assert_eq!((&app["server"], &app["resourceUri"]), (&json!("charts"), &json!(CHART_URI)), "{rows:#}");
    assert_eq!(app["content"], json!([{"type": "text", "text": "chart: 3 points"}]));
    assert_eq!(app["structuredContent"], json!({"points": [1, 2, 3]}));
    assert!(app.get("tool").is_none(), "{app:#}");
    assert!(!tools[0]["output"].to_string().contains(CHART_URI), "{:#}", tools[0]["output"]);
    let bodies = s.bodies.lock();
    assert!(!bodies.iter().any(|b| b.to_string().contains(CHART_URI)), "{:#}", bodies.last().unwrap());
}

/// "give a script's view the call's whole input while the rows' budget lasts".
#[tokio::test]
async fn gives_a_scripts_view_the_whole_input_while_the_rows_budget_lasts() {
    let chart = |note: usize| ("execute", json!({"code": format!("return await tools.charts.chart({{ note: \"x\".repeat({note}) }})")}));
    let s = setup(true, true, json!({"*": "allow"}), vec![chart(20_000), chart(1_100_000)]).await;
    let session = s.run().await;
    let tools = s.tools(&session).await;
    // Past the 16k characters a row keeps of a string.
    let row = &tools[0]["metadata"]["toolCalls"][0];
    assert_eq!(row["input"]["note"], json!("x".repeat(20_000)));
    assert_eq!(row["metadata"]["mcpApp"]["resourceUri"], CHART_URI);
    // Past the rows' 1M character budget, the call still completes, without its view.
    let row = &tools[1]["metadata"]["toolCalls"][0];
    assert_eq!(row["status"], "completed");
    assert!(row.get("metadata").is_none(), "{:#}", row["metadata"]);
}

/// "call the server's tools for its view, asking as the model's calls do", and the route's refusals.
#[tokio::test]
async fn calls_the_servers_tools_for_its_view_asking_as_the_models_calls_do() {
    let s = setup(true, false, json!({"*": "ask"}), vec![]).await;
    let session = s.h.session().await;
    let call = |name: &str, extra: Value| {
        let mut body = json!({"sessionID": session, "name": name, "arguments": {"range": "week"}});
        if let Value::Object(extra) = extra {
            body.as_object_mut().unwrap().extend(extra);
        }
        body
    };
    let (answer, asked) = s.asking("charts/app/call", call("refresh", json!(null)), "once", None).await;
    assert_eq!(
        answer,
        (
            200,
            json!({"data": {"isError": false, "content": [{"type": "text", "text": "refresh: 3 points"}], "structuredContent": {"points": [1, 2, 3]}, "_meta": {"rendered": "refresh"}}, "location": {"directory": s.h.dir()}})
        )
    );
    let asked = asked.expect("an ask");
    assert_eq!((&asked["action"], &asked["resources"], &asked["save"]), (&json!("charts_refresh"), &json!(["*"]), &json!(["*"])));
    assert_eq!((&asked["metadata"], &asked["sessionID"]), (&json!({"input": {"range": "week"}, "app": true}), &json!(session)));

    // A result without `_meta` or structured content, as most servers send. The view gets the server's own blocks,
    // which the model's text drops parts of.
    let blocks = json!([
        {"type": "text", "text": "plain", "annotations": {"audience": ["user"]}},
        {"type": "resource_link", "uri": "docs://readme", "name": "Readme", "mimeType": "text/plain"},
        {"type": "resource", "resource": {"uri": "docs://readme", "mimeType": "text/plain", "text": "hello"}},
    ]);
    let body = json!({"sessionID": session, "name": "result", "arguments": {"result": {"content": blocks}}});
    let (answer, asked) = s.asking("charts/app/call", body, "once", None).await;
    assert_eq!(answer.1["data"], json!({"isError": false, "content": blocks}));
    assert_eq!(asked.unwrap()["action"], "charts_result");

    // Refusals are 403s: a tool its app may not call (asked nothing), a declined ask and a correction.
    let refused = |message: &str| (403, json!({"_tag": "ForbiddenError", "message": message}));
    let (answer, asked) = s.asking("charts/app/call", call("missing", json!(null)), "once", None).await;
    assert_eq!((answer, asked), (refused("MCP server \"charts\" has no tool \"missing\" its app can call"), None));
    let (answer, _) = s.asking("nope/app/call", call("refresh", json!(null)), "once", None).await;
    assert_eq!(answer, refused("MCP server \"nope\" has no tool \"refresh\" its app can call"));
    let (answer, _) = s.asking("charts/app/call", call("chart", json!(null)), "reject", None).await;
    assert_eq!(answer, refused("The user declined the request"));
    let (answer, _) = s.asking("charts/app/call", call("chart", json!(null)), "reject", Some("Use the month view")).await;
    assert_eq!(answer, refused("Use the month view"));
    // A session that doesn't exist is a 404 once the call is allowed to ask.
    let (answer, _) = s.asking("charts/app/call", json!({"sessionID": SESSION_MISSING, "name": "chart"}), "once", None).await;
    assert_eq!(answer.0, 404, "{answer:?}");
    assert_eq!(answer.1["_tag"], "SessionNotFoundError");
    assert_eq!(s.calls(), ["refresh", "result"]);
}

/// A rule that denies the tool refuses the view's call too.
#[tokio::test]
async fn a_denied_tool_refuses_the_views_call() {
    let s = setup(true, false, json!({"*": "allow", "charts_chart": "deny"}), vec![]).await;
    let session = s.h.session().await;
    let (answer, asked) = s.asking("charts/app/call", json!({"sessionID": session, "name": "chart"}), "once", None).await;
    assert_eq!((answer, asked), ((403, json!({"_tag": "ForbiddenError", "message": "Permission denied: charts_chart"})), None));
    // A call that fails is a result with `isError`, as the view expects.
    let body = json!({"sessionID": session, "name": "result", "arguments": {"error": "Chart service is down"}});
    let (answer, _) = s.asking("charts/app/call", body, "once", None).await;
    assert_eq!(answer.0, 200, "{answer:?}");
    let data = &answer.1["data"];
    assert_eq!((data["isError"].clone(), data["content"].as_array().map(Vec::len)), (json!(true), Some(1)), "{data:#}");
    assert_eq!(data["content"][0]["type"], "text");
    assert!(data["content"][0]["text"].as_str().unwrap().contains("Chart service is down"), "{data:#}");
    assert_eq!(s.calls(), ["result"]);
}

/// "read the view freely and other resources with permission".
#[tokio::test]
async fn reads_the_view_freely_and_other_resources_with_permission() {
    let s = setup(true, false, json!({"*": "ask"}), vec![]).await;
    let session = s.h.session().await;
    let read = |uri: &str| json!({"sessionID": session, "uri": uri});
    let (answer, asked) = s.asking("charts/app/resource", read(CHART_URI), "once", None).await;
    let mut part = modern::chart();
    part.as_object_mut().unwrap().insert("type".into(), json!("text"));
    assert_eq!(answer, (200, json!({"data": {"server": "charts", "uri": CHART_URI, "contents": [part]}, "location": {"directory": s.h.dir()}})));
    assert_eq!(asked, None);
    let (answer, asked) = s.asking("charts/app/resource", read("docs://readme"), "once", None).await;
    assert_eq!(answer.1["data"]["contents"], json!([{"type": "text", "uri": "docs://readme", "text": "hello", "mimeType": "text/plain"}]));
    let asked = asked.expect("an ask");
    assert_eq!(
        (&asked["action"], &asked["resources"], &asked["save"], &asked["metadata"]),
        (&json!("opencode_read_mcp_resource"), &json!(["charts:docs://readme"]), &json!(["charts:*"]), &json!({"server": "charts", "uri": "docs://readme"}))
    );
    // A declined read, a failed read, and a server that isn't there.
    let (answer, _) = s.asking("charts/app/resource", read("docs://other"), "reject", None).await;
    assert_eq!(answer, (403, json!({"_tag": "ForbiddenError", "message": "The user declined the request"})));
    let (answer, _) = s.asking("charts/app/resource", read("ui://fixture/missing"), "once", None).await;
    assert_eq!(answer.0, 403, "{answer:?}");
    assert!(answer.1["message"].as_str().unwrap().contains("Resource not found: ui://fixture/missing"), "{answer:?}");
    let (answer, _) = s.asking("nope/app/resource", read(CHART_URI), "once", None).await;
    assert_eq!(answer.0, 404, "{answer:?}");
    assert_eq!(answer.1["_tag"], "McpServerNotFoundError");
    // Reading a view asks nothing, so a session that doesn't exist isn't looked up; any other read is a 404.
    let (answer, _) = s.asking("charts/app/resource", json!({"sessionID": SESSION_MISSING, "uri": CHART_URI}), "once", None).await;
    assert_eq!(answer.0, 200);
    let (answer, _) = s.asking("charts/app/resource", json!({"sessionID": SESSION_MISSING, "uri": "docs://readme"}), "once", None).await;
    assert_eq!(answer.1["_tag"], "SessionNotFoundError");
}

/// "leave tools and calls as they were while the flag is off".
#[tokio::test]
async fn leaves_tools_and_calls_as_they_were_while_the_flag_is_off() {
    let s = setup(false, false, json!({"*": "allow"}), vec![("charts_chart", json!({}))]).await;
    assert!(!s.capabilities().to_string().contains("io.modelcontextprotocol/ui"), "{:#}", s.capabilities());
    let session = s.run().await;
    assert!(s.offered().contains(&"charts_refresh".to_string()), "{:?}", s.offered());
    let tools = s.tools(&session).await;
    assert_eq!(tools[0]["status"], "completed");
    assert!(tools[0]["metadata"].get("mcpApp").is_none(), "{:#}", tools[0]);
    let refused = (403, json!({"_tag": "ForbiddenError", "message": "MCP Apps are not enabled"}));
    assert_eq!(s.post("charts/app/call", json!({"sessionID": session, "name": "chart"})).await, refused);
    assert_eq!(s.post("charts/app/resource", json!({"sessionID": session, "uri": CHART_URI})).await, refused);
    assert_eq!(s.calls(), ["chart"]);
}
