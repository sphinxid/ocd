//! `experimental.full_codemode` (2.3.1): the built-in tools Code Mode programs call (`tools.shell`,
//! `read`, `edit`, `write`, `patch`, `websearch`, the first five pinned), grep, glob and webfetch hidden, and slow
//! scripts moved to the background as `codemode` jobs whose result arrives as a `<codemode>` message
//! (`tool-shell.test.ts`, `tool-read.test.ts`, `tool-search.test.ts`, `tool-webfetch.test.ts`,
//! `subagent-idle-e2e.test.ts` "Code Mode session jobs").

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{body::Body, response::Response, routing::post, Router};
use oc_core::{app::App, inbox::Scope, runner::Engine, session::{CreateInput, PromptInput}};
use oc_schema::message::{AssistantContent, ToolState};
use oc_schema::types::LocationRef;
use oc_schema::Message;
use oc_tools::tool::{DefinitionContext, ToolOptions};
use oc_tools::{Tool, ToolContext, ToolDefinition, ToolError, ToolResult};
use parking_lot::Mutex;
use serde_json::{json, Value};

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

fn tool_call(id: &str, name: &str, args: Value) -> Vec<Value> {
    vec![
        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":""}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":args.to_string()}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
    ]
}

fn text(text: &str) -> Vec<Value> {
    vec![
        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
    ]
}

/// The scripted provider: each main request takes the next turn and is recorded.
#[derive(Default)]
struct Mock {
    turns: Mutex<VecDeque<Vec<Value>>>,
    requests: Mutex<Vec<Value>>,
}

/// A Code Mode tool that waits for a release (upstream's `hold`).
struct Hold {
    started: tokio::sync::mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl Tool for Hold {
    fn name(&self) -> &str {
        "hold"
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { codemode: true, ..ToolOptions::default() }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new("hold", "Wait for release", json!({"type": "object", "properties": {}}))
    }
    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let _ = self.started.send(());
        self.release.acquire().await.unwrap().forget();
        Ok(ToolResult::text("done"))
    }
}

fn tool_part(app: &App, session: &str, call: &str) -> Option<AssistantContent> {
    app.db.session_messages(session).unwrap().into_iter().find_map(|(_, m)| match m {
        Message::Assistant(a) => a.content.into_iter().find(|p| matches!(p, AssistantContent::Tool { id, .. } if id == call)),
        _ => None,
    })
}

/// The data a running call saved (`session.tool.durable`), or `None` when it saved none.
fn running_data(part: Option<AssistantContent>) -> Option<Value> {
    match part {
        Some(AssistantContent::Tool { state: ToolState::Running { data, .. }, .. }) => data,
        other => panic!("not running: {other:?}"),
    }
}

fn completed_text(part: Option<AssistantContent>) -> String {
    match part {
        Some(AssistantContent::Tool { state: ToolState::Completed { content, .. }, .. }) => content
            .iter()
            .filter_map(|c| match c {
                oc_schema::ToolContent::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("not completed: {other:?}"),
    }
}

/// The system messages' text of a chat request.
fn system_text(body: &Value) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "system")
        .map(|m| match &m["content"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !check() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn idle(app: &App, session: &str) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(60), app.coordinator().await_idle(session)).await.unwrap();
}

#[tokio::test]
async fn full_codemode_end_to_end() {
    let root = std::env::temp_dir().join(format!("oc-full-codemode-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        unsafe { std::env::set_var(k, root.join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.join("home"));
        std::env::set_var("OPENCODE_DISABLE_FILEWATCHER", "1");
        std::env::remove_var("OPENCODE_FLAGS");
    }

    let mock = Arc::new(Mock::default());
    let m = mock.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let m = m.clone();
            async move {
                if body.0.to_string().contains("You name conversations") {
                    return sse(&text("Title"));
                }
                m.requests.lock().push(body.0.clone());
                let turn = m.turns.lock().pop_front().unwrap_or_else(|| text("Out of turns."));
                sse(&turn)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let project = |name: &str, flag: Option<bool>| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("README.md"), "hello").unwrap();
        let mut config = json!({
            "model": "mock/m1",
            "providers": {"mock": {
                "name": "Mock",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
                "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
            }}
        });
        // `all_flags` turns the Code Mode REPL on too since 2.5.1, and 2.6.4's `codemode_shell_timeout`; these
        // programs are about tools and background scripts as upstream's flag-off tests have them, so both stay off
        // (oc-tools' tests cover the shell timeout).
        if let Some(flag) = flag {
            config["experimental"] =
                json!({ "full_codemode": flag, "all_flags": true, "codemode_repl": false, "codemode_shell_timeout": false });
        }
        std::fs::write(dir.join("opencode.json"), config.to_string()).unwrap();
        dir
    };
    let on = project("on", Some(true));
    // `all_flags` turns every flag on, `full_codemode` too since 2.4.1, but the flag's own `false` wins.
    let off = project("off", Some(false));
    let default = project("default", None);
    // An agent that can't run `execute` keeps every tool direct, under the flag-off policy (2.4.5).
    let noexec = project("noexec", Some(true));
    {
        let path = noexec.join("opencode.json");
        let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["permission"] = json!({ "execute": "deny" });
        std::fs::write(&path, config.to_string()).unwrap();
    }

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.3.1");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();
    let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    engine.extra_tools.lock().push(Arc::new(Hold { started: started_tx, release: release.clone() }));

    let session = |dir: &std::path::Path| {
        let app = app.clone();
        let directory = dir.display().to_string();
        async move {
            app.sessions
                .create(CreateInput { location: Some(LocationRef { directory, workspace_id: None }), ..Default::default() })
                .await
                .unwrap()
        }
    };

    // The tools the model can find, by path.
    fn paths_of(entries: &[oc_codemode::catalog::CatalogEntry], parent: &str, out: &mut Vec<String>) {
        for entry in entries {
            match entry {
                oc_codemode::catalog::CatalogEntry::Tool(tool) => out.push(format!("{parent}{}", tool.name)),
                oc_codemode::catalog::CatalogEntry::Namespace(namespace) => {
                    paths_of(&namespace.tools, &format!("{parent}{}.", namespace.name), out)
                }
            }
        }
    }
    let listed = |snapshot: &oc_tools::Snapshot| -> Vec<String> {
        let mut out = Vec::new();
        paths_of(&oc_core::codemode::catalog_inventory(snapshot), "", &mut out);
        out.sort();
        out
    };
    let s_on = session(&on).await;
    let selected = engine.select(&s_on.id).await.unwrap();
    let direct: Vec<&str> = selected.snapshot.direct.iter().map(|(n, _)| n.as_str()).collect();
    for name in ["shell", "read", "edit", "write", "patch", "websearch", "grep", "glob", "webfetch"] {
        assert!(!direct.contains(&name), "{name} is direct: {direct:?}");
    }
    // tool-model-policy.test.ts: the model policy hides grep, glob and webfetch where full Code Mode applies, and
    // `patch` from a model that edits with `edit` and `write`; they stay registered.
    let registered: Vec<&str> = selected.snapshot.registered.iter().map(|(n, _)| n.as_str()).collect();
    for name in ["grep", "glob", "webfetch"] {
        assert!(registered.contains(&name), "{name} is not registered: {registered:?}");
    }
    let paths: Vec<String> = listed(&selected.snapshot);
    for name in ["shell", "read", "edit", "write", "websearch", "hold"] {
        assert!(paths.contains(&name.to_string()), "{name} is not listed: {paths:?}");
    }
    for name in ["patch", "grep", "glob", "webfetch"] {
        assert!(!paths.contains(&name.to_string()), "{name} is listed: {paths:?}");
    }
    assert!(selected.snapshot.full);
    // codemode-execute-options.test.ts "adds timeout and background with full_codemode".
    let execute = oc_core::codemode::execute_definition(&selected.snapshot).unwrap();
    let inputs: Vec<&String> = execute.input_schema["properties"].as_object().unwrap().keys().collect();
    assert_eq!(inputs, ["code", "timeout", "background"]);
    assert!(execute.description.contains("Don't poll, sleep, or run it again."), "{}", execute.description);
    // tool-execute.test.ts "with full_codemode, execute names Bun's file APIs instead of ruling out filesystem
    // access" (2.6.7 wording, #74742).
    assert!(
        execute.description.contains("Use `fetch` for HTTP requests, and `Bun.file`, `Bun.write`, and `Bun.Glob` instead of Node's `fs`. Imports and timers (`setTimeout`, sleep) aren't available; all other external access goes through `tools`."),
        "{}",
        execute.description
    );
    assert!(!execute.description.contains("direct filesystem access"), "{}", execute.description);
    assert_eq!(
        execute.description.lines().next(),
        Some("Run JavaScript in a confined Code Mode runtime to work with files and data, script tool calls and HTTP requests, and compose results.")
    );
    // Pinned: listed with their signatures, with the result contract in the field annotations and no background
    // parameter.
    struct Listing {
        path: String,
        line: String,
    }
    let pinned: Vec<Listing> = oc_core::codemode::catalog_blocks(&selected.snapshot)
        .unwrap()
        .blocks
        .into_iter()
        .filter_map(|block| match block {
            oc_codemode::catalog::Block::Tool { path, text } => Some(Listing { path: path.join("."), line: text }),
            _ => None,
        })
        .collect();
    let builtins: Vec<&str> = pinned.iter().map(|l| l.path.as_str()).filter(|p| !p.contains('.')).collect();
    // 2.6.4 pins `generate_image` and `generate_video` too (tool-image-generate.test.ts,
    // tool-video-generate.test.ts).
    assert_eq!(builtins, ["edit", "generate_image", "generate_video", "read", "shell", "websearch", "write"]);
    // tool-shell.test.ts "gives Code Mode shells no timeout or background parameter".
    let shell = pinned.iter().find(|l| l.path == "shell").unwrap();
    assert!(shell.line.contains("Commands run until they exit."), "{}", shell.line);
    assert!(shell.line.contains("Execute a shell command and return its output."), "{}", shell.line);
    assert!(!shell.line.contains("timeout?:"), "{}", shell.line);
    assert!(!shell.line.contains("background?:"), "{}", shell.line);
    assert!(!shell.line.contains("after their timeout move to the background"), "{}", shell.line);
    assert!(!shell.line.contains("Background commands return immediately"), "{}", shell.line);
    assert!(shell.line.contains("A result without shellID is final"), "{}", shell.line);
    assert!(shell.line.contains("there are no separate stdout or stderr fields"), "{}", shell.line);
    let read = pinned.iter().find(|l| l.path == "read").unwrap();
    assert!(read.line.contains("An image or PDF is attached to the execute result even if the program doesn't return it."), "{}", read.line);
    assert!(!read.line.contains("Each text line is prefixed"), "{}", read.line);
    // tool-read.test.ts: the signature has no `lineCount`, and `limit` is positive (2.6.7, #73502).
    assert!(!read.line.contains("lineCount"), "{}", read.line);
    assert!(read.line.contains("@integer @exclusiveMinimum 0"), "{}", read.line);
    let read_tool = selected.snapshot.codemode_tool("read").unwrap();
    assert_eq!(read_tool.codemode_definition().unwrap().description, oc_tools::tools::code_mode::READ_DESCRIPTION);
    assert!(read_tool.options().pinned && read_tool.options().idempotent);
    let websearch = selected.snapshot.codemode_tool("websearch").unwrap().options();
    assert!(websearch.pinned && websearch.idempotent);
    let edit = selected.snapshot.codemode_tool("edit").unwrap();
    assert_eq!(edit.options().permission.as_deref(), Some("edit"));
    assert_eq!(edit.codemode_definition().unwrap().description, oc_tools::tools::code_mode::EDIT_DESCRIPTION);
    let write = pinned.iter().find(|l| l.path == "write").unwrap();
    assert!(write.line.contains(oc_tools::tools::code_mode::WRITE_DESCRIPTION), "{}", write.line);

    // With execute denied, the flag changes nothing the model sees: every tool is direct, as registered.
    let s = session(&noexec).await;
    let selected = engine.select(&s.id).await.unwrap();
    assert!(!selected.snapshot.full && !selected.snapshot.execute_enabled);
    let direct: Vec<&str> = selected.snapshot.direct.iter().map(|(n, _)| n.as_str()).collect();
    for name in ["shell", "read", "edit", "write", "grep", "glob", "webfetch"] {
        assert!(direct.contains(&name), "{name} is not direct: {direct:?}");
    }
    assert_eq!(
        selected.snapshot.direct_tool("read").unwrap().definition(&DefinitionContext::default()).description,
        oc_tools::tools::read::DESCRIPTION
    );
    let shell_inputs = selected.snapshot.direct_tool("shell").unwrap().definition(&DefinitionContext::default()).input_schema;
    assert!(shell_inputs["properties"].get("timeout").is_some() && shell_inputs["properties"].get("background").is_some());

    // Without the flag (off, or left to `all_flags`, or unset) nothing moves.
    for dir in [&off, &default] {
        let s = session(dir).await;
        let selected = engine.select(&s.id).await.unwrap();
        let direct: Vec<&str> = selected.snapshot.direct.iter().map(|(n, _)| n.as_str()).collect();
        // The model policy has already hidden `patch` from this model, which edits with `edit` and `write`.
        for name in ["shell", "read", "edit", "write", "grep", "glob", "webfetch"] {
            assert!(direct.contains(&name), "{name} is not direct: {direct:?}");
        }
        assert!(!direct.contains(&"patch"), "{direct:?}");
        let paths: Vec<String> = listed(&selected.snapshot).into_iter().filter(|p| !p.contains('.')).collect();
        // The media tools are Code Mode tools since 2.4.3 (#66465), with or without the flag. `all_flags` turns on
        // `machines` too, which adds `cd` (2.4.5). `classify` (2.4.6) is there while a decision model is available, and
        // the bundled catalog's free OpenCode models include one.
        let expected: &[&str] = if dir == &off {
            &["cd", "classify", "generate_image", "generate_video", "hold"]
        } else {
            &["classify", "generate_image", "generate_video", "hold"]
        };
        assert_eq!(paths, expected);
        assert_eq!(
            selected.snapshot.direct_tool("read").unwrap().definition(&DefinitionContext::default()).description,
            oc_tools::tools::read::DESCRIPTION
        );
        // codemode-execute-options.test.ts "has only code without full_codemode".
        assert!(!selected.snapshot.full);
        let execute = oc_core::codemode::execute_definition(&selected.snapshot).unwrap();
        assert_eq!(execute.input_schema["properties"].as_object().unwrap().keys().collect::<Vec<_>>(), ["code"]);
        assert_eq!(execute.description, oc_codemode::execute_tool::DESCRIPTION);
    }

    // A shell and a read through Code Mode: parallel shells, each with the Code Mode default timeout.
    let shells = "return await Promise.all([tools.shell({ command: \"echo one\" }), tools.shell({ command: \"echo two\" })])";
    mock.turns.lock().extend([
        tool_call("call_shells", "execute", json!({ "code": shells })),
        tool_call("call_read", "execute", json!({ "code": "return await tools.read({ path: \"README.md\" })" })),
        text("Done."),
    ]);
    let s = session(&on).await;
    app.sessions.prompt(&s.id, PromptInput { text: "run".into(), ..Default::default() }).await.unwrap();
    app.coordinator().wake(&s.id, Scope::Input);
    idle(&app, &s.id).await;
    let results: Value = serde_json::from_str(&completed_text(tool_part(&app, &s.id, "call_shells"))).unwrap();
    for (result, expected) in results.as_array().unwrap().iter().zip(["one", "two"]) {
        assert_eq!(result["output"].as_str().map(str::trim_end), Some(expected), "{results}");
        assert_eq!(result["exitCode"], json!(0), "{results}");
        assert!(result["wallTimeSeconds"].is_number(), "{results}");
        assert!(result.get("shellID").is_none(), "{results}");
    }
    let read: Value = serde_json::from_str(&completed_text(tool_part(&app, &s.id, "call_read"))).unwrap();
    assert_eq!(read, json!({ "type": "text", "content": "hello", "offset": 1 }));
    let tools: Vec<String> = mock.requests.lock()[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().to_string())
        .collect();
    for name in ["shell", "read", "edit", "write", "patch", "grep", "glob", "webfetch", "websearch"] {
        assert!(!tools.contains(&name.to_string()), "{name} offered: {tools:?}");
    }
    assert!(tools.contains(&"execute".to_string()));
    // session-model-request-hooks.test.ts (2.6.4, #69826): with full Code Mode and `execute` offered, the system
    // prompt's parallel tool line is the Code Mode batching line.
    let system = system_text(&mock.requests.lock()[0]);
    assert!(system.contains(oc_core::plugin_request::CODEMODE_PARALLEL_LINE), "{system}");
    assert!(!system.contains(oc_core::plugin_request::PARALLEL_TOOLS_LINE), "{system}");

    // tool-registry.test.ts "Code Mode path": a session's `execute` gets `path` only with the flag.
    for (dir, expected) in [(&on, "[\"object\"]"), (&off, "[\"undefined\"]")] {
        mock.turns.lock().extend([tool_call("call_path", "execute", json!({ "code": "return [typeof path]" })), text("Done.")]);
        let before = mock.requests.lock().len();
        let s = session(dir).await;
        app.sessions.prompt(&s.id, PromptInput { text: "path".into(), ..Default::default() }).await.unwrap();
        app.coordinator().wake(&s.id, Scope::Input);
        idle(&app, &s.id).await;
        assert_eq!(completed_text(tool_part(&app, &s.id, "call_path")), expected);
        // "keeps the original line when full_codemode is off", where `execute` is still offered.
        let system = system_text(&mock.requests.lock()[before]);
        assert_eq!(system.contains(oc_core::plugin_request::CODEMODE_PARALLEL_LINE), dir == &on, "{system}");
        assert_eq!(system.contains(oc_core::plugin_request::PARALLEL_TOOLS_LINE), dir == &off, "{system}");
    }

    let script = json!({ "code": "const prefix = \"result: \"; return prefix + await tools.hold({})" });
    let launch = |dir: std::path::PathBuf, turns: Vec<Vec<Value>>| {
        let (app, mock) = (app.clone(), mock.clone());
        async move {
            mock.turns.lock().extend(turns);
            let s = app
                .sessions
                .create(CreateInput { location: Some(LocationRef { directory: dir.display().to_string(), workspace_id: None }), ..Default::default() })
                .await
                .unwrap();
            app.sessions.prompt(&s.id, PromptInput { text: "Run the script".into(), ..Default::default() }).await.unwrap();
            app.coordinator().wake(&s.id, Scope::Input);
            s.id
        }
    };

    // A fast script returns normally.
    let id = launch(on.clone(), vec![tool_call("call_fast", "execute", script.clone()), text("Finished the step")]).await;
    tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("the hold tool started").unwrap();
    // A direct execute call saves its run on its running part (2.4.5): inside its job, the run is the job.
    let data = running_data(tool_part(&app, &id, "call_fast")).expect("the call's durable data");
    let run = data["runID"].as_str().unwrap().to_string();
    assert!(run.starts_with("cm_"), "{data}");
    assert_eq!(data, json!({ "runID": run }));
    assert!(oc_core::codemode_runs::is_live(&run));
    release.add_permits(1);
    idle(&app, &id).await;
    assert_eq!(completed_text(tool_part(&app, &id, "call_fast")), "result: done");
    assert!(app.jobs.pending_background().is_empty());

    // With the flag off a script is no job: a session-wide background request leaves it in the foreground.
    let id = launch(off.clone(), vec![tool_call("call_off", "execute", script.clone()), text("Finished the step")]).await;
    tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("the hold tool started").unwrap();
    // Nor does it save durable data.
    assert_eq!(running_data(tool_part(&app, &id, "call_off")), None);
    assert!(app.jobs.background_all(&id, None).is_empty());
    release.add_permits(1);
    idle(&app, &id).await;
    assert_eq!(completed_text(tool_part(&app, &id, "call_off")), "result: done");
    assert!(app.jobs.pending_background().is_empty());

    // A slow script (a session-wide background request, its own `timeout`, or `background: true`) returns a receipt,
    // then wakes its session with the result (codemode-execute-options.test.ts).
    for case in ["requested", "timeout", "background"] {
        let call = format!("call_{case}");
        let call = call.as_str();
        let by_request = case == "requested";
        let requests = mock.requests.lock().len();
        let mut input = script.clone();
        match case {
            "timeout" => input["timeout"] = json!(150),
            "background" => input["background"] = json!(true),
            _ => {}
        }
        let id = launch(
            on.clone(),
            vec![tool_call(call, "execute", input), text("Finished the step"), text("Received the result")],
        )
        .await;
        tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("the hold tool started").unwrap();
        if by_request {
            let data = running_data(tool_part(&app, &id, call)).expect("the call's durable data");
            assert!(data["runID"].as_str().is_some_and(|run| run.starts_with("cm_")), "{data}");
            let moved = app.jobs.background_all(&id, None);
            assert_eq!(moved.len(), 1);
            assert_eq!(moved[0].kind, "codemode");
        }
        wait_until("the receipt step", || mock.requests.lock().len() >= requests + 2).await;
        idle(&app, &id).await;
        let pending = app.jobs.pending_background();
        assert_eq!(pending.len(), 1, "{pending:?}");
        let job = pending[0]["id"].as_str().unwrap().to_string();
        assert!(job.starts_with("cm_"), "{job}");
        assert_eq!(pending[0]["status"], json!("running"));
        // The script's run is its job.
        assert!(oc_core::codemode_runs::is_live(&job));
        assert_eq!(pending[0]["recovery"], json!({ "kind": "codemode", "sessionID": id, "jobID": job }));
        let receipt = match case {
            "background" => format!("Script {job} started in the background. You'll be notified when it finishes. Don't poll, sleep, or run it again."),
            _ => format!(
                "Script {job} is still running after {} and moved to the background. You'll be notified when it finishes. Don't poll, sleep, or run it again.",
                if case == "timeout" { "0.15 seconds" } else { "2 minutes" }
            ),
        };
        assert_eq!(completed_text(tool_part(&app, &id, call)), receipt);
        let listed = app.jobs.background_jobs();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].kind(), listed[0].title.as_deref(), listed[0].session_id()), ("codemode", Some("Code Mode script"), id.as_str()));
        assert_eq!(oc_core::job::outstanding(&app, &id, &[]), vec![json!({ "kind": "codemode", "sessionID": id, "jobID": job })]);

        release.add_permits(1);
        wait_until("the result step", || mock.requests.lock().len() >= requests + 3).await;
        idle(&app, &id).await;
        assert!(app.jobs.pending_background().is_empty());
        let notice = format!("<background-result kind=\"codemode\" id=\"{job}\" state=\"completed\">\nresult: done\n</background-result>");
        let last = mock.requests.lock().last().unwrap().to_string();
        let escaped = serde_json::to_string(&notice).unwrap();
        assert!(last.contains(escaped.trim_matches('"')), "{last}");
        let synthetic = app.db.session_messages(&id).unwrap().into_iter().find_map(|(_, m)| match m {
            Message::Synthetic { text, metadata, description, .. } if text == notice => Some((metadata, description)),
            _ => None,
        });
        let (metadata, description) = synthetic.expect("the <codemode> message");
        assert_eq!(description.as_deref(), Some("Script"));
        assert_eq!(serde_json::to_value(metadata).unwrap(), json!({ "source": "codemode", "jobID": job, "state": "completed" }));
    }

    // A backgrounded script's file results are saved under the tool-output directory and named in its message.
    use base64::Engine as _;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    std::fs::write(on.join("pixel.png"), base64::engine::general_purpose::STANDARD.decode(png).unwrap()).unwrap();
    let requests = mock.requests.lock().len();
    let media = json!({ "code": "await tools.hold({}); await tools.read({ path: \"pixel.png\" }); return \"done\"", "background": true });
    let id = launch(on.clone(), vec![tool_call("call_media", "execute", media), text("Finished the step"), text("Received the result")]).await;
    tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("the hold tool started").unwrap();
    wait_until("the receipt step", || mock.requests.lock().len() >= requests + 2).await;
    idle(&app, &id).await;
    release.add_permits(1);
    wait_until("the result step", || mock.requests.lock().len() >= requests + 3).await;
    idle(&app, &id).await;
    let text = app
        .db
        .session_messages(&id)
        .unwrap()
        .into_iter()
        .find_map(|(_, m)| match m {
            Message::Synthetic { text, .. } if text.starts_with("<background-result kind=\"codemode\"") => Some(text),
            _ => None,
        })
        .unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!((lines.len(), lines[1]), (4, "done"), "{text}");
    let saved = std::path::Path::new(lines[2]);
    assert!(saved.starts_with(oc_tools::tool_output::directory(&app.global.data)), "{text}");
    assert_eq!(saved.extension().and_then(|e| e.to_str()), Some("png"));
    assert_eq!(base64::engine::general_purpose::STANDARD.encode(std::fs::read(saved).unwrap()), png);

    // codemode-execute-options.test.ts "a background call with bad syntax or invalid input fails on this call and
    // starts no job".
    for (n, input) in [
        json!({ "code": "return (", "background": true }),
        json!({ "code": "   ", "background": true }),
        json!({ "code": "return 1", "timeout": -1, "background": true }),
    ]
    .into_iter()
    .enumerate()
    {
        let call = format!("call_bad_{n}");
        let id = launch(on.clone(), vec![tool_call(&call, "execute", input), self::text("Finished the step")]).await;
        idle(&app, &id).await;
        let part = format!("{:?}", tool_part(&app, &id, &call));
        assert!(!part.contains("started in the background"), "{part}");
        assert!(app.jobs.pending_background().is_empty());
    }

    // codemode-execute-options.test.ts (2.4.6) "a caller cancel of a background script delivers its cancelled notice
    // and completes its outbox row".
    let requests = mock.requests.lock().len();
    let background = json!({ "code": "return await tools.hold({})", "background": true });
    let id = launch(on.clone(), vec![tool_call("call_cancelled", "execute", background.clone()), self::text("Started"), self::text("Noted")]).await;
    tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("the hold tool started").unwrap();
    wait_until("the receipt step", || mock.requests.lock().len() >= requests + 2).await;
    idle(&app, &id).await;
    let job = app.jobs.pending_background()[0]["id"].as_str().unwrap().to_string();
    app.jobs.cancel(&job);
    wait_until("the cancel's notice step", || mock.requests.lock().len() >= requests + 3).await;
    idle(&app, &id).await;
    let notice = format!("<background-result kind=\"codemode\" id=\"{job}\" state=\"cancelled\">\ncancelled\n</background-result>");
    let synthetic: Vec<(String, Value)> = app
        .db
        .session_messages(&id)
        .unwrap()
        .into_iter()
        .filter_map(|(_, m)| match m {
            Message::Synthetic { text, metadata, .. } => Some((text, serde_json::to_value(metadata).unwrap())),
            _ => None,
        })
        .collect();
    assert_eq!(synthetic, [(notice, json!({ "source": "codemode", "jobID": job, "state": "cancelled" }))]);
    assert!(app.jobs.pending_background().is_empty());

    // "a teardown session cancel keeps its cancelled background script silent".
    let requests = mock.requests.lock().len();
    let id = launch(on.clone(), vec![tool_call("call_teardown", "execute", background.clone()), self::text("Started")]).await;
    tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("the hold tool started").unwrap();
    wait_until("the receipt step", || mock.requests.lock().len() >= requests + 2).await;
    idle(&app, &id).await;
    app.jobs.cancel_session(&id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(mock.requests.lock().len(), requests + 2);
    assert!(app.db.session_messages(&id).unwrap().iter().all(|(_, m)| !matches!(m, Message::Synthetic { .. })));
    assert!(app.db.session_inbox(&id).unwrap().is_empty());

    // "a cancelled foreground script's call ends interrupted instead of waiting on a result its run can no longer
    // report": a caller's cancel of the job (`POST /api/experimental/job/{id}/cancel`); the run is the job. The
    // interrupted call ends the turn, so no answer follows it (an extra turn would answer the next test's step).
    let id = launch(on.clone(), vec![tool_call("call_quiet", "execute", script.clone())]).await;
    tokio::time::timeout(Duration::from_secs(60), started.recv()).await.expect("the hold tool started").unwrap();
    let job = running_data(tool_part(&app, &id, "call_quiet")).expect("the call's durable data")["runID"].as_str().unwrap().to_string();
    app.jobs.cancel_unlocated(&job);
    wait_until("the interrupted call", || matches!(tool_part(&app, &id, "call_quiet"), Some(AssistantContent::Tool { state: ToolState::Error { .. }, .. })))
        .await;
    match tool_part(&app, &id, "call_quiet") {
        Some(AssistantContent::Tool { state: ToolState::Error { error, .. }, .. }) => {
            assert_eq!(error.message, "Tool execution interrupted");
        }
        other => panic!("{other:?}"),
    }
    idle(&app, &id).await;

    // "a background script started during a handoff fails on its call and starts no job", and a Code Mode tool called
    // at the top level too (tool-registry.test.ts): neither runs while a handoff is in flight.
    app.server_handoff.begin();
    let calls = [
        tool_call("call_handoff", "execute", json!({ "code": "return 1", "background": true })),
        tool_call("call_handoff_read", "read", json!({ "path": "README.md" })),
    ];
    for (call, turn) in ["call_handoff", "call_handoff_read"].into_iter().zip(calls) {
        let id = launch(on.clone(), vec![turn, self::text("Refused")]).await;
        idle(&app, &id).await;
        match tool_part(&app, &id, call) {
            Some(AssistantContent::Tool { state: ToolState::Error { error, .. }, .. }) => {
                assert_eq!(error.message, oc_core::codemode::RESTARTING);
                assert_eq!(error.kind, "tool.execution");
            }
            other => panic!("{call}: {other:?}"),
        }
        assert!(app.jobs.pending_background().is_empty());
        assert!(app.jobs.background_jobs().is_empty());
    }
    app.server_handoff.clear();
    // Once the handoff is dropped, a script runs again.
    let id = launch(on.clone(), vec![tool_call("call_after_handoff", "execute", json!({ "code": "return 3" })), self::text("Ran")]).await;
    idle(&app, &id).await;
    assert_eq!(completed_text(tool_part(&app, &id, "call_after_handoff")), "3");

    // durable-tool-restart.test.ts (2.4.6) "wakes an idle session when a running codemode job's snapshot is missing":
    // with `full_codemode`, the next server's interruption notice wakes the idle owner; with the flag off it stays
    // admit-only, and a worker is never woken (it keeps the notice for its own turn).
    let insert_job = |notification: &str, id: &str, session: &str| {
        app.db
            .with(|c| {
                c.execute(
                    "INSERT INTO job (notification_id, id, session_id, child_session_id, kind, title, status, output, error, recovery, time_created, time_updated) VALUES (?, ?, ?, NULL, 'codemode', 'Code Mode script', 'running', NULL, NULL, ?, 1, 1)",
                    rusqlite::params![notification, id, session, json!({"kind": "codemode", "sessionID": session, "jobID": id}).to_string()],
                )
            })
            .unwrap();
    };
    let interrupted = |run: &str| {
        format!("<background-result kind=\"codemode\" id=\"{run}\" state=\"cancelled\">\nInterrupted by server restart.\n</background-result>")
    };
    let requests = mock.requests.lock().len();
    mock.turns.lock().push_back(self::text("Noted the restart"));
    let idle_on = session(&on).await.id;
    insert_job("msg_0001idlenotice", "cm_0001idle", &idle_on);
    let idle_off = session(&off).await.id;
    insert_job("msg_0001offnotice", "cm_0001off", &idle_off);
    let parent = session(&on).await.id;
    let worker = app
        .sessions
        .create(CreateInput {
            location: Some(LocationRef { directory: on.display().to_string(), workspace_id: None }),
            parent_id: Some(parent.clone()),
            ..Default::default()
        })
        .await
        .unwrap()
        .id;
    let mut metadata = oc_schema::Metadata::new();
    metadata.insert("codemodeAgent".into(), json!({ "childID": worker, "structured": false, "kind": "worker" }));
    app.sessions.set_metadata(&worker, metadata).unwrap();
    // A live handle keeps recovery from treating the worker as a dead tree, so its job is recovered normally.
    oc_core::codemode_agents::open_worker(&worker);
    insert_job("msg_0001workernotice", "cm_0001worker", &worker);
    tokio::time::timeout(Duration::from_secs(60), engine.resume_suspended()).await.unwrap().unwrap();
    wait_until("the woken turn", || mock.requests.lock().len() > requests).await;
    idle(&app, &idle_on).await;
    let last = mock.requests.lock().last().unwrap().to_string();
    let escaped = serde_json::to_string(&interrupted("cm_0001idle")).unwrap();
    assert!(last.contains(escaped.trim_matches('"')), "{last}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    // One snapshot: a lock guard held by `assert_eq!` would deadlock against its own message.
    let woken: Vec<String> = mock.requests.lock()[requests..].iter()
        .map(|r| {
            let messages = r["messages"].as_array().cloned().unwrap_or_default();
            messages.iter().skip(1).map(|m| m["content"].to_string().chars().take(200).collect::<String>()).collect::<Vec<_>>().join(" | ")
        })
        .collect();
    assert_eq!(woken.len(), 1, "only the full_codemode owner was woken: {woken:#?}");
    for (session, run) in [(&idle_off, "cm_0001off"), (&worker, "cm_0001worker")] {
        let inbox: Vec<String> = app
            .db
            .session_inbox(session)
            .unwrap()
            .into_iter()
            .map(|(_, _, payload, ..)| payload["text"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(inbox, [interrupted(run)], "{session}");
    }
    assert!(app.jobs.pending_background().is_empty());
    oc_core::codemode_agents::release_worker(&worker);

    std::fs::remove_dir_all(&root).ok();
}

struct NoHost;

#[async_trait]
impl oc_tools::host::ToolHost for NoHost {
    async fn ask_permission(&self, _request: oc_tools::host::PermissionRequest) -> Result<(), oc_tools::host::PermissionError> {
        Ok(())
    }
}

// job.test.ts (2.5.1, #68617) "sends no notice for a Code Mode script whose worker closed before it settled": the
// delivery still runs and settles the job, so a wait sees it, but a closed worker isn't woken by its notice.
#[tokio::test]
async fn sends_no_notice_for_a_script_whose_worker_closed_before_it_settled() {
    let root = tempfile::tempdir().unwrap();
    let dir = |name: &str| {
        let path = root.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    };
    let global = oc_util::Global {
        home: dir("home"),
        data: dir("data"),
        cache: dir("cache"),
        config: dir("config"),
        state: dir("state"),
        tmp: dir("tmp"),
        bin: dir("bin"),
        log: dir("log"),
        repos: dir("repos"),
    };
    let project = dir("project");
    let app = App::new(global.clone(), oc_storage::Database::memory().unwrap(), "2.5.1");
    let session = app
        .sessions
        .create(CreateInput { location: Some(LocationRef { directory: project.display().to_string(), workspace_id: None }), ..Default::default() })
        .await
        .unwrap()
        .id;
    oc_core::codemode_agents::open_worker(&session);
    struct Release(String);
    impl Drop for Release {
        fn drop(&mut self) {
            oc_core::codemode_agents::release_worker(&self.0);
        }
    }
    let _release = Release(session.clone());
    let ctx = ToolContext {
        session_id: session.clone(),
        message_id: "msg_worker".into(),
        call_id: "call_worker".into(),
        agent: "build".into(),
        directory: project.clone(),
        worktree: project.clone(),
        project_id: "global".into(),
        workspace_id: None,
        global: Arc::new(global),
        cancel: tokio_util::sync::CancellationToken::new(),
        stop: oc_tools::tool::Stop::none(),
        progress: Arc::new(|_| {}),
        config: Arc::new(oc_tools::tool::ToolConfig::default()),
        host: Arc::new(NoHost),
        codemode: false,
        parent_call_id: None,
        calls: None,
    };
    let (open, gate) = tokio::sync::oneshot::channel::<()>();
    let output = oc_core::codemode_job::Output { max_lines: 2000, max_bytes: 50 * 1024, data: root.path().join("data") };
    let options = oc_core::codemode_job::Options { timeout: None, background: true };
    let id = oc_core::codemode_job::id();
    let receipt = oc_core::codemode_job::run(
        app.clone(),
        id.clone(),
        ctx,
        output,
        options,
        Box::new(move |_ctx| {
            Box::pin(async move {
                let _ = gate.await;
                Ok(ToolResult::text("done"))
            })
        }),
    )
    .await
    .unwrap();
    assert_eq!(receipt.metadata.unwrap()["jobID"], json!(id));
    // The wait starts while the delivery is still to come.
    let mut waiting = Box::pin(oc_core::codemode_job::wait_background(&session));
    assert!(futures::poll!(&mut waiting).is_pending());
    oc_core::codemode_agents::release_worker(&session);
    open.send(()).unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(30), waiting).await.unwrap());
    let messages = app.db.session_messages(&session).unwrap();
    assert!(messages.iter().all(|(_, m)| !matches!(m, Message::Synthetic { .. })), "{messages:?}");
    assert!(app.db.session_inbox(&session).unwrap().is_empty());
    assert!(app.jobs.get(&id).is_none_or(|job| job.status != oc_tools::host::JobStatus::Running));
}
