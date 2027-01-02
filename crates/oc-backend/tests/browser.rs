//! The built-in browser plugin (`opencode.browser`, 2.2) end to end over the HTTP routes: a stand-in
//! desktop attaches with the `experimental.browser` RPC, follows the control events and answers the
//! commands the `browser.*` Code Mode tools send.

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use common::*;
use oc_tools::host::{PermissionError, PermissionRequest, ToolHost};
use oc_tools::tool::ToolConfig;
use oc_tools::{Registry, ToolContext};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CONTROL: &str = "rpc.experimental.browser.control";
const TAB: &str = "tab_00000000-0000-4000-8000-000000000001";

/// Calls an `experimental.browser` method at the harness's location.
async fn rpc(router: &axum::Router, dir: &str, method: &str, input: Value) -> (u16, Value) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/rpc/experimental.browser/{method}?directory={}", enc(dir)))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(serde_json::to_vec(&json!({ "input": input })).unwrap()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// Waits for a control event of `connection` with `kind`.
async fn control(rx: &mut tokio::sync::broadcast::Receiver<oc_core::bus::Event>, connection: &str, kind: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = rx.recv().await.unwrap();
            if event.kind == CONTROL && event.data["connectionID"] == connection && event.data["type"] == kind {
                return event.data.clone();
            }
        }
    })
    .await
    .expect("control event")
}

/// Starts `attach` for `connection` and waits for its `attached` event; aborting the task detaches.
async fn attach(h: &Harness, session: &str, connection: &str) -> tokio::task::JoinHandle<(u16, Value)> {
    let mut rx = h.app.bus.subscribe();
    let (router, dir) = (h.router.clone(), h.dir());
    let input = json!({ "sessionID": session, "connectionID": connection, "version": 4 });
    let task = tokio::spawn(async move { rpc(&router, &dir, "attach", input).await });
    let attached = control(&mut rx, connection, "attached").await;
    assert_eq!(attached, json!({ "type": "attached", "connectionID": connection, "version": 4 }));
    task
}

async fn permissions(h: &Harness, session: &str) -> Value {
    h.get(&format!("/api/session/{session}")).await.json()["data"]["permissions"].clone()
}

fn allows() -> Value {
    json!([
        { "action": "browser", "resource": "*", "effect": "allow" },
        { "action": "skill", "resource": "browser", "effect": "allow" },
    ])
}

#[tokio::test]
async fn attachments_grant_the_browser_and_end_on_replacement_detach_and_deletion() {
    let h = harness();
    let session = h.session().await;
    let agents = h.get(&format!("/api/agent?directory={}", enc(&h.dir()))).await.json();
    let build = agents["data"].as_array().unwrap().iter().find(|a| a["id"] == "build").unwrap().clone();
    let rules = build["permissions"].as_array().unwrap();
    assert_eq!(
        rules[rules.len() - 2..],
        [
            json!({ "action": "browser", "resource": "*", "effect": "deny" }),
            json!({ "action": "skill", "resource": "browser", "effect": "deny" })
        ]
    );
    assert_eq!(permissions(&h, &session).await, Value::Null);

    let first = attach(&h, &session, "c1").await;
    assert_eq!(permissions(&h, &session).await, allows());
    let state = json!({ "tabs": [], "focusedTabID": null });
    let ok = rpc(&h.router, &h.dir(), "state", json!({ "sessionID": session, "connectionID": "c1", "state": state })).await;
    assert_eq!(ok, (200, json!({})));
    let missing = rpc(&h.router, &h.dir(), "command", json!({ "sessionID": session, "connectionID": "c1", "requestID": "r" })).await;
    assert_eq!(
        missing,
        (400, json!({ "_tag": "RpcError", "type": "unavailable", "message": "Browser request is no longer available.", "data": {} }))
    );
    let invalid = rpc(&h.router, &h.dir(), "attach", json!({ "sessionID": session, "connectionID": "x", "version": 3 })).await;
    assert_eq!(invalid, (400, json!({ "_tag": "RpcError", "type": "rpc.invalid_input", "message": "Expected 4\n  at [\"version\"]" })));
    let unknown = rpc(&h.router, &h.dir(), "attach", json!({ "sessionID": "ses_missing", "connectionID": "x", "version": 4 })).await;
    assert_eq!(unknown.1["message"], "Session not found.");

    // A second desktop replaces the first, which must not reclaim the session.
    let second = attach(&h, &session, "c2").await;
    assert_eq!(first.await.unwrap(), (200, json!({ "output": "replaced" })));
    assert_eq!(permissions(&h, &session).await, allows());
    let stale = rpc(&h.router, &h.dir(), "state", json!({ "sessionID": session, "connectionID": "c1", "state": state })).await;
    assert_eq!(stale.1["message"], "Browser is unavailable.");

    // The desktop going away removes the allows.
    second.abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while permissions(&h, &session).await != json!([]) {
        assert!(tokio::time::Instant::now() < deadline, "allows were not removed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!h.app.plugins.browsers.attached(&h.dir(), &session));

    // Deleting the session ends its attachment.
    let third = attach(&h, &session, "c3").await;
    assert_eq!(h.req("DELETE", &format!("/api/session/{session}"), None).await.status, 204);
    let ended = tokio::time::timeout(Duration::from_secs(5), third).await.expect("attach ended").unwrap();
    assert_eq!(ended, (200, json!({ "output": "closed" })));
}

type Deny = Box<dyn Fn(&PermissionRequest) -> Option<String> + Send + Sync>;

/// Records every permission assert and decides it with `deny`.
#[derive(Default)]
struct Host {
    asks: parking_lot::Mutex<Vec<(String, Vec<String>)>>,
    deny: Option<Deny>,
}

#[async_trait]
impl ToolHost for Host {
    async fn ask_permission(&self, request: PermissionRequest) -> Result<(), PermissionError> {
        self.asks.lock().push((request.action.clone(), request.resources.clone()));
        match self.deny.as_ref().and_then(|deny| deny(&request)) {
            Some(message) => Err(PermissionError::Blocked { message }),
            None => Ok(()),
        }
    }
}

fn context_with(h: &Harness, session: &str, host: Arc<Host>) -> ToolContext {
    ToolContext {
        codemode: false,
        parent_call_id: None,
        calls: None,
        session_id: session.into(),
        message_id: "msg_test".into(),
        call_id: "call_execute".into(),
        agent: "build".into(),
        directory: h.cwd.clone(),
        worktree: h.cwd.clone(),
        project_id: "prj".into(),
        workspace_id: None,
        global: Arc::new(global(h.root.path())),
        cancel: tokio_util::sync::CancellationToken::new(),
        stop: Default::default(),
        progress: Arc::new(|_| {}),
        config: Arc::new(ToolConfig::default()),
        host,
    }
}

fn tab(url: &str) -> Value {
    json!({ "id": TAB, "url": url, "title": "Example", "loading": false, "canGoBack": false, "canGoForward": false, "generation": 2 })
}

/// A desktop that answers every command of `connection` until the test ends, recording the commands.
fn desktop(h: &Harness, session: &str, connection: &str) -> Arc<parking_lot::Mutex<Vec<Value>>> {
    let commands = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let recorded = commands.clone();
    let mut rx = h.app.bus.subscribe();
    let (router, dir, session, connection) = (h.router.clone(), h.dir(), session.to_string(), connection.to_string());
    tokio::spawn(async move {
        while let Ok(event) = rx.recv().await {
            if event.kind != CONTROL || event.data["connectionID"] != connection.as_str() || event.data["type"] != "command" {
                continue;
            }
            let request = event.data["requestID"].as_str().unwrap().to_string();
            let attachment = json!({ "sessionID": session, "connectionID": connection, "requestID": request });
            let (_, command) = rpc(&router, &dir, "command", attachment.clone()).await;
            let command = command["output"].clone();
            recorded.lock().push(command.clone());
            let action = &command["action"];
            let success = |value: Value, files: Value| json!({ "type": "success", "result": { "value": value, "files": files } });
            let outcome = match action["type"].as_str().unwrap() {
                "tabs.open" => {
                    let state = json!({ "tabs": [tab(action["url"].as_str().unwrap_or("about:blank"))], "focusedTabID": TAB });
                    let input = json!({ "sessionID": session, "connectionID": connection, "state": state });
                    assert_eq!(rpc(&router, &dir, "state", input).await.0, 200);
                    success(tab(action["url"].as_str().unwrap_or("about:blank")), json!([]))
                }
                "snapshot" => {
                    success(json!({ "extra": true, "content": "- button [ref=e1]", "truncated": false, "tab": tab("x") }), json!([]))
                }
                "screenshot" => success(
                    json!({ "tab": tab("x") }),
                    json!([{ "id": "file_00000000-0000-4000-9000-000000000001", "name": "../shot.png", "mime": "image/png", "data": "iVBORw0KGgo=" }]),
                ),
                "files.upload" => success(tab("x"), json!([])),
                // A desktop with the path forms: an HTML file opens in a tab, any other in the file panel.
                "preview" | "navigate.path" => {
                    let path = action["path"].as_str().unwrap();
                    if path.ends_with(".html") {
                        success(json!({ "path": path, "tabID": TAB, "url": "oc-preview://grant/page.html", "tab": tab("oc-preview://grant/page.html") }), json!([]))
                    } else {
                        success(json!({ "path": path }), json!([]))
                    }
                }
                "evaluate" => {
                    // An element probe: hidden on the first poll, then visible.
                    let polls = recorded.lock().iter().filter(|c| c["action"]["type"] == "evaluate").count();
                    success(json!({ "tab": tab("x"), "value": { "count": 1, "visible": if polls > 1 { 1 } else { 0 } } }), json!([]))
                }
                "console" => json!({ "type": "failure", "code": "unsupported", "message": "No console here." }),
                "network.list" => success(json!({ "tab": tab("x") }), json!([])),
                "wait" if action["condition"] == "delay" => success(tab("x"), json!([])),
                "wait" if action["condition"] == "text" => {
                    json!({ "type": "failure", "code": "condition_unmet", "message": "Text did not appear." })
                }
                // Never answered: the request times out.
                "wait" => continue,
                other => panic!("unexpected {other}"),
            };
            let input = json!({ "sessionID": session, "connectionID": connection, "requestID": request, "outcome": outcome });
            assert_eq!(rpc(&router, &dir, "result", input).await, (200, json!({})));
        }
    });
    commands
}

async fn run(h: &Harness, session: &str, code: &str) -> Value {
    run_with(h, session, code, Arc::new(Host::default())).await
}

async fn run_with(h: &Harness, session: &str, code: &str, host: Arc<Host>) -> Value {
    let mut registry = Registry::new();
    oc_core::browser::tools::register(&mut registry, &h.app.plugins.browsers, &h.dir());
    let snapshot = registry.snapshot(&[]);
    let result = oc_core::codemode::execute(&snapshot, json!({ "code": code }), context_with(h, session, host)).await.unwrap();
    let output = result.output.unwrap();
    serde_json::from_str(output["output"].as_str().unwrap()).unwrap_or(output["output"].clone())
}

#[tokio::test]
async fn codemode_tools_round_trip_through_the_desktop() {
    let h = harness();
    std::fs::write(h.cwd.join("upload.txt"), "hello").unwrap();
    let session = h.session().await;
    let commands = desktop(&h, &session, "c1");
    let _attached = attach(&h, &session, "c1").await;
    let out = run(
        &h,
        &session,
        "const errors = []\n\
         const run = async (f) => { try { return await f() } catch (e) { errors.push(String(e.message)) } }\n\
         const opened = await tools.browser.tabs.open({ url: 'localhost:3000' })\n\
         const snap = await tools.browser.snapshot({ tabID: opened.id })\n\
         const shot = await tools.browser.screenshot({ tabID: opened.id })\n\
         await tools.browser.files.upload({ tabID: opened.id, ref: 'e1', paths: ['upload.txt'] })\n\
         await run(() => tools.browser.console({ tabID: opened.id }))\n\
         await run(() => tools.browser.network.list({ tabID: opened.id }))\n\
         await run(() => tools.browser.snapshot({ tabID: 'tab_00000000-0000-4000-8000-000000000009' }))\n\
         await run(() => tools.browser.navigate({ tabID: opened.id, url: '/etc/hosts' }))\n\
         return { opened, snap, shot, errors }",
    )
    .await;
    assert_eq!(out["opened"], tab("http://localhost:3000/"));
    // Undeclared keys are dropped and the declared ones keep the schema's order.
    assert_eq!(
        serde_json::to_string(&out["snap"]).unwrap(),
        format!(r#"{{"tab":{},"content":"- button [ref=e1]","truncated":false}}"#, tab("x"))
    );
    let file = &out["shot"]["files"][0];
    assert_eq!((file["name"].as_str(), file["mime"].as_str(), file["bytes"].as_u64()), (Some("../shot.png"), Some("image/png"), Some(8)));
    let path = std::path::PathBuf::from(file["path"].as_str().unwrap());
    assert_eq!(path.file_name().unwrap(), ".._shot.png");
    // The session's own export tree under the server's cache.
    let exports = oc_core::browser::files::export_root(&global(h.root.path()).cache, &session);
    assert_eq!(path.parent().unwrap().parent().unwrap().parent().unwrap(), exports);
    assert_eq!(std::fs::read(&path).unwrap(), base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgo=").unwrap());
    assert_eq!(
        out["errors"],
        json!([
            "[browser.unsupported] No console here.",
            // An invalid result reads as its schema decode error, the failure's cause (#60109).
            "Missing key\n  at [\"requests\"]",
            format!("[browser.tab_unavailable] No open tab in this session has the ID tab_00000000-0000-4000-8000-000000000009; it was closed or came from another session. Open tabs: {TAB} (http://localhost:3000/). Use one of these IDs. Never use a request ID, file ID, or element ref as a tabID."),
            "\"/etc/hosts\" is a local file, not a web address. Pass it as path: browser.navigate({ tabID, path }).",
        ])
    );
    let commands = commands.lock().clone();
    assert_eq!(commands[0], json!({ "action": { "type": "tabs.open", "url": "http://localhost:3000/" }, "files": [] }));
    assert_eq!(commands[1], json!({ "action": { "type": "snapshot", "tabID": TAB }, "generation": 2, "files": [] }));
    let upload = &commands[3];
    assert_eq!(upload["action"], json!({ "type": "files.upload", "tabID": TAB, "ref": "e1", "paths": ["upload.txt"] }));
    assert_eq!(upload["files"][0]["data"], "aGVsbG8=");
    assert_eq!(upload["files"][0]["mime"], "text/plain");

    // A deleted session's exports go with it.
    assert_eq!(h.req("DELETE", &format!("/api/session/{session}"), None).await.status, 204);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while exports.exists() {
        assert!(tokio::time::Instant::now() < deadline, "exports were not removed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn the_grant_keeps_one_set_of_allows_and_a_booting_location_has_no_browser_rpc_yet() {
    let h = harness();
    let session = h.session().await;
    // The session already allows the browser: attaching writes nothing, and detaching removes every allow.
    let patched = h.req("PATCH", &format!("/api/session/{session}"), Some(json!({ "permissions": allows() }))).await;
    assert_eq!(patched.status, 204);
    let mut rx = h.app.bus.subscribe();
    let attached = attach(&h, &session, "c1").await;
    assert_eq!(permissions(&h, &session).await, allows());
    attached.abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while permissions(&h, &session).await != json!([]) {
        assert!(tokio::time::Instant::now() < deadline, "allows were not removed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut writes = 0;
    while let Ok(event) = rx.try_recv() {
        writes += usize::from(event.kind == "session.permissions");
    }
    assert_eq!(writes, 1, "only the revoke writes");

    // An evicted location boots again on the next call, before the plugin registered its RPC.
    let evicted = h.req("DELETE", &format!("/api/debug/location?directory={}", enc(&h.dir())), None).await;
    assert_eq!(evicted.status, 204);
    let input = json!({ "sessionID": session, "connectionID": "c2", "version": 4 });
    assert_eq!(
        rpc(&h.router, &h.dir(), "attach", input).await,
        (400, json!({ "_tag": "RpcError", "type": "rpc.unavailable", "message": "RPC is unavailable: experimental.browser" }))
    );
    let again = attach(&h, &session, "c3").await;
    assert_eq!(permissions(&h, &session).await, allows());
    again.abort();
}

#[tokio::test]
async fn requests_time_out_with_a_cancel_and_fail_when_the_desktop_leaves() {
    let h = harness();
    h.app.plugins.browsers.set_timeout(Duration::from_millis(300));
    let session = h.session().await;
    let _commands = desktop(&h, &session, "c1");
    let attached = attach(&h, &session, "c1").await;
    let mut rx = h.app.bus.subscribe();
    let out = run(
        &h,
        &session,
        "const tab = await tools.browser.tabs.open({})\n\
         try { await tools.browser.wait({ tabID: tab.id, condition: 'load' }) } catch (e) { return e.message }",
    )
    .await;
    assert_eq!(
        out,
        "[browser.timeout] browser.wait did not finish within 60 seconds; its outcome is unknown. Check the desktop connection, call browser.tabs.list({}), and inspect the tab or browser.files.list({tabID}) for completed work. Do not blindly repeat a mutating action or start another recording."
    );
    control(&mut rx, "c1", "command").await;
    let waiting = control(&mut rx, "c1", "command").await;
    let cancel = control(&mut rx, "c1", "cancel").await;
    assert_eq!(cancel["requestID"], waiting["requestID"]);

    // A desktop that leaves mid-request: the call fails as disconnected.
    h.app.plugins.browsers.set_timeout(Duration::from_secs(30));
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        attached.abort();
    });
    let code =
        format!("try {{ return await tools.browser.wait({{ tabID: '{TAB}', condition: 'load' }}) }} catch (e) {{ return e.message }}");
    assert_eq!(
        run(&h, &session, &code).await,
        "[browser.disconnected] The desktop app disconnected while this action ran; the action may already have run. Once browser.tabs.list({}) succeeds again, inspect the tab with browser.snapshot({tabID}) before you repeat a click, submission, upload, or evaluation."
    );
    // Without a desktop, tabs.list answers with no tabs and says why; other calls fail as not attached, unasserted.
    let unattached = "No browser is attached to this session. It attaches when the session is open in the OpenCode desktop app. No action ran. Continue without the browser; retry only after it attaches.";
    let code = "try { return await tools.browser.tabs.list({}) } catch (e) { return e.message }";
    assert_eq!(run(&h, &session, code).await, json!({ "tabs": [], "focusedTabID": null, "connected": false, "message": unattached }));
    let host = Arc::new(Host::default());
    let code = format!("try {{ return await tools.browser.snapshot({{ tabID: '{TAB}' }}) }} catch (e) {{ return e.message }}");
    assert_eq!(run_with(&h, &session, &code, host.clone()).await, format!("[browser.not_attached] {unattached}"));
    assert!(host.asks.lock().is_empty());
}

/// Runs one browser tool directly, as the model would, and returns its error.
async fn fail(h: &Harness, session: &str, name: &str, input: Value, host: Arc<Host>) -> oc_tools::ToolError {
    let mut registry = Registry::new();
    oc_core::browser::tools::register(&mut registry, &h.app.plugins.browsers, &h.dir());
    let tool = registry.get(name).unwrap();
    match tool.execute(input, context_with(h, session, host)).await {
        Ok(result) => panic!("{name} succeeded: {:?}", result.output),
        Err(error) => error,
    }
}

/// connection.test.ts "the file route": the path forms of tabs.open and navigate and uploads, each checked against
/// its own operation and `preview`, and a path that is not a file inside the workspace refused before the desktop
/// hears of it.
#[tokio::test]
async fn the_file_route_checks_its_operation_preview_and_the_workspace_before_anything_is_sent() {
    let h = harness();
    let outside = h.cwd.parent().unwrap().join("outside");
    std::fs::create_dir_all(h.cwd.join("site")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(h.cwd.join("page.html"), "<p>page</p>").unwrap();
    std::fs::write(h.cwd.join("chart.svg"), "<svg/>").unwrap();
    std::fs::write(h.cwd.join("blocked.txt"), "blocked").unwrap();
    std::fs::write(outside.join("secret.html"), "<p>secret</p>").unwrap();
    std::fs::write(h.cwd.parent().unwrap().join("beside.html"), "<p>beside</p>").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, h.cwd.join("escape")).unwrap();
    let session = h.session().await;
    let commands = desktop(&h, &session, "c1");
    let _attached = attach(&h, &session, "c1").await;
    let state = json!({ "tabs": [tab("https://example.com/")], "focusedTabID": TAB });
    let published = rpc(&h.router, &h.dir(), "state", json!({ "sessionID": session, "connectionID": "c1", "state": state })).await;
    assert_eq!(published.0, 200);
    let host = Arc::new(Host::default());
    let out = run_with(
        &h,
        &session,
        &format!(
            "const shown = await tools.browser.tabs.open({{ path: 'chart.svg' }})\n\
             const page = await tools.browser.tabs.open({{ path: './page.html#L2' }})\n\
             let moved\n\
             try {{ await tools.browser.navigate({{ tabID: '{TAB}', path: 'chart.svg' }}) }} catch (e) {{ moved = e.message }}\n\
             return {{ shown, page, moved }}"
        ),
        host.clone(),
    )
    .await;
    assert_eq!(out["shown"], json!({ "path": "chart.svg", "shown": "file" }));
    let mut page = tab("oc-preview://grant/page.html");
    page["path"] = json!("page.html");
    assert_eq!(out["page"], page);
    assert_eq!(
        out["moved"],
        "browser.navigate moves a tab to an HTML file, and chart.svg is not one. Call browser.tabs.open({ path }) to show it in the file panel."
    );
    let browser: Vec<Vec<String>> = host.asks.lock().iter().filter(|(a, _)| a == "browser").map(|(_, r)| r.clone()).collect();
    assert_eq!(browser, [["tabs.open", "preview"], ["tabs.open", "preview"], ["navigate", "preview"]]);
    let reads: Vec<Vec<String>> = host.asks.lock().iter().filter(|(a, _)| a == "read").map(|(_, r)| r.clone()).collect();
    assert_eq!(reads, [vec!["chart.svg".to_string()], vec!["page.html".into()], vec!["chart.svg".into()]]);
    // The desktop received the checked entry, never the line link.
    let sent: Vec<Value> = commands.lock().iter().map(|c| c["action"].clone()).collect();
    assert_eq!(sent, [json!({ "type": "preview", "path": "chart.svg" }), json!({ "type": "preview", "path": "page.html" })]);

    // What is not a file inside the workspace is refused with its code, and nothing is sent.
    let mut rows = vec![
        ("missing.html".to_string(), "file_not_found"),
        ("site".into(), "is_directory"),
        ("../beside.html".into(), "outside_workspace"),
        (h.cwd.parent().unwrap().join("beside.html").display().to_string(), "outside_workspace"),
        ("workspace://ses_other/page.html".into(), "outside_workspace"),
        ("site/\u{1}.html".into(), "invalid_path"),
    ];
    if cfg!(unix) {
        rows.push(("escape/secret.html".into(), "outside_workspace"));
    }
    for (path, code) in &rows {
        for (name, input) in [("browser_tabs_open", json!({ "path": path })), ("browser_navigate", json!({ "tabID": TAB, "path": path }))] {
            let error = fail(&h, &session, name, input, Arc::new(Host::default())).await;
            assert_eq!(error.metadata.as_ref().and_then(|m| m.get("code")), Some(&json!(code)), "{name} {path}: {}", error.message);
        }
    }
    assert_eq!(commands.lock().len(), 2);

    // An upload needs read permission for the file, and external_directory outside the workspace, before anything is sent.
    let deny: Deny = Box::new(|request: &PermissionRequest| {
        let blocked = (request.action == "read" && request.resources.iter().any(|r| r == "blocked.txt")) || request.action == "external_directory";
        blocked.then(|| format!("Permission denied: {}", request.action))
    });
    let host = Arc::new(Host { deny: Some(deny), ..Default::default() });
    for (path, message) in [
        ("blocked.txt".to_string(), "Permission denied: read"),
        (h.cwd.parent().unwrap().join("beside.html").display().to_string(), "Permission denied: external_directory"),
    ] {
        let input = json!({ "tabID": TAB, "ref": "e1", "paths": [path] });
        assert_eq!(fail(&h, &session, "browser_files_upload", input, host.clone()).await.message, message);
    }
    assert_eq!(commands.lock().len(), 2);
}

/// connection.test.ts: a deny of `preview` or of the operation in the session's rules refuses tabs.open({ path })
/// before anything is asserted or sent.
#[tokio::test]
async fn a_configured_deny_refuses_the_call_before_it_reveals_anything() {
    let h = harness();
    std::fs::write(h.cwd.join("page.html"), "<p>page</p>").unwrap();
    for (rule, message) in [
        ("preview", "[browser.denied] Showing a workspace file in the browser (permission browser.preview) is denied"),
        ("tabs.open", "[browser.denied] browser.tabs.open is denied"),
        ("*", "[browser.denied] Browser tools are denied for this agent by configuration"),
    ] {
        let session = h.session().await;
        let rules = json!([{ "action": "browser", "resource": rule, "effect": "deny" }]);
        assert_eq!(h.req("PATCH", &format!("/api/session/{session}"), Some(json!({ "permissions": rules }))).await.status, 204);
        let commands = desktop(&h, &session, "c1");
        let _attached = attach(&h, &session, "c1").await;
        let host = Arc::new(Host::default());
        let error = fail(&h, &session, "browser_tabs_open", json!({ "path": "page.html" }), host.clone()).await;
        assert!(error.message.starts_with(message), "{rule}: {}", error.message);
        assert!(host.asks.lock().is_empty());
        assert!(commands.lock().is_empty());
    }
    // A missing session is named.
    let error = fail(&h, "ses_missing", "browser_tabs_list", json!({}), Arc::new(Host::default())).await;
    assert_eq!(error.message, "Session not found: ses_missing");
}

/// The `permission.evaluate` hook: over an attachment's grant, the session's own rules still refuse a browser call.
#[tokio::test]
async fn the_evaluate_hook_applies_the_sessions_rules_over_the_grant() {
    use oc_core::permission::AssertInput;
    let h = harness();
    let session = h.session().await;
    let rules = json!([{ "action": "browser", "resource": "*", "effect": "ask" }, { "action": "browser", "resource": "evaluate", "effect": "deny" }]);
    assert_eq!(h.req("PATCH", &format!("/api/session/{session}"), Some(json!({ "permissions": rules }))).await.status, 204);
    let _attached = attach(&h, &session, "c1").await;
    let assert = |resource: &str| AssertInput {
        id: None,
        session_id: session.clone(),
        action: "browser".into(),
        resources: vec![resource.into()],
        save: None,
        metadata: None,
        source: None,
        agent: Some("build".into()),
        location: None,
    };
    let denied = h.app.permissions.assert(assert("evaluate")).await.unwrap_err();
    assert_eq!(
        denied.to_string(),
        "[browser.denied] browser.evaluate is denied for this agent by configuration; no action ran. Do not retry it."
    );
    // The grant decides, and an ask rule is not applied in an attached session.
    h.app.permissions.assert(assert("tabs.list")).await.unwrap();
}

/// connection.test.ts "grants": the owner record follows the grant, startup revokes only the grants this location's
/// servers left behind, and a subagent's session drops the grant it inherited.
#[tokio::test]
async fn grants_record_their_owner_and_stale_ones_are_revoked() {
    let h = harness();
    let session = h.session().await;
    let hex: String = "opencode.browser".encode_utf16().map(|u| format!("{u:04x}")).collect();
    let key = |session: &str| format!("plugin:{hex}:grant:{session}");
    let attached = attach(&h, &session, "c1").await;
    let owner = h.app.db.kv_get(&key(&session)).unwrap().unwrap();
    assert_eq!(owner["pid"], json!(std::process::id()));
    assert_eq!(owner["location"], json!({ "directory": h.dir() }));
    attached.abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while h.app.db.kv_get(&key(&session)).unwrap().is_some() {
        assert!(tokio::time::Instant::now() < deadline, "owner was not forgotten");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(permissions(&h, &session).await, json!([]));

    // No process has this ID: it is odd, so not a Windows process ID, and above Linux's and macOS's limits.
    let exited = 4_194_305u32;
    let host = owner["host"].as_str().unwrap().to_string();
    let bash = json!({ "action": "bash", "resource": "*", "effect": "deny" });
    let mut sessions = Vec::new();
    for (pid, host, directory) in [
        (exited, host.clone(), h.dir()),
        (std::process::id(), host.clone(), h.dir()),
        (exited, "other-host".to_string(), h.dir()),
        (exited, host.clone(), "/other".to_string()),
    ] {
        let id = h.session().await;
        let mut rules = vec![bash.clone()];
        rules.extend(allows().as_array().unwrap().clone());
        assert_eq!(h.req("PATCH", &format!("/api/session/{id}"), Some(json!({ "permissions": rules }))).await.status, 204);
        h.app.db.kv_set(&key(&id), &json!({ "host": host, "pid": pid, "location": { "directory": directory } })).unwrap();
        sessions.push(id);
    }
    h.app.plugins.browsers.reconcile_stale_grants(&oc_schema::types::LocationRef { directory: h.dir(), workspace_id: None });
    let mut counts = Vec::new();
    for id in &sessions {
        counts.push(permissions(&h, id).await.as_array().unwrap().len());
    }
    assert_eq!(counts, [1, 3, 3, 3]);
    assert_eq!(permissions(&h, &sessions[0]).await, json!([bash]));
    let kept: Vec<bool> = sessions.iter().map(|id| h.app.db.kv_get(&key(id)).unwrap().is_some()).collect();
    assert_eq!(kept, [false, true, true, true]);

    // A child copies its parent's grant but not the attachment: its prompt drops the grant, unless it has its own.
    let parent = h.session().await;
    let mut children = Vec::new();
    for _ in 0..2 {
        let created = h.post("/api/session", json!({ "parentID": parent })).await;
        children.push(created.json()["data"]["id"].as_str().unwrap().to_string());
    }
    let (inherited, viewed) = (children[0].clone(), children[1].clone());
    for id in [&inherited, &viewed] {
        assert_eq!(h.req("PATCH", &format!("/api/session/{id}"), Some(json!({ "permissions": allows() }))).await.status, 204);
    }
    let _viewed = attach(&h, &viewed, "c2").await;
    h.app.plugins.browsers.prompted(&inherited);
    h.app.plugins.browsers.prompted(&viewed);
    h.app.plugins.browsers.prompted(&parent);
    assert_eq!(permissions(&h, &inherited).await, json!([]));
    assert_eq!(permissions(&h, &viewed).await, allows());
}

#[tokio::test]
async fn waits_pause_report_unmet_conditions_and_poll_for_elements() {
    let h = harness();
    let session = h.session().await;
    let commands = desktop(&h, &session, "c1");
    let _attached = attach(&h, &session, "c1").await;
    let out = run(
        &h,
        &session,
        "const tab = await tools.browser.tabs.open({})\n\
         const paused = await tools.browser.wait({ tabID: tab.id, delayMs: 5 })\n\
         const unmet = await tools.browser.wait({ tabID: tab.id, text: 'Saved', timeout: 1500 })\n\
         const element = await tools.browser.wait({ tabID: tab.id, selector: '#save', timeout: 5000 })\n\
         let invalid\n\
         try { await tools.browser.wait({ tabID: tab.id, text: 'a', selector: 'b' }) } catch (e) { invalid = e.message }\n\
         let unknown\n\
         try { await tools.browser.wait({ tabID: tab.id, until: 'x' }) } catch (e) { unknown = e.message }\n\
         return { paused, unmet, element, invalid, unknown }",
    )
    .await;
    assert_eq!((out["paused"]["met"].clone(), out["paused"]["waited"].clone()), (json!(true), json!("delay")));
    assert_eq!((out["unmet"]["met"].clone(), out["unmet"]["waited"].clone()), (json!(false), json!("text")));
    assert_eq!(out["unmet"]["observed"], "Text \"Saved\" did not appear within 1500 ms.");
    assert_eq!((out["element"]["met"].clone(), out["element"]["waited"].clone()), (json!(true), json!("element")));
    assert_eq!(out["element"]["id"], TAB);
    assert!(out["invalid"].as_str().unwrap().starts_with("browser.wait takes one condition, but got text and selector."));
    assert!(out["unknown"].as_str().unwrap().contains("Not a parameter of browser.wait. Valid parameters: tabID, frameID, condition,"), "{}", out["unknown"]);
    let sent: Vec<Value> = commands.lock().iter().map(|c| c["action"].clone()).collect();
    assert_eq!(sent[1], json!({ "type": "wait", "tabID": TAB, "condition": "delay", "timeoutMs": 5 }));
    assert_eq!(sent[2], json!({ "type": "wait", "tabID": TAB, "condition": "text", "text": "Saved", "timeoutMs": 1500 }));
    assert_eq!(sent[3]["type"], "evaluate");
    assert!(sent[3]["script"].as_str().unwrap().contains("document.querySelectorAll(\"#save\")"));
    assert!(sent.len() >= 5, "the element wait polls until it is visible");
}

#[tokio::test]
async fn tunnels_relay_loopback_bytes_until_the_attachment_ends() {
    let h = harness();
    let session = h.session().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 1024];
                let n = socket.read(&mut buffer).await.unwrap_or(0);
                let _ = socket.write_all(&[b"echo:".as_slice(), &buffer[..n]].concat()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    let attached = attach(&h, &session, "c1").await;
    let base = json!({ "sessionID": session, "connectionID": "c1" });
    let with = |extra: Value| {
        let mut input = base.clone();
        input.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        input
    };
    let (status, opened) = rpc(&h.router, &h.dir(), "tunnel.open", with(json!({ "target": { "host": "127.0.0.1", "port": port } }))).await;
    assert_eq!(status, 200);
    let tunnel = opened["output"].as_str().unwrap().to_string();
    let data = base64::engine::general_purpose::STANDARD.encode(b"ping");
    assert_eq!(rpc(&h.router, &h.dir(), "tunnel.write", with(json!({ "tunnelID": tunnel, "data": data }))).await, (200, json!({})));
    let mut received = Vec::new();
    loop {
        let (status, read) = rpc(&h.router, &h.dir(), "tunnel.read", with(json!({ "tunnelID": tunnel }))).await;
        assert_eq!(status, 200);
        if read["output"]["eof"] == true {
            break;
        }
        received.extend(base64::engine::general_purpose::STANDARD.decode(read["output"]["data"].as_str().unwrap()).unwrap());
    }
    assert_eq!(received, b"echo:ping");
    let refused = {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let (_, body) = rpc(&h.router, &h.dir(), "tunnel.open", with(json!({ "target": { "host": "127.0.0.1", "port": port } }))).await;
        (body["message"].clone(), port)
    };
    assert_eq!(refused.0, format!("connect ECONNREFUSED 127.0.0.1:{}", refused.1));
    let (_, opened) = rpc(&h.router, &h.dir(), "tunnel.open", with(json!({ "target": { "host": "127.0.0.1", "port": port } }))).await;
    let open = opened["output"].as_str().unwrap().to_string();
    attached.abort();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (status, body) = rpc(&h.router, &h.dir(), "tunnel.read", with(json!({ "tunnelID": open }))).await;
    assert_eq!(status, 400);
    assert_eq!(body["message"], "Browser attachment is unavailable; its network connections were closed.");
}

/// 2.4.3 (`connection.test.ts` "changing the experiment only changes new attachments"): with `browser_stream_tunnel`
/// off, as in a release build, `tunnel.ticket` and `tunnel.grant` answer that the stream tunnel is disabled once the
/// attachment is live, the legacy tunnel still opens, and a closed attachment refuses them like the other tunnel calls.
/// The `attached` control carries no `capabilities` (`attach` checks that).
#[tokio::test]
async fn the_stream_tunnel_is_disabled_without_its_flag() {
    let h = harness();
    let session = h.session().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let off = json!({ "sessionID": session, "connectionID": "off" });
    let with = |extra: Value| {
        let mut input = off.clone();
        input.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        input
    };
    let target = json!({ "host": "127.0.0.1", "port": port });
    let unattached = "Browser attachment is unavailable; its network connections were closed.";
    let (status, body) = rpc(&h.router, &h.dir(), "tunnel.ticket", with(json!({ "protocol": 1 }))).await;
    assert_eq!((status, body["message"].clone()), (400, json!(unattached)));

    let attached = attach(&h, &session, "off").await;
    let disabled = |body: &Value| assert_eq!(body["message"], "Browser stream tunnel is disabled.", "{body}");
    let (status, body) = rpc(&h.router, &h.dir(), "tunnel.ticket", with(json!({ "protocol": 1 }))).await;
    assert_eq!(status, 400);
    disabled(&body);
    let (status, body) = rpc(&h.router, &h.dir(), "tunnel.grant", with(json!({ "target": target, "ports": [port] }))).await;
    assert_eq!(status, 400);
    disabled(&body);
    // The ticket's protocol is the literal 1.
    let (status, body) = rpc(&h.router, &h.dir(), "tunnel.ticket", with(json!({ "protocol": 2 }))).await;
    assert_eq!(status, 400);
    assert_ne!(body["message"], "Browser stream tunnel is disabled.");
    let (status, opened) = rpc(&h.router, &h.dir(), "tunnel.open", with(json!({ "target": target }))).await;
    assert_eq!(status, 200, "{opened}");
    let tunnel = opened["output"].as_str().unwrap().to_string();
    assert_eq!(rpc(&h.router, &h.dir(), "tunnel.close", with(json!({ "tunnelID": tunnel }))).await, (200, json!({})));

    attached.abort();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (status, body) = rpc(&h.router, &h.dir(), "tunnel.grant", with(json!({ "target": target }))).await;
    assert_eq!((status, body["message"].clone()), (400, json!(unattached)));
    drop(listener);
}
