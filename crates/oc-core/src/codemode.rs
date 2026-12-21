//! CodeMode exposure as the `execute` tool, its catalog instructions, and the `fetch` extension
//! (`core/src/codemode/{tool,catalog,instructions,fetch}.ts`). The interpreter lives in `oc-codemode`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use oc_codemode::catalog::{self, Catalog};
use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::execute_tool::{self, ExecuteFile, ProgressRows};
use oc_codemode::host::{CallResult, ExtensionInvocation, Host, HostValue, Json, ToolCallError, ToolInvocation};
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use oc_codemode::tool_schema::ToolSchema;
use oc_schema::{Metadata, ToolContent};
use oc_tools::registry::{execute_tool as run_tool, ExecuteHooks, NoHooks};
use oc_tools::tool::{normalized_name, DefinitionContext};
use oc_tools::host::PermissionError;
use oc_tools::{Snapshot, Tool, ToolContext, ToolDefinition, ToolError, ToolResult};
use serde_json::{json, Value};

use crate::instructions::{Read, Source};

pub const KEY: &str = "core/codemode";

/// The `execute` tool definition, when CodeMode is not wholly disabled.
pub fn execute_definition(snapshot: &Snapshot) -> Option<ToolDefinition> {
    if !snapshot.execute_enabled {
        return None;
    }
    Some(
        // Full Code Mode (2.4.5) describes its file APIs and takes `timeout` and `background`.
        ToolDefinition::new(
            execute_tool::NAME,
            execute_tool::description_with(snapshot.full, snapshot.repl, snapshot.wait),
            execute_tool::input_schema_for(snapshot.full),
        )
            .with_freeform(Some(oc_schema::Freeform::text().with_field("code")))
            .with_output(Some(output_schema())),
    )
}

/// JSON Schema of `ExecuteOutput`.
fn output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "output": { "type": "string" },
            "toolCalls": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "tool": { "type": "string" },
                        "status": { "type": "string", "enum": ["running", "completed", "error"] },
                        "input": { "type": "object", "additionalProperties": { "$ref": "#/$defs/Json" } }
                    },
                    "required": ["tool", "status"],
                    "additionalProperties": false
                }
            },
            "error": { "type": "boolean", "enum": [true] },
            "files": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "data": { "type": "string" },
                        "mime": { "type": "string" },
                        "name": { "type": "string" }
                    },
                    "required": ["data", "mime"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["output", "toolCalls", "files"],
        "additionalProperties": false
    })
}

/// `qualifiedName(registration)`: `<namespace>.<normalized name>` or the normalized name.
pub(crate) fn qualified_name(tool: &dyn Tool) -> String {
    let normalized = normalized_name(tool.name());
    match tool.options().namespace {
        None => normalized,
        Some(ns) => format!("{ns}.{normalized}"),
    }
}

/// `CodeModeTool.find(inventory, name)`: the snapshot's Code Mode tool with registry ID `name`, else the one whose
/// path is `name`.
pub(crate) fn find(snapshot: &Snapshot, name: &str) -> Option<(String, Arc<dyn Tool>)> {
    snapshot
        .codemode
        .iter()
        .find(|(id, _)| id == name)
        .or_else(|| snapshot.codemode.iter().find(|(_, tool)| qualified_name(tool.as_ref()) == name))
        .cloned()
}

#[derive(Default)]
struct Node {
    tool: Option<(String, Arc<dyn Tool>)>,
    namespace: Option<String>,
    children: Vec<(String, Node)>,
}

fn node<'a>(root: &'a mut Node, path: &str) -> &'a mut Node {
    let mut current = root;
    for name in path.split('.') {
        let index = match current.children.iter().position(|(n, _)| n == name) {
            Some(i) => i,
            None => {
                current.children.push((name.to_string(), Node::default()));
                current.children.len() - 1
            }
        };
        current = &mut current.children[index].1;
    }
    current
}

/// The CodeMode tool tree of a snapshot (core's `runtime()`): namespaces first, then tools at their qualified paths.
fn entries(snapshot: &Snapshot) -> Vec<ToolEntry> {
    let mut root = Node::default();
    for namespace in &snapshot.namespaces {
        node(&mut root, &namespace.name).namespace = Some(namespace.description.clone());
    }
    for (name, tool) in &snapshot.codemode {
        node(&mut root, &qualified_name(tool.as_ref())).tool = Some((name.clone(), tool.clone()));
    }
    fn walk(node: &Node, path: &mut Vec<String>, out: &mut Vec<ToolEntry>) {
        if let Some(description) = &node.namespace {
            out.push(ToolEntry::Namespace { path: path.join("."), description: Some(description.clone()) });
        }
        if let Some((_, tool)) = &node.tool {
            out.push(ToolEntry::Tool(tool_def(path.join("."), tool.as_ref())));
        }
        for (name, child) in &node.children {
            path.push(name.clone());
            walk(child, path, out);
            path.pop();
        }
    }
    let mut out = Vec::new();
    walk(&root, &mut Vec::new(), &mut out);
    out
}

/// `adaptTool`: a registered tool as a program calls it at `path`, with its Code Mode definition (the direct one when it
/// has none).
fn tool_def(path: String, tool: &dyn Tool) -> ToolDef {
    let definition = tool.codemode_definition().unwrap_or_else(|| tool.definition(&DefinitionContext::default()));
    ToolDef {
        path,
        description: definition.description,
        input: ToolSchema::Json(definition.input_schema),
        freeform: definition.freeform.is_some(),
        // Without a declared output the value is the joined text or null. JSON Schema, which Code Mode renders but
        // does not check: a plugin may have renamed the call to a tool with another output (#64333).
        output: Some(ToolSchema::Json(definition.output_schema.unwrap_or_else(|| json!({ "type": ["string", "null"] })))),
    }
}

/// The tools a program reaches outside the catalog (`unlisted(inventory)`, 2.6.4 #69434): the direct tools its request
/// offers, by registry ID or dotted path, hidden from `tools`' keys, `search` and the catalog.
#[derive(Clone)]
struct Direct {
    /// The request's direct tools, by registry ID.
    tools: Arc<Vec<(String, Arc<dyn Tool>)>>,
    /// The registry IDs of the request's Code Mode tools, which are never unlisted.
    codemode: Arc<HashSet<String>>,
    /// `DirectOffers`: the direct tools the request advertised; `None` offers them all.
    offered: Option<Arc<HashSet<String>>>,
}

impl Direct {
    fn of(snapshot: &Snapshot) -> Direct {
        Direct {
            tools: Arc::new(snapshot.direct.clone()),
            codemode: Arc::new(snapshot.codemode.iter().map(|(id, _)| id.clone()).collect()),
            offered: snapshot.offered.clone(),
        }
    }

    /// The direct tool at `path`, with its registry ID, and whether the request offers it.
    fn find(&self, path: &str) -> Option<(String, Arc<dyn Tool>, bool)> {
        let id = path.replace('.', "_");
        if self.codemode.contains(&id) {
            return None;
        }
        let (_, tool) = self.tools.iter().find(|(name, _)| *name == id)?;
        if path != id && path != qualified_name(tool.as_ref()) {
            return None;
        }
        let offered = self.offered.as_ref().is_none_or(|offered| offered.contains(&id));
        Some((id, tool.clone(), offered))
    }

    fn unlisted(&self, path: &str) -> Option<oc_codemode::host::Unlisted> {
        let (_, tool, offered) = self.find(path)?;
        Some(oc_codemode::host::Unlisted { tool: tool_def(path.to_string(), tool.as_ref()), offered })
    }
}

type FetchChecks = (oc_codemode::web::Authorize, oc_codemode::web::CheckRedirect, oc_codemode::web::ApiAuthorize);

fn runtime(
    snapshot: &Snapshot,
    host: Arc<dyn Host>,
    checks: Option<FetchChecks>,
    path: Option<String>,
    bun: Option<&Arc<crate::codemode_bun::BunHost>>,
    agents: Option<Arc<dyn oc_codemode::host::Extension>>,
    journal: Option<&Arc<crate::codemode_journal::Journal>>,
) -> CodeMode {
    let runtime = CodeMode::new(entries(snapshot), host, extensions(checks, path, bun, agents, journal), ExecutionLimits::default())
        .expect("CodeMode tool names are validated at registration");
    match journal {
        Some(journal) => runtime.with_recorder(journal.recorder.clone()),
        None => runtime,
    }
}

/// A run's extension globals: `fetch`, and with full Code Mode `path` and `Bun`, and with Code Mode agents `agent`
/// and `llm`. A durable full run journals what they do outside the interpreter: each HTTP exchange and fetch check,
/// and each `Bun`, `agent` and `llm` call.
fn extensions(
    checks: Option<FetchChecks>,
    path: Option<String>,
    bun: Option<&Arc<crate::codemode_bun::BunHost>>,
    agents: Option<Arc<dyn oc_codemode::host::Extension>>,
    journal: Option<&Arc<crate::codemode_journal::Journal>>,
) -> Vec<Arc<dyn oc_codemode::host::Extension>> {
    let checks = match (checks, journal) {
        (Some(checks), Some(journal)) => Some(journaled_checks(checks, journal)),
        (checks, _) => checks,
    };
    let (authorize, redirect, api) = match checks {
        Some((authorize, redirect, api)) => (Some(authorize), Some(redirect), Some(api)),
        None => (None, None, None),
    };
    let client: Arc<dyn oc_codemode::host::HttpClient> = Arc::new(oc_codemode::web::ReqwestClient::manual());
    let client: Arc<dyn oc_codemode::host::HttpClient> = match journal {
        Some(journal) => Arc::new(crate::codemode_journal::JournalClient { inner: client, journal: journal.clone() }),
        None => client,
    };
    let journaled = |extension: Arc<dyn oc_codemode::host::Extension>| match journal {
        Some(journal) => crate::codemode_journal::extension(extension, journal.clone()),
        None => extension,
    };
    // A session's `opencode://` request: the local-only `opencode_api` flag is off in a release build (2.4.1, #65725).
    let refusal = Some(oc_codemode::web::OPENCODE_DISABLED.to_string());
    let mut extensions = vec![oc_codemode::web::extension_full(client, authorize, redirect, refusal, api)];
    // `codemode/path.ts` (2.3.1 #64476): with `full_codemode`, the host's `path` module, `resolve` and `relative`
    // starting from the session's directory. Its calls show no progress rows (only `fetch`'s do).
    extensions.extend(path.map(oc_codemode::path::extension));
    // `codemode/bun.ts` (2.4.5): with `full_codemode`, Bun's file APIs over the session's files.
    extensions.extend(bun.map(crate::codemode_bun::extension).map(journaled));
    // `codemode/agents.ts` (2.4.5): with `codemode_agents`, `agent` (with `agent.start`) and `llm`.
    extensions.extend(agents.map(journaled));
    extensions
}

/// A journaled run's fetch checks: a permission answered before a restart isn't asked again when the run is re-run.
fn journaled_checks(checks: FetchChecks, journal: &Arc<crate::codemode_journal::Journal>) -> FetchChecks {
    use crate::codemode_journal::{args_digest, check, fetch_idempotent};
    let (authorize, redirect, api) = checks;
    let authorize: oc_codemode::web::Authorize = {
        let journal = journal.clone();
        Arc::new(move |url: String, args: Vec<HostValue>| {
            let digest = format!("{url} {}", args_digest(&args));
            let idempotent = fetch_idempotent(&args);
            let authorize = authorize.clone();
            check(&journal, "fetch", digest, idempotent, move || authorize(url, args))
        })
    };
    let redirect: oc_codemode::web::CheckRedirect = {
        let journal = journal.clone();
        Arc::new(move |next: String, args: Vec<HostValue>, from: String| {
            let digest = format!("{next} {from} {}", args_digest(&args));
            let idempotent = fetch_idempotent(&args);
            let redirect = redirect.clone();
            check(&journal, "redirect", digest, idempotent, move || redirect(next, args, from))
        })
    };
    let api: oc_codemode::web::ApiAuthorize = {
        let journal = journal.clone();
        Arc::new(move |url: String, method: String, path: String, args: Vec<HostValue>| {
            let digest = format!("{method} {url} {}", args_digest(&args));
            let idempotent = method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD");
            let api = api.clone();
            check(&journal, "opencode", digest, idempotent, move || api(url, method, path, args))
        })
    };
    (authorize, redirect, api)
}

/// `codemode/fetch.ts`: the same rules as the webfetch tool, so a URL denied there is denied here; "Allow always"
/// saves the URL's site (2.4.3, #66000). A correction reaches the program as the error's message; a decline ends the
/// execution like a declined tool call.
fn fetch_authorize(ctx: ToolContext, stop: Stopper) -> oc_codemode::web::Authorize {
    Arc::new(move |url: String, args: Vec<HostValue>| {
        let metadata: Metadata = execute_tool::fetch_display(&args).into_iter().collect();
        let save = oc_tools::policy::site(&url);
        let request = ctx.permission("webfetch", vec![url.clone()], Some(save), Some(metadata));
        fetch_assert(ctx.clone(), stop.clone(), request, url)
    })
}

/// `fetchOpencode`'s check (2.4.3, #65931): an `opencode:///api/...` call is checked as the `opencode api` command
/// that would make it, so shell rules for that command cover it too, and "Allow always" saves what the shell tool
/// saves for it.
fn opencode_authorize(ctx: ToolContext, stop: Stopper) -> oc_codemode::web::ApiAuthorize {
    Arc::new(move |url: String, method: String, path: String, args: Vec<HostValue>| {
        let mut shown = args;
        match shown.first_mut() {
            Some(first) => *first = HostValue::String(url.clone()),
            None => shown.push(HostValue::String(url.clone())),
        }
        let metadata: Metadata = execute_tool::fetch_display(&shown).into_iter().collect();
        let resource = format!("opencode api {} {path}", method.to_lowercase());
        let request = ctx.permission("shell", vec![resource], Some(vec!["opencode *".into()]), Some(metadata));
        fetch_assert(ctx.clone(), stop.clone(), request, url)
    })
}

fn fetch_assert(
    ctx: ToolContext,
    stop: Stopper,
    request: oc_tools::host::PermissionRequest,
    url: String,
) -> BoxFuture<'static, Result<(), HostValue>> {
    Box::pin(async move {
        match ctx.host.ask_permission(request).await {
            Ok(()) => Ok(()),
            Err(PermissionError::Corrected { feedback }) => {
                Err(HostValue::error("Error", format!("The user rejected fetching {url}: {feedback}")))
            }
            Err(PermissionError::Blocked { message }) | Err(PermissionError::Other { message }) => Err(HostValue::error("Error", message)),
            Err(defect) => {
                stop.stop(defect.into_tool_error(""));
                Err(HostValue::error("Error", ""))
            }
        }
    })
}

/// Redirects are followed by `fetch` so each new URL meets the same deny rules as the webfetch tool's hops
/// (`assertNotDenied`, which never asks), with the original call's method and the URL it redirected from.
fn fetch_redirect_check(ctx: ToolContext) -> oc_codemode::web::CheckRedirect {
    Arc::new(move |next: String, args: Vec<HostValue>, from: String| {
        let ctx = ctx.clone();
        Box::pin(async move {
            let mut call = args.clone();
            match call.first_mut() {
                Some(first) => *first = HostValue::String(next.clone()),
                None => call.push(HostValue::String(next.clone())),
            }
            let mut metadata: Metadata = execute_tool::fetch_display(&call).into_iter().collect();
            metadata.insert("redirectedFrom".into(), Value::String(from));
            let request = ctx.permission("webfetch", vec![next], None, Some(metadata));
            ctx.host.check_permission(request).await.map_err(|error| match error {
                PermissionError::Blocked { message } | PermissionError::Other { message } => HostValue::error("Error", message),
                PermissionError::Corrected { feedback } => HostValue::error("Error", feedback),
                other => HostValue::error("Error", other.into_tool_error("").model_message()),
            })
        }) as BoxFuture<'static, Result<(), HostValue>>
    })
}

/// Ends an execution with a defect (a declined permission) the way upstream's `Effect.die` does: the program
/// stops and the `execute` call fails with the defect instead of a result.
#[derive(Clone, Default)]
struct Stopper {
    defect: Arc<Mutex<Option<ToolError>>>,
    token: tokio_util::sync::CancellationToken,
}

impl Stopper {
    fn stop(&self, error: ToolError) {
        self.defect.lock().unwrap().get_or_insert(error);
        self.token.cancel();
    }
}

/// Host used only to render the catalog (no tool may run).
struct CatalogOnly;

impl Host for CatalogOnly {
    fn call(&self, _path: &str, _input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        Box::pin(async { Err(ToolCallError::failure("Execute context is unavailable")) })
    }
}

/// The catalog inventory of a snapshot (core's `CodeModeTool.catalog`): each tool with its registration order, so the
/// other top-level tools that fit the catalog's budget are the first registered (2.6.4, #68798).
pub fn catalog_inventory(snapshot: &Snapshot) -> Vec<catalog::CatalogEntry> {
    let pinned: HashSet<String> = snapshot
        .codemode
        .iter()
        .filter(|(_, tool)| tool.options().pinned)
        .map(|(_, tool)| qualified_name(tool.as_ref()))
        .collect();
    // `new Map(...)`: a path registered twice keeps its last place.
    let order: HashMap<String, usize> =
        snapshot.codemode.iter().enumerate().map(|(index, (_, tool))| (qualified_name(tool.as_ref()), index)).collect();
    let namespaces: Vec<(String, Option<String>)> =
        snapshot.namespaces.iter().map(|n| (n.name.clone(), Some(n.description.clone()))).collect();
    let descriptions = runtime(snapshot, Arc::new(CatalogOnly), None, None, None, None, None).catalog();
    catalog::inventory(&descriptions, &namespaces, &pinned, &order)
}

/// The catalog advertised for a snapshot, or `None` when `execute` is wholly disabled.
pub fn catalog_blocks(snapshot: &Snapshot) -> Option<Catalog> {
    if !snapshot.execute_enabled {
        return None;
    }
    Some(catalog::build(&catalog_inventory(snapshot)))
}

/// `CodeModeInstructions.render` of a stored catalog, in either layout; `None` when it doesn't decode.
pub fn render_stored(value: &Value) -> Option<String> {
    Some(catalog::render(&Catalog::decode(value)?))
}

/// The `core/codemode` instruction source (`CodeModeInstructions.make`).
pub fn instruction_source(snapshot: &Snapshot) -> Source {
    let read = match catalog_blocks(snapshot) {
        Some(catalog) => Read::Value(serde_json::to_value(catalog).unwrap_or(Value::Null)),
        None => Read::Removed,
    };
    Source {
        key: KEY.into(),
        read,
        initial: Box::new(|v| Some(catalog::render(&Catalog::decode(v)?))),
        // A catalog stored before blocks decodes into the new layout, so moving a session to it says only what the
        // model wasn't shown; a previous value that doesn't decode at all (a 2.2.5 summary) restates the whole catalog.
        // An update that names nothing new is still committed, without a message.
        changed: Box::new(|previous, current| {
            let after = Catalog::decode(current)?;
            match Catalog::decode(previous) {
                None => Some(catalog::render(&after)),
                Some(before) => catalog::update(&before, &after),
            }
        }),
        removed: Box::new(|_| Some(catalog::REMOVED_CATALOG.into())),
    }
}

/// `bindings(sessionID, inputs, extra)`: a program's globals, the calling session's ID always among them (2.6.4,
/// #70429), and its input blocks as `inputs`.
fn program_bindings(session_id: &str, inputs: Option<Value>, extra: Vec<(String, Value)>) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = extra.into_iter().filter(|(name, _)| name != "sessionID" && name != "inputs").collect();
    out.push(("sessionID".into(), Value::String(session_id.to_string())));
    out.extend(inputs.map(|inputs| ("inputs".to_string(), inputs)));
    out
}

struct Collected {
    index: usize,
    files: Vec<ExecuteFile>,
}

/// Execute progress throttling: each update replaces the last, so at most one is sent per 100 ms, and a trailing
/// one carries the latest rows (`codemode/tool.ts` `record`/`publish`).
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Default)]
struct Throttle {
    published_at: Option<tokio::time::Instant>,
    /// The pending trailing update.
    trailing: Option<tokio::task::JoinHandle<()>>,
}

/// The host bridging programs to the registry's CodeMode tools.
struct ExecuteHost {
    tools: Arc<Vec<(String, String, Arc<dyn Tool>)>>,
    /// The direct tools the program may call too.
    direct: Direct,
    ctx: ToolContext,
    /// The program's calls, marked as made by the `execute` call until it ends: their permission requests show on its
    /// row (2.3.1, #64324).
    nested: Mutex<Vec<crate::permission::Nested>>,
    /// `tool.execute.before/after` for nested calls (`beforeExecute` → `executeTool`).
    hooks: Arc<dyn ExecuteHooks>,
    rows: ProgressRows,
    throttle: Mutex<Throttle>,
    calls: Mutex<usize>,
    files: Arc<Mutex<Vec<Collected>>>,
    /// The files the program changes, shown under the call as it runs and when it ends in the foreground. A failed
    /// or stopped one keeps them too, since they really changed (2.4.1, #65002/#65247).
    diffs: Arc<Mutex<crate::codemode_diffs::Diffs>>,
    stop: Stopper,
    this: std::sync::Weak<ExecuteHost>,
    /// The `Bun` global's side of the run, with `full_codemode`.
    bun: std::sync::OnceLock<Arc<crate::codemode_bun::BunHost>>,
    /// A durable full run's journal (S16): each call's outcome, which a re-run after a restart takes from here.
    journal: Option<Arc<crate::codemode_journal::Journal>>,
}

/// A nested call's outcome as its journal keeps it: the result, with the name it ran under and the input it ran with
/// (so a re-run collects the same file changes), or the failure the program saw.
fn journaled(name: &str, called: &Value, executed: &Result<ToolResult, String>) -> Value {
    match executed {
        Ok(result) => json!({
            "name": name,
            "called": called,
            "output": result.output,
            "content": result.content,
            "metadata": result.metadata,
        }),
        Err(message) => json!({ "error": message }),
    }
}

/// A journaled outcome back as the call's result.
fn rejournaled(outcome: &Value) -> Result<(String, Value, ToolResult), String> {
    if let Some(message) = outcome.get("error").and_then(Value::as_str) {
        return Err(message.to_string());
    }
    let result = ToolResult {
        output: outcome.get("output").filter(|v| !v.is_null()).cloned(),
        content: serde_json::from_value(outcome.get("content").cloned().unwrap_or(Value::Array(Vec::new()))).unwrap_or_default(),
        metadata: outcome.get("metadata").and_then(Value::as_object).cloned(),
    };
    let name = outcome.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    Ok((name, outcome.get("called").cloned().unwrap_or(Value::Null), result))
}

impl ExecuteHost {
    /// Sends the current rows (the caller holds the throttle lock).
    fn publish_locked(&self, throttle: &mut Throttle) {
        throttle.trailing = None;
        throttle.published_at = Some(tokio::time::Instant::now());
        let mut metadata = Metadata::new();
        metadata.insert("toolCalls".into(), serde_json::to_value(self.rows.rows()).unwrap_or(Value::Array(Vec::new())));
        let diffs = self.diffs.lock().unwrap();
        if !diffs.is_empty() {
            metadata.insert("files".into(), diffs.to_json());
        }
        drop(diffs);
        self.ctx.progress(metadata);
    }

    /// `record`: the rows already changed; publish now, or schedule the trailing update unless one is pending.
    fn record(&self, changed: bool) {
        if !changed {
            return;
        }
        let mut throttle = self.throttle.lock().unwrap();
        if throttle.trailing.is_some() {
            return;
        }
        let now = tokio::time::Instant::now();
        let due = throttle.published_at.map(|at| at + PROGRESS_INTERVAL).filter(|due| *due > now);
        let Some(due) = due else { return self.publish_locked(&mut throttle) };
        let this = self.this.clone();
        throttle.trailing = Some(tokio::spawn(async move {
            tokio::time::sleep_until(due).await;
            if let Some(host) = this.upgrade() {
                let mut throttle = host.throttle.lock().unwrap();
                if throttle.trailing.is_some() {
                    host.publish_locked(&mut throttle);
                }
            }
        }));
    }

    /// A success drops the pending update, since the result carries the final rows.
    fn drop_trailing(&self) {
        if let Some(handle) = self.throttle.lock().unwrap().trailing.take() {
            handle.abort();
        }
    }

    /// The execution ends without a result: running calls settle as interrupted, and the pending rows are sent.
    fn interrupt(&self) {
        self.record(self.rows.interrupt_running());
        self.flush_trailing();
    }

    /// A failed or interrupted execution keeps its last progress, so pending rows are sent before it settles.
    fn flush_trailing(&self) {
        let mut throttle = self.throttle.lock().unwrap();
        if let Some(handle) = throttle.trailing.take() {
            handle.abort();
            self.publish_locked(&mut throttle);
        }
    }
}

/// The tool a call runs after the plugin hooks: a plugin may rename a call in a Code Mode program, as it may a direct
/// call, to another of the program's tools (2.3.1, #63633).
/// It may rename it to any tool the request offers, directly or inside Code Mode (2.6.4: `reachable`).
fn renamed(
    tools: &[(String, String, Arc<dyn Tool>)],
    direct: &[(String, Arc<dyn Tool>)],
    name: String,
    tool: Arc<dyn Tool>,
    hooked: String,
) -> Result<(String, Arc<dyn Tool>), ToolError> {
    if hooked == name {
        return Ok((name, tool));
    }
    let found = direct
        .iter()
        .find(|(registered, _)| *registered == hooked)
        .map(|(registered, tool)| (registered, tool))
        .or_else(|| tools.iter().find(|(_, registered, _)| *registered == hooked).map(|(_, registered, tool)| (registered, tool)));
    match found {
        Some((registered, tool)) => Ok((registered.clone(), tool.clone())),
        None => Err(ToolError::new(format!("Tool is not available for this request: {hooked}"))),
    }
}

fn output_files(content: &[ToolContent]) -> Vec<ExecuteFile> {
    content
        .iter()
        .filter_map(|part| match part {
            ToolContent::File { uri, mime, name } => execute_tool::output_file(uri, mime, name.as_deref()),
            _ => None,
        })
        .collect()
}

/// The program-visible value of a nested result: declared output, else the joined text (null when empty).
fn result_value(result: &ToolResult) -> Value {
    if let Some(output) = &result.output {
        return output.clone();
    }
    let text = result.text_content();
    if text.is_empty() { Value::Null } else { Value::String(text) }
}

impl ExecuteHost {
    /// A nested call's result reached the program: its row keeps the call's metadata (2.5.1, #69288).
    fn attach(&self, row: Option<u64>, input: Option<&Json>, executed: &ToolResult) {
        if let Some(row) = row {
            self.record(self.rows.attach_metadata(row, executed.metadata.as_ref(), input));
        }
    }

    /// [`Host::call`]; `row` is the call's progress row, which takes the call's metadata once it returns.
    fn call_row(&self, row: Option<u64>, path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        let shown = input.clone();
        let found = self.tools.iter().find(|(qualified, _, _)| qualified == path).cloned().or_else(|| {
            self.direct.find(path).filter(|(_, _, offered)| *offered).map(|(id, tool, _)| (path.to_string(), id, tool))
        });
        // A durable run's shell call runs as upstream's durable phases (`Tool.durable`), whose result never reaches the
        // row, so its row keeps no metadata.
        let row = row.filter(|_| self.journal.is_none() || found.as_ref().is_none_or(|(_, name, _)| name != "shell"));
        let index = {
            let mut calls = self.calls.lock().unwrap();
            let index = *calls;
            *calls += 1;
            index
        };
        let mut ctx = self.ctx.clone();
        ctx.codemode = true;
        // Its own ID, so plugin hooks and traces can tell the program's calls apart. It has no row, so until the
        // program ends its permission requests show on the execute call's (#64324).
        ctx.call_id = oc_schema::id::ascending("call");
        ctx.parent_call_id = Some(self.ctx.call_id.clone());
        self.nested.lock().unwrap().push(crate::permission::nested(&ctx.call_id, &self.ctx.call_id));
        // Progress replaces the execute call's own, so an inner tool's updates would hide the call rows (#60480).
        ctx.progress = Arc::new(|_| {});
        // A stop is the execute call's to handle: a nested call never fails it with its own error (2.3.0).
        ctx.stop = oc_tools::Stop::none();
        let files = self.files.clone();
        let diffs = self.diffs.clone();
        let this = self.this.clone();
        let hooks = self.hooks.clone();
        let stop = self.stop.clone();
        let tools = self.tools.clone();
        let direct = self.direct.tools.clone();
        // A durable full run journals the call: a re-run after a restart answers it from there, and a call that may
        // run again (`codemode: { idempotent }`) keeps what its before hook produced.
        let token = match &self.journal {
            None => None,
            Some(journal) => {
                let idempotent = found.as_ref().is_some_and(|(_, _, tool)| tool.options().idempotent);
                let digest = crate::codemode_journal::digest(input.as_ref().unwrap_or(&Value::Null));
                match journal.begin("tool", path, &digest, idempotent) {
                    crate::codemode_journal::Begin::Live(token) => Some(token),
                    crate::codemode_journal::Begin::Frozen | crate::codemode_journal::Begin::Diverged => {
                        return Box::pin(std::future::pending());
                    }
                    crate::codemode_journal::Begin::Replay(outcome) => {
                        return Box::pin(async move {
                            let (name, called, executed) = rejournaled(&outcome).map_err(ToolCallError::Failure)?;
                            if let Some(host) = this.upgrade() {
                                host.attach(row, shown.as_ref(), &executed);
                            }
                            let changed = crate::codemode_diffs::changes(&name, &called, &executed);
                            if !changed.is_empty() {
                                let mut collector = diffs.lock().unwrap();
                                for change in changed {
                                    collector.record(change);
                                }
                                drop(collector);
                                if let Some(host) = this.upgrade() {
                                    host.record(true);
                                }
                            }
                            let collected = output_files(&executed.content);
                            if !collected.is_empty() {
                                files.lock().unwrap().push(Collected { index, files: collected });
                            }
                            Ok(Some(result_value(&executed)))
                        });
                    }
                }
            }
        };
        Box::pin(async move {
            let Some((_, name, tool)) = found else {
                return Err(ToolCallError::failure("Execute context is unavailable"));
            };
            // The program sees the same failure text the model gets for a direct call (#60109); a defect such as
            // a declined permission ends the execution instead. A permission request a location reload cancelled
            // reaches the program as an error (2.6.4, #71748): the script's result says the location shut down.
            let fail = |e: ToolError| {
                if e.is_defect() && e.kind != oc_tools::tool::ToolErrorKind::LocationClosed {
                    let message = e.model_message();
                    stop.stop(e);
                    return ToolCallError::Failure(message);
                }
                ToolCallError::Failure(e.model_message())
            };
            let mut input = input.unwrap_or(Value::Null);
            let mut hooked = name.clone();
            match token.as_ref().and_then(|token| token.before.clone()) {
                // Run again after a restart: its before hook already ran, and produced this.
                Some(before) => {
                    hooked = before.tool;
                    input = before.input;
                }
                None => {
                    hooks.before(&mut hooked, &mut input, &ctx).await.map_err(fail)?;
                    if let Some(token) = &token {
                        token.record_before(&hooked, &input);
                    }
                }
            }
            let (name, tool) = renamed(&tools, &direct, name, tool, hooked).map_err(fail)?;
            let called = input.clone();
            let executed = run_tool(tool.as_ref(), &name, input, ctx, hooks.as_ref()).await;
            if let Some(token) = token {
                match &executed {
                    Ok(result) => token.finish(journaled(&name, &called, &Ok(result.clone()))),
                    // A defect ends the run: there is nothing to give a re-run.
                    Err(error) if error.is_defect() => drop(token),
                    Err(error) => token.finish(journaled(&name, &called, &Err(error.model_message()))),
                }
            }
            let executed = executed.map_err(fail)?;
            // The name the program called, so a namespaced tool that happens to be named edit or write records nothing.
            let changed = crate::codemode_diffs::changes(&name, &called, &executed);
            if !changed.is_empty() {
                let mut collector = diffs.lock().unwrap();
                for change in changed {
                    collector.record(change);
                }
                drop(collector);
                if let Some(host) = this.upgrade() {
                    host.record(true);
                }
            }
            let collected = output_files(&executed.content);
            if !collected.is_empty() {
                files.lock().unwrap().push(Collected { index, files: collected });
            }
            if let Some(host) = this.upgrade() {
                host.attach(row, shown.as_ref(), &executed);
            }
            Ok(Some(result_value(&executed)))
        })
    }
}

impl Host for ExecuteHost {
    fn call(&self, path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        self.call_row(None, path, input)
    }

    fn unlisted(&self, path: &str) -> Option<oc_codemode::host::Unlisted> {
        self.direct.unlisted(path)
    }

    fn call_invocation(&self, call: &ToolInvocation) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        self.call_row(Some(call.id), &call.name, call.input.clone())
    }

    fn tool_before(&self, call: &ToolInvocation) -> BoxFuture<'static, Result<(), ToolCallError>> {
        self.rows.tool_started(call);
        self.record(true);
        Box::pin(async { Ok(()) })
    }

    fn tool_after(&self, call: &ToolInvocation, result: &CallResult) {
        self.record(self.rows.settled(call.id, self.cancelled_as_interrupted(result)).is_some());
    }

    fn extension_before(&self, call: &ExtensionInvocation) -> BoxFuture<'static, Result<(), HostValue>> {
        // A Bun call shows as the file tool it stands in for (2.4.5).
        if call.extension == "bun" {
            if let Some(bun) = self.bun.get() {
                let (tool, input) = crate::codemode_bun::display(bun, &call.name, &call.args);
                self.rows.extension_row(call.id, tool, input);
                self.record(true);
            }
            return Box::pin(async { Ok(()) });
        }
        // `agent`, `agent.start` and `llm` show which global ran, and with what (2.4.5).
        if call.extension == "agents" {
            let input = crate::codemode_agents::display(&call.name, &call.args);
            self.rows.extension_row(call.id, call.name.clone(), input);
            self.record(true);
            return Box::pin(async { Ok(()) });
        }
        self.record(self.rows.extension_started(call).is_some());
        Box::pin(async { Ok(()) })
    }

    fn extension_after(&self, call: &ExtensionInvocation, result: &CallResult) {
        self.record(self.rows.settled(call.id, self.cancelled_as_interrupted(result)).is_some());
    }
}

impl ExecuteHost {
    /// A call the execution's cancellation ended is interrupted, whether the runtime sees the call fail or the
    /// execution end first (2.5.1, #68000).
    fn cancelled_as_interrupted<'a>(&self, result: &'a CallResult) -> &'a CallResult {
        static INTERRUPTED: CallResult = CallResult::Interrupted;
        match result {
            CallResult::Failure(_) if self.ctx.cancel.is_cancelled() => &INTERRUPTED,
            result => result,
        }
    }
}

/// Runs the `execute` tool: `{ code }` → `{ output, content, metadata }` like upstream `CodeModeTool.create`.
pub async fn execute(snapshot: &Snapshot, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
    execute_with(snapshot, input, ctx, Arc::new(NoHooks)).await
}

/// [`execute`] with plugin hooks around every nested tool call.
pub async fn execute_with(snapshot: &Snapshot, input: Value, ctx: ToolContext, hooks: Arc<dyn ExecuteHooks>) -> Result<ToolResult, ToolError> {
    execute_in(snapshot, input, ctx, hooks, None).await
}

/// Runs a prepared program until it ends, the call is cancelled, or a nested call stops it.
async fn run_prepared(
    runtime: &CodeMode,
    code: &str,
    cancel: &tokio_util::sync::CancellationToken,
    stop: &Stopper,
    host: &Arc<ExecuteHost>,
) -> Result<oc_codemode::codemode::ExecResult, ToolError> {
    tokio::select! {
        result = runtime.execute(code) => Ok(result),
        _ = cancel.cancelled() => {
            host.interrupt();
            Err(ToolError::interrupted())
        }
        _ = stop.token.cancelled() => {
            host.interrupt();
            let defect = stop.defect.lock().unwrap().take();
            Err(defect.unwrap_or_else(ToolError::declined))
        }
    }
}

/// [`execute_with`] where, with `full_codemode`, programs also get the experimental `path` global resolving against
/// `path` (the session's directory).
pub async fn execute_in(
    snapshot: &Snapshot,
    input: Value,
    ctx: ToolContext,
    hooks: Arc<dyn ExecuteHooks>,
    path: Option<String>,
) -> Result<ToolResult, ToolError> {
    execute_run(snapshot, input, ctx, hooks, path, None, None, None).await
}

/// What a run's `agent()`, `agent.start()` and `llm()` act through, with `codemode_agents`, and the durable run's ID
/// their children are marked with.
pub type Agents = (crate::codemode_agents::Setup, Option<String>);

/// What an `execute` call needs to run as a REPL cell (`codemode_repl`, 2.4.6): where the REPL saves its state.
#[derive(Clone)]
pub struct ReplUse {
    pub db: Option<oc_storage::Database>,
    pub repl: Arc<crate::codemode_repl::Repl>,
    /// The durable run's ID, which the cell runs under; a fresh `cmr_<id>` otherwise.
    pub run_id: Option<String>,
}

impl ReplUse {
    /// The process's REPLs, saving to `db`.
    pub fn new(db: Option<oc_storage::Database>) -> ReplUse {
        ReplUse { db, repl: crate::codemode_repl::global().clone(), run_id: None }
    }

    fn with_run(self, run_id: &str) -> ReplUse {
        ReplUse { run_id: Some(run_id.to_string()), ..self }
    }
}

/// [`execute_in`], with Code Mode agents when `agents` is given and the snapshot has them, and as a cell of the
/// session's REPL when `repl` is given and the snapshot has the REPL. A durable full run journals its calls in
/// `journal`, and when that journal holds a run saved before a restart, re-runs it from there.
#[allow(clippy::too_many_arguments)]
pub async fn execute_run(
    snapshot: &Snapshot,
    input: Value,
    ctx: ToolContext,
    hooks: Arc<dyn ExecuteHooks>,
    path: Option<String>,
    agents: Option<Agents>,
    repl: Option<ReplUse>,
    journal: Option<Arc<crate::codemode_journal::Journal>>,
) -> Result<ToolResult, ToolError> {
    let Some(code) = input.get("code").and_then(|c| c.as_str()).map(String::from) else {
        return Err(ToolError::new(
            "The execute tool was called with invalid arguments: expected { code: string }.".to_string(),
        ));
    };
    let files = Arc::new(Mutex::new(Vec::new()));
    let tools = Arc::new(
        snapshot
            .codemode
            .iter()
            .map(|(name, tool)| (qualified_name(tool.as_ref()), name.clone(), tool.clone()))
            .collect(),
    );
    let stop = Stopper::default();
    let host = Arc::new_cyclic(|this| ExecuteHost {
        tools,
        direct: Direct::of(snapshot),
        nested: Mutex::new(Vec::new()),
        ctx: ctx.clone(),
        hooks,
        rows: ProgressRows::new(),
        throttle: Mutex::new(Throttle::default()),
        calls: Mutex::new(0),
        files: files.clone(),
        diffs: Arc::new(Mutex::new(crate::codemode_diffs::Diffs::default())),
        stop: stop.clone(),
        this: this.clone(),
        bun: std::sync::OnceLock::new(),
        journal: journal.clone(),
    });
    // Full Code Mode's `Bun` global writes through the session's files and records its changes with the tools'.
    let bun = path.is_some().then(|| {
        let (decline, record) = (stop.clone(), Arc::downgrade(&host));
        let bun = crate::codemode_bun::BunHost::new(
            ctx.clone(),
            Box::new(move |error| decline.stop(error)),
            Box::new(move |change| {
                if let Some(host) = record.upgrade() {
                    host.diffs.lock().unwrap().record(change);
                    host.record(true);
                }
            }),
        );
        let _ = host.bun.set(bun.clone());
        bun
    });
    let checks = (
        fetch_authorize(ctx.clone(), stop.clone()),
        fetch_redirect_check(ctx.clone()),
        opencode_authorize(ctx.clone(), stop.clone()),
    );
    // The script's agents: a decline while one starts ends the execution like a declined tool call.
    let agents = agents.filter(|_| snapshot.agents).map(|(setup, run_id)| {
        let decline = stop.clone();
        crate::codemode_agents::Run::new(setup, ctx.clone(), run_id, Arc::new(move |error| decline.stop(error)))
    });
    let cancel = ctx.cancel.clone();
    // The program's calls stop showing on this call's row once it ends, however it ends.
    struct Unnest(Arc<ExecuteHost>);
    impl Drop for Unnest {
        fn drop(&mut self) {
            self.0.nested.lock().unwrap().clear();
        }
    }
    let _unnest = Unnest(host.clone());
    let repl = repl.filter(|_| snapshot.full && snapshot.repl);
    let result = if let Some(repl) = repl {
        // The REPL (2.4.6): the input blocks are taken out, and the rest runs as a cell of the session's interpreter,
        // whose parse failure is explained as a program's is.
        match oc_codemode::input_blocks::parse(&code) {
            Err(error) => oc_codemode::codemode::ExecResult::Failure { error, logs: None, truncated: false, tool_calls: Vec::new() },
            Ok(parsed) => {
                let extensions =
                    extensions(Some(checks), path, bun.as_ref(), agents.as_ref().map(|run| run.extension()), journal.as_ref());
                let runtime = crate::codemode_repl::Runtime::new(entries(snapshot), ExecutionLimits::default(), host.clone(), extensions);
                let inputs = parsed
                    .inputs
                    .as_ref()
                    .map(|inputs| Value::Object(inputs.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect()));
                let explain = parsed.clone();
                let cell = crate::codemode_repl::Cell {
                    db: repl.db.clone(),
                    session_id: ctx.session_id.clone(),
                    message_id: Some(ctx.message_id.clone()).filter(|id| !id.is_empty()),
                    run_id: repl.run_id.clone().unwrap_or_else(|| oc_schema::id::ascending("cmr")),
                    runtime,
                    mode_key: crate::codemode_repl::mode_key(snapshot.agents),
                    location: Some(ctx.directory.to_string_lossy().into_owned()),
                    subagent: Some(snapshot.subagent),
                    code: parsed.code,
                    bindings: program_bindings(&ctx.session_id, inputs, Vec::new()),
                    on_parse_error: Some(Box::new(move |error| oc_codemode::input_blocks::explain(&explain, error))),
                    journal: journal.clone(),
                };
                let result = tokio::select! {
                    result = repl.repl.run(cell) => Ok(result),
                    _ = cancel.cancelled() => {
                        host.interrupt();
                        Err(ToolError::interrupted())
                    }
                    _ = stop.token.cancelled() => {
                        host.interrupt();
                        let defect = stop.defect.lock().unwrap().take();
                        Err(defect.unwrap_or_else(ToolError::declined))
                    }
                };
                if let Some(run) = &agents {
                    run.finish().await;
                }
                result?
            }
        }
    } else {
        let runtime =
            runtime(snapshot, host.clone(), Some(checks), path, bun.as_ref(), agents.as_ref().map(|run| run.extension()), journal.as_ref());
        // Input blocks are taken out and bound as `inputs`, and the rest is checked to compile, in every mode (2.4.5).
        match oc_codemode::input_blocks::prepare(&code) {
        Err(error) => oc_codemode::codemode::ExecResult::Failure { error, logs: None, truncated: false, tool_calls: Vec::new() },
        Ok(prepared) => {
            let runtime = runtime.with_bindings(program_bindings(&ctx.session_id, prepared.inputs_value(), Vec::new()));
            let result = run_prepared(&runtime, &prepared.code, &cancel, &stop, &host).await;
            // However the script ends, its workers close and the agents it still waited on stop.
            if let Some(run) = &agents {
                run.finish().await;
            }
            result?
        }
        }
    };
    if let Some(defect) = stop.defect.lock().unwrap().take() {
        host.interrupt();
        return Err(defect);
    }
    host.drop_trailing();
    let tool_calls = host.rows.rows();
    let mut collected = std::mem::take(&mut *files.lock().unwrap());
    collected.sort_by_key(|c| c.index);
    let files: Vec<ExecuteFile> = collected.into_iter().flat_map(|c| c.files).collect();
    let value = execute_tool::output(&result, tool_calls.clone(), files);
    let mut content = vec![ToolContent::Text { text: value.output.clone() }];
    for file in &value.files {
        content.push(ToolContent::File {
            uri: format!("data:{};base64,{}", file.mime, file.data),
            mime: file.mime.clone(),
            name: file.name.clone(),
        });
    }
    let mut metadata = Metadata::new();
    // The rows with their calls' metadata, which the model's copy in `output` leaves out (2.5.1, #69288).
    metadata.insert("toolCalls".into(), serde_json::to_value(&tool_calls).unwrap_or(Value::Array(Vec::new())));
    if value.error == Some(true) {
        metadata.insert("error".into(), Value::Bool(true));
    }
    let changed = host.diffs.lock().unwrap().clone();
    if !changed.is_empty() {
        metadata.insert("files".into(), changed.to_json());
    }
    let output = serde_json::to_value(&value).unwrap_or(Value::Null);
    Ok(ToolResult { output: Some(output), content, metadata: Some(metadata) })
}


/// The host of an automation's code (`CodeModeTool.check`): nested calls get the ids `call_<messageID>_<n>`, run
/// through the plugin hooks, and see the declared output (or the joined text) like an `execute` call.
struct CheckHost {
    tools: Arc<Vec<(String, String, Arc<dyn Tool>)>>,
    ctx: ToolContext,
    hooks: Arc<dyn ExecuteHooks>,
    calls: Mutex<usize>,
    /// The `Unattended` rules in effect: nested calls run on the interpreter thread, outside the caller's task.
    unattended: Option<oc_schema::types::Ruleset>,
}

impl Host for CheckHost {
    fn call(&self, path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        let found = self.tools.iter().find(|(qualified, _, _)| qualified == path).cloned();
        let index = {
            let mut calls = self.calls.lock().unwrap();
            let index = *calls;
            *calls += 1;
            index
        };
        let mut ctx = self.ctx.clone();
        ctx.call_id = format!("call_{}_{index}", ctx.message_id);
        ctx.codemode = true;
        ctx.stop = oc_tools::Stop::none();
        let hooks = self.hooks.clone();
        let unattended = self.unattended.clone();
        let tools = self.tools.clone();
        let run = async move {
            let Some((_, name, tool)) = found else {
                return Err(ToolCallError::failure("Execute context is unavailable"));
            };
            let mut input = input.unwrap_or(Value::Null);
            let mut hooked = name.clone();
            let fail = |e: ToolError| ToolCallError::Failure(e.model_message());
            hooks.before(&mut hooked, &mut input, &ctx).await.map_err(fail)?;
            let (name, tool) = renamed(&tools, &[], name, tool, hooked).map_err(fail)?;
            let executed = run_tool(tool.as_ref(), &name, input, ctx, hooks.as_ref()).await.map_err(fail)?;
            Ok(Some(result_value(&executed)))
        };
        match unattended {
            Some(rules) => Box::pin(crate::permission::unattended(rules, run)),
            None => Box::pin(run),
        }
    }
}

/// The fetch checks of an automation's program, under the `Unattended` rules in effect: the interpreter runs them
/// outside the caller's task.
fn unattended_authorize(authorize: oc_codemode::web::Authorize, rules: Option<oc_schema::types::Ruleset>) -> oc_codemode::web::Authorize {
    match rules {
        None => authorize,
        Some(rules) => Arc::new(move |url: String, args: Vec<HostValue>| {
            Box::pin(crate::permission::unattended(rules.clone(), authorize(url, args))) as BoxFuture<'static, Result<(), HostValue>>
        }),
    }
}

fn unattended_api(check: oc_codemode::web::ApiAuthorize, rules: Option<oc_schema::types::Ruleset>) -> oc_codemode::web::ApiAuthorize {
    match rules {
        None => check,
        Some(rules) => Arc::new(move |url: String, method: String, path: String, args: Vec<HostValue>| {
            Box::pin(crate::permission::unattended(rules.clone(), check(url, method, path, args)))
                as BoxFuture<'static, Result<(), HostValue>>
        }),
    }
}

fn unattended_redirect(check: oc_codemode::web::CheckRedirect, rules: Option<oc_schema::types::Ruleset>) -> oc_codemode::web::CheckRedirect {
    match rules {
        None => check,
        Some(rules) => Arc::new(move |next: String, args: Vec<HostValue>, from: String| {
            Box::pin(crate::permission::unattended(rules.clone(), check(next, args, from))) as BoxFuture<'static, Result<(), HostValue>>
        }),
    }
}

/// `CodeModeTool.check`: runs one program over the snapshot's Code Mode tools alone, with no model step, binding
/// `bindings` as outer globals. Since 2.4.1 (#65236) the program has `fetch`, checked like an `execute` call's as
/// `call_<messageID>_execute`; it has no OpenCode API, so `opencode://` is unavailable.
pub async fn check(
    snapshot: &Snapshot,
    code: &str,
    bindings: Vec<(String, Value)>,
    limits: ExecutionLimits,
    ctx: ToolContext,
    hooks: Arc<dyn ExecuteHooks>,
) -> oc_codemode::codemode::ExecResult {
    let tools = Arc::new(
        snapshot
            .codemode
            .iter()
            .map(|(name, tool)| (qualified_name(tool.as_ref()), name.clone(), tool.clone()))
            .collect(),
    );
    let unattended = crate::permission::current_unattended();
    let session_id = ctx.session_id.clone();
    let mut execution = ctx.clone();
    execution.call_id = format!("call_{}_execute", ctx.message_id);
    let stop = Stopper::default();
    let fetch = oc_codemode::web::extension_full(
        Arc::new(oc_codemode::web::ReqwestClient::manual()),
        Some(unattended_authorize(fetch_authorize(execution.clone(), stop.clone()), unattended.clone())),
        Some(unattended_redirect(fetch_redirect_check(execution.clone()), unattended.clone())),
        None,
        Some(unattended_api(opencode_authorize(execution, stop.clone()), unattended.clone())),
    );
    // With `full_codemode` an automation's code gets full Code Mode's `path` and `Bun` globals too (2.4.5).
    let mut extensions = vec![fetch];
    let mut _bun = None;
    if snapshot.full {
        extensions.push(oc_codemode::path::extension(ctx.directory.to_string_lossy().into_owned()));
        let decline = stop.clone();
        let bun = crate::codemode_bun::BunHost::new(ctx.clone(), Box::new(move |error| decline.stop(error)), Box::new(|_| {}));
        extensions.push(crate::codemode_bun::extension(&bun));
        // The extension holds its host weakly; the run keeps it alive.
        _bun = Some(bun);
    }
    let host = Arc::new(CheckHost { tools, ctx, hooks, calls: Mutex::new(0), unattended });
    // Automation code is prepared as `execute` prepares it: input blocks are bound as `inputs` (2.4.5).
    let prepared = match oc_codemode::input_blocks::prepare(code) {
        Ok(prepared) => prepared,
        Err(error) => return oc_codemode::codemode::ExecResult::Failure { error, logs: None, truncated: false, tool_calls: Vec::new() },
    };
    let bindings = program_bindings(&session_id, prepared.inputs_value(), bindings);
    let runtime = match CodeMode::new(entries(snapshot), host, extensions, limits) {
        Ok(runtime) => runtime.with_bindings(bindings),
        Err(e) => {
            return oc_codemode::codemode::ExecResult::Failure {
                error: oc_codemode::interp::errors::Diagnostic::new(oc_codemode::interp::errors::DiagnosticKind::ExecutionFailure, e.to_string()),
                logs: None,
                truncated: false,
                tool_calls: Vec::new(),
            };
        }
    };
    runtime.execute(&prepared.code).await
}

/// What a full script started during a planned handoff fails with (2.4.6, #68168, #68400).
pub const RESTARTING: &str =
    "The server is restarting, so this Code Mode script was not started. Run it again after the restart.";

/// The `execute` tool over a request snapshot, so it runs through the same hooks and normalization as direct tools.
/// The flag is `full_codemode`, which gives programs the `path` global for the call's directory.
/// The execute tool: the request's snapshot, the hooks its calls run through, whether `full_codemode` is on, and
/// with it, for a call the model made, what its durable run needs.
pub struct ExecuteTool(
    pub Snapshot,
    pub Arc<dyn ExecuteHooks>,
    pub bool,
    pub Option<crate::codemode_runs::Durable>,
    /// With `codemode_agents`, what the script's `agent()` and `llm()` act through.
    pub Option<crate::codemode_agents::Setup>,
    /// With `codemode_repl`, where the session's REPL keeps its state.
    pub Option<ReplUse>,
);

#[async_trait::async_trait]
impl Tool for ExecuteTool {
    fn name(&self) -> &str {
        execute_tool::NAME
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        execute_definition(&self.0).unwrap_or_else(|| {
            ToolDefinition::new(
                execute_tool::NAME,
                execute_tool::description_with(self.0.full, self.0.repl, self.0.wait),
                execute_tool::input_schema_for(self.0.full),
            )
        })
    }
    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let path = self.2.then(|| ctx.directory.to_string_lossy().into_owned());
        // `start`: a planned handoff saves every running script and blocks new ones (2.4.6, #68168).
        if self.0.full && self.3.as_ref().is_some_and(|durable| durable.app.server_handoff.active()) {
            return Err(ToolError::new(RESTARTING));
        }
        // A direct call runs durably (`runDurable`); nested and Code Mode calls run the execute itself.
        let Some(durable) = self.3.as_ref().filter(|_| !ctx.codemode && ctx.parent_call_id.is_none()) else {
            let agents = self.4.clone().map(|setup| (setup, None));
            return execute_run(&self.0, input, ctx, self.1.clone(), path, agents, self.5.clone(), None).await;
        };
        // start: the run is registered under its ID, which the running part saves.
        let run_id = crate::codemode_runs::run_id(durable.job.as_deref());
        let (session_id, host) = (ctx.session_id.clone(), ctx.host.clone());
        // A job's run was saved as the job started (the runner), before its receipt.
        if durable.job.is_none() {
            host.tool_durable(&session_id, &ctx.message_id, &ctx.call_id, serde_json::json!({ "runID": run_id })).await;
        }
        // wait: the run settles here.
        let repl = self.5.clone().filter(|_| self.0.full && self.0.repl);
        self.durable_run(durable, &run_id, input, ctx, path, repl, crate::codemode_journal::Journal::new()).await
    }
}

impl ExecuteTool {
    /// `waitSaved`: runs the durable run `run_id`, journaled so a planned handoff can save it for the next server. One
    /// that ends without a result is cancelled, unless the handoff saved it (2.4.6: a handoff that could not save the
    /// run no longer leaves it for the next server). A re-run that goes another way than the run it replays is lost.
    async fn durable_run(
        &self,
        durable: &crate::codemode_runs::Durable,
        run_id: &str,
        input: Value,
        mut ctx: ToolContext,
        path: Option<String>,
        repl: Option<ReplUse>,
        journal: Arc<crate::codemode_journal::Journal>,
    ) -> Result<ToolResult, ToolError> {
        let session_id = ctx.session_id.clone();
        let cache = durable.app.global.cache.clone();
        ctx.cancel = ctx.cancel.child_token();
        let repl = repl.map(|repl| repl.with_run(run_id));
        let full = crate::codemode_runs::Full { journal: journal.clone(), input: input.clone(), cache: cache.clone(), repl: repl.is_some() };
        let _registered = crate::codemode_runs::register_full(run_id, &session_id, ctx.cancel.clone(), full);
        // A re-run that went another way stops at once rather than wait on calls that never start.
        let cancel = ctx.cancel.clone();
        let stop = journal.stop.clone();
        let _diverged = tokio::spawn(async move {
            stop.cancelled().await;
            cancel.cancel();
        })
        .abort_handle();
        struct Abort(tokio::task::AbortHandle);
        impl Drop for Abort {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _diverged = Abort(_diverged);
        let agents = self.4.clone().map(|setup| (setup, Some(run_id.to_string())));
        let replaying = journal.recorder.replaying_now();
        let result = execute_run(&self.0, input, ctx, self.1.clone(), path, agents, repl, Some(journal.clone())).await;
        // A run a handoff saved belongs to the next server, which re-runs it: however it ended here (a call in flight
        // answering as it stopped), that isn't its result, and its job waits for the handoff's outcome.
        if crate::codemode_runs::saved_run(run_id) {
            return Err(ToolError::interrupted());
        }
        if replaying && result.is_ok() {
            journal.check_spent();
        }
        if let Some(reason) = journal.diverged() {
            tracing::warn!(runID = run_id, reason = %reason, "a resumed Code Mode script went another way than before the restart");
            crate::codemode_runs::cancel(&cache, run_id, &session_id);
            return Err(ToolError::new(crate::codemode_runs::lost(run_id)));
        }
        if result.is_err() && !crate::codemode_runs::saved_run(run_id) {
            crate::codemode_runs::cancel(&cache, run_id, &session_id);
        }
        result
    }

    /// Re-runs the durable run `run_id` a handoff saved before a restart (`resume` + `waitSaved`): from the start, with
    /// its journaled calls answered from the journal, live from the first call it doesn't hold. A REPL cell re-runs on
    /// the saved REPL state it started from, and is lost when that state changed since.
    pub async fn resume(&self, run_id: &str, state: crate::codemode_runs::State, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let Some(durable) = self.3.as_ref() else { return Err(ToolError::new(crate::codemode_runs::lost(run_id))) };
        let path = self.2.then(|| ctx.directory.to_string_lossy().into_owned());
        let journal = crate::codemode_journal::Journal::resume(state.journal);
        // A cell re-runs as a cell, on the REPL state it started from; a script as a script.
        let repl = match &state.repl {
            None => None,
            Some(base) => {
                let repl = self.5.clone().filter(|_| self.0.full && self.0.repl);
                let current = repl.as_ref().and_then(|repl| repl.repl.base(repl.db.as_ref(), &ctx.session_id));
                if current.as_ref() != Some(base) {
                    crate::codemode_runs::cancel(&durable.app.global.cache, run_id, &ctx.session_id);
                    return Err(ToolError::new(crate::codemode_runs::lost(run_id)));
                }
                repl
            }
        };
        // The saved run is spent once resumed; a later handoff saves a new one.
        crate::codemode_snapshots::Store::new(&durable.app.global.cache).remove(run_id);
        self.durable_run(durable, run_id, state.input, ctx, path, repl, journal).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A journaled call answers its re-run with the metadata it ran with, so the resumed script's row carries the same
    /// metadata (a read's `truncated`) as the row the first server showed (2.5.1, #69288).
    #[test]
    fn a_journaled_call_keeps_its_metadata_for_the_rerun() {
        let mut metadata = Metadata::new();
        metadata.insert("truncated".into(), json!(true));
        let result = ToolResult { output: Some(json!("body")), content: vec![ToolContent::Text { text: "body".into() }], metadata: Some(metadata.clone()) };
        let outcome = journaled("read", &json!({ "filePath": "a.txt" }), &Ok(result));
        // As the saved run's file keeps it.
        let outcome: Value = serde_json::from_str(&outcome.to_string()).unwrap();
        let (name, called, executed) = rejournaled(&outcome).unwrap();
        assert_eq!(name, "read");
        assert_eq!(called, json!({ "filePath": "a.txt" }));
        assert_eq!(executed.metadata, Some(metadata));
        assert_eq!(executed.output, Some(json!("body")));
        // A call without metadata replays without any, and a failure as the failure.
        let bare = journaled("read", &Value::Null, &Ok(ToolResult { output: None, content: Vec::new(), metadata: None }));
        assert_eq!(rejournaled(&bare).unwrap().2.metadata, None);
        assert_eq!(rejournaled(&journaled("read", &Value::Null, &Err("boom".into()))).unwrap_err(), "boom");
    }
}
