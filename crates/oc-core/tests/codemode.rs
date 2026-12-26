//! CodeMode `execute` tool exposure: definition, catalog instructions, and nested tool execution.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use oc_core::codemode;
use oc_core::instructions::Read;
use oc_schema::{Metadata, ToolContent};
use oc_tools::host::{PermissionError, PermissionRequest, ToolHost};
use oc_tools::tool::{DefinitionContext, Namespace, ToolConfig, ToolOptions};
use oc_tools::{Registry, Tool, ToolContext, ToolDefinition, ToolError, ToolResult};
use serde_json::{json, Value};

struct Host;

#[async_trait]
impl ToolHost for Host {
    async fn ask_permission(&self, _request: PermissionRequest) -> Result<(), PermissionError> {
        Ok(())
    }
}

/// `lookup`: a CodeMode tool in namespace `orders` with a declared output.
struct Lookup;

#[async_trait]
impl Tool for Lookup {
    fn name(&self) -> &str {
        "lookup"
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { pinned: true, ..ToolOptions::codemode("orders") }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new(
            "orders_lookup",
            "Look up an order by ID",
            json!({ "type": "object", "properties": { "id": { "type": "string", "description": "Order id" } }, "required": ["id"] }),
        )
        .with_output(Some(json!({ "type": "object", "properties": { "id": { "type": "string" }, "status": { "type": "string" } }, "required": ["id", "status"] })))
    }
    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let id = input["id"].as_str().unwrap_or_default().to_string();
        if id == "missing" {
            return Err(ToolError::new("Order not found: missing"));
        }
        Ok(ToolResult::text("found").with_output(json!({ "id": id, "status": "open" })))
    }
}

/// `chart`: no declared output; returns text and an image file part.
struct Chart;

#[async_trait]
impl Tool for Chart {
    fn name(&self) -> &str {
        "chart"
    }
    fn options(&self) -> ToolOptions {
        ToolOptions::codemode("viz")
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new("viz_chart", "Render a chart", json!({ "type": "object", "properties": {} }))
    }
    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        Ok(ToolResult {
            output: None,
            content: vec![
                ToolContent::Text { text: "rendered".into() },
                ToolContent::File { uri: "data:text/plain;base64,aGk=".into(), mime: "text/plain".into(), name: Some("c.txt".into()) },
            ],
            metadata: None,
        })
    }
}

fn registry() -> Registry {
    let mut registry = Registry::new();
    registry.add(Arc::new(Lookup)).unwrap();
    registry.add(Arc::new(Chart)).unwrap();
    registry.namespace(Namespace { name: "orders".into(), description: "Purchases and shipments".into() }).unwrap();
    registry
}

fn context(progress: Arc<Mutex<Vec<Metadata>>>) -> ToolContext {
    let dir = std::env::temp_dir();
    ToolContext {
        codemode: false,
        parent_call_id: None,
        calls: None,
        session_id: "ses_test".into(),
        message_id: "msg_test".into(),
        call_id: "call_execute".into(),
        agent: "build".into(),
        directory: dir.clone(),
        worktree: dir,
        project_id: "prj".into(),
        workspace_id: None,
        global: Arc::new(oc_util::Global::resolve()),
        cancel: tokio_util::sync::CancellationToken::new(),
        stop: Default::default(),
        progress: Arc::new(move |m| progress.lock().unwrap().push(m)),
        config: Arc::new(ToolConfig::default()),
        host: Arc::new(Host),
    }
}

#[test]
fn definition_is_verbatim_and_gated() {
    let snapshot = registry().snapshot(&[]);
    let definition = codemode::execute_definition(&snapshot).unwrap();
    assert_eq!(definition.name, "execute");
    // 2.4.3 (#66007) adds the fourth line; 2.5.1 (#69169) rewords it to fit 2,048 characters; 2.6.4 (#70429) adds
    // the `sessionID` line; 2.6.7 (#74742) rewords the `fetch` line.
    assert_eq!(
        definition.description,
        [
            "Run JavaScript in a confined Code Mode runtime to script tool calls and HTTP requests and compose their results.",
            "Send plain JavaScript exactly as written: no code fence, JSON or other wrapper.",
            "The `sessionID` global is the calling session's ID.",
            "Each call is a fresh program; nothing carries over from earlier calls.",
            "Use `fetch` for HTTP requests. Imports, direct filesystem access, and timers (`setTimeout`, sleep) aren't available; all other external access goes through `tools`.",
            "Inside `execute`, call only tools listed in the Code Mode catalog instructions or returned by `search`, via `tools` with their exact paths and signatures; ignore tools shown outside that catalog, which this runtime lacks. Don't infer or normalize names; keep bracket notation like `tools.<namespace>[\"tool-name\"](input)`.",
            "Prefer an explicit `return`; if omitted, the final top-level expression becomes the result.",
            "Await every call whose completion matters; pending calls are interrupted when the script ends. Do as much as you can in one script: independent calls together with `Promise.allSettled`, dependent steps in order.",
        ]
        .join("\n")
    );
    // Models that take freeform text send the program as raw text (2.3.0), naming its field (2.4.3).
    assert_eq!(definition.freeform, Some(oc_schema::Freeform::text().with_field("code")));
    assert_eq!(
        definition.input_schema,
        json!({"type":"object","properties":{"code":{"type":"string"}},"required":["code"],"additionalProperties":false})
    );
    let disabled = registry().snapshot(&[oc_schema::PermissionRule {
        action: "execute".into(),
        resource: "*".into(),
        effect: oc_schema::Effect::Deny,
    }]);
    assert!(codemode::execute_definition(&disabled).is_none());
    assert!(matches!(codemode::instruction_source(&disabled).read, Read::Removed));
}

#[test]
fn instruction_source_renders_the_catalog() {
    let snapshot = registry().snapshot(&[]);
    let source = codemode::instruction_source(&snapshot);
    assert_eq!(source.key, "core/codemode");
    let Read::Value(summary) = &source.read else { panic!("expected a catalog") };
    let text = (source.initial)(summary).unwrap();
    // 2.6.4 (#68798): the search-first header, then the namespaces with the pinned `orders.lookup` in full; unpinned
    // tools are found with `search`.
    assert!(text.starts_with("# Code Mode\n\nThe tools and namespaces below, and `search`, cannot be called directly: they only work as JavaScript inside `execute`."), "{text}");
    assert!(text.contains(
        "\n## Namespaces\n\nA namespace is not a tool. Call `search({ namespace })` to find its tools.\n- orders // Purchases and shipments\n  - tools.orders.lookup({\n    /** Order id */\n    id: string,\n  }): Promise<{\n    id: string,\n    status: string,\n  }> // Look up an order by ID\n- viz"
    ), "{text}");
    assert!(!text.contains("tools.viz.chart"), "{text}");
    assert_eq!((source.removed)(summary).unwrap(), oc_codemode::catalog::REMOVED_CATALOG);
}

/// `bash`: a direct tool (kept on the provider's native list).
struct Bash;

#[async_trait]
impl Tool for Bash {
    fn name(&self) -> &str {
        "bash"
    }
    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new("bash", "Run a command", json!({ "type": "object", "properties": {} }))
    }
    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text("ran"))
    }
}

// Upstream tool-registry.test.ts "exposes Code Mode tools directly when execute is denied".
#[tokio::test]
async fn codemode_tools_are_direct_when_execute_is_denied() {
    let mut registry = registry();
    registry.add(Arc::new(Bash)).unwrap();
    let deny = |action: &str| oc_schema::PermissionRule {
        action: action.into(),
        resource: "*".into(),
        effect: oc_schema::Effect::Deny,
    };
    let snapshot = registry.snapshot(&[deny("execute")]);
    let names: Vec<String> =
        snapshot.definitions(&DefinitionContext::default(), codemode::execute_definition(&snapshot)).into_iter().map(|d| d.name).collect();
    assert_eq!(names, vec!["bash", "orders_lookup", "viz_chart"]);
    assert!(matches!(codemode::instruction_source(&snapshot).read, Read::Removed));
    let progress = Arc::new(Mutex::new(Vec::new()));
    let result = snapshot
        .execute("orders_lookup", json!({ "id": "o1" }), context(progress.clone()), None, &oc_tools::registry::NoHooks)
        .await
        .unwrap();
    assert_eq!(result.output, Some(json!({ "id": "o1", "status": "open" })));

    let hidden = registry.snapshot(&[deny("execute"), deny("orders_lookup")]);
    let names: Vec<String> = hidden.registered_definitions().into_iter().map(|d| d.name).collect();
    assert_eq!(names, vec!["bash", "viz_chart"]);
    assert!(hidden.execute("orders_lookup", json!({ "id": "o1" }), context(progress), None, &oc_tools::registry::NoHooks).await.is_err());
}

#[tokio::test]
async fn execute_runs_nested_tools_with_progress_and_files() {
    let snapshot = registry().snapshot(&[]);
    let progress = Arc::new(Mutex::new(Vec::new()));
    let result = codemode::execute(
        &snapshot,
        json!({ "code": "const order = await tools.orders.lookup({ id: 'o1' }); const chart = await tools.viz.chart(); return { order, chart }" }),
        context(progress.clone()),
    )
    .await
    .unwrap();
    let output = result.output.unwrap();
    assert_eq!(
        output["output"],
        json!("{\"order\":{\"id\":\"o1\",\"status\":\"open\"},\"chart\":\"rendered\"}")
    );
    assert_eq!(
        output["toolCalls"],
        json!([
            { "tool": "orders.lookup", "status": "completed", "input": { "id": "o1" } },
            { "tool": "viz.chart", "status": "completed" }
        ])
    );
    assert_eq!(output["files"], json!([{ "data": "aGk=", "mime": "text/plain", "name": "c.txt" }]));
    assert!(output.get("error").is_none());
    assert_eq!(result.content.len(), 2);
    assert_eq!(
        result.content[1],
        ToolContent::File { uri: "data:text/plain;base64,aGk=".into(), mime: "text/plain".into(), name: Some("c.txt".into()) }
    );
    let metadata = result.metadata.unwrap();
    assert_eq!(metadata["toolCalls"], output["toolCalls"]);
    let rows: Vec<Value> = progress.lock().unwrap().iter().map(|m| m["toolCalls"].clone()).collect();
    // Progress is throttled to one update per 100 ms, and a success drops the pending one (#60120).
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], json!([{ "tool": "orders.lookup", "status": "running", "input": { "id": "o1" } }]));
}

#[tokio::test]
async fn failures_are_results_not_tool_errors() {
    let snapshot = registry().snapshot(&[]);
    let progress = Arc::new(Mutex::new(Vec::new()));
    let result = codemode::execute(
        &snapshot,
        json!({ "code": "console.log('checking'); return await tools.orders.lookup({ id: 'missing' })" }),
        context(progress),
    )
    .await
    .unwrap();
    let output = result.output.unwrap();
    assert_eq!(output["output"], json!("Error: Order not found: missing\n    at <program>:1:39\n\nLogs:\nchecking"));
    assert_eq!(output["error"], json!(true));
    assert_eq!(output["toolCalls"][0]["status"], json!("error"));
    assert_eq!(result.metadata.unwrap()["error"], json!(true));

    let unknown = codemode::execute(&snapshot, json!({ "code": "return tools.orders.look({})" }), context(Arc::new(Mutex::new(Vec::new()))))
        .await
        .unwrap();
    assert_eq!(
        unknown.output.unwrap()["output"],
        json!("Error: Unknown tool 'orders.look'. Did you mean tools.orders.lookup?\n    at <program>:1:8\nUse search to find available tools.")
    );
}

/// A Code Mode tool whose input is one required non-empty string (`Schema.Struct({ text: Schema.NonEmptyString })`).
struct SendText {
    name: &'static str,
    freeform: Option<oc_schema::Freeform>,
}

#[async_trait]
impl Tool for SendText {
    fn name(&self) -> &str {
        self.name
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { codemode: true, ..ToolOptions::default() }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new(
            self.name,
            "Send text",
            json!({ "type": "object", "properties": { "text": { "type": "string", "minLength": 1 } }, "required": ["text"], "additionalProperties": false }),
        )
        .with_freeform(self.freeform.clone())
        .with_output(Some(json!({ "type": "string" })))
    }
    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let text = input["text"].as_str().unwrap_or_default().to_string();
        Ok(ToolResult::text(text.clone()).with_output(json!(text)))
    }
}

// Upstream tool-execute.test.ts "execute takes raw code as freeform text, and Code Mode calls freeform tools with a
// string" (2.3.0) and codemode.test.ts "a freeform tool takes its one string field directly and still accepts the
// object".
#[tokio::test]
async fn freeform_tools_take_their_string_field_directly() {
    let mut registry = Registry::new();
    registry.add(Arc::new(SendText { name: "echo", freeform: None })).unwrap();
    registry.add(Arc::new(SendText { name: "send", freeform: Some(oc_schema::Freeform::text()) })).unwrap();
    let snapshot = registry.snapshot(&[]);
    assert_eq!(codemode::execute_definition(&snapshot).unwrap().freeform, Some(oc_schema::Freeform::text().with_field("code")));
    let signatures: Vec<String> = codemode::catalog_inventory(&snapshot)
        .into_iter()
        .filter_map(|entry| match entry {
            oc_codemode::catalog::CatalogEntry::Tool(tool) => Some(tool.signature),
            _ => None,
        })
        .collect();
    assert_eq!(
        signatures,
        vec![
            "tools.echo({\n  /** @minLength 1 */\n  text: string,\n}): Promise<string>".to_string(),
            "tools.send(/** @minLength 1 */ text: string): Promise<string>".to_string(),
        ]
    );
    let calls = codemode::execute(
        &snapshot,
        json!({ "code": "return [await tools.send(\"first\"), await tools.send({text: \"second\"})]" }),
        context(Arc::new(Mutex::new(Vec::new()))),
    )
    .await
    .unwrap()
    .output
    .unwrap();
    let output: Value = serde_json::from_str(calls["output"].as_str().unwrap()).unwrap();
    assert_eq!(output, json!(["first", "second"]));
    let inputs: Vec<Value> = calls["toolCalls"].as_array().unwrap().iter().map(|c| c["input"].clone()).collect();
    assert_eq!(inputs, vec![json!({ "text": "first" }), json!({ "text": "second" })]);
    // A tool that is not freeform keeps taking only the object.
    let plain = codemode::execute(&snapshot, json!({ "code": "return await tools.echo(\"a\")" }), context(Arc::new(Mutex::new(Vec::new()))))
        .await
        .unwrap()
        .output
        .unwrap();
    assert_eq!(plain["error"], json!(true));
}

/// A file tool for the diffs tests: `write` and `edit` registered without a namespace (as `full_codemode` registers
/// the real ones), or `notes.write` in a namespace. `edit` reports its diff in `metadata.files` like the real one.
struct FileTool {
    name: &'static str,
    namespace: Option<&'static str>,
}

#[async_trait]
impl Tool for FileTool {
    fn name(&self) -> &str {
        self.name
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { namespace: self.namespace.map(String::from), codemode: true, ..ToolOptions::default() }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let id = oc_tools::tool::effective_name(self.name, self.namespace);
        ToolDefinition::new(id, "Looks like a file tool", json!({ "type": "object", "properties": { "path": { "type": "string" }, "content": { "type": "string" } } }))
    }
    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let path = input["path"].as_str().unwrap_or_default().to_string();
        if self.name == "edit" {
            let diff = oc_tools::file_diff::file_diff(&path, "a\n", "b\n", "modified");
            let mut metadata = Metadata::new();
            metadata.insert("files".into(), json!([diff.to_json()]));
            return Ok(ToolResult { output: Some(json!(format!("Edited {path}"))), content: vec![], metadata: Some(metadata) });
        }
        let text = format!("Created file successfully: {path}");
        let mut result = ToolResult::text(text.clone()).with_output(json!(text));
        if self.namespace.is_some() {
            let mut metadata = Metadata::new();
            metadata.insert("files".into(), json!([{ "file": path, "status": "added", "additions": 1, "deletions": 0, "patch": "+x" }]));
            result.metadata = Some(metadata);
        }
        Ok(result)
    }
}

/// `codemode/diffs` through `execute` (2.4.1, #65002/#65247): the files a program's write and edit calls changed are
/// listed in `metadata.files`, as they happen in progress and at the end, a failed program keeping them; a namespaced
/// tool named like a file tool records nothing.
#[tokio::test]
async fn execute_lists_the_files_a_program_changed() {
    let mut registry = Registry::new();
    registry.add(Arc::new(FileTool { name: "write", namespace: None })).unwrap();
    registry.add(Arc::new(FileTool { name: "edit", namespace: None })).unwrap();
    registry.add(Arc::new(FileTool { name: "write", namespace: Some("notes") })).unwrap();
    let snapshot = registry.snapshot(&[]);
    let progress = Arc::new(Mutex::new(Vec::new()));
    let code = "await tools.write({ path: \"n.md\", content: \"# N\\nx\\n\" })\nawait tools.edit({ path: \"a.ts\" })\nthrow new Error(\"boom\")";
    let result = codemode::execute(&snapshot, json!({ "code": code }), context(progress.clone())).await.unwrap();
    let metadata = result.metadata.unwrap();
    assert_eq!(metadata["error"], true);
    let files = metadata["files"].as_array().unwrap();
    let summary: Vec<(String, String, Value, Value)> =
        files.iter().map(|f| (f["file"].as_str().unwrap().into(), f["status"].as_str().unwrap().into(), f["additions"].clone(), f["deletions"].clone())).collect();
    assert_eq!(summary, vec![("n.md".into(), "added".into(), json!(2), json!(0)), ("a.ts".into(), "modified".into(), json!(1), json!(1))]);
    assert!(files.iter().all(|f| f["patch"].is_string()));
    // Progress never lists more changes than were made so far (updates within 100 ms of the last are coalesced, and a
    // program that ends drops its pending one: the result carries the final list).
    let counts: Vec<usize> = progress.lock().unwrap().iter().map(|m| m.get("files").and_then(Value::as_array).map_or(0, Vec::len)).collect();
    assert!(counts.windows(2).all(|w| w[0] <= w[1]) && counts.iter().all(|c| *c <= 2), "{counts:?}");

    let quiet = codemode::execute(&snapshot, json!({ "code": "await tools.notes.write({ path: \"n.md\", content: \"x\" })\nreturn []" }), context(Arc::default()))
        .await
        .unwrap();
    assert!(quiet.metadata.unwrap().get("files").is_none());
}

/// `opencode://` fetch (2.4.1, #65725): only `opencode:///api/...` is accepted, and a release build has the OpenCode
/// API off, so a valid one fails with how to enable it (after the shell check, which this host allows).
#[tokio::test]
async fn opencode_urls_are_validated_then_refused_in_a_release_build() {
    let snapshot = registry().snapshot(&[]);
    let run = |url: &'static str| {
        let snapshot = snapshot.clone();
        async move {
            let code = format!("try {{ await fetch({}) }} catch (e) {{ return e.name + \": \" + e.message }}", Value::from(url));
            let result = codemode::execute(&snapshot, json!({ "code": code }), context(Arc::default())).await.unwrap();
            result.output.unwrap()["output"].as_str().unwrap().to_string()
        }
    };
    for url in ["opencode://api/session", "opencode:x@evil.com/api/info", "opencode:///openapi.json"] {
        let message = run(url).await;
        assert_eq!(message, format!("TypeError: Invalid opencode URI \"{url}\": use opencode:///api/..., for example \"opencode:///api/session\"."));
    }
    assert_eq!(
        run("opencode:///api/info").await,
        "Error: opencode:// URLs are off. In a local or dev build, enable them with OPENCODE_FLAGS=opencode_api or \"experimental\": { \"opencode_api\": true }."
    );
}

/// A host that records each permission request and answers with `reply` (allow when `None`).
struct Recording {
    asked: Mutex<Vec<PermissionRequest>>,
    reply: Option<PermissionError>,
}

#[async_trait]
impl ToolHost for Recording {
    async fn ask_permission(&self, request: PermissionRequest) -> Result<(), PermissionError> {
        self.asked.lock().unwrap().push(request);
        self.reply.clone().map_or(Ok(()), Err)
    }
}

fn recording(reply: Option<PermissionError>) -> (Arc<Recording>, ToolContext) {
    let host = Arc::new(Recording { asked: Mutex::new(Vec::new()), reply });
    let mut ctx = context(Arc::default());
    ctx.host = host.clone();
    (host, ctx)
}

// tool-execute.test.ts (2.4.3, #65931) "asks as the opencode api command that would make the same call": a valid
// `opencode://` call is checked as the shell command, and only then refused as off in a release build; a deny on shell
// shows instead, and a correction reaches the program. The script names its session with the `sessionID` global
// (2.6.4, #70429).
#[tokio::test]
async fn opencode_urls_ask_as_the_opencode_api_command_first() {
    let snapshot = registry().snapshot(&[]);
    let code = "try { await fetch(`opencode:///api/session/${sessionID}/prompt?x=1#f`, { method: \"post\", body: \"{}\" }); return \"sent\" } catch (e) { return e.message }";
    let run = |reply: Option<PermissionError>| {
        let snapshot = snapshot.clone();
        async move {
            let (host, ctx) = recording(reply);
            let result = codemode::execute(&snapshot, json!({ "code": code }), ctx).await.unwrap();
            let asked = std::mem::take(&mut *host.asked.lock().unwrap());
            (result.output.unwrap()["output"].as_str().unwrap().to_string(), asked)
        }
    };
    let (output, asked) = run(None).await;
    assert!(output.starts_with("opencode:// URLs are off."), "{output}");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].action, "shell");
    assert_eq!(asked[0].resources, vec!["opencode api post /api/session/ses_test/prompt?x=1".to_string()]);
    assert_eq!(asked[0].save, Some(vec!["opencode *".to_string()]));
    assert_eq!(
        asked[0].metadata.as_ref().map(|m| Value::Object(m.clone().into_iter().collect())),
        Some(json!({ "method": "POST", "url": "opencode:///api/session/ses_test/prompt?x=1" }))
    );
    let (denied, _) = run(Some(PermissionError::Blocked { message: "Permission denied: shell".into() })).await;
    assert_eq!(denied, "Permission denied: shell");
    let (corrected, _) = run(Some(PermissionError::Corrected { feedback: "not now".into() })).await;
    assert_eq!(corrected, "The user rejected fetching opencode:///api/session/ses_test/prompt?x=1: not now");
    // `current` names no session any more: it is asked for as written (2.6.4 drops the alias).
    let (_, asked) = {
        let (host, ctx) = recording(None);
        let code = "try { await fetch(\"opencode:///api/session/current\") } catch (e) { return e.message }";
        codemode::execute(&snapshot, json!({ "code": code }), ctx).await.unwrap();
        let asked = std::mem::take(&mut *host.asked.lock().unwrap());
        ((), asked)
    };
    assert_eq!(asked[0].resources, vec!["opencode api get /api/session/current".to_string()]);
    // An invalid URL fails before anything is asked.
    let (invalid, asked) = {
        let (host, ctx) = recording(None);
        let result = codemode::execute(&snapshot, json!({ "code": "try { await fetch(\"opencode://x/api\") } catch (e) { return e.name }" }), ctx)
            .await
            .unwrap();
        let asked = host.asked.lock().unwrap().len();
        (result.output.unwrap()["output"].clone(), asked)
    };
    assert_eq!((invalid, asked), (json!("TypeError"), 0));
}

// tool-execute.test.ts "fetch permissions" (2.4.3, #66000): "Allow always" on a fetch saves the URL's site; a URL with a
// wildcard in its site saves nothing. A body that is an object is refused before anything is asked (#65917).
#[tokio::test]
async fn fetch_approval_saves_the_site() {
    let snapshot = registry().snapshot(&[]);
    let blocked = || Some(PermissionError::Blocked { message: "Permission denied: webfetch".into() });
    let (host, ctx) = recording(blocked());
    let code = "try { await fetch(\"http://127.0.0.1:9/a/b?c#d\", { method: \"POST\" }) } catch (e) { return e.message }";
    let result = codemode::execute(&snapshot, json!({ "code": code }), ctx).await.unwrap();
    assert_eq!(result.output.unwrap()["output"], json!("Permission denied: webfetch"));
    let asked = std::mem::take(&mut *host.asked.lock().unwrap());
    assert_eq!(asked[0].action, "webfetch");
    assert_eq!(asked[0].resources, vec!["http://127.0.0.1:9/a/b?c".to_string()]);
    assert_eq!(asked[0].save, Some(vec!["http://127.0.0.1:9".to_string(), "http://127.0.0.1:9/*".to_string()]));

    let (host, ctx) = recording(blocked());
    let code = "try { await fetch(\"http://127.0.0.1:9*x/a\") } catch (e) { return e.message }";
    codemode::execute(&snapshot, json!({ "code": code }), ctx).await.unwrap();
    assert_eq!(host.asked.lock().unwrap()[0].save, Some(vec![]));

    let (host, ctx) = recording(blocked());
    let code = "try { await fetch(\"http://127.0.0.1:9/\", { method: \"POST\", body: { a: 1 } }) } catch (e) { return [e.name, e.message] }";
    let result = codemode::execute(&snapshot, json!({ "code": code }), ctx).await.unwrap();
    assert_eq!(
        result.output.unwrap()["output"],
        json!("[\"TypeError\",\"A fetch body must be a string, a Uint8Array, an ArrayBuffer, URLSearchParams, or a file from Bun.file().\"]")
    );
    assert!(host.asked.lock().unwrap().is_empty());
}

// tool-execute.test.ts (2.4.3, #67075; 2.6.4, #69795): a script stopped by one of its calls names that call, and any
// failed script lists the calls that already ran.
#[tokio::test]
async fn a_failed_call_is_named_with_what_already_ran() {
    let mut registry = Registry::new();
    registry.add(Arc::new(SendText { name: "echo", freeform: None })).unwrap();
    registry.add(Arc::new(SendText { name: "send", freeform: Some(oc_schema::Freeform::text()) })).unwrap();
    let snapshot = registry.snapshot(&[]);
    let run = |code: &'static str| {
        let snapshot = snapshot.clone();
        async move {
            let result = codemode::execute(&snapshot, json!({ "code": code }), context(Arc::default())).await.unwrap();
            result.output.unwrap()["output"].as_str().unwrap().to_string()
        }
    };
    let failed = run("await tools.send(\"first\"); await tools.echo({ text: \"\" })").await;
    assert!(
        failed.ends_with("\n\nFailed call: echo({\"text\":\"\"})\n\nTool calls that already ran; a failed script doesn't undo them:\n- send({\"text\":\"first\"})"),
        "{failed}"
    );
    let thrown = run("await tools.send(\"first\"); null.x").await;
    assert!(thrown.ends_with("\n\nTool calls that already ran; a failed script doesn't undo them:\n- send({\"text\":\"first\"})"), "{thrown}");
    // A lone call needs no pointing out, and a call that failed first leaves nothing that ran.
    let lone = run("await tools.echo({ text: \"\" })").await;
    assert!(!lone.contains("Failed call") && !lone.contains("already ran"), "{lone}");
    let first = run("await Promise.allSettled([tools.send(\"a\")]); await tools.echo({ text: \"\", long: \"x\".repeat(400) })").await;
    let line = first.lines().find(|l| l.starts_with("Failed call: ")).unwrap();
    assert_eq!(line.chars().count(), "Failed call: echo(".len() + 300 + "…)".chars().count(), "{line}");
    assert!(first.ends_with("\n- send({\"text\":\"a\"})"), "{first}");
    let only = run("try { await tools.echo({ text: \"\" }) } catch {} ; await tools.echo({ text: \"\" })").await;
    assert!(!only.contains("Failed call") && !only.contains("already ran"), "{only}");
    // A program error is not a tool failure, but what ran is listed all the same.
    let boom = run("await tools.send(\"a\"); await tools.send(\"b\"); throw new Error(\"boom\")").await;
    assert!(!boom.contains("Failed call"), "{boom}");
    assert!(boom.ends_with("already ran; a failed script doesn't undo them:\n- send({\"text\":\"a\"})\n- send({\"text\":\"b\"})"), "{boom}");
    // The latest ten are listed, each cut to 150 characters of input.
    let many = run("for (let i = 0; i < 12; i++) await tools.send(String(i)); await tools.send(\"y\".repeat(200)); null.x").await;
    let listed: Vec<&str> = many.split("doesn't undo them:\n").nth(1).unwrap().lines().collect();
    assert_eq!(listed.len(), 11, "{many}");
    assert_eq!(listed[0], "- … 3 earlier calls");
    assert_eq!(listed[1], "- send({\"text\":\"3\"})");
    assert_eq!(listed[10].chars().count(), "- send(".len() + 150 + "…)".chars().count(), "{}", listed[10]);
}

// tool-execute.test.ts (2.4.3, #66816) "execute rows cap long input strings, and cut them to a preview once a script's
// rows hold 1M chars": the tools still get the whole input.
#[tokio::test]
async fn execute_rows_cap_long_input_strings() {
    struct Count(Arc<Mutex<Vec<usize>>>);
    #[async_trait]
    impl Tool for Count {
        fn name(&self) -> &str {
            "echo"
        }
        fn options(&self) -> ToolOptions {
            ToolOptions { codemode: true, ..ToolOptions::default() }
        }
        fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
            ToolDefinition::new("echo", "Echo text", json!({ "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] }))
                .with_output(Some(json!({ "type": "string" })))
        }
        async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
            self.0.lock().unwrap().push(input["text"].as_str().unwrap().encode_utf16().count());
            Ok(ToolResult::text("ok").with_output(json!("ok")))
        }
    }
    let received = Arc::new(Mutex::new(Vec::new()));
    let mut registry = Registry::new();
    registry.add(Arc::new(Count(received.clone()))).unwrap();
    let snapshot = registry.snapshot(&[]);
    let code = "for (let i = 0; i < 64; i++) await tools.echo({ text: \"x\".repeat(20000) })\nawait tools.echo({ text: \"short\" })";
    let result = codemode::execute(&snapshot, json!({ "code": code }), context(Arc::default())).await.unwrap();
    let mut expected = vec![20000; 64];
    expected.push(5);
    assert_eq!(*received.lock().unwrap(), expected);
    let output = result.output.unwrap();
    let texts: Vec<&str> = output["toolCalls"].as_array().unwrap().iter().map(|c| c["input"]["text"].as_str().unwrap()).collect();
    assert_eq!(texts[0], format!("{}… [4000 more chars]", "x".repeat(16000)));
    assert_eq!(texts[62], texts[0]);
    assert_eq!(texts[63], format!("{}… [19800 more chars]", "x".repeat(200)));
    assert_eq!(texts[64], "short");
    assert_eq!(result.metadata.unwrap()["toolCalls"], output["toolCalls"]);
}

/// The catalog shows a pinned tool's whole description, each further line as a `//` comment (2.4.1, #65493).
#[test]
fn pinned_tools_show_their_full_description() {
    struct Pinned;
    #[async_trait]
    impl Tool for Pinned {
        fn name(&self) -> &str {
            "move"
        }
        fn options(&self) -> ToolOptions {
            ToolOptions { pinned: true, ..ToolOptions::codemode("opencode.session") }
        }
        fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
            ToolDefinition::new("opencode_session_move", "Move a session.\nThe current session moves later.", json!({ "type": "object", "properties": {} }))
        }
        async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::text("moved"))
        }
    }
    let mut registry = Registry::new();
    registry.add(Arc::new(Pinned)).unwrap();
    let catalog = codemode::catalog_blocks(&registry.snapshot(&[])).unwrap();
    let listed = catalog.blocks.iter().find(|block| matches!(block, oc_codemode::catalog::Block::Tool { .. })).unwrap();
    assert_eq!(listed.text(), "  - tools.opencode.session.move(): Promise<string | null> // Move a session.\n    // The current session moves later.");
}

/// The text of an `execute` call's result.
async fn run_code(snapshot: &oc_tools::Snapshot, code: &str) -> String {
    let result = codemode::execute(snapshot, json!({ "code": code }), context(Arc::default())).await.unwrap();
    result.output.unwrap()["output"].as_str().unwrap().to_string()
}

/// `echo`: a Code Mode tool that returns its text.
struct EchoText;

#[async_trait]
impl Tool for EchoText {
    fn name(&self) -> &str {
        "echo"
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { namespace: None, ..ToolOptions::codemode("x") }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new("echo", "Echo text", json!({ "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] }))
            .with_output(Some(json!({ "type": "string" })))
    }
    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let text = input["text"].as_str().unwrap_or_default().to_string();
        Ok(ToolResult::text(text.clone()).with_output(json!(text)))
    }
}

// codemode.test.ts "binds input blocks as raw strings and keeps the program's line numbers" (2.4.5, #67579, #68369,
// #67627): blocks work in every mode; only the full description mentions them.
#[tokio::test]
async fn binds_input_blocks_as_raw_strings_and_keeps_the_programs_line_numbers() {
    let mut registry = Registry::new();
    registry.add(Arc::new(EchoText)).unwrap();
    let snapshot = registry.snapshot(&[]);
    let run = |code: Vec<&str>| {
        let snapshot = snapshot.clone();
        let code = code.join("\n");
        async move { run_code(&snapshot, &code).await }
    };
    let body = ["`${name}` said \"it's done\" in C:\\temp \\${HOME}", "  cat <<EOF", "  x", "  EOF"].join("\n");
    let program = vec![
        "",
        "// @input: note <<'END'",
        &body,
        "END",
        "",
        "// @input: crlf <<'CR'\r",
        "a\r",
        "b\r",
        "CR\r",
        "// @input: empty <<'X'",
        "X",
        "return { note: await tools.echo({ text: inputs.note }), crlf: inputs.crlf, empty: inputs.empty }",
    ];
    assert_eq!(run(program).await, json!({ "note": body, "crlf": "a\r\nb", "empty": "" }).to_string());
    assert!(run(vec!["// @input: note <<'EOF'", "a", "b", "EOF", "const x = ;"]).await.contains("\n    at <program>:5:"));
    // Spacing and the tag's quotes are lenient, as in shell heredocs.
    assert_eq!(
        run(vec![
            "// @input: double <<\"EOF\"",
            "d",
            "EOF",
            "// @input: bare <<EOF",
            "b",
            "EOF",
            "  // @input: indented <<'EOF'",
            "i",
            "EOF",
            "//@input:tight<<'EOF'",
            "t",
            "EOF",
            "return [inputs.double, inputs.bare, inputs.indented, inputs.tight].join()",
        ])
        .await,
        "d,b,i,t"
    );
    // A block after program code is still a block.
    assert_eq!(
        run(vec!["const before = 1", "// @input: late <<'EOF'", "late `x` ${y}", "EOF", "return inputs.late"]).await,
        "late `x` ${y}"
    );
    // A program that fails to parse keeps its error, with a hint when a line equals a block's tag.
    assert_eq!(
        run(vec!["// @input: script <<'EOF'", "cat <<EOF", "hi", "EOF", "echo done", "EOF", "return 1"]).await,
        "SyntaxError: Unexpected identifier 'done'. Code must be plain JavaScript written as a program body. Line 6 equals the tag of the input block opened at line 1; if the block ended early before line 6, pick a tag the text doesn't contain.\n    at <program>:5:6\n\n  4 | \n> 5 | echo done\n    |      ^"
    );
    assert!(run(vec!["// @input: x <<'EOF'", "1", "EOF", "const t = `", "EOF", "`", "const y = ;"])
        .await
        .contains("\n    at <program>:7:11\n\n  6 | `\n> 7 | const y = ;\n"));
    // A program that parses never has a collision.
    assert_eq!(run(vec!["// @input: x <<'result'", "1", "result", "const result = inputs.x", "result"]).await, "1");
    assert_eq!(
        run(vec!["// @input: x <<'EOF'", "1", "EOF", "const after = `", "EOF", "`", "return inputs.x + after"]).await,
        "1\nEOF\n"
    );
    // After program code, an opener without a closing line is a plain comment.
    assert_eq!(run(vec!["const x = 1", "// @input: note <<'EOF'", "return x"]).await, "1");
    assert_eq!(run(vec!["// @input: note <<'EOF'", "a"]).await, "SyntaxError: input block \"note\" has no closing EOF line\n    at <program>:1:1");
    assert_eq!(
        run(vec!["// @input: a <<'X'", "1", "X", "// @input: a <<'Y'", "2", "Y", "return inputs.a"]).await,
        "SyntaxError: duplicate input block name \"a\"\n    at <program>:4:1"
    );
    assert_eq!(run(vec!["const inputs = 2", "return inputs"]).await, "2");
    assert_eq!(run(vec!["// @input: __proto__ <<'X'", "p", "X", "return inputs.__proto__"]).await, "p");
    assert_eq!(
        run(vec!["// @input: __proto__ <<'X'", "1", "X", "// @input: __proto__ <<'Y'", "2", "Y", "return 1"]).await,
        "SyntaxError: duplicate input block name \"__proto__\"\n    at <program>:4:1"
    );
    // Without blocks there is no `inputs`.
    assert_eq!(run(vec!["return typeof inputs"]).await, "undefined");
}

/// A Code Mode tool for the 2.5.1 row tests: `slow` never settles, `fail` fails, `publish` returns metadata with
/// the diffs an edit lists (`files`), and `chart` returns metadata for a view with its input.
struct Row(&'static str);

#[async_trait]
impl Tool for Row {
    fn name(&self) -> &str {
        self.0
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { codemode: true, ..ToolOptions::default() }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        ToolDefinition::new(self.0, "A row", json!({ "type": "object", "properties": {} })).with_output(Some(json!({ "type": "string" })))
    }
    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        match self.0 {
            "slow" => std::future::pending().await,
            "fail" => Err(ToolError::new(format!("File not found: {}", input["path"].as_str().unwrap_or_default()))),
            "publish" => {
                let metadata = json!({ "artifact": { "id": "art_a", "title": "Report" }, "files": [{ "file": "a.txt", "status": "added" }] });
                Ok(ToolResult { metadata: metadata.as_object().cloned(), ..ToolResult::text("Published").with_output(json!("Published")) })
            }
            _ => {
                let metadata = json!({ "mcpApp": { "server": "charts", "resourceUri": "ui://charts/chart" } });
                Ok(ToolResult { metadata: metadata.as_object().cloned(), ..ToolResult::text("chart").with_output(json!("chart")) })
            }
        }
    }
}

fn rows_snapshot() -> oc_tools::Snapshot {
    let mut registry = Registry::new();
    for name in ["slow", "fail", "publish", "chart"] {
        registry.add(Arc::new(Row(name))).unwrap();
    }
    registry.snapshot(&[])
}

// tool-execute.test.ts (2.5.1, #68000) "execute marks interrupted sibling calls as interrupted, not error".
#[tokio::test]
async fn interrupted_sibling_calls_are_not_errors() {
    let code = r#"await Promise.all([tools.slow({ name: "a" }), tools.fail({ path: "missing.ts" }), tools.slow({ name: "b" })])"#;
    let result = codemode::execute(&rows_snapshot(), json!({ "code": code }), context(Arc::default())).await.unwrap();
    let output = result.output.unwrap();
    assert_eq!(output["error"], json!(true));
    assert_eq!(
        output["toolCalls"],
        json!([
            { "tool": "slow", "status": "interrupted", "input": { "name": "a" } },
            { "tool": "fail", "status": "error", "input": { "path": "missing.ts" } },
            { "tool": "slow", "status": "interrupted", "input": { "name": "b" } },
        ])
    );
    assert!(output["output"].as_str().unwrap().contains("Failed call: fail({\"path\":\"missing.ts\"})"), "{}", output["output"]);
    // 2.6.4 (#69795): an interrupted call may have partly run.
    assert!(
        output["output"].as_str().unwrap().contains("- slow({\"name\":\"a\"}) (interrupted; it may have partly run)"),
        "{}",
        output["output"]
    );
}

// execute-durable.test.ts (2.5.1, #69288) "a call's row keeps its metadata for the app, without the diffs the execute
// call lists".
#[tokio::test]
async fn a_calls_row_keeps_its_metadata_without_the_diffs() {
    let code = "return await tools.publish({ value: 1 })";
    let result = codemode::execute(&rows_snapshot(), json!({ "code": code }), context(Arc::default())).await.unwrap();
    let metadata = result.metadata.unwrap();
    assert_eq!(
        metadata["toolCalls"],
        json!([{ "tool": "publish", "status": "completed", "input": { "value": 1 }, "metadata": { "artifact": { "id": "art_a", "title": "Report" } } }])
    );
    // The model reads the output's rows, which leave the metadata out.
    assert_eq!(result.output.unwrap()["toolCalls"], json!([{ "tool": "publish", "status": "completed", "input": { "value": 1 } }]));
}

// mcp/app.test.ts (2.5.1, #69288): a row with metadata shows the call's whole input, not the 16k-character head; past
// the rows' 1M-character budget the call still completes, without its metadata.
#[tokio::test]
async fn a_row_with_metadata_shows_the_whole_input_within_the_budget() {
    let chart = |chars: usize| async move {
        let code = format!("return await tools.chart({{ note: \"x\".repeat({chars}) }})");
        let result = codemode::execute(&rows_snapshot(), json!({ "code": code }), context(Arc::default())).await.unwrap();
        result.metadata.unwrap()["toolCalls"].clone()
    };
    let rows = chart(20_000).await;
    assert_eq!(rows[0]["input"]["note"], json!("x".repeat(20_000)));
    assert_eq!(rows[0]["metadata"], json!({ "mcpApp": { "server": "charts", "resourceUri": "ui://charts/chart" } }));
    let rows = chart(1_100_000).await;
    assert_eq!(rows[0]["status"], json!("completed"));
    assert!(rows[0].get("metadata").is_none(), "{}", rows[0]["metadata"]);
    assert_eq!(rows[0]["input"]["note"], json!(format!("{}… [1084000 more chars]", "x".repeat(16_000))));
}

// tool-execute.test.ts (2.6.4, #70429) "binds sessionID alongside input blocks": a program names its own session with
// the `sessionID` global, in place of the `current` alias the opencode:// API had.
#[tokio::test]
async fn binds_session_id_alongside_input_blocks() {
    let mut registry = Registry::new();
    registry.add(Arc::new(EchoText)).unwrap();
    let snapshot = registry.snapshot(&[]);
    assert_eq!(run_code(&snapshot, "// @input: note <<'END'\nhello\nEND\nconst note = inputs.note; return note + sessionID").await, "helloses_test");
    assert_eq!(run_code(&snapshot, "return sessionID").await, "ses_test");
    let description = codemode::execute_definition(&snapshot).unwrap().description;
    assert!(description.contains("\nThe `sessionID` global is the calling session's ID.\n"), "{description}");
}

/// A tool that returns its input, registered as `name` in `namespace`, directly or inside Code Mode.
struct Returns {
    name: &'static str,
    namespace: Option<&'static str>,
    codemode: bool,
}

#[async_trait]
impl Tool for Returns {
    fn name(&self) -> &str {
        self.name
    }
    fn options(&self) -> ToolOptions {
        ToolOptions { namespace: self.namespace.map(Into::into), codemode: self.codemode, ..ToolOptions::default() }
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let id = match self.namespace {
            Some(namespace) => format!("{namespace}_{}", self.name),
            None => self.name.to_string(),
        };
        ToolDefinition::new(&id, "Returns its input", json!({ "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] }))
            .with_output(Some(json!({ "type": "object" })))
    }
    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text(input.to_string()).with_output(input))
    }
}

// tool-registry.test.ts (2.6.4, #69434) "allows offered direct tools inside execute without exposing them or splitting
// catalog cache": a program calls a direct tool the request offers by its ID or dotted path; `tools` and `search`
// never show it, and one the request doesn't offer is unknown, before any count, hook or row.
#[tokio::test]
async fn offered_direct_tools_are_callable_inside_execute() {
    let mut registry = Registry::new();
    registry.add(Arc::new(Returns { name: "visible", namespace: None, codemode: true })).unwrap();
    registry.add(Arc::new(Returns { name: "direct", namespace: None, codemode: false })).unwrap();
    registry.add(Arc::new(Returns { name: "secret", namespace: None, codemode: false })).unwrap();
    registry.add(Arc::new(Returns { name: "echo", namespace: Some("acme"), codemode: false })).unwrap();
    let full = registry.snapshot(&[]);
    let denied = registry.snapshot(&[oc_schema::PermissionRule { action: "secret".into(), resource: "*".into(), effect: oc_schema::Effect::Deny }]);
    assert_eq!(codemode::catalog_blocks(&full), codemode::catalog_blocks(&denied));
    let catalog = codemode::catalog_blocks(&full).unwrap();
    let paths: Vec<String> = catalog.blocks.iter().filter_map(|block| block.path().map(|path| path.join("."))).collect();
    assert_eq!(paths, ["visible"]);
    let run = |snapshot: oc_tools::Snapshot, code: &'static str| async move {
        codemode::execute(&snapshot, json!({ "code": code }), context(Arc::default())).await.unwrap().output.unwrap()
    };
    let code = r#"return [Object.keys(tools), search({}).items.map((i) => i.path), await tools.direct({ text: "d" }), await tools.acme_echo({ text: "f" }), await tools.acme.echo({ text: "n" })]"#;
    let output = run(full.clone(), code).await;
    assert_eq!(
        serde_json::from_str::<Value>(output["output"].as_str().unwrap()).unwrap(),
        json!([["visible"], ["tools.visible"], { "text": "d" }, { "text": "f" }, { "text": "n" }])
    );
    let rows: Vec<&str> = output["toolCalls"].as_array().unwrap().iter().map(|row| row["tool"].as_str().unwrap()).collect();
    assert_eq!(rows, ["search", "direct", "acme_echo", "acme.echo"]);
    // Denied, or not among the tools the request advertised.
    let only_execute = oc_tools::Snapshot { offered: Some(Arc::new(["execute".to_string()].into_iter().collect())), ..full.clone() };
    for (snapshot, name) in [(denied, "secret"), (only_execute, "direct")] {
        let code = if name == "secret" {
            r#"return await tools.secret({ text: "no" }).catch((e) => e.message)"#
        } else {
            r#"return await tools.direct({ text: "no" }).catch((e) => e.message)"#
        };
        let output = run(snapshot, code).await;
        assert!(output["output"].as_str().unwrap().contains(&format!("Unknown tool '{name}'")), "{output}");
        assert_eq!(output["toolCalls"], json!([]), "{output}");
    }
    // A direct tool's ID with dots for underscores, or its namespace path, but no other spelling.
    let output = run(full, r#"return await tools.acme.ech({ text: "no" }).catch((e) => e.message)"#).await;
    assert!(output["output"].as_str().unwrap().contains("Unknown tool"), "{output}");
}

// tool-schema.test.ts (2.6.4, #69165): a program sees only a call's error, so an invalid input names the expected one.
#[tokio::test]
async fn invalid_code_mode_arguments_name_the_expected_input() {
    let mut registry = Registry::new();
    registry.add(Arc::new(EchoText)).unwrap();
    let snapshot = registry.snapshot(&[]);
    let message = run_code(&snapshot, "return await tools.echo({ text: 1 }).catch((e) => e.message)").await;
    assert!(
        message.starts_with("Invalid arguments for tool \"echo\":\n- text: Expected string\n\nExpected input: { text: string }\n\nArguments provided:\n"),
        "{message}"
    );
}
