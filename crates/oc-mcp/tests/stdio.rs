//! End-to-end tests against a fake stdio MCP server. The server is this test binary re-executed
//! with `OC_MCP_FAKE_STDIO=1` (see `fake_stdio_server_entry`); libtest's own non-JSON output
//! lines are reported as invalid stdio messages and otherwise ignored.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use oc_mcp::{
    CallToolContent, ClientInfo, ElicitationHandler, LocalConfig, ManagerOptions, McpEvent, McpManager, ServerConfig,
    Status, TimeoutConfig,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn write(out: &mut impl Write, value: Value) {
    let mut line = serde_json::to_string(&value).unwrap();
    line.push('\n');
    out.write_all(line.as_bytes()).unwrap();
    out.flush().unwrap();
}

fn run_fake_server() {
    eprintln!("fake server starting");
    // A server that takes a while to start.
    if let Some(delay) = std::env::var("FAKE_START_DELAY_MS").ok().and_then(|d| d.parse().ok()) {
        std::thread::sleep(Duration::from_millis(delay));
    }
    // `exit`: dies on the `server/discover` probe like servers built on SDKs that terminate on any pre-`initialize`
    // request; `ignore`: never answers it.
    let discover = std::env::var("FAKE_DISCOVER").unwrap_or_default();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    // libtest printed "test <name> ... " without a newline; terminate that line.
    stdout.write_all(b"\n").unwrap();
    stdout.flush().unwrap();
    let mut lines = stdin.lock().lines();
    let mut changed = false;
    let mut prompts_broken = false;
    let mut next_server_id = 1000;
    while let Some(Ok(line)) = lines.next() {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(method) = msg.get("method").and_then(Value::as_str) else { continue };
        let Some(id) = msg.get("id").cloned() else { continue };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        if method == "server/discover" && discover == "exit" {
            std::process::exit(0);
        }
        if method == "server/discover" && discover == "ignore" {
            continue;
        }
        let result: Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {"listChanged": true}, "prompts": {"listChanged": true}, "resources": {}},
                "serverInfo": {"name": "fake", "version": "1.0.0", "title": "  Fake Server  "},
                "instructions": "  Use the fake server.  \n",
                "echoClient": {"clientInfo": params["clientInfo"], "capabilities": params["capabilities"]}
            })),
            "tools/list" => {
                if changed {
                    Ok(json!({"tools": [{"name": "late tool", "inputSchema": {"type": "object"}}]}))
                } else if params.get("cursor").is_none() {
                    Ok(json!({"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}], "nextCursor": "p2"}))
                } else {
                    Ok(json!({"tools": [
                        {"name": "fail", "inputSchema": {"type": "object"}},
                        {"name": "image", "inputSchema": {"type": "object"}},
                        {"name": "structured", "inputSchema": {"type": "object"}, "outputSchema": {"type": "object", "properties": {"n": {"type": "number"}}, "required": ["n"]}},
                        {"name": "env", "inputSchema": {"type": "object"}},
                        {"name": "roots", "inputSchema": {"type": "object"}},
                        {"name": "notify", "inputSchema": {"type": "object"}},
                        {"name": "crash", "inputSchema": {"type": "object"}},
                        {"name": "rpc_error", "inputSchema": {"type": "object"}},
                        {"name": "slow", "inputSchema": {"type": "object"}},
                        {"name": "break_prompts", "inputSchema": {"type": "object"}}
                    ]}))
                }
            }
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or("");
                match name {
                    "echo" => Ok(json!({"content": [{"type": "text", "text": json!({"arguments": params["arguments"], "meta": params["_meta"]}).to_string()}]})),
                    "fail" => Ok(json!({"isError": true, "content": [{"type": "text", "text": "bad things"}]})),
                    "image" => Ok(json!({"content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"}, {"type": "resource", "resource": {"uri": "x://y", "text": "embedded"}}]})),
                    "structured" => Ok(json!({"content": [], "structuredContent": {"n": params["arguments"]["n"]}})),
                    "env" => Ok(json!({"content": [{"type": "text", "text": format!("{}|{}", std::env::var("FAKE_VAR").unwrap_or_default(), std::env::current_dir().unwrap().display())}]})),
                    "roots" => {
                        let rid = next_server_id;
                        next_server_id += 1;
                        write(&mut stdout, json!({"jsonrpc": "2.0", "id": rid, "method": "roots/list"}));
                        let mut text = String::new();
                        while let Some(Ok(line)) = lines.next() {
                            let Ok(reply) = serde_json::from_str::<Value>(&line) else { continue };
                            if reply.get("id") == Some(&json!(rid)) {
                                text = reply["result"].to_string();
                                break;
                            }
                        }
                        Ok(json!({"content": [{"type": "text", "text": text}]}))
                    }
                    "notify" => {
                        changed = true;
                        write(&mut stdout, json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
                        Ok(json!({"content": [{"type": "text", "text": "ok"}]}))
                    }
                    "crash" => {
                        eprintln!("fatal: crashed on purpose");
                        std::process::exit(3);
                    }
                    "rpc_error" => Err((-32000, "kaboom".to_string())),
                    "break_prompts" => {
                        prompts_broken = true;
                        write(&mut stdout, json!({"jsonrpc": "2.0", "method": "notifications/prompts/list_changed"}));
                        Ok(json!({"content": []}))
                    }
                    "slow" => {
                        std::thread::sleep(Duration::from_millis(1500));
                        Ok(json!({"content": []}))
                    }
                    _ => Err((-32602, format!("Unknown tool: {name}"))),
                }
            }
            "prompts/list" if prompts_broken => Err((-32603, "prompts unavailable".to_string())),
            "prompts/list" => Ok(json!({"prompts": [{"name": "greet", "description": "Greets", "arguments": [{"name": "who", "required": true}]}]})),
            "prompts/get" => Ok(json!({"messages": [{"role": "user", "content": {"type": "text", "text": format!("Hello {}", params["arguments"]["who"].as_str().unwrap_or(""))}}]})),
            "resources/list" => Ok(json!({"resources": [
                {"name": "b", "uri": "mem://b", "mimeType": "text/plain"},
                {"name": "a", "uri": "mem://a", "description": "first"}
            ]})),
            "resources/templates/list" => Err((-32601, "Method not found".to_string())),
            "resources/read" => Ok(json!({"contents": [
                {"uri": params["uri"], "text": "hello", "mimeType": "text/plain",
                 "_meta": {"ui": {"csp": {"connectDomains": ["https://api.example.com"]}, "prefersBorder": false}}},
                {"uri": params["uri"], "blob": "QUJD", "mimeType": "image/png", "_meta": null}
            ]})),
            "ping" => Ok(json!({})),
            _ => Err((-32601, "Method not found".to_string())),
        };
        match result {
            Ok(result) => write(&mut stdout, json!({"jsonrpc": "2.0", "id": id, "result": result})),
            Err((code, message)) => write(&mut stdout, json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})),
        }
    }
    // A server that ignores the closed stdin for a while (stopped by the grace-period kill).
    if std::env::var("FAKE_SLOW_EXIT").is_ok() {
        std::thread::sleep(Duration::from_secs(6));
    }
}

#[test]
fn fake_stdio_server_entry() {
    if std::env::var("OC_MCP_FAKE_STDIO").is_err() {
        return;
    }
    run_fake_server();
    std::process::exit(0);
}

fn server_config(extra_env: &[(&str, &str)], cwd: Option<&str>) -> ServerConfig {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let mut environment = IndexMap::new();
    environment.insert("OC_MCP_FAKE_STDIO".to_string(), "1".to_string());
    for (k, v) in extra_env {
        environment.insert(k.to_string(), v.to_string());
    }
    ServerConfig::Local(LocalConfig {
        command: vec![exe, "fake_stdio_server_entry".into(), "--exact".into(), "--nocapture".into(), "--test-threads=1".into()],
        cwd: cwd.map(String::from),
        environment: Some(environment),
        disabled: None,
        codemode: None,
        timeout: Some(TimeoutConfig { startup: Some(20_000), catalog: Some(10_000), execution: Some(1_000) }),
        protocol: None,
        pool: None,
    })
}

fn manager(directory: PathBuf) -> McpManager {
    McpManager::new(ManagerOptions {
        directory,
        client_info: ClientInfo { name: "opencode".into(), version: "2.0.26".into() },
        credentials: None,
        elicitation: None,
        pool: None,
        ..Default::default()
    })
}

async fn connected(manager: &McpManager, name: &str) {
    manager.wait_ready(name).await.unwrap();
    assert_eq!(manager.status(name), Some(Status::Connected), "{:?}", manager.servers());
}

#[tokio::test]
async fn stdio_lifecycle_tools_and_calls() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let manager = manager(dir.path().to_path_buf());
    let mut events = manager.subscribe();
    let mut servers = IndexMap::new();
    servers.insert("my.fake".to_string(), server_config(&[("FAKE_VAR", "hello")], Some("sub")));
    servers.insert(
        "off".to_string(),
        ServerConfig::Local(LocalConfig {
            command: vec!["true".into()],
            cwd: None,
            environment: None,
            disabled: Some(true),
            codemode: None,
            timeout: None,
            protocol: None,
            pool: None,
        }),
    );
    manager.set_servers(servers).await;
    connected(&manager, "my.fake").await;
    assert_eq!(manager.status("off"), Some(Status::Disabled));

    let infos = manager.servers();
    assert_eq!(infos.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["my.fake", "off"]);
    assert!(infos[0].integration_id.is_none());
    // `serverInfo.title`, trimmed, only while connected (#58950).
    assert_eq!(infos[0].title.as_deref(), Some("Fake Server"));
    assert_eq!(infos[1].title, None);
    assert_eq!(
        serde_json::to_value(&infos[0]).unwrap().as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["name", "status", "title"]
    );

    // Pagination joined both pages; names sorted; prefixed ids sanitized.
    let tools = manager.tools();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["break_prompts", "crash", "echo", "env", "fail", "image", "notify", "roots", "rpc_error", "slow", "structured"]);
    assert_eq!(tools[2].prefixed_name(), "my_fake_echo");
    assert_eq!(tools[2].description.as_deref(), Some("Echo"));

    // Instructions are trimmed.
    assert_eq!(manager.instructions(), vec![("my.fake".to_string(), "Use the fake server.".to_string())]);

    // Events: status pending → connected, tools/resources changed.
    let mut seen = Vec::new();
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
        seen.push(event);
    }
    assert!(seen.contains(&McpEvent::StatusChanged { server: "off".into() }));
    // On connect: tools, resources and prompts changed, then the status; the prompts announce themselves again once
    // they loaded in the background.
    let fake: Vec<&McpEvent> = seen.iter().filter(|e| e.server() == "my.fake").collect();
    let server = || "my.fake".to_string();
    assert_eq!(
        fake,
        [
            &McpEvent::StatusChanged { server: server() },
            &McpEvent::ToolsChanged { server: server() },
            &McpEvent::ResourcesChanged { server: server() },
            &McpEvent::PromptsChanged { server: server() },
            &McpEvent::SkillsChanged { server: server() },
            &McpEvent::StatusChanged { server: server() },
            &McpEvent::PromptsChanged { server: server() },
        ]
    );

    // Echo carries arguments and the session id meta + progress token.
    let result = manager.call_tool("my.fake", "echo", Some(json!({"x": 1})), Some("ses_1")).await.unwrap();
    let CallToolContent::Text { text } = &result.content[0] else { panic!() };
    let echoed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(echoed["arguments"], json!({"x": 1}));
    assert_eq!(echoed["meta"]["ai.opencode/sessionID"], "ses_1");
    assert!(echoed["meta"]["progressToken"].is_number());
    // No args → {}
    let result = manager.call_tool("my.fake", "echo", None, None).await.unwrap();
    let CallToolContent::Text { text } = &result.content[0] else { panic!() };
    assert_eq!(serde_json::from_str::<Value>(text).unwrap()["arguments"], json!({}));

    // isError and content mapping.
    let result = manager.call_tool("my.fake", "fail", None, None).await.unwrap();
    assert!(result.is_error);
    assert_eq!(oc_mcp::naming::tool_output(&result, None).unwrap_err(), "bad things");
    let result = manager.call_tool("my.fake", "image", None, None).await.unwrap();
    assert_eq!(
        result.content,
        vec![
            CallToolContent::Media { data: "AAAA".into(), mime_type: "image/png".into(), uri: None },
            CallToolContent::Text { text: "embedded".into() }
        ]
    );

    // Structured content is not checked against the output schema (#61254): a result that breaks the tool's own
    // schema still completes.
    let result = manager.call_tool("my.fake", "structured", Some(json!({"n": 5})), None).await.unwrap();
    assert_eq!(result.structured, Some(json!({"n": 5})));
    let result = manager.call_tool("my.fake", "structured", Some(json!({"n": "x"})), None).await.unwrap();
    assert_eq!(result.structured, Some(json!({"n": "x"})));
    assert_eq!(
        manager.tools()[10].output_schema,
        Some(json!({"type": "object", "properties": {"n": {"type": "number"}}, "required": ["n"]}))
    );

    // A failed prompt refresh keeps the previous prompts and publishes nothing (#62266).
    let prompt_names = |m: &McpManager| m.prompts().iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    assert_eq!(prompt_names(&manager), ["greet"]);
    let mut events = manager.subscribe();
    manager.call_tool("my.fake", "break_prompts", None, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, McpEvent::PromptsChanged { .. }), "{event:?}");
    }
    assert_eq!(prompt_names(&manager), ["greet"]);

    // Environment and resolved cwd.
    let result = manager.call_tool("my.fake", "env", None, None).await.unwrap();
    let CallToolContent::Text { text } = &result.content[0] else { panic!() };
    let expected_cwd = oc_util::fs::canonicalize(dir.path().join("sub")).unwrap();
    let (var, cwd) = text.split_once('|').unwrap();
    assert_eq!(var, "hello");
    assert_eq!(oc_util::fs::canonicalize(cwd).unwrap(), expected_cwd);

    // Server → client roots/list request.
    let result = manager.call_tool("my.fake", "roots", None, None).await.unwrap();
    let CallToolContent::Text { text } = &result.content[0] else { panic!() };
    let roots: Value = serde_json::from_str(text).unwrap();
    assert_eq!(roots["roots"][0]["uri"], oc_mcp::connection::file_url(dir.path()));

    // JSON-RPC error and execution timeout.
    let error = manager.call_tool("my.fake", "rpc_error", None, None).await.unwrap_err();
    assert_eq!(error.to_string(), "MCP tool \"rpc_error\" on server \"my.fake\" failed: kaboom");
    let error = manager.call_tool("my.fake", "slow", None, None).await.unwrap_err();
    assert_eq!(error.to_string(), "MCP tool \"slow\" on server \"my.fake\" failed: Request timed out");

    // Unknown server.
    let error = manager.call_tool("nope", "x", None, None).await.unwrap_err();
    assert_eq!(error.to_string(), "MCP server not found: nope");
    // Disabled server.
    let error = manager.call_tool("off", "x", None, None).await.unwrap_err();
    assert_eq!(error.to_string(), "MCP server \"off\" is disabled.");

    // Prompts (refreshed in the background after connect).
    tokio::time::sleep(Duration::from_millis(300)).await;
    let prompts = manager.prompts();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].arguments[0].name, "who");
    let args = oc_mcp::naming::prompt_arguments(&prompts[0].arguments, "\"big world\"");
    let prompt = manager.prompt("my.fake", "greet", Some(args)).await.unwrap().unwrap();
    assert_eq!(oc_mcp::naming::prompt_result_text(&prompt), "Hello big world");

    // Resources: template listing failure is swallowed, catalog sorted.
    let catalog = manager.resource_catalog().await;
    assert_eq!(catalog.resources.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
    assert!(catalog.templates.is_empty());
    assert_eq!(
        serde_json::to_value(&catalog.resources[0]).unwrap(),
        json!({"server": "my.fake", "name": "a", "uri": "mem://a", "description": "first"})
    );
    // A part keeps its `_meta` (#68890: an MCP App view's CSP); one that isn't an object is left out.
    let content = manager.read_resource("my.fake", "mem://a").await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&content).unwrap(),
        json!({"server": "my.fake", "uri": "mem://a", "contents": [
            {"type": "text", "uri": "mem://a", "text": "hello", "mimeType": "text/plain",
             "_meta": {"ui": {"csp": {"connectDomains": ["https://api.example.com"]}, "prefersBorder": false}}},
            {"type": "blob", "uri": "mem://a", "blob": "QUJD", "mimeType": "image/png"}
        ]})
    );
    assert_eq!(oc_mcp::naming::resource_files(&content).len(), 1);

    // The session tool registry reads the tools once, then again only after `ToolsChanged` settles for 100 ms.
    let registered = |m: &McpManager| m.registered_tools().iter().map(|t| t.prefixed_name()).collect::<Vec<_>>();
    let before = registered(&manager);
    assert_eq!(before, manager.tools().iter().map(|t| t.prefixed_name()).collect::<Vec<_>>());

    // list_changed → tools re-listed.
    let mut events = manager.subscribe();
    manager.call_tool("my.fake", "notify", None, None).await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(event @ McpEvent::ToolsChanged { .. }) = events.recv().await {
                return event;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(event.server(), "my.fake");
    assert_eq!(manager.tools().iter().map(|t| t.prefixed_name()).collect::<Vec<_>>(), vec!["my_fake_late_tool"]);
    assert_eq!(registered(&manager), before);
    tokio::time::sleep(oc_mcp::manager::TOOLS_DEBOUNCE * 3).await;
    assert_eq!(registered(&manager), vec!["my_fake_late_tool"]);

    // Disconnect / connect.
    manager.disconnect("my.fake").await.unwrap();
    assert_eq!(manager.status("my.fake"), Some(Status::Disabled));
    assert!(manager.tools().is_empty());
    manager.connect("my.fake").await.unwrap();
    assert_eq!(manager.status("my.fake"), Some(Status::Connected));

    // Unexpected exit → failed with exit code and stderr tail.
    let error = manager.call_tool("my.fake", "crash", None, None).await.unwrap_err();
    assert!(error.to_string().contains("failed: Connection closed"), "{error}");
    let status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status @ Status::Failed { .. }) = manager.status("my.fake") {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let Status::Failed { error } = status else { unreachable!() };
    assert!(error.starts_with("Connection closed: MCP server process exited with code 3: "), "{error}");
    assert!(error.contains("fatal: crashed on purpose"), "{error}");
    // The dropped server keeps its tools, and the next call reconnects it (2.4.5).
    assert_eq!(manager.tools().len(), 11);
    let result = manager.call_tool("my.fake", "echo", None, None).await.unwrap();
    assert!(!result.is_error);
    assert_eq!(manager.status("my.fake"), Some(Status::Connected));

    // Remove.
    manager.remove("my.fake").await.unwrap();
    assert!(manager.status("my.fake").is_none());
    manager.shutdown().await;
}

#[tokio::test]
async fn stdio_spawn_failure_and_reload() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path().to_path_buf());
    let mut servers = IndexMap::new();
    servers.insert(
        "missing".to_string(),
        ServerConfig::Local(LocalConfig {
            command: vec!["/definitely/not/here-oc-mcp".into()],
            cwd: None,
            environment: None,
            disabled: None,
            codemode: None,
            timeout: None,
            protocol: None,
            pool: None,
        }),
    );
    manager.set_servers(servers.clone()).await;
    manager.wait_ready("missing").await.unwrap();
    match manager.status("missing").unwrap() {
        Status::Failed { error } => assert!(error.contains("/definitely/not/here-oc-mcp"), "{error}"),
        other => panic!("{other:?}"),
    }
    // Reload with the same config leaves the entry alone; a new server is added.
    servers.insert("fake".to_string(), server_config(&[], None));
    manager.set_servers(servers.clone()).await;
    connected(&manager, "fake").await;
    // Removing from config removes the server.
    servers.shift_remove("fake");
    manager.set_servers(servers).await;
    assert!(manager.status("fake").is_none());
    // Runtime add.
    manager.add("added", server_config(&[], None)).await;
    connected(&manager, "added").await;
    manager.shutdown().await;
}

/// `awaitStartup` (#60490): a model call waits up to 2 s for servers that are still connecting, counted from when
/// each began; slow servers miss that step's tools and join once they connect.
#[tokio::test]
async fn model_calls_wait_two_seconds_for_servers_still_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path().to_path_buf());
    let mut servers = IndexMap::new();
    servers.insert("quick".to_string(), server_config(&[], None));
    servers.insert("slow".to_string(), server_config(&[("FAKE_START_DELAY_MS", "4000")], None));
    // The window starts when `set_servers` starts the servers, so the clock starts before it: under load starting
    // them can take a while, and the flush waits only for what is left of the window.
    let started = std::time::Instant::now();
    manager.set_servers(servers).await;
    manager.flush().await;
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(1_900) && waited < Duration::from_millis(3_500), "{waited:?}");
    assert_eq!(manager.status("quick"), Some(Status::Connected));
    assert_eq!(manager.status("slow"), Some(Status::Pending));
    let servers_of = |tools: Vec<oc_mcp::Tool>| {
        let mut servers: Vec<String> = tools.into_iter().map(|t| t.server).collect();
        servers.dedup();
        servers
    };
    assert_eq!(servers_of(manager.registered_tools()), ["quick"]);
    // A server past its window never waits.
    let started = std::time::Instant::now();
    manager.await_startup().await;
    assert!(started.elapsed() < Duration::from_millis(200));
    // Once it connected, the next model call lists its tools without waiting for the debounced reload.
    connected(&manager, "slow").await;
    manager.flush().await;
    assert_eq!(servers_of(manager.registered_tools()), ["quick", "slow"]);
    manager.shutdown().await;
}

/// Legacy stdio servers (#61496): the SDK classifies upstream's stdio transport as stdio, where an unanswered probe
/// means a legacy server and a closed one fails with the in-place probe text, after which `auto` respawns the server
/// for the legacy handshake (#65282: some legacy servers exit on the probe's unknown request).
#[tokio::test]
async fn stdio_probe_that_closes_or_goes_unanswered() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path().to_path_buf());
    let config = |discover: &str, protocol: oc_mcp::Protocol| {
        let mut config = server_config(&[("FAKE_DISCOVER", discover)], None);
        if let ServerConfig::Local(local) = &mut config {
            local.protocol = Some(protocol);
            local.timeout = Some(TimeoutConfig { startup: Some(1_500), catalog: Some(10_000), execution: Some(1_000) });
        }
        config
    };
    let mut servers = IndexMap::new();
    servers.insert("auto-ignore".to_string(), config("ignore", oc_mcp::Protocol::Auto));
    servers.insert("auto-exit".to_string(), config("exit", oc_mcp::Protocol::Auto));
    servers.insert("pin-ignore".to_string(), config("ignore", oc_mcp::Protocol::V2026_07_28));
    servers.insert("pin-exit".to_string(), config("exit", oc_mcp::Protocol::V2026_07_28));
    manager.set_servers(servers).await;
    for name in ["auto-ignore", "auto-exit", "pin-ignore", "pin-exit"] {
        manager.wait_ready(name).await.unwrap();
    }
    assert_eq!(manager.status("auto-ignore"), Some(Status::Connected), "{:?}", manager.servers());
    assert_eq!(manager.status("auto-exit"), Some(Status::Connected), "{:?}", manager.servers());
    assert_eq!(
        manager.status("pin-ignore"),
        Some(Status::failed(
            "Version negotiation failed: the server did not offer pinned protocol version 2026-07-28 via server/discover (no fallback in pin mode)"
        ))
    );
    assert_eq!(
        manager.status("pin-exit"),
        Some(Status::failed(
            "Version negotiation failed: the connection closed during the server/discover probe before the server offered pinned protocol version 2026-07-28 (no fallback in pin mode)"
        ))
    );
    manager.shutdown().await;
}

/// `connect` finishes even when its caller goes away (an HTTP client dropping the request), instead of leaving the
/// server `pending`.
#[tokio::test]
async fn connect_finishes_when_the_caller_goes_away() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path().to_path_buf());
    let mut servers = IndexMap::new();
    servers.insert("s".to_string(), server_config(&[("FAKE_START_DELAY_MS", "500")], None));
    manager.set_servers(servers).await;
    connected(&manager, "s").await;
    assert!(tokio::time::timeout(Duration::from_millis(100), manager.connect("s")).await.is_err());
    assert_eq!(manager.status("s"), Some(Status::Pending));
    let status = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match manager.status("s") {
                Some(Status::Pending) => tokio::time::sleep(Duration::from_millis(50)).await,
                other => return other,
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(status, Some(Status::Connected));
    manager.shutdown().await;
}

struct AcceptAll;

#[async_trait::async_trait]
impl ElicitationHandler for AcceptAll {
    async fn create(&self, _server: &str, _params: Value, _cancel: CancellationToken) -> Result<Value, String> {
        Ok(json!({"action": "accept", "content": {}}))
    }
    async fn complete(&self, _server: &str, _id: &str) {}
}

#[tokio::test]
async fn stdio_handshake_declares_capabilities() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let exe = std::env::current_exe().unwrap().display().to_string();
    let mut env = IndexMap::new();
    env.insert("OC_MCP_FAKE_STDIO".to_string(), "1".to_string());
    let transport: Arc<dyn oc_mcp::transport::Transport> = oc_mcp::transport::stdio::StdioTransport::new(
        oc_mcp::transport::stdio::StdioOptions {
            server: "raw".into(),
            command: exe,
            args: vec!["fake_stdio_server_entry".into(), "--exact".into(), "--nocapture".into()],
            cwd: dir.path().to_path_buf(),
            environment: env,
        },
        tx,
    );
    let client = oc_mcp::protocol::Client::new(
        transport.clone(),
        rx,
        oc_mcp::protocol::ClientConfig {
            server: "raw".into(),
            client_info: ClientInfo::default(),
            negotiation: None,
            probe_timeout: None,
            elicitation: Some(Arc::new(AcceptAll)),
            root_uri: "file:///tmp".into(),
            without_roots: false,
            events: false,
            skills: false,
            apps: false,
        },
    );
    client.connect(Duration::from_secs(20)).await.unwrap();
    assert_eq!(client.negotiated_protocol_version().as_deref(), Some("2025-11-25"));
    assert!(!client.is_modern());
    assert_eq!(client.server_info().unwrap()["name"], "fake");
    assert_eq!(
        client.capabilities(),
        &json!({"elicitation": {"form": {}, "url": {}}, "roots": {}})
    );
    // Starting twice is rejected.
    assert_eq!(transport.start().await.unwrap_err().to_string(), "Stdio transport already started");
    client.close().await;
    assert_eq!(
        transport.send(json!({}), Default::default()).await.unwrap_err().to_string(),
        "Not connected"
    );
}

// 7b14ad4be: servers stop in parallel on shutdown, so one slow server's stop grace does not delay the rest.
#[tokio::test]
async fn slow_servers_stop_in_parallel() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path().to_path_buf());
    let mut servers = IndexMap::new();
    for name in ["slow1", "slow2", "slow3"] {
        servers.insert(name.to_string(), server_config(&[("FAKE_SLOW_EXIT", "1")], None));
    }
    manager.set_servers(servers).await;
    for name in ["slow1", "slow2", "slow3"] {
        connected(&manager, name).await;
    }
    let mut events = manager.subscribe();
    let started = std::time::Instant::now();
    manager.shutdown().await;
    let elapsed = started.elapsed();
    // mcp.test.ts (#60668): connections closing with the Location publish nothing.
    let quiet = tokio::time::timeout(Duration::from_millis(300), events.recv()).await;
    assert!(quiet.is_err(), "{quiet:?}");
    // Each server waits out the close grace; one after another would take three of them.
    assert!(elapsed < oc_mcp::transport::stdio::CLOSE_GRACE * 2, "{elapsed:?}");
}

/// The fake framing server: writes the output `OC_MCP_FAKE_FRAMING` names to stdout, then exits or, with
/// `-open`, keeps stdout open until it is killed.
#[test]
fn fake_framing_server_entry() {
    let Ok(mode) = std::env::var("OC_MCP_FAKE_FRAMING") else { return };
    let mut stdout = std::io::stdout();
    // libtest printed "test <name> ... " without a newline; terminate that line.
    stdout.write_all(b"\n").unwrap();
    const MIB: usize = 1024 * 1024;
    let frame = |size: usize| {
        let prefix = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"text\":\"";
        let suffix = "\"}}\n";
        format!("{prefix}{}{suffix}", "x".repeat(size - prefix.len() - suffix.len()))
    };
    let output = match mode.trim_end_matches("-open") {
        "12mib" => frame(12 * MIB),
        // Frame sizes include the newline.
        "16mib" => frame(16 * MIB + 1),
        "over" => frame(16 * MIB + 2) + "{\"jsonrpc\":\"2.0\",\"method\":\"after\"}\n",
        _ => [
            "{\"jsonrpc\":\"2.0\",\"method\":\"first\",\"params\":{\"text\":\"héllo 🙂\"}}\r\n",
            "\n",
            "  \r\n",
            "not json\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"second\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"third\"}\r\n",
        ]
        .concat(),
    };
    for piece in output.as_bytes().chunks(64 * 1024) {
        let _ = stdout.write_all(piece);
    }
    let _ = stdout.flush();
    if mode.ends_with("-open") {
        std::thread::sleep(Duration::from_secs(60));
    }
    std::process::exit(0);
}

/// Runs the stdio transport against the fake framing server until it closes: (messages, framing errors other
/// than the ones libtest's own output lines cause).
async fn framing(mode: &str) -> (Vec<Value>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut env = IndexMap::new();
    env.insert("OC_MCP_FAKE_FRAMING".to_string(), mode.to_string());
    let transport = oc_mcp::transport::stdio::StdioTransport::new(
        oc_mcp::transport::stdio::StdioOptions {
            server: "framing".into(),
            command: std::env::current_exe().unwrap().display().to_string(),
            args: vec!["fake_framing_server_entry".into(), "--exact".into(), "--nocapture".into()],
            cwd: dir.path().to_path_buf(),
            environment: env,
        },
        tx,
    );
    oc_mcp::transport::Transport::start(transport.as_ref()).await.unwrap();
    let (mut messages, mut errors) = (vec![], vec![]);
    let collect = async {
        while let Some(event) = rx.recv().await {
            match event {
                oc_mcp::transport::TransportEvent::Message(m) => messages.push(m),
                oc_mcp::transport::TransportEvent::Error(e) => errors.push(e.to_string()),
                oc_mcp::transport::TransportEvent::Closed => break,
                oc_mcp::transport::TransportEvent::StreamEnded(_) => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), collect).await.expect("transport closed");
    let libtest = |e: &String| {
        e.starts_with("MCP server process exited")
            || ["running", "test"].iter().any(|w| e.ends_with(&format!("SyntaxError: JSON Parse error: Unexpected identifier \"{w}\"")))
    };
    errors.retain(|e| !libtest(e));
    (messages, errors)
}

/// mcp-stdio.test.ts (#60694): frames above the SDK's old 10 MiB read buffer arrive, CRLF and blank lines are
/// handled, invalid lines are reported, and a line over 16 MiB closes the transport.
#[tokio::test]
async fn stdio_framing_without_the_read_buffer() {
    let (messages, errors) = framing("12mib").await;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["id"], 1);

    let (messages, errors) = framing("16mib").await;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(messages.len(), 1);

    let (messages, errors) = framing("lines").await;
    assert_eq!(
        messages,
        vec![
            json!({"jsonrpc": "2.0", "method": "first", "params": {"text": "héllo 🙂"}}),
            json!({"jsonrpc": "2.0", "method": "second"}),
            json!({"jsonrpc": "2.0", "method": "third"}),
        ]
    );
    assert_eq!(errors, vec!["Invalid MCP stdio message from framing: SyntaxError: JSON Parse error: Unexpected identifier \"not\"".to_string()]);

    // stdout stays open until the process is killed, so finishing at all means the transport closed itself.
    let (messages, errors) = framing("over-open").await;
    assert!(messages.is_empty(), "{messages:?}");
    assert_eq!(errors, vec!["MCP server framing wrote more than 16 MiB to stdout without a message boundary".to_string()]);
}

/// A server configured by a bare name that is a `.cmd` shim on PATH, as `npx` is on Windows: cross-spawn finds it
/// through PATHEXT and runs it through cmd.exe.
#[cfg(windows)]
#[tokio::test]
async fn stdio_bare_command_runs_its_cmd_shim() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let exe = std::env::current_exe().unwrap();
    std::fs::write(
        bin.join("fake-npx.cmd"),
        format!("@\"{}\" %*\r\n", exe.display()),
    )
    .unwrap();
    let path = format!("{};{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let ServerConfig::Local(mut config) = server_config(&[("PATH", &path)], None) else {
        unreachable!()
    };
    // The arguments go through the shim's `%*`.
    config.command[0] = "fake-npx".into();
    let manager = manager(dir.path().to_path_buf());
    let mut servers = IndexMap::new();
    servers.insert("shim".to_string(), ServerConfig::Local(config));
    manager.set_servers(servers).await;
    connected(&manager, "shim").await;
    assert!(manager.tools().iter().any(|t| t.name == "env"), "{:?}", manager.tools());
    manager.shutdown().await;
}
