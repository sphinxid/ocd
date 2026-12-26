//! `opencode acp` — Agent Client Protocol over stdio (`cli/src/acp/*.ts`, spec 01 §14).
//!
//! Newline-delimited JSON-RPC 2.0 on stdin/stdout, mapped onto the HTTP API of a private
//! standalone server. Implemented: initialize/authenticate, session new/load/list/delete/resume/
//! close/fork/set_config_option/set_mode/prompt, `session/cancel` and `$/cancel_request`,
//! catalog + config options, the event fold (text, reasoning, tools, retries, compaction, child
//! sessions), permission requests, form elicitation, usage updates, history replay, additional
//! directories, MCP registration and the JSON-RPC error mapping.
//! File diffs on permission requests and completed edit/patch calls (`acp/permission.ts`).
//! After the prompt's response the session's event subscription stays open and a background consumer keeps
//! streaming it until the next prompt takes it over (`turn.ts` `handoff`/`followBackground`, 2.6.7): child updates and
//! asks, and every turn that wakes the session (subagent reports, shell notices, MCP events, media completions). A
//! registry of pending asks per subscription holds a prompt's response only for its own tool calls' asks; only the
//! closest attached listener asks a descendant's permissions and forms, once (2.6.7, #74441).

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use base64::Engine;
use oc_util::Global;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use oc_tools::jsdiff;
use oc_tools::patch::Hunk;

use crate::cli::parse::Input;
use crate::client::{Client, ClientError, EventStream, Req};
use crate::connection::Standalone;

const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const AUTH_METHOD_ID: &str = "opencode-login";
const CHILD_UPDATE_METHOD: &str = "opencode/session/child_update";
const DIRECTORIES_KEY: &str = "opencode.acp.additionalDirectories";
const UNSHOWN_QUESTION: &str = "The question couldn't be shown to the user in this client. Continue without an answer: make reasonable assumptions and state them, or ask the user in your reply if you can't proceed.";

// ---------------------------------------------------------------------------------------------
// errors (`acp/error.ts`)

#[derive(Debug, Clone)]
pub struct AcpError {
    pub code: i64,
    pub message: String,
    pub data: Value,
}

impl AcpError {
    fn invalid_params(detail: impl Into<String>, data: Value) -> Self {
        AcpError { code: -32602, message: format!("Invalid params: {}", detail.into()), data }
    }
    fn internal(detail: impl Into<String>, data: Value) -> Self {
        AcpError { code: -32603, message: format!("Internal error: {}", detail.into()), data }
    }
    fn session_not_found(id: &str) -> Self {
        Self::invalid_params(format!("session not found: {id}"), json!({"sessionId": id}))
    }
    fn invalid_request(message: &str, field: Option<&str>) -> Self {
        Self::invalid_params(message, field.map(|f| json!({"field": f})).unwrap_or(json!({})))
    }
    fn server_unavailable() -> Self {
        Self::internal("OpenCode server is unavailable", json!({"errorName": "ServerUnavailable"}))
    }
    fn defect() -> Self {
        tracing::warn!("ACP request failed");
        Self::internal("Internal service failure", json!({"errorName": "Error"}))
    }
    fn service_failure(safe: &str, service: Option<&str>, name: Option<&str>) -> Self {
        let mut data = Map::new();
        if let Some(s) = service {
            data.insert("service".into(), json!(s));
        }
        if let Some(n) = name {
            data.insert("errorName".into(), json!(n));
        }
        // An exhausted provider quota gets its own code and the bare message (2.6.7, #73743).
        if service == Some("session") && name == Some("provider.quota") {
            return AcpError { code: -32003, message: safe.to_string(), data: Value::Object(data) };
        }
        Self::internal(safe, Value::Object(data))
    }
    /// A session error's provider `status` and `retryAfterMs`, when it has them (2.4.3, #65520).
    fn with_retry_hints(mut self, error: &Value) -> Self {
        for key in ["status", "retryAfterMs"] {
            if let Some(n) = error.get(key).filter(|v| v.is_number())
                && let Some(data) = self.data.as_object_mut()
            {
                data.insert(key.into(), n.clone());
            }
        }
        self
    }
    fn auth_required() -> Self {
        AcpError { code: -32000, message: "Authentication required: provider authentication required".into(), data: json!({}) }
    }
    fn method_not_found(method: &str) -> Self {
        AcpError { code: -32601, message: format!("\"Method not found\": {method}"), data: json!({"method": method}) }
    }
    fn invalid_config(id: &str) -> Self {
        Self::invalid_params(format!("unknown config option: {id}"), json!({"configId": id}))
    }
    fn invalid_model(provider: &str, model: &str) -> Self {
        Self::invalid_params(format!("model not found: {model}"), json!({"providerId": provider, "modelId": model}))
    }
    fn invalid_effort(effort: &str) -> Self {
        Self::invalid_params(format!("effort not found: {effort}"), json!({"effort": effort}))
    }
    fn invalid_mode(mode: &str) -> Self {
        Self::invalid_params(format!("mode not found: {mode}"), json!({"mode": mode}))
    }
    fn reloadable(&self) -> bool {
        self.code == -32602
            && (self.message.contains("model not found") || self.message.contains("effort not found") || self.message.contains("mode not found"))
    }
}

/// `ACPClient.classify`
fn classify(e: ClientError) -> AcpError {
    if e.is_transport() || matches!(&e, ClientError::Client { reason: "MalformedResponse", .. }) {
        return AcpError::server_unavailable();
    }
    let body = e.body().cloned().unwrap_or(Value::Null);
    match e.tag() {
        Some("SessionNotFoundError") => AcpError::session_not_found(body.get("sessionID").and_then(Value::as_str).unwrap_or("")),
        Some("InvalidRequestError") => {
            AcpError::invalid_request(body.get("message").and_then(Value::as_str).unwrap_or(""), body.get("field").and_then(Value::as_str))
        }
        Some("InvalidCursorError") => AcpError::invalid_request(body.get("message").and_then(Value::as_str).unwrap_or(""), Some("cursor")),
        Some("CommandNotFoundError") => AcpError::invalid_request(body.get("message").and_then(Value::as_str).unwrap_or(""), Some("prompt")),
        // The message is the command's own, such as its usage, so the client shows it instead of a generic failure.
        Some("CommandExecutionError") => {
            AcpError::service_failure(body.get("message").and_then(Value::as_str).unwrap_or(""), Some("command"), Some("CommandExecutionError"))
        }
        _ => AcpError::defect(),
    }
}

type R<T> = Result<T, AcpError>;

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

// ---------------------------------------------------------------------------------------------
// connection

struct Conn {
    out: Mutex<Box<dyn Write + Send>>,
    next_id: AtomicI64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, Value>>>>,
}

impl Conn {
    fn send(&self, v: &Value) {
        let mut out = self.out.lock();
        let _ = out.write_all(format!("{v}\n").as_bytes());
        let _ = out.flush();
    }
    fn notify(&self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }
    fn update(&self, session: &str, update: Value) {
        self.notify("session/update", json!({"sessionId": session, "update": update}));
    }
    fn request(&self, method: &str, params: Value) -> (i64, oneshot::Receiver<Result<Value, Value>>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().insert(id, tx);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        (id, rx)
    }
    fn cancel_request(&self, id: i64) {
        self.pending.lock().remove(&id);
        self.notify("$/cancel_request", json!({"requestId": id}));
    }
    fn respond(&self, id: &Value, result: R<Value>) {
        match result {
            Ok(v) => self.send(&json!({"jsonrpc": "2.0", "id": id, "result": v})),
            Err(e) => self.send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message, "data": e.data}})),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// paths & directories (`acp/directories.ts`)

/// `path.resolve(FSUtil.windowsPath(p))` against the process directory.
fn node_resolve(p: &str) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    oc_tools::util::resolve(&cwd, &oc_tools::file_access::windows_path(p)).display().to_string()
}

/// `FSUtil.resolve`: [`node_resolve`], then the real path when there is one.
fn fs_resolve(p: &str) -> String {
    let abs = node_resolve(p);
    oc_util::fs::canonicalize(&abs).map(|c| c.display().to_string()).unwrap_or(abs)
}

/// `absolutePath` (`acp/tool.ts`): `path.resolve(cwd, p)` unless `p` is absolute already.
fn absolutize(p: &str, cwd: &str) -> String {
    if std::path::Path::new(p).has_root() {
        return p.to_string();
    }
    oc_tools::util::resolve(std::path::Path::new(cwd), p).display().to_string()
}

fn parse_cwd(cwd: &Value) -> R<String> {
    let c = cwd.as_str().unwrap_or("");
    if c.is_empty() || !std::path::Path::new(c).has_root() {
        return Err(AcpError::invalid_request(&format!("cwd must be an absolute path: {c}"), Some("cwd")));
    }
    Ok(c.to_string())
}

fn parse_directories(cwd: &Value, dirs: Option<&Value>) -> R<(String, Vec<String>)> {
    let cwd = parse_cwd(cwd)?;
    let mut out: Vec<String> = vec![];
    for d in dirs.and_then(Value::as_array).cloned().unwrap_or_default() {
        let d = d.as_str().unwrap_or("").to_string();
        if d.is_empty() || !std::path::Path::new(&d).has_root() || d.contains('*') || d.contains('?') {
            return Err(AcpError::invalid_params(
                format!("additional directory must be an absolute path without glob characters: {d}"),
                json!({"additionalDirectory": d}),
            ));
        }
        let n = node_resolve(&d);
        if !out.contains(&n) {
            out.push(n);
        }
    }
    let root = fs_resolve(&cwd);
    out.retain(|d| fs_resolve(d) != root);
    Ok((cwd, out))
}

fn directory_rules(dirs: &[String]) -> Vec<Value> {
    let mut rules = vec![];
    for d in dirs {
        let mut paths = vec![d.clone()];
        let real = fs_resolve(d);
        if !paths.contains(&real) {
            paths.push(real);
        }
        for p in paths {
            rules.push(json!({"action": "external_directory", "resource": std::path::Path::new(&p).join("*").display().to_string(), "effect": "allow"}));
        }
    }
    rules
}

/// `mcpConfig(server)`: an ACP MCP server as the config core adds.
fn mcp_config(server: &Value) -> Value {
    let pairs = |k: &str, kk: &str| -> Map<String, Value> {
        server.get(k).and_then(Value::as_array).map(|a| a.iter().map(|e| (s(e, "name").to_string(), e.get(kk).cloned().unwrap_or(Value::Null))).collect()).unwrap_or_default()
    };
    if server.get("type").is_some() {
        json!({"type": "remote", "url": server.get("url"), "headers": pairs("headers", "value"), "oauth": false})
    } else {
        let mut cmd = vec![server.get("command").cloned().unwrap_or(Value::Null)];
        cmd.extend(server.get("args").and_then(Value::as_array).cloned().unwrap_or_default());
        json!({"type": "local", "command": cmd, "environment": pairs("env", "value")})
    }
}

fn listed_directories(session: &Value) -> Vec<String> {
    session
        .pointer(&format!("/metadata/{}", DIRECTORIES_KEY.replace('/', "~1")))
        .and_then(Value::as_array)
        .filter(|a| a.iter().all(Value::is_string))
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// catalog & config options (`acp/catalog.ts`, `acp/config-option.ts`)

#[derive(Clone, Debug, Default, PartialEq)]
struct Catalog {
    models: Vec<Value>,
    default_model: Value,
    modes: Vec<Value>,
    default_mode: String,
    commands: Vec<Value>,
    /// Skills whose ID no command or built-in command already claims (2.4.3).
    skills: Vec<Value>,
    /// Provider ID → display name, for the model option names (2.4.3).
    provider_names: HashMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Selection {
    model: Option<Value>,
    mode: Option<String>,
}

fn variant_ids(model: &Value) -> Vec<String> {
    model.get("variants").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.get("id").and_then(Value::as_str).map(String::from)).collect()).unwrap_or_default()
}

fn find_model<'a>(catalog: &'a Catalog, provider: &str, id: &str) -> Option<&'a Value> {
    catalog.models.iter().find(|m| s(m, "providerID") == provider && s(m, "id") == id)
}

fn select_variant(v: Option<&str>, variants: &[String]) -> String {
    match v {
        None | Some("") | Some("default") => "default".into(),
        Some(v) if variants.iter().any(|x| x == v) => v.into(),
        _ if variants.iter().any(|x| x == "default") => "default".into(),
        _ => variants.first().cloned().unwrap_or_else(|| "default".into()),
    }
}

fn effort_name(v: &str) -> String {
    v.split(['_', '-'])
        .map(|p| {
            let mut c = p.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn config_options(catalog: &Catalog, sel: &Selection) -> Value {
    let model = sel.model.clone().unwrap_or_else(|| catalog.default_model.clone());
    let mut models = catalog.models.clone();
    models.sort_by(|a, b| s(a, "providerID").cmp(s(b, "providerID")).then(crate::term::locale_cmp(s(a, "name"), s(b, "name"))));
    let mut options = vec![json!({
        "id": "model", "name": "Model", "category": "model", "type": "select",
        "currentValue": format!("{}/{}", s(&model, "providerID"), s(&model, "id")),
        "options": models.iter().map(|m| {
            let provider = catalog.provider_names.get(s(m, "providerID")).map(String::as_str).unwrap_or(s(m, "providerID"));
            json!({"value": format!("{}/{}", s(m, "providerID"), s(m, "id")), "name": format!("{provider} / {}", s(m, "name"))})
        }).collect::<Vec<_>>(),
    })];
    if let Some(current) = find_model(catalog, s(&model, "providerID"), s(&model, "id")) {
        let variants = variant_ids(current);
        if !variants.is_empty() {
            let mut values = variants.clone();
            if !values.iter().any(|v| v == "default") {
                values.push("default".into());
            }
            options.push(json!({
                "id": "effort", "name": "Effort", "description": "Available effort levels for this model", "category": "thought_level", "type": "select",
                "currentValue": select_variant(model.get("variant").and_then(Value::as_str), &variants),
                "options": values.iter().map(|v| json!({"value": v, "name": effort_name(v)})).collect::<Vec<_>>(),
            }));
        }
    }
    options.push(json!({
        "id": "mode", "name": "Session Mode", "category": "mode", "type": "select",
        "currentValue": sel.mode.clone().unwrap_or_else(|| catalog.default_mode.clone()),
        "options": catalog.modes.iter().map(|m| {
            let mut o = json!({"value": m.get("id"), "name": m.get("name")});
            if let Some(d) = m.get("description").and_then(Value::as_str).filter(|d| !d.is_empty()) { o["description"] = json!(d); }
            o
        }).collect::<Vec<_>>(),
    }));
    Value::Array(options)
}

fn available_commands(catalog: &Catalog) -> Value {
    let mut list: Vec<Value> = catalog.commands.iter().map(|c| json!({"name": c.get("name"), "description": c.get("description").and_then(Value::as_str).unwrap_or("")})).collect();
    list.push(json!({"name": "compact", "description": "Compact the session"}));
    list.extend(catalog.skills.iter().map(|k| json!({"name": k.get("id"), "description": k.get("description").and_then(Value::as_str).unwrap_or("")})));
    Value::Array(list)
}

#[derive(Clone, Debug, PartialEq)]
enum Change {
    Model(Value),
    Mode(String),
}

impl Change {
    fn same_kind(&self, other: &Change) -> bool {
        matches!((self, other), (Change::Model(_), Change::Model(_)) | (Change::Mode(_), Change::Mode(_)))
    }
    /// `sameChange`
    fn same(&self, other: &Change) -> bool {
        self.same_kind(other) && other.held_by(&self.apply_to(&Selection::default()))
    }
    /// `holds(selection, change)`: the selection has this value already. Core treats a missing variant as the default
    /// one.
    fn held_by(&self, sel: &Selection) -> bool {
        match self {
            Change::Model(m) => sel.model.as_ref().is_some_and(|c| {
                let variant = |v: &Value| v.get("variant").and_then(Value::as_str).unwrap_or("default").to_string();
                c.get("providerID") == m.get("providerID") && c.get("id") == m.get("id") && variant(c) == variant(m)
            }),
            Change::Mode(mode) => sel.mode.as_deref() == Some(mode.as_str()),
        }
    }
    fn apply_to(&self, sel: &Selection) -> Selection {
        let mut next = sel.clone();
        match self {
            Change::Model(m) => next.model = Some(m.clone()),
            Change::Mode(mode) => next.mode = Some(mode.clone()),
        }
        next
    }
    /// `field(selection, change)` merged into `into`: the value `from` has for the setting this change switches.
    fn restore(&self, into: &mut Selection, from: &Selection) {
        match self {
            Change::Model(_) => into.model = from.model.clone(),
            Change::Mode(_) => into.mode = from.mode.clone(),
        }
    }
}

fn resolve_change(catalog: &Catalog, sel: &Selection, config: &str, value: &str) -> R<Change> {
    let current = sel.model.clone().unwrap_or_else(|| catalog.default_model.clone());
    match config {
        "model" => {
            let advertised = |p: &str, i: &str| find_model(catalog, p, i).is_some();
            let (provider, id, variant) = if let Some((p, i)) = value.split_once('/').filter(|(p, i)| advertised(p, i)) {
                (p.to_string(), i.to_string(), None)
            } else if let Some((prefix, suffix)) = value.rsplit_once('/').and_then(|(pre, suf)| {
                let (p, i) = pre.split_once('/')?;
                find_model(catalog, p, i).filter(|m| variant_ids(m).iter().any(|v| v == suf)).map(|_| (pre.to_string(), suf.to_string()))
            }) {
                let (p, i) = prefix.split_once('/').unwrap();
                (p.to_string(), i.to_string(), Some(suffix))
            } else {
                match value.split_once('/') {
                    Some((p, i)) => (p.to_string(), i.to_string(), None),
                    None => (value.to_string(), String::new(), None),
                }
            };
            let model = find_model(catalog, &provider, &id).ok_or_else(|| AcpError::invalid_model(&provider, value))?;
            let variants = variant_ids(model);
            if let Some(v) = &variant
                && !variants.contains(v)
            {
                return Err(AcpError::invalid_effort(v));
            }
            let variant = variant.or_else(|| {
                let cv = current.get("variant").and_then(Value::as_str)?;
                (s(&current, "providerID") == provider && s(&current, "id") == id && (cv == "default" || variants.iter().any(|x| x == cv))).then(|| cv.to_string())
            });
            let mut m = json!({"providerID": provider, "id": id});
            if let Some(v) = variant {
                m["variant"] = json!(v);
            }
            Ok(Change::Model(m))
        }
        "effort" => {
            let model = find_model(catalog, s(&current, "providerID"), s(&current, "id")).ok_or_else(|| AcpError::invalid_effort(value))?;
            if value != "default" && !variant_ids(model).iter().any(|v| v == value) {
                return Err(AcpError::invalid_effort(value));
            }
            let mut m = json!({"providerID": current.get("providerID"), "id": current.get("id")});
            m["variant"] = json!(value);
            Ok(Change::Model(m))
        }
        "mode" => {
            if !catalog.modes.iter().any(|m| s(m, "id") == value) {
                return Err(AcpError::invalid_mode(value));
            }
            Ok(Change::Mode(value.into()))
        }
        other => Err(AcpError::invalid_config(other)),
    }
}

// ---------------------------------------------------------------------------------------------
// tools (`acp/tool.ts`)

fn canonical(name: &str) -> String {
    let n = name.to_lowercase();
    crate::run::canonical_tool_name(&n).to_string()
}

fn tool_kind(name: &str) -> &'static str {
    match canonical(name).as_str() {
        "shell" => "execute",
        "webfetch" => "fetch",
        "edit" | "patch" | "write" => "edit",
        "grep" | "glob" | "context" | "context7_resolve_library_id" | "context7_get_library_docs" => "search",
        "read" => "read",
        "subagent" => "think",
        _ => "other",
    }
}

/// `patchHunks(input)`: the parsed `patchText`, or nothing when it doesn't parse.
fn patch_hunks(input: &Value) -> Vec<Hunk> {
    let Some(text) = input.get("patchText").and_then(Value::as_str).filter(|t| !t.is_empty()) else { return vec![] };
    oc_tools::patch::parse(text).unwrap_or_default()
}

fn locations(name: &str, input: &Value, cwd: &str) -> Value {
    let str_of = |k: &str| input.get(k).and_then(Value::as_str).map(String::from);
    let values: Vec<String> = match canonical(name).as_str() {
        "shell" => vec![str_of("workdir").or_else(|| str_of("cwd")).unwrap_or_else(|| cwd.to_string())],
        "read" | "edit" | "write" => str_of("path").or_else(|| str_of("filePath")).into_iter().collect(),
        "patch" => patch_hunks(input)
            .into_iter()
            .flat_map(|h| match h {
                Hunk::Update { path, move_path, .. } => std::iter::once(path).chain(move_path).collect::<Vec<_>>(),
                h => vec![h.path().to_string()],
            })
            .collect(),
        "external_directory" => str_of("filepath").into_iter().collect(),
        "grep" | "glob" | "context" | "context7_resolve_library_id" | "context7_get_library_docs" => str_of("path").into_iter().collect(),
        _ => vec![],
    };
    let mut seen = vec![];
    for v in values.into_iter().filter(|v| !v.is_empty()) {
        let a = absolutize(&v, cwd);
        if !seen.contains(&a) {
            seen.push(a);
        }
    }
    Value::Array(seen.into_iter().map(|p| json!({"path": p})).collect())
}

fn tool_title(name: &str, input: &Value, fallback: Option<&str>) -> String {
    if canonical(name) == "shell" {
        return input
            .get("command")
            .and_then(Value::as_str)
            .or_else(|| input.get("cmd").and_then(Value::as_str))
            .or(fallback)
            .unwrap_or(name)
            .to_string();
    }
    fallback.filter(|f| !f.is_empty()).unwrap_or(name).to_string()
}

fn raw_input(name: &str, input: &Value, cwd: &str) -> Value {
    if canonical(name) != "shell" || input.get("cwd").is_some_and(|v| !v.is_null() && v != "") || input.get("workdir").is_some_and(|v| !v.is_null() && v != "") {
        return input.clone();
    }
    let mut o = input.as_object().cloned().unwrap_or_default();
    o.insert("cwd".into(), json!(cwd));
    Value::Object(o)
}

fn pending_tool_call(id: &str, name: &str, input: &Value, title: Option<&str>, cwd: &str) -> Value {
    json!({"toolCallId": id, "name": name, "title": tool_title(name, input, title), "kind": tool_kind(name), "status": "pending", "locations": locations(name, input, cwd), "rawInput": raw_input(name, input, cwd)})
}

fn running_update(id: &str, name: &str, input: &Value, cwd: &str) -> Value {
    json!({"toolCallId": id, "status": "in_progress", "kind": tool_kind(name), "title": tool_title(name, input, None), "locations": locations(name, input, cwd), "rawInput": raw_input(name, input, cwd)})
}

fn tool_content(content: &Value) -> Vec<Value> {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^data:([^;,]+)(?:;[^,]*)*;base64,(.*)$").unwrap());
    content
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|p| {
            if s(p, "type") == "text" {
                return Some(json!({"type": "content", "content": {"type": "text", "text": s(p, "text")}}));
            }
            let c = RE.captures(s(p, "uri"))?;
            let mime = c.get(1)?.as_str();
            let data = c.get(2)?.as_str();
            mime.starts_with("image/").then(|| json!({"type": "content", "content": {"type": "image", "mimeType": mime, "data": data}}))
        })
        .collect()
}

fn completed_update(id: &str, name: &str, input: &Value, content: &Value, metadata: Option<&Value>, cwd: &str) -> Value {
    let normalized = tool_content(content);
    let first_text = content.as_array().and_then(|a| a.iter().find(|p| s(p, "type") == "text")).map(|p| s(p, "text").to_string());
    let read = if canonical(name) == "read" { first_text.as_deref().and_then(crate::run::read_display_text) } else { None };
    let is_image = |p: &Value| p.pointer("/content/type").and_then(Value::as_str) == Some("image");
    let images: Vec<Value> = normalized.iter().filter(|p| is_image(p)).cloned().collect();
    let mut all: Vec<Value> = match read {
        Some(r) => vec![json!({"type": "content", "content": {"type": "text", "text": r}})],
        None => normalized.iter().filter(|p| !is_image(p)).cloned().collect(),
    };
    all.extend(images);
    let mut raw = Map::new();
    if let Some(m) = metadata {
        raw.insert("metadata".into(), m.clone());
    }
    json!({"toolCallId": id, "status": "completed", "locations": locations(name, input, cwd), "content": all, "rawOutput": raw})
}

fn error_update(id: &str, name: &str, input: &Value, content: &Value, metadata: Option<&Value>, error: &str, cwd: &str) -> Value {
    let mut c = tool_content(content);
    c.push(json!({"type": "content", "content": {"type": "text", "text": error}}));
    let mut raw = Map::new();
    if let Some(m) = metadata {
        raw.insert("metadata".into(), m.clone());
    }
    raw.insert("error".into(), json!(error));
    json!({"toolCallId": id, "status": "failed", "kind": tool_kind(name), "title": tool_title(name, input, None), "locations": locations(name, input, cwd), "rawInput": raw_input(name, input, cwd), "content": c, "rawOutput": raw})
}

// ---------------------------------------------------------------------------------------------
// file diffs (`acp/permission.ts`: `withCompletedDiffs`, `permissionPreviews`)

/// A `{type: "diff", path, oldText, newText}` tool-call content item.
fn diff_item(path: &str, old_text: Option<&str>, new_text: &str) -> Value {
    json!({"type": "diff", "path": path, "oldText": old_text, "newText": new_text})
}

struct FileInfo {
    file: String,
    patch: String,
    status: String,
}

/// `Schema.decodeUnknownOption(Schema.Array(FileDiff.Info))(metadata?.files)`: every entry must
/// decode, or there are none.
fn decode_files(metadata: Option<&Value>) -> Vec<FileInfo> {
    let count = |v: Option<&Value>| v.and_then(Value::as_f64).is_some_and(|n| n.is_finite() && n >= 0.0 && n.fract() == 0.0);
    let Some(files) = metadata.and_then(|m| m.get("files")).and_then(Value::as_array) else { return vec![] };
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let (Some(file), Some(patch), Some(status)) = (f.get("file").and_then(Value::as_str), f.get("patch").and_then(Value::as_str), f.get("status").and_then(Value::as_str)) else {
            return vec![];
        };
        if !count(f.get("additions")) || !count(f.get("deletions")) || !["added", "deleted", "modified"].contains(&status) {
            return vec![];
        }
        out.push(FileInfo { file: file.into(), patch: patch.into(), status: status.into() });
    }
    out
}

/// `Bun.file(path).text()`.
fn read_text(path: &str) -> Option<String> {
    std::fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `withCompletedDiffs(update, source, cwd)`: appends a diff per changed file in the completed
/// tool's `metadata.files`, rebuilding the old text by reversing the recorded patch against the
/// file as it is now.
fn with_completed_diffs(mut update: Value, tool_name: &str, input: &Value, metadata: Option<&Value>, cwd: &str) -> Value {
    if s(&update, "sessionUpdate") != "tool_call_update" {
        return update;
    }
    // A script lists each change it made, some without a diff, and the same file more than once; rebuilding them from
    // the file on disk would show its final text for every change.
    if canonical(tool_name) == "execute" {
        return update;
    }
    let hunks = if canonical(tool_name) == "patch" { patch_hunks(input) } else { vec![] };
    let diffs: Vec<Value> = decode_files(metadata).iter().filter_map(|f| completed_diff(f, &hunks, cwd)).collect();
    if diffs.is_empty() {
        return update;
    }
    match update.get_mut("content").and_then(Value::as_array_mut) {
        Some(content) => content.extend(diffs),
        None => update["content"] = Value::Array(diffs),
    }
    update
}

fn completed_diff(file: &FileInfo, hunks: &[Hunk], cwd: &str) -> Option<Value> {
    let path = absolutize(&file.file, cwd);
    let new_text = if file.status == "deleted" { String::new() } else { read_text(&path)? };
    if file.status == "added" {
        return Some(diff_item(&path, None, &new_text));
    }
    let recorded = jsdiff::parse_patch(&file.patch).ok()?.into_iter().next()?;
    if let Some(old_text) = jsdiff::apply_patch(&new_text, &jsdiff::reverse_patch(&recorded)) {
        return Some(diff_item(&path, Some(&old_text), &new_text));
    }
    // Core trims indentation from patch-tool diffs, so rebuild those from its hunks and keep them if the ranges agree.
    let hunk = hunks.iter().find(|h| matches!(h, Hunk::Update { path: p, move_path, .. } if absolutize(move_path.as_deref().unwrap_or(p), cwd) == path));
    let Some(Hunk::Update { path: hunk_path, chunks, .. }) = hunk else { return None };
    if chunks.iter().any(|c| c.old_lines.is_empty() || c.new_lines.is_empty()) {
        return None;
    }
    let swapped: Vec<_> = chunks.iter().map(|c| oc_tools::patch::UpdateFileChunk { old_lines: c.new_lines.clone(), new_lines: c.old_lines.clone(), ..c.clone() }).collect();
    let rebuilt = oc_tools::patch::derive(hunk_path, &swapped, &new_text).ok()?.content;
    let ranges = |h: &[jsdiff::PatchHunk]| h.iter().map(|h| (h.old_start, h.old_lines, h.new_start, h.new_lines)).collect::<Vec<_>>();
    (ranges(&jsdiff::structured_patch(&rebuilt, &new_text)) == ranges(&recorded)).then(|| diff_item(&path, Some(&rebuilt), &new_text))
}

/// `permissionPreviews(toolName, input, metadata, cwd)`: the diffs a permission request shows.
/// Any failure drops every preview, like upstream's `orElseSucceed`.
fn permission_previews(tool_name: &str, input: &Value, metadata: Option<&Value>, cwd: &str) -> Vec<Value> {
    let previews = if canonical(tool_name) == "patch" {
        patch_previews(input, cwd)
    } else {
        decode_files(metadata)
            .iter()
            .map(|f| {
                let path = absolutize(&f.file, cwd);
                let old_text = if f.status == "added" { None } else { Some(read_text(&path)?) };
                let new_text = jsdiff::apply_patch_str(old_text.as_deref().unwrap_or(""), &f.patch).ok()?;
                Some(new_text.map(|n| diff_item(&path, old_text.as_deref(), &n)))
            })
            .collect::<Option<Vec<_>>>()
            .map(|v| v.into_iter().flatten().collect())
    };
    previews.unwrap_or_default()
}

// Core trims the patch tool's diffs for display, which breaks `applyPatch`, so its previews come from its own hunks.
fn patch_previews(input: &Value, cwd: &str) -> Option<Vec<Value>> {
    patch_hunks(input)
        .iter()
        .map(|hunk| {
            let path = absolutize(hunk.path(), cwd);
            match hunk {
                Hunk::Add { contents, .. } => {
                    let new_text = contents.clone();
                    Some(diff_item(&path, None, &new_text))
                }
                Hunk::Delete { .. } => Some(diff_item(&path, Some(&read_text(&path)?), "")),
                Hunk::Update { path: rel, move_path, chunks } => {
                    let old_text = read_text(&path)?;
                    let derived = oc_tools::patch::derive(rel, chunks, &old_text).ok()?;
                    let target = move_path.as_deref().map(|m| absolutize(m, cwd)).unwrap_or(path);
                    Some(diff_item(&target, Some(&old_text), &derived.content))
                }
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// prompt content (`acp/content.ts`, `acp/prompt.ts`)

/// `path.basename`: the last segment, trailing separators ignored (a backslash is one too on Windows).
fn basename(p: &str) -> &str {
    let separator = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    p.trim_end_matches(separator).rsplit(separator).next().unwrap_or("")
}

/// `decodeURIComponent`, or the text unchanged where it throws (a malformed escape or invalid UTF-8).
fn decode_component(text: &str) -> String {
    oc_core::browser::preview::decode_uri_component(text).unwrap_or_else(|| text.to_string())
}

/// `filenameFromUri`: Zed's `path` query is already decoded; a URL path is not (2.4.3).
fn filename_from_uri(uri: &str) -> Option<String> {
    if uri.is_empty() || uri.starts_with("data:") {
        return None;
    }
    let some = |b: String| (!b.is_empty()).then_some(b);
    match url::Url::parse(uri) {
        Ok(u) => {
            let zed = (u.scheme() == "zed").then(|| u.query_pairs().find(|(k, _)| k == "path").map(|(_, p)| p.into_owned())).flatten().filter(|p| !p.is_empty());
            match zed {
                Some(p) => some(basename(&p).to_string()),
                None => some(decode_component(basename(u.path()))),
            }
        }
        Err(_) => some(basename(uri).to_string()),
    }
}

/// `Bun.file(name).type` without its parameters: mime-db's type for the extension, with Bun's own table where it
/// differs, else `application/octet-stream`.
fn bun_file_type(name: &str) -> String {
    let base = basename(name);
    let ext = base.rfind('.').filter(|&i| i > 0).map(|i| base[i + 1..].to_ascii_lowercase()).filter(|e| !e.is_empty());
    let Some(ext) = ext else { return "application/octet-stream".into() };
    if let Ok(i) = BUN_MIME_OVERRIDES.binary_search_by(|(k, _)| (*k).cmp(ext.as_str())) {
        return BUN_MIME_OVERRIDES[i].1.into();
    }
    oc_tools::mime::lookup_str(&format!("file.{ext}")).unwrap_or("application/octet-stream").to_string()
}

/// Extensions whose type in Bun 1.4's table differs from mime-db's (or that mime-db lacks), sorted.
const BUN_MIME_OVERRIDES: &[(&str, &str)] = &[
    ("210", "application/octet-stream"), ("aac", "audio/x-aac"), ("ac", "application/vnd.nokia.n-gage.ac+xml"),
    ("adts", "application/octet-stream"), ("aml", "application/octet-stream"), ("amlx", "application/octet-stream"),
    ("appinstaller", "application/octet-stream"), ("appx", "application/octet-stream"), ("appxbundle", "application/octet-stream"),
    ("asc", "application/pgp-signature"), ("bary", "application/octet-stream"), ("bdo", "application/octet-stream"),
    ("bdoc", "application/x-bdoc"), ("blend", "application/octet-stream"), ("bmp", "image/x-ms-bmp"),
    ("brush", "application/octet-stream"), ("brushset", "application/octet-stream"), ("btf", "application/octet-stream"),
    ("cjs", "text/javascript"), ("cld", "application/octet-stream"), ("cts", "text/javascript"), ("cwl", "application/octet-stream"),
    ("dcm", "application/octet-stream"), ("dcmp", "application/octet-stream"), ("dib", "application/octet-stream"),
    ("disposition-notification", "application/octet-stream"), ("dng", "application/octet-stream"), ("dpx", "application/octet-stream"),
    ("drm", "application/octet-stream"), ("env", "application/octet-stream"), ("exe", "application/x-msdownload"),
    ("fbx", "application/octet-stream"), ("fdf", "application/vnd.fdf"), ("gdraw", "application/octet-stream"),
    ("gform", "application/octet-stream"), ("ggs", "application/octet-stream"), ("gjam", "application/octet-stream"),
    ("gmap", "application/octet-stream"), ("go", "application/octet-stream"), ("gscript", "application/octet-stream"),
    ("gsite", "application/octet-stream"), ("ico", "image/x-icon"), ("ipynb", "application/octet-stream"),
    ("jaii", "application/octet-stream"), ("jais", "application/octet-stream"), ("jfif", "application/octet-stream"),
    ("jpgm", "video/jpm"), ("jpm", "video/jpm"), ("jsx", "text/javascript"), ("jt", "application/octet-stream"),
    ("jxl", "application/octet-stream"), ("key", "application/x-iwork-keynote-sffkey"), ("lock", "application/octet-stream"),
    ("lottie", "application/octet-stream"), ("m2t", "application/octet-stream"), ("m2ts", "application/octet-stream"),
    ("m4a", "audio/x-m4a"), ("m4b", "application/octet-stream"), ("mht", "application/octet-stream"),
    ("mhtml", "application/octet-stream"), ("mpp", "application/vnd.ms-project"), ("msix", "application/octet-stream"),
    ("msixbundle", "application/octet-stream"), ("mts", "text/javascript"), ("n-gage", "application/octet-stream"),
    ("numbers", "application/x-iwork-numbers-sffnumbers"), ("one", "application/octet-stream"), ("onea", "application/octet-stream"),
    ("org", "text/x-org"), ("p21", "application/octet-stream"), ("pages", "application/x-iwork-pages-sffpages"), ("pcx", "image/x-pcx"),
    ("pdb", "application/x-pilot"), ("py", "application/octet-stream"), ("pyo", "application/octet-stream"),
    ("pyox", "application/octet-stream"), ("ra", "audio/x-realaudio"), ("rar", "application/x-rar-compressed"), ("rtf", "text/rtf"),
    ("sfd-hdstx", "application/octet-stream"), ("sql", "application/x-sql"), ("step", "application/octet-stream"),
    ("stp", "application/octet-stream"), ("stpnc", "application/octet-stream"), ("svelte", "application/octet-stream"),
    ("ts", "text/javascript"), ("tsx", "text/javascript"), ("uo", "application/octet-stream"), ("usda", "application/octet-stream"),
    ("vbox-extpack", "application/octet-stream"), ("vdx", "application/octet-stream"), ("vsdx", "application/octet-stream"),
    ("vtx", "application/octet-stream"), ("vue", "application/octet-stream"), ("wav", "audio/x-wav"), ("wgsl", "application/octet-stream"),
    ("wmz", "application/x-msmetafile"), ("x3dv", "model/x3d+vrml"), ("xdcf", "application/octet-stream"),
    ("xfdf", "application/vnd.adobe.xfdf"), ("xhtm", "application/octet-stream"), ("xsf", "application/octet-stream"),
    ("xsl", "application/xslt+xml"), ("zig", "application/octet-stream"),
];

/// Converted ACP prompt part: `(text, synthetic, ignored)` or a file `(url, filename, mime)`.
#[derive(Debug, Clone)]
enum Part {
    Text { text: String, synthetic: bool, ignored: bool },
    File { url: String, filename: String, #[allow(dead_code)] mime: String },
}

fn resource_link_to_part(uri: &str, name: Option<&str>, mime: Option<&str>) -> Part {
    let mime = mime.unwrap_or("text/plain").to_string();
    let parsed = url::Url::parse(uri).ok();
    // `file:/path` and `file:///path` name the same file; the parsed URL spells both as the latter (2.4.3).
    if let Some(u) = parsed.as_ref().filter(|u| u.scheme() == "file") {
        let filename = name.filter(|n| !n.is_empty()).map(String::from).or_else(|| filename_from_uri(uri)).unwrap_or_else(|| "file".into());
        return Part::File { url: u.to_string(), filename, mime };
    }
    if let Some(u) = parsed.as_ref().filter(|u| u.scheme() == "zed")
        && let Some((_, path)) = u.query_pairs().find(|(k, _)| k == "path").filter(|(_, p)| !p.is_empty())
    {
        let file_url = url::Url::from_file_path(path.as_ref()).map(|u| u.to_string()).unwrap_or_else(|_| format!("file://{path}"));
        let filename = name.filter(|n| !n.is_empty()).map(String::from).or_else(|| Some(basename(&path).to_string()).filter(|b| !b.is_empty())).unwrap_or_else(|| "file".into());
        return Part::File { url: file_url, filename, mime };
    }
    Part::Text { text: match name { Some(n) if !n.is_empty() => format!("[{n}]({uri})"), _ => uri.to_string() }, synthetic: false, ignored: false }
}

fn prompt_parts(blocks: &[Value]) -> Vec<Part> {
    let mut parts = vec![];
    for b in blocks {
        match s(b, "type") {
            "text" => {
                let audience: Vec<&str> = b.pointer("/annotations/audience").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                parts.push(Part::Text {
                    text: s(b, "text").into(),
                    synthetic: audience == ["assistant"],
                    ignored: audience == ["user"],
                });
            }
            "image" => {
                let data = s(b, "data");
                let uri = s(b, "uri");
                let mime = s(b, "mimeType");
                let url = if !data.is_empty() { format!("data:{mime};base64,{data}") } else { uri.to_string() };
                if url.is_empty() {
                    continue;
                }
                let filename = filename_from_uri(uri).unwrap_or_else(|| "image".into());
                if url.starts_with("data:") {
                    parts.push(Part::File { url, filename, mime: mime.into() });
                } else {
                    parts.push(resource_link_to_part(&url, Some(&filename), Some(mime)));
                }
            }
            "resource_link" => parts.push(resource_link_to_part(s(b, "uri"), b.get("name").and_then(Value::as_str), b.get("mimeType").and_then(Value::as_str))),
            "resource" => {
                let r = b.get("resource").cloned().unwrap_or(Value::Null);
                let uri = s(&r, "uri");
                if let Some(text) = r.get("text").and_then(Value::as_str) {
                    let label = match url::Url::parse(uri) {
                        Ok(u) if u.scheme() == "file" => {
                            let path = u.to_file_path().map(|p| p.display().to_string()).unwrap_or_else(|_| percent_encoding::percent_decode_str(u.path()).decode_utf8_lossy().into_owned());
                            let line = u.fragment().and_then(|f| f.strip_prefix('L')).and_then(|l| {
                                let digits: String = l.chars().take_while(char::is_ascii_digit).collect();
                                (!digits.is_empty()).then_some(digits)
                            });
                            format!("{path}{}", line.map(|l| format!(":{l}")).unwrap_or_default())
                        }
                        _ => uri.to_string(),
                    };
                    parts.push(Part::Text { text: format!("[{label}]\n{text}"), synthetic: false, ignored: false });
                } else if let Some(blob) = r.get("blob").and_then(Value::as_str) {
                    let filename = filename_from_uri(uri).unwrap_or_else(|| "file".into());
                    // ACP makes `mimeType` optional, so infer it from the name rather than dropping the bytes (2.4.3).
                    let mime = r.get("mimeType").and_then(Value::as_str).filter(|m| !m.is_empty()).map(String::from).unwrap_or_else(|| bun_file_type(&filename));
                    let url = if uri.starts_with("data:") { uri.to_string() } else { format!("data:{mime};base64,{blob}") };
                    parts.push(Part::File { url, filename, mime });
                }
            }
            _ => {}
        }
    }
    parts
}

struct Prepared {
    text: String,
    files: Vec<Value>,
    synthetic: Vec<String>,
    slash: Option<(String, String)>,
    start_compaction: bool,
    start_id: String,
    command: Option<Value>,
    /// A `/skill` prompt sends its text with the skill attached, as an `@skill` mention does elsewhere (2.4.3).
    skills: Vec<Value>,
}

impl Prepared {
    /// The `session.prompt` body for this prompt.
    fn prompt_body(&self, resume: Option<bool>) -> Value {
        let mut body = json!({"id": self.start_id, "text": self.text, "files": self.files});
        if !self.skills.is_empty() {
            body["skills"] = json!(self.skills);
        }
        body["delivery"] = json!("steer");
        if let Some(resume) = resume {
            body["resume"] = json!(resume);
        }
        body
    }
}

fn prepare(catalog: &Catalog, blocks: &[Value]) -> R<Prepared> {
    if blocks.iter().any(|b| s(b, "type") == "image" && s(b, "data").is_empty() && s(b, "uri").is_empty()) {
        return Err(AcpError::invalid_request("image content has no data or uri", Some("prompt")));
    }
    let mut parts = prompt_parts(blocks);
    for p in parts.iter_mut() {
        if let Part::File { url, filename, .. } = p
            && url.starts_with("file://")
        {
            let path = url::Url::parse(url).ok().and_then(|u| u.to_file_path().ok());
            let readable = path.as_ref().is_some_and(|p| p.is_dir() || std::fs::File::open(p).is_ok());
            if !readable {
                *p = Part::Text { text: format!("[{filename}]({url})"), synthetic: false, ignored: false };
            }
        }
    }
    let visible: Vec<&Part> = parts.iter().filter(|p| !matches!(p, Part::Text { synthetic: true, .. } | Part::Text { ignored: true, .. })).collect();
    let text = visible.iter().filter_map(|p| if let Part::Text { text, .. } = p { Some(text.clone()) } else { None }).collect::<Vec<_>>().join("\n");
    let files = visible.iter().filter_map(|p| if let Part::File { url, filename, .. } = p { Some(json!({"uri": url, "name": filename})) } else { None }).collect();
    let synthetic = parts.iter().filter_map(|p| if let Part::Text { text, synthetic: true, .. } = p { Some(text.clone()) } else { None }).collect();
    let trimmed = text.trim();
    let slash = trimmed.strip_prefix('/').and_then(|rest| {
        let mut tokens = rest.split_whitespace();
        let name = tokens.next()?.to_string();
        Some((name, tokens.collect::<Vec<_>>().join(" ").trim().to_string()))
    });
    let start_compaction = slash.as_ref().is_some_and(|(n, _)| n == "compact");
    let command = slash.as_ref().and_then(|(n, _)| catalog.commands.iter().find(|c| s(c, "name") == n).cloned());
    let skills = catalog.skills.iter().filter(|k| slash.as_ref().is_some_and(|(n, _)| s(k, "id") == n)).map(|k| json!({"id": k.get("id")})).collect();
    Ok(Prepared { text, files, synthetic, slash, start_compaction, start_id: oc_schema::id::message(), command, skills })
}

/// `partsToContentChunks` for replayed user files.
fn file_chunk(url: &str, filename: Option<&str>, mime: &str) -> Option<Value> {
    if url.starts_with("file://") {
        return Some(json!({"type": "resource_link", "uri": url, "name": filename.unwrap_or("file"), "mimeType": mime}));
    }
    let re = regex::Regex::new(r"^data:([^;]+);base64,(.*)$").unwrap();
    let c = re.captures(url)?;
    let (m, data) = (c.get(1)?.as_str(), c.get(2)?.as_str());
    let file_url = |n: &str| url::Url::from_file_path(std::env::current_dir().unwrap_or_default().join(n)).map(|u| u.to_string()).unwrap_or_default();
    if m.starts_with("image/") {
        return Some(json!({"type": "image", "mimeType": m, "data": data, "uri": file_url(filename.unwrap_or("image"))}));
    }
    if m.starts_with("text/") || m == "application/json" {
        let text = base64::engine::general_purpose::STANDARD.decode(data).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        return Some(json!({"type": "resource", "resource": {"uri": file_url(filename.unwrap_or("file")), "mimeType": m, "text": text}}));
    }
    Some(json!({"type": "resource", "resource": {"uri": file_url(filename.unwrap_or("file")), "mimeType": m, "blob": data}}))
}

// ---------------------------------------------------------------------------------------------
// capabilities

#[derive(Clone, Copy, Default)]
struct Caps {
    child_updates: bool,
    form_elicitation: bool,
    compaction: bool,
}

fn parse_caps(c: Option<&Value>) -> Caps {
    let Some(c) = c else { return Caps::default() };
    let present = |p: &str| c.pointer(p).is_some_and(|v| !v.is_null());
    Caps {
        child_updates: c.pointer("/_meta/opencode~1child-session-updates") == Some(&Value::Bool(true)),
        form_elicitation: present("/elicitation/form"),
        compaction: present("/session/compaction"),
    }
}

// ---------------------------------------------------------------------------------------------
// agent

struct Attached {
    cwd: String,
    selection: Selection,
    /// The selection the server last reported, which a switch to the same value leaves alone without an echo (2.4.3).
    confirmed: Selection,
    /// This adapter's switches whose echo has not arrived, oldest first, each with an identity for its rollback.
    pending: Vec<(u64, Change)>,
    /// The attachment's scope (`sessions.ts` `Entry.scope`): set when the session is detached or attached again,
    /// which stops whatever was forked into it (background following of child sessions).
    scope: Arc<watch::Sender<bool>>,
}

impl Attached {
    /// `echoed`: the server reported a selection. Echoes arrive in switch order, so a matched echo also settles this
    /// adapter's earlier switches of the same kind, and while one of them is in flight it, not the echo, decides the
    /// selection (2.4.3). Whether the echo changes the selection (another client's switch).
    fn echoed(&mut self, change: &Change) -> bool {
        self.confirmed = change.apply_to(&self.confirmed);
        let index = self.pending.iter().position(|(_, c)| c.same(change));
        if let Some(index) = index {
            let mut position = 0;
            self.pending.retain(|(_, c)| {
                let settled = position <= index && c.same_kind(change);
                position += 1;
                !settled
            });
        }
        index.is_none() && !self.pending.iter().any(|(_, c)| c.same_kind(change))
    }

    /// A switch failed: forget it and restore the newest switch of its kind still in flight, else the confirmed value.
    fn failed(&mut self, switch: u64, change: &Change) {
        self.pending.retain(|(n, _)| *n != switch);
        match self.pending.iter().rev().find(|(_, c)| c.same_kind(change)).map(|(_, c)| c.clone()) {
            Some(latest) => self.selection = latest.apply_to(&self.selection),
            None => {
                let confirmed = self.confirmed.clone();
                change.restore(&mut self.selection, &confirmed);
            }
        }
    }
}

struct TurnCtl {
    cancel: Arc<watch::Sender<bool>>,
    done: watch::Receiver<bool>,
}

struct Agent {
    conn: Arc<Conn>,
    client: Client,
    caps: Mutex<Caps>,
    catalogs: tokio::sync::Mutex<HashMap<String, Catalog>>,
    sessions: Mutex<HashMap<String, Attached>>,
    /// Per session: the MCP servers it was given and those added to its Location (`McpState`); a Location shutdown
    /// drops the added ones, so the next prompt adds them again (2.4.3).
    mcp: Mutex<HashMap<String, McpState>>,
    next_switch: AtomicI64,
    turns: Mutex<HashMap<String, Arc<TurnCtl>>>,
    prompt_requests: Mutex<HashMap<String, String>>,
    /// Sessions `session/new` created that were not prompted yet: clients often open a session and close it
    /// without prompting, and closing removes those instead of keeping an empty session.
    unprompted: Mutex<HashSet<String>>,
    /// Per attached session (`backgrounds`, keyed by the attachment's scope): the state the last turn left, and the
    /// background consumer still reading its subscription, which the next prompt takes over.
    backgrounds: Mutex<HashMap<String, Background>>,
    /// Per open subscription (`listeners`): the depth of each session below the attached one (zero), so only the
    /// closest listener asks a descendant's permissions and forms.
    listeners: Mutex<HashMap<u64, HashMap<String, i64>>>,
    /// Permission and form IDs some listener already asked (`seen`).
    seen: Mutex<HashSet<String>>,
    serial: AtomicI64,
    /// Set once a prompt request's response was written (`ACPConnection.Responded`), by request ID.
    responded: Mutex<HashMap<String, watch::Sender<bool>>>,
    /// Updates sent after the response of new/load/resume/fork has been written, by request ID.
    after: Mutex<HashMap<String, (String, Catalog)>>,
}

#[derive(Default)]
struct McpState {
    servers: Vec<(String, Value)>,
    registered: HashMap<String, Value>,
}

struct Background {
    scope: Arc<watch::Sender<bool>>,
    /// The state the next prompt inherits when it opens a new subscription.
    state: Arc<Mutex<TurnState>>,
    /// The background consumer and the task running it, which the next prompt takes over.
    active: Option<(Turn, tokio::task::JoinHandle<()>)>,
    serial: u64,
}

impl Agent {
    fn new(conn: Arc<Conn>, client: Client) -> Arc<Agent> {
        Arc::new(Agent {
            conn,
            client,
            caps: Mutex::new(Caps::default()),
            catalogs: tokio::sync::Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            mcp: Mutex::new(HashMap::new()),
            next_switch: AtomicI64::new(0),
            turns: Mutex::new(HashMap::new()),
            prompt_requests: Mutex::new(HashMap::new()),
            unprompted: Mutex::new(HashSet::new()),
            backgrounds: Mutex::new(HashMap::new()),
            listeners: Mutex::new(HashMap::new()),
            seen: Mutex::new(HashSet::new()),
            serial: AtomicI64::new(0),
            responded: Mutex::new(HashMap::new()),
            after: Mutex::new(HashMap::new()),
        })
    }

    async fn read_catalog(&self, cwd: &str) -> R<Catalog> {
        let dir = cwd.to_string();
        let c = &self.client;
        let (models, default, agents, commands, skills, providers) = tokio::join!(
            c.call("model.list", Req::new().location(&dir)),
            c.call("model.default", Req::new().location(&dir)),
            c.call("agent.list", Req::new().location(&dir)),
            c.call("command.list", Req::new().location(&dir)),
            c.call("skill.list", Req::new().location(&dir)),
            c.call("provider.list", Req::new().location(&dir)),
        );
        let load = |r: Result<Value, ClientError>| -> R<Vec<Value>> {
            match r {
                Ok(v) => Ok(v.get("data").and_then(Value::as_array).cloned().unwrap_or_default()),
                Err(e) if e.is_transport() => Err(AcpError::server_unavailable()),
                Err(_) => Err(AcpError::defect()),
            }
        };
        let models: Vec<Value> = load(models)?.into_iter().filter(|m| m.get("enabled").and_then(Value::as_bool) != Some(false)).collect();
        let default = match default {
            Ok(v) => v.get("data").cloned().filter(|d| !d.is_null()),
            Err(e) if e.is_transport() => return Err(AcpError::server_unavailable()),
            Err(_) => return Err(AcpError::defect()),
        };
        let not_ready = |what: &str| AcpError::service_failure(if what == "models" { "No models are available" } else { "No primary agents are available" }, None, Some("CatalogNotReady"));
        let chosen = match default {
            Some(d) => find_model(&Catalog { models: models.clone(), ..Default::default() }, s(&d, "providerID"), s(&d, "id")).cloned().ok_or_else(|| not_ready("models"))?,
            None => models.first().cloned().ok_or_else(|| not_ready("models"))?,
        };
        let mut default_model = json!({"providerID": chosen.get("providerID"), "id": chosen.get("id")});
        if variant_ids(&chosen).iter().any(|v| v == "default") {
            default_model["variant"] = json!("default");
        }
        let agents: Vec<Value> = load(agents)?.into_iter().filter(|a| s(a, "mode") != "subagent" && a.get("hidden").and_then(Value::as_bool) != Some(true)).collect();
        let first = agents.first().ok_or_else(|| not_ready("agents"))?;
        let default_mode = s(first, "id").to_string();
        let modes = agents.iter().map(|a| json!({"id": a.get("id"), "name": a.get("name"), "description": a.get("description")})).collect();
        let commands: Vec<Value> = load(commands)?.into_iter().filter(|c| s(c, "name") != "compact").collect();
        let skills = load(skills)?.into_iter().filter(|k| s(k, "id") != "compact" && !commands.iter().any(|c| s(c, "name") == s(k, "id"))).collect();
        let provider_names = load(providers)?.iter().map(|p| (s(p, "id").to_string(), s(p, "name").to_string())).collect();
        Ok(Catalog { models, default_model, modes, default_mode, commands, skills, provider_names })
    }

    async fn load_catalog(&self, cwd: &str) -> R<Catalog> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match self.client.call("plugin.list", Req::new().location(cwd)).await {
                Ok(v) if v.get("data").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) => break,
                _ => tokio::time::sleep(Duration::from_millis(25)).await,
            }
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match self.read_catalog(cwd).await {
                Err(e) if e.data.get("errorName") == Some(&json!("CatalogNotReady")) && tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(25)).await
                }
                other => return other,
            }
        }
    }

    async fn catalog(&self, cwd: &str) -> R<Catalog> {
        let key = fs_resolve(cwd);
        let mut cache = self.catalogs.lock().await;
        if let Some(c) = cache.get(&key) {
            return Ok(c.clone());
        }
        let c = self.load_catalog(cwd).await?;
        cache.insert(key, c.clone());
        Ok(c)
    }

    async fn reload(&self, cwd: &str) -> R<Catalog> {
        let c = self.load_catalog(cwd).await?;
        self.catalogs.lock().await.insert(fs_resolve(cwd), c.clone());
        Ok(c)
    }

    async fn get_session(&self, id: &str, cwd: &str) -> R<Value> {
        if !id.starts_with("ses") {
            return Err(AcpError::invalid_request("Invalid session ID", Some("sessionID")));
        }
        let session = self.client.call("session.get", Req::new().path("sessionID", id)).await.map_err(classify)?.get("data").cloned().unwrap_or(Value::Null);
        let directory = s(session.get("location").unwrap_or(&Value::Null), "directory").to_string();
        if fs_resolve(cwd) == fs_resolve(&directory) {
            return Ok(session);
        }
        // A session moved into a worktree keeps the client's original cwd, which names the same project (2.4.3).
        let location = self.client.call("location.get", Req::new().location(cwd)).await.map_err(classify)?;
        let project = location.pointer("/project/id").and_then(Value::as_str).unwrap_or("");
        if !project.is_empty() && project != "global" && project == s(&session, "projectID") {
            return Ok(session);
        }
        Err(AcpError::invalid_params(format!("session {id} does not belong to cwd: {cwd}"), json!({"sessionId": id, "cwd": cwd, "directory": directory})))
    }

    async fn activate(&self, session: &Value, dirs: &[String]) -> R<()> {
        let previous = listed_directories(session);
        let owned = directory_rules(&previous);
        let current: Vec<Value> = session.get("permissions").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut next = directory_rules(dirs);
        next.extend(current.iter().filter(|r| !owned.contains(r)).cloned());
        let mut body = Map::new();
        if next != current {
            body.insert("permissions".into(), Value::Array(next));
        }
        if previous != dirs {
            let mut meta = session.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default();
            meta.remove(DIRECTORIES_KEY);
            if !dirs.is_empty() {
                meta.insert(DIRECTORIES_KEY.into(), json!(dirs));
            }
            body.insert("metadata".into(), Value::Object(meta));
        }
        if body.is_empty() {
            return Ok(());
        }
        self.client.call("session.update", Req::new().path("sessionID", s(session, "id")).body(Value::Object(body))).await.map_err(classify)?;
        Ok(())
    }

    fn check_mcp(servers: Option<&Value>) -> R<Vec<Value>> {
        let list = servers.and_then(Value::as_array).cloned().unwrap_or_default();
        if list.iter().any(|s| s.get("type").is_some_and(|t| t != "http")) {
            return Err(AcpError::invalid_request("Only stdio and HTTP MCP servers are supported", Some("mcpServers")));
        }
        Ok(list)
    }

    /// `registerMcp`: remembers the servers and adds every one not added to the session's Location yet.
    async fn register_mcp(&self, id: &str, cwd: &str, servers: &[Value]) -> R<()> {
        let all = {
            let mut mcp = self.mcp.lock();
            let state = mcp.entry(id.to_string()).or_default();
            for server in servers {
                let (name, config) = (s(server, "name").to_string(), mcp_config(server));
                match state.servers.iter_mut().find(|(n, _)| *n == name) {
                    Some(entry) => entry.1 = config,
                    None => state.servers.push((name, config)),
                }
            }
            state.servers.clone()
        };
        for (name, config) in all {
            {
                let mut mcp = self.mcp.lock();
                let state = mcp.entry(id.to_string()).or_default();
                if state.registered.get(&name) == Some(&config) {
                    continue;
                }
                state.registered.insert(name.clone(), config.clone());
            }
            if let Err(e) = self.client.call("experimental.mcp.add", Req::new().path("server", &name).location(cwd).body(json!({"config": config}))).await {
                if let Some(m) = self.mcp.lock().get_mut(id) {
                    m.registered.remove(&name);
                }
                return Err(classify(e));
            }
        }
        Ok(())
    }

    /// `restoreMcp`: adds the session's MCP servers again after its Location was shut down, which drops them.
    async fn restore_mcp(&self, id: &str, cwd: &str) -> R<()> {
        if !self.mcp.lock().contains_key(id) {
            return Ok(());
        }
        self.register_mcp(id, cwd, &[]).await
    }

    async fn attach(&self, session: &Value, cwd: &str, servers: &[Value]) -> R<(String, Value, Catalog)> {
        let catalog = self.catalog(cwd).await?;
        let id = s(session, "id").to_string();
        let selection = Selection {
            model: session.get("model").filter(|m| !m.is_null()).cloned(),
            mode: session.get("agent").and_then(Value::as_str).map(String::from),
        };
        let options = config_options(&catalog, &selection);
        // Swap synchronously so concurrent attaches of one ID cannot both keep a scope.
        let attached = Attached { cwd: cwd.to_string(), confirmed: selection.clone(), selection, pending: vec![], scope: Arc::new(watch::channel(false).0) };
        let replaced = self.sessions.lock().insert(id.clone(), attached);
        if let Some(old) = replaced {
            old.scope.send_replace(true);
            self.drop_background(&id);
        }
        if let Err(e) = self.register_mcp(&id, cwd, servers).await {
            if let Some(a) = self.sessions.lock().remove(&id) {
                a.scope.send_replace(true);
            }
            return Err(e);
        }
        Ok((id, options, catalog))
    }

    fn after_attach(&self, id: &str, catalog: &Catalog) {
        self.conn.update(id, json!({"sessionUpdate": "available_commands_update", "availableCommands": available_commands(catalog)}));
    }

    fn detach(&self, id: &str) {
        if let Some(a) = self.sessions.lock().remove(id) {
            a.scope.send_replace(true);
        }
        self.drop_background(id);
        self.mcp.lock().remove(id);
    }

    /// `location.shutdown` drops the MCP servers added to the Location, so they are added again before the next
    /// prompt (2.4.3).
    fn location_shutdown(&self, directory: Option<&str>) {
        let target = directory.map(fs_resolve);
        let ids: Vec<String> = self.sessions.lock().iter().filter(|(_, a)| target.as_ref().is_none_or(|t| fs_resolve(&a.cwd) == *t)).map(|(id, _)| id.clone()).collect();
        let mut mcp = self.mcp.lock();
        for id in ids {
            if let Some(state) = mcp.get_mut(&id) {
                state.registered.clear();
            }
        }
    }

    fn selection(&self, id: &str) -> R<(String, Selection)> {
        self.sessions.lock().get(id).map(|a| (a.cwd.clone(), a.selection.clone())).ok_or_else(|| AcpError::session_not_found(id))
    }

    async fn select(&self, id: &str, config: &str, value: &str) -> R<()> {
        let attempt = async |catalog: &Catalog| -> R<Change> {
            let (_, sel) = self.selection(id)?;
            resolve_change(catalog, &sel, config, value)
        };
        let (cwd, _) = self.selection(id)?;
        let change = match attempt(&self.catalog(&cwd).await?).await {
            Err(e) if e.reloadable() => attempt(&self.reload(&cwd).await?).await?,
            other => other?,
        };
        // Update the selection before switching so the echoed event is a no-op, and restore it if the switch fails. The
        // server publishes nothing for a switch to its current value, so only a real change waits for an echo (2.4.3).
        let switch = self.next_switch.fetch_add(1, Ordering::SeqCst) as u64;
        let scope = {
            let mut sessions = self.sessions.lock();
            sessions.get_mut(id).map(|a| {
                if !change.held_by(&a.confirmed) {
                    a.pending.push((switch, change.clone()));
                }
                a.selection = change.apply_to(&a.selection);
                a.scope.clone()
            })
        };
        let result = match &change {
            Change::Model(m) => self.client.call("session.switchModel", Req::new().path("sessionID", id).body(json!({"model": m}))).await,
            Change::Mode(mode) => self.client.call("session.switchAgent", Req::new().path("sessionID", id).body(json!({"agent": mode}))).await,
        };
        if let Err(e) = result {
            let mut sessions = self.sessions.lock();
            if let (Some(a), Some(scope)) = (sessions.get_mut(id), scope)
                && Arc::ptr_eq(&a.scope, &scope)
            {
                a.failed(switch, &change);
            }
            return Err(classify(e));
        }
        Ok(())
    }

    async fn current_options(&self, id: &str) -> R<Value> {
        let (cwd, sel) = self.selection(id)?;
        Ok(config_options(&self.catalog(&cwd).await?, &sel))
    }

    async fn cancel_turn(&self, id: &str, wait: bool) -> bool {
        let ctl = self.turns.lock().get(id).cloned();
        let Some(ctl) = ctl else { return false };
        ctl.cancel.send_replace(true);
        if wait {
            let mut done = ctl.done.clone();
            while !*done.borrow() {
                if done.changed().await.is_err() {
                    break;
                }
            }
        }
        true
    }

    // -----------------------------------------------------------------------------------------
    // methods

    async fn handle(self: &Arc<Self>, method: &str, params: Value, request_id: &Value) -> R<Value> {
        match method {
            "initialize" => {
                let caps = params.get("clientCapabilities");
                *self.caps.lock() = parse_caps(caps);
                let mut auth = json!({"description": "Run `ocd auth login` in the terminal", "name": "Login with ocd", "id": AUTH_METHOD_ID});
                if caps.and_then(|c| c.pointer("/auth/terminal")).is_some_and(|t| t.as_bool().unwrap_or(!t.is_null())) {
                    auth["type"] = json!("terminal");
                    auth["args"] = json!(["--login"]);
                }
                if caps.and_then(|c| c.pointer("/_meta/terminal-auth")) == Some(&Value::Bool(true)) {
                    auth["_meta"] = json!({"terminal-auth": {"command": crate::cli::spec::CLI_NAME, "args": ["auth", "login"], "label": "OpenCode Login"}});
                }
                Ok(json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": true,
                        "mcpCapabilities": {"http": true, "sse": false},
                        "promptCapabilities": {"embeddedContext": true, "image": true},
                        "sessionCapabilities": {"additionalDirectories": {}, "close": {}, "delete": {}, "fork": {}, "list": {}, "resume": {}},
                        "_meta": {"opencode/child-session-updates": true},
                    },
                    "authMethods": [auth],
                    "_meta": {"steering": {"supported": true}},
                    "agentInfo": {"name": "OpenCode", "version": oc_util::version::VERSION},
                }))
            }
            "authenticate" => {
                let m = s(&params, "methodId");
                if m != AUTH_METHOD_ID {
                    return Err(AcpError::invalid_params(format!("unknown auth method: {m}"), json!({"methodId": m})));
                }
                Ok(json!({}))
            }
            "session/new" => {
                let (cwd, dirs) = parse_directories(params.get("cwd").unwrap_or(&Value::Null), params.get("additionalDirectories"))?;
                let servers = Self::check_mcp(params.get("mcpServers"))?;
                self.catalog(&cwd).await?;
                let mut body = json!({"location": {"directory": cwd}});
                if !dirs.is_empty() {
                    body["permissions"] = Value::Array(directory_rules(&dirs));
                    body["metadata"] = json!({DIRECTORIES_KEY: dirs});
                }
                let created = self.client.call("session.create", Req::new().body(body)).await.map_err(classify)?.get("data").cloned().unwrap_or(Value::Null);
                let (id, options, catalog) = self.attach(&created, &cwd, &servers).await?;
                self.unprompted.lock().insert(id.clone());
                self.pending_after(request_id, id.clone(), catalog);
                Ok(json!({"sessionId": id, "configOptions": options}))
            }
            "session/load" | "session/resume" => {
                let (cwd, dirs) = parse_directories(params.get("cwd").unwrap_or(&Value::Null), params.get("additionalDirectories"))?;
                let servers = Self::check_mcp(params.get("mcpServers"))?;
                let session = self.get_session(s(&params, "sessionId"), &cwd).await?;
                self.activate(&session, &dirs).await?;
                let dir = s(session.get("location").unwrap_or(&Value::Null), "directory").to_string();
                let (id, options, catalog) = self.attach(&session, &dir, &servers).await?;
                if method == "session/load" {
                    if let Err(e) = self.replay(&id, &dir).await {
                        self.detach(&id);
                        return Err(e);
                    }
                    self.pending_after(request_id, id.clone(), catalog);
                    return Ok(json!({"configOptions": self.current_options(&id).await.unwrap_or(options)}));
                }
                self.pending_after(request_id, id, catalog);
                Ok(json!({"configOptions": options}))
            }
            "session/fork" => {
                let (cwd, dirs) = parse_directories(params.get("cwd").unwrap_or(&Value::Null), params.get("additionalDirectories"))?;
                let servers = Self::check_mcp(params.get("mcpServers"))?;
                let session = self.get_session(s(&params, "sessionId"), &cwd).await?;
                let forked = self.client.call("session.fork", Req::new().path("sessionID", s(&session, "id")).body(json!({}))).await.map_err(classify)?.get("data").cloned().unwrap_or(Value::Null);
                self.activate(&forked, &dirs).await?;
                let dir = s(forked.get("location").unwrap_or(&Value::Null), "directory").to_string();
                let (id, options, catalog) = self.attach(&forked, &dir, &servers).await?;
                self.pending_after(request_id, id.clone(), catalog);
                Ok(json!({"sessionId": id, "configOptions": options}))
            }
            "session/list" => {
                let mut req = Req::new();
                if let Some(cwd) = params.get("cwd").filter(|c| !c.is_null()) {
                    req = req.query("directory", json!(parse_cwd(cwd)?));
                }
                req = req.query("order", json!("desc")).query("limit", json!(100));
                if let Some(c) = params.get("cursor").and_then(Value::as_str).filter(|c| !c.is_empty()) {
                    req = req.query("cursor", json!(c));
                }
                let page = self.client.call("session.list", req).await.map_err(classify)?;
                let sessions: Vec<Value> = page
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(listed_session)
                    .collect();
                let mut out = json!({"sessions": sessions});
                if let Some(n) = page.pointer("/cursor/next").and_then(Value::as_str) {
                    out["nextCursor"] = json!(n);
                }
                Ok(out)
            }
            "session/delete" => {
                let id = s(&params, "sessionId").to_string();
                self.unprompted.lock().remove(&id);
                self.cancel_turn(&id, true).await;
                if id.starts_with("ses") {
                    match self.client.call("session.remove", Req::new().path("sessionID", &id)).await {
                        Ok(_) => {}
                        Err(e) if matches!(e.tag(), Some("SessionNotFoundError") | Some("InvalidRequestError")) => {}
                        Err(e) => return Err(classify(e)),
                    }
                }
                self.detach(&id);
                Ok(json!({}))
            }
            "session/close" => {
                let id = s(&params, "sessionId").to_string();
                if !self.cancel_turn(&id, true).await && id.starts_with("ses") {
                    match self.client.call("session.interrupt", Req::new().path("sessionID", &id)).await {
                        Ok(_) => {}
                        Err(e) if matches!(e.tag(), Some("SessionNotFoundError") | Some("InvalidRequestError")) => {}
                        Err(e) => return Err(classify(e)),
                    }
                }
                self.detach(&id);
                self.discard_unprompted(&id).await;
                Ok(json!({}))
            }
            "session/set_config_option" => {
                let id = s(&params, "sessionId").to_string();
                self.selection(&id)?;
                let config = s(&params, "configId").to_string();
                let Some(value) = params.get("value").and_then(Value::as_str) else { return Err(AcpError::invalid_config(&config)) };
                self.select(&id, &config, value).await?;
                Ok(json!({"configOptions": self.current_options(&id).await?}))
            }
            "session/set_mode" => {
                let id = s(&params, "sessionId").to_string();
                self.selection(&id)?;
                self.select(&id, "mode", s(&params, "modeId")).await?;
                Ok(json!({}))
            }
            "session/prompt" => {
                let id = s(&params, "sessionId").to_string();
                self.unprompted.lock().remove(&id);
                self.prompt_requests.lock().insert(request_id.to_string(), id.clone());
                let (responded_tx, responded) = watch::channel(false);
                self.responded.lock().insert(request_id.to_string(), responded_tx);
                let r = self.clone().prompt(&id, params.get("prompt").and_then(Value::as_array).cloned().unwrap_or_default(), responded).await;
                self.prompt_requests.lock().remove(&request_id.to_string());
                r
            }
            // Interim extension until ACP has native mid-turn steering.
            "_session/steering" => {
                let (id, blocks) = parse_steering(&params)?;
                self.steer(&id, blocks).await
            }
            other => Err(AcpError::method_not_found(other)),
        }
    }

    /// `discardUnprompted`: a session `session/new` created and nobody prompted is removed on close, unless another
    /// client of the same server used it.
    async fn discard_unprompted(&self, id: &str) {
        if !self.unprompted.lock().remove(id) {
            return;
        }
        let result: Result<(), String> = async {
            if !id.starts_with("ses") {
                return Err(format!("Invalid session ID: {id}"));
            }
            let messages = self
                .client
                .call("session.message.list", Req::new().path("sessionID", id).query("limit", json!(1)))
                .await
                .map_err(|e| e.to_string())?;
            if messages.get("data").and_then(Value::as_array).is_none_or(|a| a.is_empty()) {
                self.client.call("session.remove", Req::new().path("sessionID", id)).await.map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, "ACP could not remove an unused session");
        }
    }

    /// `turn.steer`: redirects a running turn; an idle session is left alone so a steer never starts a turn.
    async fn steer(&self, id: &str, blocks: Vec<Value>) -> R<Value> {
        let (cwd, _) = self.selection(id)?;
        let active = self.client.call("session.active", Req::new()).await.map_err(classify)?;
        if !active.get("data").and_then(Value::as_object).is_some_and(|o| o.contains_key(id)) {
            return Ok(json!({"outcome": "promptRequired", "reason": "noRunningTurn"}));
        }
        let catalog = self.catalog(&cwd).await?;
        let prepared = prepare(&catalog, &blocks)?;
        let c = &self.client;
        if !prepared.synthetic.is_empty() {
            c.call("session.synthetic", Req::new().path("sessionID", id).body(json!({"text": prepared.synthetic.join("\n\n"), "description": "ACP embedded context", "delivery": "steer", "resume": false})))
                .await
                .map_err(classify)?;
        }
        // Without resume, a session that went idle after the check keeps the steer queued instead of starting a turn.
        c.call("session.prompt", Req::new().path("sessionID", id).body(prepared.prompt_body(Some(false)))).await.map_err(classify)?;
        Ok(json!({"outcome": "injected"}))
    }

    /// Updates sent after the response of new/load/resume/fork has been written.
    fn pending_after(&self, request_id: &Value, id: String, catalog: Catalog) {
        self.after.lock().insert(request_id.to_string(), (id, catalog));
    }

    async fn replay(&self, id: &str, cwd: &str) -> R<()> {
        let caps = *self.caps.lock();
        let mut cursor: Option<String> = None;
        loop {
            let mut req = Req::new().path("sessionID", id).query("limit", json!(200));
            req = match &cursor {
                Some(c) => req.query("cursor", json!(c)),
                None => req.query("order", json!("asc")),
            };
            let page = self.client.call("session.message.list", req).await.map_err(classify)?;
            for m in page.get("data").and_then(Value::as_array).cloned().unwrap_or_default() {
                for update in replay_message(&m, cwd, caps) {
                    self.conn.update(id, update);
                }
            }
            match page.pointer("/cursor/next").and_then(Value::as_str) {
                Some(n) => cursor = Some(n.into()),
                None => return Ok(()),
            }
        }
    }
}

/// A `session/list` entry.
fn listed_session(session: &Value) -> Value {
    let iso = |ms: i64| chrono::DateTime::from_timestamp_millis(ms).map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default();
    let mut o = Map::new();
    o.insert("sessionId".into(), session["id"].clone());
    o.insert("cwd".into(), session.pointer("/location/directory").cloned().unwrap_or(Value::Null));
    let dirs = listed_directories(session);
    if !dirs.is_empty() {
        o.insert("additionalDirectories".into(), json!(dirs));
    }
    let title = session.get("title").and_then(Value::as_str).map(String::from).unwrap_or_else(|| {
        format!(
            "{} session - {}",
            if session.get("parentID").is_some_and(|p| !p.is_null()) { "Child" } else { "New" },
            iso(session.pointer("/time/created").and_then(Value::as_i64).unwrap_or(0))
        )
    });
    o.insert("title".into(), json!(title));
    o.insert("updatedAt".into(), json!(iso(session.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(0))));
    // Subagent sessions name their parent (2.4.3).
    if let Some(parent) = session.get("parentID").filter(|p| p.as_str().is_some_and(|p| !p.is_empty())) {
        let mut child = json!({"id": session["id"], "parentID": parent});
        if let Some(title) = session.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            child["title"] = json!(title);
        }
        o.insert("_meta".into(), json!({"opencode/child-session": child}));
    }
    Value::Object(o)
}


fn compaction_update(status: &str, message_id: &str, reason: &Value, summary: Option<&str>, error: Option<&Value>, standard: bool) -> Value {
    if !standard {
        let mut marker = json!({"status": status, "messageId": message_id, "reason": reason});
        if status == "failed" {
            marker["error"] = error.cloned().unwrap_or(Value::Null);
        }
        return json!({"sessionUpdate": "session_info_update", "_meta": {"opencode/compaction": marker}});
    }
    match status {
        "started" => json!({"sessionUpdate": "compaction_update", "compactionId": message_id, "status": "in_progress"}),
        "completed" => {
            let summary = summary.filter(|s| !s.is_empty()).map(|s| json!([{"type": "text", "text": s}])).unwrap_or(Value::Null);
            json!({"sessionUpdate": "compaction_update", "compactionId": message_id, "status": "completed", "summary": summary})
        }
        _ => {
            let e = error.cloned().unwrap_or(Value::Null);
            let ty = s(&e, "type");
            if ty == "aborted" || ty == "compaction.interrupted" {
                return json!({"sessionUpdate": "compaction_update", "compactionId": message_id, "status": "cancelled", "summary": null});
            }
            let msg = s(&e, "message");
            let display = if msg.is_empty() || (ty == "compaction.failed" && msg.contains('\n')) { "Compaction failed" } else { msg };
            json!({"sessionUpdate": "compaction_update", "compactionId": message_id, "status": "failed", "summary": null, "error": display})
        }
    }
}

/// `ACPReplay` for one projected message.
fn replay_message(m: &Value, cwd: &str, caps: Caps) -> Vec<Value> {
    let id = s(m, "id").to_string();
    let mut out = vec![];
    match s(m, "type") {
        "user" => {
            out.push(json!({"sessionUpdate": "user_message_chunk", "messageId": id, "content": {"type": "text", "text": s(m, "text")}}));
            for f in m.get("files").and_then(Value::as_array).cloned().unwrap_or_default() {
                let url = if f.pointer("/source/type").and_then(Value::as_str) == Some("uri") {
                    f.pointer("/source/uri").and_then(Value::as_str).unwrap_or("").to_string()
                } else {
                    format!("data:{};base64,{}", s(&f, "mime"), f.pointer("/source/data").and_then(Value::as_str).or_else(|| f.get("data").and_then(Value::as_str)).unwrap_or(""))
                };
                if let Some(chunk) = file_chunk(&url, f.get("name").and_then(Value::as_str), s(&f, "mime")) {
                    out.push(json!({"sessionUpdate": "user_message_chunk", "messageId": id, "content": chunk}));
                }
            }
        }
        "compaction" => {
            let status = s(m, "status");
            if status != "running" {
                let st = if status == "failed" { "failed" } else { "completed" };
                out.push(compaction_update(st, &id, m.get("reason").unwrap_or(&Value::Null), m.get("summary").and_then(Value::as_str), m.get("error"), caps.compaction));
            }
        }
        "assistant" => {
            let mut reasoning = 0;
            for item in m.get("content").and_then(Value::as_array).cloned().unwrap_or_default() {
                match s(&item, "type") {
                    "text" => out.push(json!({"sessionUpdate": "agent_message_chunk", "messageId": id, "content": {"type": "text", "text": s(&item, "text")}})),
                    "reasoning" => {
                        out.push(json!({"sessionUpdate": "agent_thought_chunk", "messageId": format!("{id}:reasoning:{reasoning}"), "content": {"type": "text", "text": s(&item, "text")}}));
                        reasoning += 1;
                    }
                    "tool" => {
                        let tid = s(&item, "id");
                        let name = s(&item, "name");
                        let state = item.get("state").cloned().unwrap_or(Value::Null);
                        let status = s(&state, "status");
                        let input = if status == "streaming" { json!({}) } else { state.get("input").cloned().unwrap_or(json!({})) };
                        let mut call = pending_tool_call(tid, name, &input, None, cwd);
                        call["sessionUpdate"] = json!("tool_call");
                        out.push(reorder_update(call));
                        let update = match status {
                            "completed" => Some(completed_update(tid, name, &input, state.get("content").unwrap_or(&json!([])), state.get("metadata"), cwd)),
                            "running" => Some(running_update(tid, name, &input, cwd)),
                            "error" => Some(error_update(tid, name, &input, state.get("content").unwrap_or(&json!([])), state.get("metadata"), state.pointer("/error/message").and_then(Value::as_str).unwrap_or(""), cwd)),
                            _ => None,
                        };
                        if let Some(mut u) = update {
                            u["sessionUpdate"] = json!("tool_call_update");
                            let u = reorder_update(u);
                            out.push(if status == "completed" { with_completed_diffs(u, name, &input, state.get("metadata"), cwd) } else { u });
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    out
}

/// `{sessionUpdate, ...rest}` key order.
fn reorder_update(v: Value) -> Value {
    let Value::Object(mut o) = v else { return v };
    let mut out = Map::new();
    if let Some(su) = o.remove("sessionUpdate") {
        out.insert("sessionUpdate".into(), su);
    }
    out.extend(o);
    Value::Object(out)
}

fn with_update(kind: &str, body: Value) -> Value {
    let mut o = Map::new();
    o.insert("sessionUpdate".into(), json!(kind));
    if let Value::Object(b) = body {
        o.extend(b);
    }
    Value::Object(o)
}

// ---------------------------------------------------------------------------------------------
// turn engine (`acp/turn.ts`, `acp/translate.ts`)

#[derive(Clone)]
struct Child {
    id: String,
    parent: String,
    depth: i64,
    title: Option<String>,
    /// The prompt (start ID) whose turn created the child, inherited by its descendants.
    turn_id: Option<String>,
}

#[derive(Clone)]
struct Tracked {
    session: String,
    id: String,
    name: String,
    input: Value,
    metadata: Value,
}

#[derive(Clone, Default)]
struct TurnState {
    started: bool,
    tools: HashMap<String, Tracked>,
    retries: HashMap<String, Value>,
    compactions: HashMap<String, (String, Value)>,
    children: HashMap<String, Child>,
    /// Children created during the turn that have not ended yet (`openChildren`).
    open_children: HashSet<String>,
    /// Background shells that will wake their session, with the inbox ID of their notice once it is queued
    /// (`shells`, 2.3.1).
    shells: HashMap<String, Option<String>>,
    asks: HashSet<String>,
    finish: Option<String>,
    usage_turn: Option<[i64; 5]>,
    usage_last: Option<[i64; 5]>,
    step_error: Option<Value>,
    execution_error: Option<Value>,
}

enum Out {
    Update(Value),
    Child(Value),
    Permission { event: Value, tool: Option<Tracked>, child: Option<Child> },
    Form { form: Value, child: Option<Child> },
    Settled(String),
}

fn tokens(t: &Value) -> [i64; 5] {
    let n = |p: &str| t.pointer(p).and_then(Value::as_f64).unwrap_or(0.0) as i64;
    [n("/input"), n("/output"), n("/reasoning"), n("/cache/read"), n("/cache/write")]
}

#[derive(Clone)]
struct Ctx {
    session: String,
    cwd: String,
    /// The prompt's start ID; none for a background follower, which streams every root turn.
    start: Option<String>,
    caps: Caps,
}

/// `projectChild`: without the child capability, only children of this prompt's turn are projected as session
/// updates.
fn project_child(ctx: &Ctx, child: &Child) -> bool {
    !ctx.caps.child_updates && ctx.start.is_some() && child.turn_id == ctx.start
}

fn child_meta(c: &Child) -> Value {
    let mut m = json!({"id": c.id, "parentID": c.parent, "depth": c.depth});
    if let Some(t) = c.title.as_ref().filter(|t| !t.is_empty()) {
        m["title"] = json!(t);
    }
    json!({"opencode/child-session": m})
}

fn child_update(ctx: &Ctx, c: &Child, event: Value) -> Value {
    let mut o = Map::new();
    o.insert("rootSessionId".into(), json!(ctx.session));
    o.insert("childSessionId".into(), json!(c.id));
    o.insert("parentSessionId".into(), json!(c.parent));
    o.insert("depth".into(), json!(c.depth));
    if let Some(t) = c.title.as_ref().filter(|t| !t.is_empty()) {
        o.insert("title".into(), json!(t));
    }
    if let Value::Object(e) = event {
        o.extend(e);
    }
    Value::Object(o)
}

fn route(ctx: &Ctx, child: Option<&Child>, update: Value) -> Vec<Out> {
    let Some(c) = child else { return vec![Out::Update(update)] };
    let mut p = update.as_object().cloned().unwrap_or_default();
    let mut meta = p.get("_meta").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Value::Object(m) = child_meta(c) {
        meta.extend(m);
    }
    p.insert("_meta".into(), Value::Object(meta));
    let kind = p.get("sessionUpdate").and_then(Value::as_str).unwrap_or("").to_string();
    if kind == "tool_call" || kind == "tool_call_update" {
        if let Some(id) = p.get("toolCallId").and_then(Value::as_str) {
            let v = format!("{}:{id}", c.id);
            p.insert("toolCallId".into(), json!(v));
        }
        if let (Some(title), Some(ct)) = (p.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()), c.title.as_ref().filter(|t| !t.is_empty())) {
            let v = format!("{ct}: {title}");
            p.insert("title".into(), json!(v));
        }
    }
    if ctx.caps.child_updates {
        return vec![Out::Child(child_update(ctx, c, json!({"type": "update", "update": Value::Object(p)})))];
    }
    if project_child(ctx, c) { vec![Out::Update(Value::Object(p))] } else { vec![] }
}

fn child_status(ctx: &Ctx, c: &Child, status: &str, error: Option<&Value>) -> Vec<Out> {
    if !ctx.caps.child_updates {
        return vec![];
    }
    let mut e = json!({"type": "status", "status": status});
    if let Some(err) = error {
        e["error"] = err.clone();
    }
    vec![Out::Child(child_update(ctx, c, e))]
}

/// `parseSteering`: `{sessionId: string, prompt: unknown[]}` (Effect Schema's messages in `details`).
fn parse_steering(params: &Value) -> R<(String, Vec<Value>)> {
    let invalid = |details: &str| AcpError { code: -32602, message: "Invalid params".into(), data: json!({"details": details}) };
    let Some(o) = params.as_object() else { return Err(invalid("Expected object")) };
    let id = match o.get("sessionId") {
        None => return Err(invalid("Missing key\n  at [\"sessionId\"]")),
        Some(Value::String(id)) => id.clone(),
        Some(_) => return Err(invalid("Expected string\n  at [\"sessionId\"]")),
    };
    let prompt = match o.get("prompt") {
        None => return Err(invalid("Missing key\n  at [\"prompt\"]")),
        Some(Value::Array(p)) => p.clone(),
        Some(_) => return Err(invalid("Expected array\n  at [\"prompt\"]")),
    };
    Ok((id, prompt))
}

fn event_session(event: &Value) -> Option<String> {
    let data = event.get("data")?;
    if let Some(sid) = data.get("sessionID").and_then(Value::as_str) {
        return Some(sid.into());
    }
    if s(event, "type") == "form.created" {
        return data.pointer("/form/sessionID").and_then(Value::as_str).map(String::from);
    }
    None
}

/// `fold(state, event)` → outputs and an optional terminal.
fn fold(st: &mut TurnState, event: &Value, ctx: &Ctx) -> (Vec<Out>, Option<&'static str>) {
    let ty = s(event, "type");
    let data = event.get("data").cloned().unwrap_or(Value::Null);
    if ty == "session.created" {
        let Some(parent) = data.get("parentID").and_then(Value::as_str) else { return (vec![], None) };
        let parent_child = st.children.get(parent).cloned();
        if parent_child.is_none() && parent != ctx.session {
            return (vec![], None);
        }
        let c = Child {
            id: s(&data, "sessionID").into(),
            parent: parent.into(),
            depth: parent_child.as_ref().map(|p| p.depth + 1).unwrap_or(1),
            title: data.get("title").and_then(Value::as_str).map(String::from),
            turn_id: match &parent_child {
                Some(p) => p.turn_id.clone(),
                None => ctx.start.clone(),
            },
        };
        st.children.insert(c.id.clone(), c.clone());
        st.open_children.insert(c.id.clone());
        return (child_status(ctx, &c, "created", None), None);
    }
    let sid = event_session(event);
    let child = sid.as_ref().and_then(|s| st.children.get(s)).cloned();
    // Only a child that has not ended routes its asks.
    let open_child = child.clone().filter(|c| st.open_children.contains(&c.id));
    if ty == "permission.asked" && (sid.as_deref() == Some(ctx.session.as_str()) || open_child.is_some()) {
        st.asks.insert(s(&data, "id").into());
        let tool = data.pointer("/source/id").and_then(Value::as_str).and_then(|t| st.tools.get(&format!("{}:{t}", s(&data, "sessionID")))).cloned();
        return (vec![Out::Permission { event: event.clone(), tool, child: open_child }], None);
    }
    if ty == "form.created" && (sid.as_deref() == Some(ctx.session.as_str()) || open_child.is_some()) {
        let form = data.get("form").cloned().unwrap_or(Value::Null);
        st.asks.insert(s(&form, "id").into());
        return (vec![Out::Form { form, child: open_child }], None);
    }
    let settled = match ty {
        "permission.replied" => data.get("requestID").and_then(Value::as_str),
        "form.replied" | "form.cancelled" => data.get("id").and_then(Value::as_str),
        _ => None,
    };
    if let Some(id) = settled
        && st.asks.remove(id)
    {
        return (vec![Out::Settled(id.into())], None);
    }
    let Some(sid) = sid else { return (vec![], None) };
    if sid != ctx.session && child.is_none() {
        return (vec![], None);
    }
    if ty == "session.inbox.enqueued" {
        shell_noticed(st, &data);
        return (vec![], None);
    }
    if ty == "session.inbox.delivered" || ty == "session.inbox.cancelled" {
        let inbox = s(&data, "inboxID");
        st.shells.retain(|_, notice| notice.as_deref() != Some(inbox));
        // A follower (no start ID) starts streaming at any root delivery, such as a subagent report or a shell's
        // notice starting a turn.
        if sid == ctx.session && ty == "session.inbox.delivered" && ctx.start.as_deref().is_none_or(|start| inbox == start) {
            st.started = true;
        }
        return (vec![], None);
    }
    if child.is_none() && !st.started {
        return (vec![], None);
    }
    if let Some(c) = &child {
        return match ty {
            "session.execution.started" => {
                st.open_children.insert(c.id.clone());
                (child_status(ctx, c, "running", None), None)
            }
            "session.execution.succeeded" => {
                st.open_children.remove(&c.id);
                (child_status(ctx, c, "completed", None), None)
            }
            "session.execution.interrupted" => {
                st.open_children.remove(&c.id);
                (child_status(ctx, c, "interrupted", None), None)
            }
            "session.execution.failed" => {
                st.open_children.remove(&c.id);
                (child_status(ctx, c, "failed", data.get("error")), None)
            }
            _ => (session_event(st, ty, &data, event, ctx, Some(c)), None),
        };
    }
    match ty {
        "session.step.started" => {
            st.step_error = None;
            (session_event(st, ty, &data, event, ctx, None), None)
        }
        "session.step.ended" => {
            record(st, data.get("tokens"));
            st.finish = data.get("finish").and_then(Value::as_str).map(String::from);
            (vec![], None)
        }
        "session.step.failed" => {
            if data.get("tokens").is_some_and(|t| !t.is_null()) {
                record(st, data.get("tokens"));
            }
            st.step_error = data.get("error").cloned();
            (vec![], None)
        }
        // A follower waits for the next root delivery again.
        "session.execution.succeeded" => {
            st.started = ctx.start.is_some();
            (vec![], Some("succeeded"))
        }
        "session.execution.interrupted" => {
            st.started = ctx.start.is_some();
            (vec![], Some("interrupted"))
        }
        "session.execution.failed" => {
            st.started = ctx.start.is_some();
            st.execution_error = data.get("error").cloned();
            (vec![], Some("failed"))
        }
        _ => (session_event(st, ty, &data, event, ctx, None), None),
    }
}

/// What a prompt inherits from the turn before it (`open`): its children, open children and background shells.
fn inherit(previous: &TurnState) -> TurnState {
    TurnState { children: previous.children.clone(), open_children: previous.open_children.clone(), shells: previous.shells.clone(), ..Default::default() }
}

/// `pending`: whether work that outlives the turn, such as a background child or shell, can still wake the session.
fn pending(st: &TurnState) -> bool {
    !st.open_children.is_empty() || !st.shells.is_empty()
}

/// `shellNoticed`: a background shell's notice wakes the session once delivered, so the shell stays pending until
/// then. Only a job's notice wakes it: a user's shell command queues one without a job ID that waits for the next
/// prompt.
fn shell_noticed(st: &mut TurnState, data: &Value) {
    if data.pointer("/item/type").and_then(Value::as_str) != Some("synthetic") {
        return;
    }
    let Some(metadata) = data.pointer("/item/payload/metadata") else { return };
    let (Some(shell), Some(_)) = (metadata.get("shellID").and_then(Value::as_str), metadata.get("jobID").and_then(Value::as_str)) else { return };
    st.shells.insert(shell.into(), Some(s(data, "inboxID").into()));
}

fn record(st: &mut TurnState, t: Option<&Value>) {
    let t = tokens(t.unwrap_or(&Value::Null));
    st.usage_turn = Some(match st.usage_turn {
        Some(u) => [u[0] + t[0], u[1] + t[1], u[2] + t[2], u[3] + t[3], u[4] + t[4]],
        None => t,
    });
    st.usage_last = Some(t);
}

fn session_event(st: &mut TurnState, ty: &str, data: &Value, event: &Value, ctx: &Ctx, child: Option<&Child>) -> Vec<Out> {
    let sid = child.map(|c| c.id.clone()).unwrap_or_else(|| ctx.session.clone());
    let send = |u: Value| route(ctx, child, u);
    let standard = ctx.caps.compaction && (child.is_none() || ctx.caps.child_updates);
    let tool_key = |id: &str| format!("{}:{id}", s(data, "sessionID"));
    match ty {
        "session.step.started" => {
            if st.retries.remove(&sid).is_none() {
                return vec![];
            }
            send(json!({"sessionUpdate": "session_info_update", "_meta": {"opencode/retry": null}}))
        }
        "session.retry.scheduled" => {
            let at = data.get("at").and_then(Value::as_i64).unwrap_or(0);
            let retry = json!({
                "attempt": data.get("attempt"),
                "nextRetryAt": chrono::DateTime::from_timestamp_millis(at).map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default(),
                "error": data.get("error"),
            });
            st.retries.insert(sid, retry.clone());
            send(json!({"sessionUpdate": "session_info_update", "_meta": {"opencode/retry": retry}}))
        }
        "session.compaction.started" | "session.compaction.ended" | "session.compaction.failed" => {
            let reason = data.get("reason").cloned().unwrap_or(Value::Null);
            let open_id = || data.get("inputID").and_then(Value::as_str).map(String::from).unwrap_or_else(|| oc_schema::id::message_from_event(s(event, "id")));
            match ty {
                "session.compaction.started" => {
                    let id = open_id();
                    st.compactions.insert(sid, (id.clone(), reason.clone()));
                    send(compaction_update("started", &id, &reason, None, None, standard))
                }
                "session.compaction.ended" => match st.compactions.remove(&sid) {
                    None => vec![],
                    Some((id, _)) => send(compaction_update("completed", &id, &reason, data.get("text").and_then(Value::as_str), None, standard)),
                },
                _ => {
                    let current = st.compactions.remove(&sid);
                    let (id, opened) = match current {
                        Some((id, _)) => (id, true),
                        None => (open_id(), false),
                    };
                    let mut out = vec![];
                    if !opened && standard {
                        out.extend(send(compaction_update("started", &id, &reason, None, None, standard)));
                    }
                    out.extend(send(compaction_update("failed", &id, &reason, None, data.get("error"), standard)));
                    out
                }
            }
        }
        "session.compaction.delta" => match st.compactions.get(&sid) {
            Some((id, _)) if standard => send(json!({"sessionUpdate": "compaction_summary_chunk", "compactionId": id, "content": {"type": "text", "text": s(data, "text")}})),
            _ => vec![],
        },
        "session.text.delta" => send(json!({"sessionUpdate": "agent_message_chunk", "messageId": s(data, "assistantMessageID"), "content": {"type": "text", "text": s(data, "delta")}})),
        "session.reasoning.delta" => send(json!({
            "sessionUpdate": "agent_thought_chunk",
            "messageId": format!("{}:reasoning:{}", s(data, "assistantMessageID"), data.get("ordinal").cloned().unwrap_or(Value::Null)),
            "content": {"type": "text", "text": s(data, "delta")},
        })),
        "session.tool.input.started" => {
            let id = s(data, "id");
            st.tools.insert(tool_key(id), Tracked { session: s(data, "sessionID").into(), id: id.into(), name: s(data, "name").into(), input: json!({}), metadata: json!({}) });
            send(with_update("tool_call", pending_tool_call(id, s(data, "name"), &json!({}), None, &ctx.cwd)))
        }
        "session.tool.called" => {
            let id = s(data, "id");
            let k = tool_key(id);
            let mut t = st.tools.get(&k).cloned().unwrap_or(Tracked { session: s(data, "sessionID").into(), id: id.into(), name: "tool".into(), input: json!({}), metadata: json!({}) });
            t.input = data.get("input").cloned().unwrap_or(json!({}));
            st.tools.insert(k, t.clone());
            send(with_update("tool_call_update", running_update(id, &t.name, &t.input, &ctx.cwd)))
        }
        "session.tool.progress" => {
            let id = s(data, "id");
            let k = tool_key(id);
            let Some(t) = st.tools.get_mut(&k) else { return vec![] };
            t.metadata = data.get("metadata").cloned().unwrap_or(json!({}));
            let t = t.clone();
            send(with_update("tool_call_update", running_update(id, &t.name, &t.input, &ctx.cwd)))
        }
        "session.tool.success" => {
            let id = s(data, "id");
            let t = st.tools.remove(&tool_key(id)).unwrap_or(Tracked { session: sid.clone(), id: id.into(), name: "tool".into(), input: json!({}), metadata: json!({}) });
            // A shell moved to the background reports its end through a notice that wakes the session. A command
            // that exits at once can queue its notice first; keep the notice it already has.
            if data.pointer("/metadata/status").and_then(Value::as_str) == Some("running")
                && let Some(shell) = data.pointer("/metadata/shellID").and_then(Value::as_str)
            {
                st.shells.entry(shell.into()).or_insert(None);
            }
            let update = with_update("tool_call_update", completed_update(id, &t.name, &t.input, data.get("content").unwrap_or(&json!([])), data.get("metadata"), &ctx.cwd));
            send(with_completed_diffs(update, &t.name, &t.input, data.get("metadata"), &ctx.cwd))
        }
        "session.tool.failed" => {
            let id = s(data, "id");
            let t = st.tools.remove(&tool_key(id)).unwrap_or(Tracked { session: sid.clone(), id: id.into(), name: "tool".into(), input: json!({}), metadata: json!({}) });
            let metadata = data.get("metadata").filter(|m| !m.is_null()).cloned().unwrap_or(t.metadata.clone());
            let content = data.get("content").filter(|c| !c.is_null()).cloned().unwrap_or(json!([]));
            send(with_update(
                "tool_call_update",
                error_update(id, &t.name, &t.input, &content, Some(&metadata), data.pointer("/error/message").and_then(Value::as_str).unwrap_or(""), &ctx.cwd),
            ))
        }
        _ => vec![],
    }
}

fn abandon(st: &mut TurnState, ctx: &Ctx) -> Vec<Out> {
    let mut out = vec![];
    for t in std::mem::take(&mut st.tools).into_values() {
        let child = st.children.get(&t.session).cloned();
        out.extend(route(ctx, child.as_ref(), with_update("tool_call_update", error_update(&t.id, &t.name, &t.input, &json!([]), Some(&t.metadata), "Cancelled", &ctx.cwd))));
    }
    if let Some((id, reason)) = st.compactions.remove(&ctx.session) {
        out.extend(route(ctx, None, compaction_update("failed", &id, &reason, None, Some(&json!({"type": "aborted", "message": "Compaction cancelled"})), ctx.caps.compaction)));
    }
    out
}

/// What a subscription's queue carries (`turn.ts` `Event`): the server's events, and the markers `open` and the ask
/// worker put between them.
enum Ev {
    Event(Value),
    /// The next prompt takes the subscription over: the background consumer stops here.
    Prompt,
    /// One of a prompt's own asks was answered, so its consumer checks again whether it may respond.
    Replied,
    /// The feed ended or failed.
    End,
}

/// An ask in a subscription's registry (`turn.ts` `Ask`).
struct Pending {
    session: String,
    /// The tool call that raised it, while that call runs in the foreground.
    tool: Option<String>,
    /// The prompt whose response waits for it: set for an ask of the prompt's own session that no completed call
    /// raised.
    prompt: Option<String>,
    settled: watch::Sender<bool>,
}

/// An attached session's event subscription (`turn.ts` `Subscription`), kept across its prompts (2.6.7, #74441).
/// Its queue is read by one consumer at a time: the prompt's turn, or the background consumer between prompts. The
/// asks raised on it are registered here and asked one at a time by its worker.
struct Sub {
    tx: mpsc::UnboundedSender<Ev>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Ev>>,
    ended: std::sync::atomic::AtomicBool,
    asks: Mutex<HashMap<String, Pending>>,
    ask_tx: mpsc::UnboundedSender<Queued>,
    /// The subscription's scope: closing it stops the feed and the worker (the ask in progress gets its fallback).
    closed: watch::Sender<bool>,
    /// Its entry in `Agent::listeners`.
    listener: u64,
}

impl Sub {
    /// `take`: the next event or marker; a feed that ended means the server is unavailable.
    async fn take(&self) -> R<Ev> {
        if self.ended.load(Ordering::SeqCst) {
            return Err(AcpError::server_unavailable());
        }
        let next = self.rx.lock().await.recv().await;
        match next {
            Some(Ev::End) | None => {
                self.ended.store(true, Ordering::SeqCst);
                Err(AcpError::server_unavailable())
            }
            Some(ev) => Ok(ev),
        }
    }

    fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// `withdraw`: the ask was settled elsewhere, so it is not asked, or its request is cancelled.
    fn withdraw(&self, id: &str) {
        if let Some(pending) = self.asks.lock().remove(id) {
            pending.settled.send_replace(true);
        }
    }
}

/// One consumer of a subscription (`turn.ts` `Turn`): a prompt's, or the background consumer's (no start ID).
#[derive(Clone)]
struct Turn {
    ctx: Ctx,
    state: Arc<Mutex<TurnState>>,
    sub: Arc<Sub>,
    /// The turn's cancellation (`cancelled`); never set for a background consumer.
    cancel: Arc<watch::Sender<bool>>,
}

/// How a prompt's execution ended.
enum Exit {
    Done(&'static str),
    Interrupted,
    Failed(AcpError),
}

/// An ask waiting for the worker.
struct Queued {
    id: String,
    kind: AskKind,
    ctx: Ctx,
    cancel: watch::Receiver<bool>,
    settled: watch::Receiver<bool>,
}

enum AskKind {
    Permission { event: Value, tool: Option<Tracked>, child: Option<Child> },
    Form { form: Value, child: Option<Child>, schema: Value },
}

enum Outcome {
    Settled,
    Fallback,
    Answer(Option<Value>),
}

/// `CancelDrainTimeout`: core acknowledges an interrupt before its cleanup settles, and its shell tool waits 3s
/// before SIGKILL.
const CANCEL_DRAIN: Duration = Duration::from_secs(5);

/// Waits until the flag is set: true once it is, false if it never can be (its sender is gone).
async fn raised(rx: &mut watch::Receiver<bool>) -> bool {
    rx.wait_for(|v| *v).await.is_ok()
}

impl Agent {
    async fn prompt(self: Arc<Self>, id: &str, blocks: Vec<Value>, responded: watch::Receiver<bool>) -> R<Value> {
        let (cwd, sel) = self.selection(id)?;
        let scope = self.sessions.lock().get(id).map(|a| a.scope.clone()).ok_or_else(|| AcpError::session_not_found(id))?;
        let cancel = Arc::new(watch::channel(false).0);
        let (done_tx, done_rx) = watch::channel(false);
        {
            let mut turns = self.turns.lock();
            if turns.contains_key(id) {
                return Err(AcpError::service_failure(&format!("Session already has an active ACP prompt: {id}"), Some("session"), None));
            }
            turns.insert(id.to_string(), Arc::new(TurnCtl { cancel: cancel.clone(), done: done_rx }));
        }
        let result = self.clone().run_turn(id, &cwd, &sel, &scope, blocks, cancel, responded).await;
        self.turns.lock().remove(id);
        let _ = done_tx.send(true);
        result
    }

    /// `run`: prepares the prompt, opens (or takes over) the session's subscription, executes the prompt, hands the
    /// subscription to the background consumer and settles the response.
    #[allow(clippy::too_many_arguments)]
    async fn run_turn(
        self: Arc<Self>,
        id: &str,
        cwd: &str,
        sel: &Selection,
        scope: &Arc<watch::Sender<bool>>,
        blocks: Vec<Value>,
        cancel: Arc<watch::Sender<bool>>,
        responded: watch::Receiver<bool>,
    ) -> R<Value> {
        let mut cancelled = cancel.subscribe();
        self.restore_mcp(id, cwd).await?;
        let catalog = self.catalog(cwd).await?;
        let prepared = prepare(&catalog, &blocks)?;
        let caps = *self.caps.lock();
        // Commands don't have a matching inbox delivery. Leave the existing consumer running.
        let active = self.backgrounds.lock().get(id).is_some_and(|b| b.active.is_some() && Arc::ptr_eq(&b.scope, scope));
        if prepared.command.is_some() && active {
            let exit = tokio::select! {
                r = self.submit(id, &prepared) => match r {
                    Ok(()) => Exit::Done("succeeded"),
                    Err(e) => Exit::Failed(e),
                },
                _ = raised(&mut cancelled) => {
                    self.interrupt(id).await;
                    Exit::Interrupted
                }
            };
            return self.settle(id, &catalog, sel, &TurnState::default(), exit).await;
        }
        let ctx = Ctx { session: id.to_string(), cwd: cwd.to_string(), start: Some(prepared.start_id.clone()), caps };
        let state = Arc::new(Mutex::new(TurnState::default()));
        let (turn, background) = self.open(id, scope, ctx, state.clone(), cancel.clone()).await?;
        let background = Mutex::new(background);
        let exit = self.execute(&turn, &background, &prepared, &mut cancelled).await;
        self.handoff(id, scope, &turn, background.into_inner(), &exit, responded);
        let st = state.lock().clone();
        self.settle(id, &catalog, sel, &st, exit).await
    }

    /// `open`: takes over the subscription the background consumer of this attachment is reading, which drains it
    /// up to the prompt's marker and stops; its queued events, asks and ask worker stay. Without one, opens a new
    /// subscription and inherits the previous turn's children, shells, asks and tools.
    async fn open(self: &Arc<Self>, id: &str, scope: &Arc<watch::Sender<bool>>, ctx: Ctx, state: Arc<Mutex<TurnState>>, cancel: Arc<watch::Sender<bool>>) -> R<(Turn, Option<Turn>)> {
        let previous = {
            let mut backgrounds = self.backgrounds.lock();
            match backgrounds.remove(id) {
                Some(b) if Arc::ptr_eq(&b.scope, scope) => Some(b),
                _ => None,
            }
        };
        if let Some(previous) = previous {
            if let Some((turn, handle)) = previous.active {
                let _ = turn.sub.tx.send(Ev::Prompt);
                let _ = handle.await;
                if !turn.sub.is_closed() {
                    return Ok((Turn { ctx, state, sub: turn.sub.clone(), cancel }, Some(turn)));
                }
            }
            let inherited = inherit(&previous.state.lock());
            *state.lock() = inherited;
        }
        let stream = self.client.subscribe().await.map_err(|_| AcpError::server_unavailable())?;
        let listener = self.serial.fetch_add(1, Ordering::SeqCst) as u64;
        let mut depth = HashMap::from([(id.to_string(), 0)]);
        for child in state.lock().children.values() {
            depth.insert(child.id.clone(), child.depth);
        }
        self.listeners.lock().insert(listener, depth);
        let (tx, rx) = mpsc::unbounded_channel();
        let (ask_tx, ask_rx) = mpsc::unbounded_channel();
        let sub = Arc::new(Sub {
            tx: tx.clone(),
            rx: tokio::sync::Mutex::new(rx),
            ended: std::sync::atomic::AtomicBool::new(false),
            asks: Mutex::new(HashMap::new()),
            ask_tx,
            closed: watch::channel(false).0,
            listener,
        });
        tokio::spawn(self.clone().pump(stream, tx, sub.closed.subscribe()));
        tokio::spawn(self.clone().ask_worker(sub.clone(), ask_rx));
        Ok((Turn { ctx, state, sub, cancel }, None))
    }

    /// Feeds the subscription's queue. Every listener sees a new descendant before any consumer can handle its asks,
    /// even while the closer listener is still sending tool updates.
    async fn pump(self: Arc<Self>, mut stream: EventStream, tx: mpsc::UnboundedSender<Ev>, mut closed: watch::Receiver<bool>) {
        loop {
            let next = tokio::select! {
                next = stream.next() => next,
                _ = raised(&mut closed) => return,
            };
            match next {
                Some(Ok(event)) => {
                    self.index(&event);
                    if tx.send(Ev::Event(event)).is_err() {
                        return;
                    }
                }
                _ => {
                    let _ = tx.send(Ev::End);
                    return;
                }
            }
        }
    }

    /// Records a new session's depth below every listener that knows its parent.
    fn index(&self, event: &Value) {
        if s(event, "type") != "session.created" {
            return;
        }
        let Some(parent) = event.pointer("/data/parentID").and_then(Value::as_str) else { return };
        let child = event.pointer("/data/sessionID").and_then(Value::as_str).unwrap_or("");
        for listener in self.listeners.lock().values_mut() {
            if let Some(depth) = listener.get(parent).copied() {
                listener.insert(child.to_string(), depth + 1);
            }
        }
    }

    fn close_sub(&self, sub: &Sub) {
        sub.closed.send_replace(true);
        self.listeners.lock().remove(&sub.listener);
    }

    /// Stops what the background consumer of a session that is detached or attached again was doing, before the
    /// request that did it responds, so a closer listener gone no longer holds back the others.
    fn drop_background(&self, id: &str) {
        let removed = self.backgrounds.lock().remove(id);
        if let Some((turn, handle)) = removed.and_then(|b| b.active) {
            self.close_sub(&turn.sub);
            handle.abort();
        }
    }

    async fn interrupt(&self, id: &str) {
        if let Err(e) = self.client.call("session.interrupt", Req::new().path("sessionID", id)).await {
            tracing::warn!(cause = %e, "ACP server interrupt failed");
        }
    }

    async fn submit(&self, id: &str, prepared: &Prepared) -> R<()> {
        let c = &self.client;
        if !prepared.synthetic.is_empty() {
            c.call("session.synthetic", Req::new().path("sessionID", id).body(json!({"text": prepared.synthetic.join("\n\n"), "description": "ACP embedded context", "delivery": "steer", "resume": false})))
                .await
                .map_err(classify)?;
        }
        if prepared.start_compaction {
            c.call("session.compact", Req::new().path("sessionID", id).body(json!({"id": prepared.start_id}))).await.map_err(classify)?;
        } else if let Some(cmd) = &prepared.command {
            let args = prepared.slash.as_ref().map(|(_, a)| a.clone()).unwrap_or_default();
            c.call("session.command", Req::new().path("sessionID", id).body(json!({"name": cmd.get("name"), "text": args, "files": prepared.files, "delivery": "steer"})))
                .await
                .map_err(classify)?;
        } else {
            c.call("session.prompt", Req::new().path("sessionID", id).body(prepared.prompt_body(None))).await.map_err(classify)?;
        }
        Ok(())
    }

    /// `execute`: the feed opens with `server.connected`, so every event the submission causes comes after it. A
    /// command responds once submitted; a prompt once its execution ended and its own asks were answered.
    async fn execute(&self, turn: &Turn, background: &Mutex<Option<Turn>>, prepared: &Prepared, cancelled: &mut watch::Receiver<bool>) -> Exit {
        if *cancelled.borrow() {
            return Exit::Interrupted;
        }
        if background.lock().is_none() {
            let first = tokio::select! {
                first = turn.sub.take() => first,
                _ = raised(cancelled) => return Exit::Interrupted,
            };
            match first {
                Ok(Ev::Event(e)) if s(&e, "type") == "server.connected" => {}
                Ok(_) => {
                    tracing::warn!("expected server.connected");
                    return Exit::Failed(AcpError::defect());
                }
                Err(e) => return Exit::Failed(e),
            }
        }
        let consume = self.consume(turn, background);
        tokio::pin!(consume);
        let submit = self.submit(&turn.ctx.session, prepared);
        tokio::pin!(submit);
        let mut consumed: Option<R<&'static str>> = None;
        let submitted = loop {
            tokio::select! {
                biased;
                _ = raised(cancelled) => return self.wind_down(turn, consume.as_mut(), consumed).await,
                r = &mut submit => break r,
                r = &mut consume, if consumed.is_none() => consumed = Some(r),
            }
        };
        if let Err(e) = submitted {
            return Exit::Failed(e);
        }
        if prepared.command.is_some() {
            return Exit::Done("succeeded");
        }
        let result = match consumed {
            Some(r) => r,
            None => tokio::select! {
                biased;
                _ = raised(cancelled) => return self.wind_down(turn, consume.as_mut(), None).await,
                r = &mut consume => r,
            },
        };
        match result {
            Ok(terminal) => Exit::Done(terminal),
            Err(e) => Exit::Failed(e),
        }
    }

    /// `windDown`: interrupts the session; a started turn gets a moment to reach its terminal, after which its open
    /// tool calls and compaction are failed for the client.
    async fn wind_down(&self, turn: &Turn, consume: std::pin::Pin<&mut impl std::future::Future<Output = R<&'static str>>>, consumed: Option<R<&'static str>>) -> Exit {
        self.interrupt(&turn.ctx.session).await;
        if !turn.state.lock().started {
            return Exit::Interrupted;
        }
        let drained = match consumed {
            Some(r) => r.is_ok(),
            None => matches!(tokio::time::timeout(CANCEL_DRAIN, consume).await, Ok(Ok(_))),
        };
        if !drained {
            let outs = abandon(&mut turn.state.lock(), &turn.ctx);
            self.emit(turn, outs);
        }
        Exit::Interrupted
    }

    /// `consume`: an idle session can wake even after the prompt was submitted, so until the prompt's own delivery
    /// its events go to the background consumer it took over. After the terminal, the turn keeps reading (for the
    /// background) until every ask of this prompt is answered.
    async fn consume(&self, turn: &Turn, background: &Mutex<Option<Turn>>) -> R<&'static str> {
        loop {
            let Ev::Event(event) = turn.sub.take().await? else { continue };
            let previous = background.lock().clone();
            if let Some(previous) = previous {
                let delivered = s(&event, "type") == "session.inbox.delivered"
                    && event.pointer("/data/sessionID").and_then(Value::as_str) == Some(turn.ctx.session.as_str())
                    && event.pointer("/data/inboxID").and_then(Value::as_str) == turn.ctx.start.as_deref();
                if !delivered {
                    self.advance(&previous, &event);
                    continue;
                }
                let inherited = inherit(&previous.state.lock());
                *turn.state.lock() = inherited;
                *background.lock() = None;
            }
            let Some(terminal) = self.advance(turn, &event) else { continue };
            // Keep reading settlements even when a foreground reply is queued behind a child's dialog.
            let next = self.background_turn(turn);
            *background.lock() = Some(next.clone());
            while turn.sub.asks.lock().values().any(|a| a.prompt.is_some() && a.prompt == turn.ctx.start) {
                if let Ev::Event(event) = turn.sub.take().await? {
                    self.advance(&next, &event);
                }
            }
            return Ok(terminal);
        }
    }

    /// The background consumer that follows a prompt: no start ID, so it streams every turn that wakes the session.
    fn background_turn(&self, turn: &Turn) -> Turn {
        let state = TurnState { started: false, ..turn.state.lock().clone() };
        Turn { ctx: Ctx { start: None, ..turn.ctx.clone() }, state: Arc::new(Mutex::new(state)), sub: turn.sub.clone(), cancel: Arc::new(watch::channel(false).0) }
    }

    /// `advance`: folds one event and sends its outputs. A script moved to the background stops holding the prompt
    /// with its pending permissions; an interrupted execution withdraws its tools' permissions (`Permission.assert`
    /// drops them silently) while other sessions can still be running.
    fn advance(&self, turn: &Turn, event: &Value) -> Option<&'static str> {
        let ty = s(event, "type");
        let data = event.get("data").unwrap_or(&Value::Null);
        let sid = s(data, "sessionID");
        if ty == "session.tool.success" && data.pointer("/metadata/jobID").is_some_and(Value::is_string) {
            for ask in turn.sub.asks.lock().values_mut() {
                if ask.session == sid && ask.tool.as_deref() == Some(s(data, "id")) {
                    ask.tool = None;
                    ask.prompt = None;
                }
            }
        }
        if ty == "session.execution.interrupted" {
            let ids: Vec<String> = turn.sub.asks.lock().iter().filter(|(_, a)| a.tool.is_some() && a.session == sid).map(|(id, _)| id.clone()).collect();
            for id in ids {
                turn.sub.withdraw(&id);
                turn.state.lock().asks.remove(&id);
            }
        }
        let (outs, terminal) = {
            let mut st = turn.state.lock();
            fold(&mut st, event, &turn.ctx)
        };
        self.emit(turn, outs);
        terminal
    }

    /// `followBackground`: keeps folding the feed after the prompt's response, so wakes (MCP events, media and job
    /// completions, subagent reports, shell notices) and child asks reach the client, until the next prompt's marker.
    async fn follow(&self, turn: &Turn) -> R<()> {
        loop {
            match turn.sub.take().await? {
                Ev::Prompt => return Ok(()),
                Ev::Event(event) => {
                    self.advance(turn, &event);
                }
                _ => {}
            }
        }
    }

    /// The background consumer: after the prompt's response, follows until the next prompt takes the subscription
    /// over. The feed ending or the session's scope closing (close, delete, attached again) closes the subscription.
    async fn run_background(self: Arc<Self>, id: String, serial: u64, turn: Turn, mut scope: watch::Receiver<bool>, mut responded: watch::Receiver<bool>) {
        let followed = tokio::select! {
            r = async {
                let _ = responded.wait_for(|r| *r).await;
                self.follow(&turn).await
            } => r.is_ok(),
            _ = raised(&mut scope) => false,
        };
        if !followed {
            {
                let mut backgrounds = self.backgrounds.lock();
                if backgrounds.get(&id).is_some_and(|b| b.serial == serial) {
                    backgrounds.remove(&id);
                }
            }
            self.close_sub(&turn.sub);
        }
    }

    /// `handoff`: after the prompt (or with its execution failed after taking over a background consumer), the
    /// subscription goes to a background consumer once the response was sent, since MCP events and job completions
    /// can wake an idle session again and again without a known child or shell. A failed execution closes it, and so
    /// does a prompt cancelled before anything started with no work pending (keeping its children for the next
    /// prompt).
    fn handoff(self: &Arc<Self>, id: &str, scope: &Arc<watch::Sender<bool>>, turn: &Turn, background: Option<Turn>, exit: &Exit, responded: watch::Receiver<bool>) {
        let current = self.sessions.lock().get(id).is_some_and(|a| Arc::ptr_eq(&a.scope, scope)) && !*scope.borrow();
        if background.is_none() {
            if matches!(exit, Exit::Failed(_)) {
                return self.close_sub(&turn.sub);
            }
            let (idle, children) = {
                let st = turn.state.lock();
                (!st.started && !pending(&st), !st.children.is_empty())
            };
            // A cancelled prompt may already have scheduled work that will wake this session.
            if matches!(exit, Exit::Interrupted) && idle {
                if children && current {
                    let serial = self.serial.fetch_add(1, Ordering::SeqCst) as u64;
                    self.backgrounds.lock().insert(id.into(), Background { scope: scope.clone(), state: turn.state.clone(), active: None, serial });
                }
                return self.close_sub(&turn.sub);
            }
        }
        if !current {
            return self.close_sub(&turn.sub);
        }
        let next = background.unwrap_or_else(|| self.background_turn(turn));
        let serial = self.serial.fetch_add(1, Ordering::SeqCst) as u64;
        let mut backgrounds = self.backgrounds.lock();
        let handle = tokio::spawn(self.clone().run_background(id.to_string(), serial, next.clone(), scope.subscribe(), responded));
        backgrounds.insert(id.into(), Background { scope: scope.clone(), state: next.state.clone(), active: Some((next, handle)), serial });
    }

    /// `settle`: the response, or the turn's failure.
    async fn settle(&self, id: &str, catalog: &Catalog, sel: &Selection, st: &TurnState, exit: Exit) -> R<Value> {
        let terminal = match exit {
            Exit::Failed(e) => return Err(e),
            Exit::Interrupted => "interrupted",
            Exit::Done(terminal) => terminal,
        };
        if terminal != "interrupted"
            && let Some(error) = st.step_error.clone().or(st.execution_error.clone())
        {
            let ty = s(&error, "type");
            if ty == "provider.auth" {
                return Err(AcpError::auth_required());
            }
            if ty != "aborted" && ty != "provider.content-filter" {
                let msg = s(&error, "message");
                return Err(AcpError::service_failure(if msg.is_empty() { "OpenCode prompt failed" } else { msg }, Some("session"), Some(ty)).with_retry_hints(&error));
            }
        }
        // usage update
        if let Some(last) = st.usage_last {
            let used: i64 = last.iter().sum();
            let model = sel.model.clone().or_else(|| self.selection(id).ok().and_then(|(_, s)| s.model)).unwrap_or(catalog.default_model.clone());
            let size = find_model(catalog, s(&model, "providerID"), s(&model, "id")).and_then(|m| m.pointer("/limit/context")).and_then(Value::as_f64).filter(|c| *c > 0.0);
            if used > 0
                && let Some(size) = size
            {
                let (info, subagents) = tokio::join!(self.client.call("session.get", Req::new().path("sessionID", id)), subagent_cost(&self.client, id.to_string()));
                match info.and_then(|v| Ok((v, subagents?))) {
                    Ok((v, subagents)) => {
                        // Subagents record their spend on their own sessions; the session's cost includes them, as the TUI's
                        // does (2.4.3).
                        let cost = v.pointer("/data/cost").and_then(Value::as_f64).unwrap_or(0.0) + subagents;
                        self.conn.update(id, json!({"sessionUpdate": "usage_update", "used": used, "size": size as i64, "cost": {"amount": js_number(cost), "currency": "USD"}}));
                    }
                    Err(e) => tracing::warn!(cause = %e, "ACP usage update failed"),
                }
            }
        }
        let error_type = st.step_error.as_ref().or(st.execution_error.as_ref()).map(|e| s(e, "type").to_string());
        let stop = if terminal == "interrupted" || error_type.as_deref() == Some("aborted") {
            "cancelled"
        } else if st.finish.as_deref() == Some("length") {
            "max_tokens"
        } else if st.finish.as_deref() == Some("content-filter") || error_type.as_deref() == Some("provider.content-filter") {
            "refusal"
        } else {
            "end_turn"
        };
        let mut response = json!({"stopReason": stop});
        if let Some(t) = st.usage_turn {
            let mut usage = json!({"inputTokens": t[0], "outputTokens": t[1], "totalTokens": t.iter().sum::<i64>()});
            if t[2] > 0 {
                usage["thoughtTokens"] = json!(t[2]);
            }
            if t[3] > 0 {
                usage["cachedReadTokens"] = json!(t[3]);
            }
            if t[4] > 0 {
                usage["cachedWriteTokens"] = json!(t[4]);
            }
            response["usage"] = usage;
        }
        response["_meta"] = match st.retries.get(id) {
            Some(r) => json!({"opencode/retry": r}),
            None => json!({}),
        };
        Ok(response)
    }

    /// `interpret`: sends a fold's outputs. Only the closest attached listener asks a descendant's permission or form
    /// (a directly attached session is at depth zero), and only once across listeners.
    fn emit(&self, turn: &Turn, outs: Vec<Out>) {
        for o in outs {
            match o {
                Out::Update(u) => self.conn.update(&turn.ctx.session, u),
                Out::Child(u) => self.conn.notify(CHILD_UPDATE_METHOD, u),
                Out::Permission { event, tool, child } => {
                    let data = event.get("data").cloned().unwrap_or(Value::Null);
                    let id = s(&data, "id");
                    if !self.claim(id, child.as_ref()) {
                        continue;
                    }
                    let source = data.get("source").is_some_and(|s| !s.is_null());
                    let tool_id = tool.as_ref().map(|t| t.id.clone());
                    self.queue_ask(turn, id, s(&data, "sessionID"), source, tool_id, AskKind::Permission { event: event.clone(), tool, child });
                }
                Out::Form { form, child } => {
                    if !self.claim(s(&form, "id"), child.as_ref()) {
                        continue;
                    }
                    match form_schema(&form, turn.ctx.caps) {
                        Some(schema) => {
                            let (id, session) = (s(&form, "id").to_string(), s(&form, "sessionID").to_string());
                            self.queue_ask(turn, &id, &session, false, None, AskKind::Form { form, child, schema });
                        }
                        None => {
                            let client = self.client.clone();
                            tokio::spawn(async move { cancel_form(&client, &form, form.pointer("/metadata/kind").and_then(Value::as_str) == Some("question")).await });
                        }
                    }
                }
                Out::Settled(id) => turn.sub.withdraw(&id),
            }
        }
    }

    /// Whether this listener asks: no closer listener has the session, and no listener asked it yet.
    fn claim(&self, id: &str, child: Option<&Child>) -> bool {
        if let Some(c) = child
            && self.listeners.lock().values().any(|l| l.get(&c.id).is_some_and(|depth| *depth < c.depth))
        {
            return false;
        }
        self.seen.lock().insert(id.to_string())
    }

    /// `queueAsk`: registers the ask and queues it for the worker. A root ask holds the prompt's response unless a
    /// completed call raised it: such a call can still ask from its background job, even during another prompt.
    fn queue_ask(&self, turn: &Turn, id: &str, session: &str, source: bool, tool: Option<String>, kind: AskKind) {
        let root = session == turn.ctx.session && (!source || tool.is_some());
        let prompt = if root { turn.ctx.start.clone() } else { None };
        let (settled, settled_rx) = watch::channel(false);
        turn.sub.asks.lock().insert(id.to_string(), Pending { session: session.to_string(), tool, prompt, settled });
        let _ = turn.sub.ask_tx.send(Queued { id: id.to_string(), kind, ctx: turn.ctx.clone(), cancel: turn.cancel.subscribe(), settled: settled_rx });
    }

    /// Asks the client one ask at a time, until the subscription closes; the ask in progress then gets its fallback
    /// and the rest are dropped.
    async fn ask_worker(self: Arc<Self>, sub: Arc<Sub>, mut rx: mpsc::UnboundedReceiver<Queued>) {
        let mut closed = sub.closed.subscribe();
        loop {
            let queued = tokio::select! {
                q = rx.recv() => match q {
                    Some(q) => q,
                    None => return,
                },
                _ = raised(&mut closed) => return,
            };
            self.answer(&sub, queued, &mut closed).await;
            if sub.is_closed() {
                return;
            }
        }
    }

    /// One ask: not asked once settled elsewhere, or once its prompt was cancelled (the fallback answers it), which
    /// also cancels a request in progress. A settled ask's request is cancelled without a reply.
    async fn answer(&self, sub: &Sub, queued: Queued, closed: &mut watch::Receiver<bool>) {
        let Queued { id, kind, ctx, mut cancel, mut settled } = queued;
        let for_prompt = || sub.asks.lock().get(&id).is_some_and(|p| p.prompt.is_some());
        let (fallback, method, params) = match &kind {
            AskKind::Permission { event, tool, child } => {
                let data = event.get("data").cloned().unwrap_or(Value::Null);
                ("reject", "session/request_permission", permission_params(&ctx.session, &ctx.cwd, &data, tool.as_ref(), child.as_ref()))
            }
            AskKind::Form { form, child, schema } => {
                let tool_sent = child.as_ref().is_none_or(|c| project_child(&ctx, c));
                let mut p = json!({"mode": "form", "sessionId": ctx.session});
                if tool_sent && let Some(t) = form.pointer("/metadata/tool/id").and_then(Value::as_str) {
                    p["toolCallId"] = json!(match child { Some(c) => format!("{}:{t}", c.id), None => t.to_string() });
                }
                let title = s(form, "title");
                p["message"] = json!(match child.as_ref().and_then(|c| c.title.as_ref()).filter(|t| !t.is_empty()) { Some(ct) => format!("{ct}: {title}"), None => title.to_string() });
                p["requestedSchema"] = schema.clone();
                ("cancel", "elicitation/create", p)
            }
        };
        let outcome = if *settled.borrow() {
            Outcome::Settled
        } else if *cancel.borrow() && for_prompt() {
            Outcome::Fallback
        } else {
            let (rid, mut response) = self.conn.request(method, params);
            let (mut watch_settled, mut watch_cancel) = (true, true);
            loop {
                tokio::select! {
                    biased;
                    r = raised(&mut settled), if watch_settled => match r {
                        true => {
                            self.conn.cancel_request(rid);
                            break Outcome::Settled;
                        }
                        false => watch_settled = false,
                    },
                    _ = raised(closed) => {
                        self.conn.cancel_request(rid);
                        break Outcome::Fallback;
                    }
                    r = raised(&mut cancel), if watch_cancel => {
                        // Only the prompt's own asks end with it.
                        if r && for_prompt() {
                            self.conn.cancel_request(rid);
                            break Outcome::Fallback;
                        }
                        watch_cancel = false;
                    }
                    r = &mut response => break Outcome::Answer(r.ok().and_then(|r| r.ok())),
                }
            }
        };
        let answer = match outcome {
            Outcome::Settled => None,
            Outcome::Fallback => Some(None),
            Outcome::Answer(v) => Some(v),
        };
        if let Some(outcome) = answer {
            match kind {
                AskKind::Permission { event, .. } => {
                    let data = event.get("data").cloned().unwrap_or(Value::Null);
                    let decision = outcome
                        .as_ref()
                        .filter(|o| o.pointer("/outcome/outcome").and_then(Value::as_str) == Some("selected"))
                        .and_then(|o| o.pointer("/outcome/optionId").and_then(Value::as_str))
                        .filter(|d| *d == "once" || *d == "always")
                        .unwrap_or(fallback);
                    let _ = self
                        .client
                        .call("session.permission.reply", Req::new().path("sessionID", s(&data, "sessionID")).path("requestID", s(&data, "id")).body(json!({"decision": decision})))
                        .await;
                }
                AskKind::Form { form, .. } => {
                    let answer = outcome.as_ref().filter(|o| s(o, "action") == "accept").and_then(|o| form_answer(&form, o.get("content").unwrap_or(&json!({}))));
                    match answer {
                        Some(a) => {
                            let r = self
                                .client
                                .call("session.form.reply", Req::new().path("sessionID", s(&form, "sessionID")).path("formID", s(&form, "id")).body(json!({"answer": a})))
                                .await;
                            if let Err(e) = r
                                && !matches!(e.tag(), Some("FormAlreadySettledError") | Some("FormNotFoundError"))
                            {
                                tracing::warn!(cause = %e, "ACP form reply failed");
                                cancel_form(&self.client, &form, false).await;
                            }
                        }
                        None => cancel_form(&self.client, &form, false).await,
                    }
                }
            }
        }
        let removed = sub.asks.lock().remove(&id);
        if removed.is_some_and(|p| p.prompt.is_some()) {
            let _ = sub.tx.send(Ev::Replied);
        }
    }
}

/// `subagentCost`: the cost of a session's subagent sessions, theirs included, page by page.
fn subagent_cost(client: &Client, id: String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<f64, ClientError>> + Send + '_>> {
    Box::pin(async move {
        let mut total = 0.0;
        let mut cursor: Option<String> = None;
        loop {
            let req = match &cursor {
                Some(c) => Req::new().query("cursor", json!(c)).query("limit", json!(100)),
                None => Req::new().query("parentID", json!(id)).query("limit", json!(100)),
            };
            let page = client.call("session.list", req).await?;
            for child in page.get("data").and_then(Value::as_array).cloned().unwrap_or_default() {
                let nested = subagent_cost(client, s(&child, "id").to_string()).await?;
                total += child.get("cost").and_then(Value::as_f64).unwrap_or(0.0) + nested;
            }
            match page.pointer("/cursor/next").and_then(Value::as_str) {
                Some(next) => cursor = Some(next.to_string()),
                None => return Ok(total),
            }
        }
    })
}

/// A number as JavaScript prints it: an integral value without a fraction.
fn js_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 { json!(n as i64) } else { json!(n) }
}

async fn cancel_form(client: &Client, form: &Value, unshown_question: bool) {
    let mut req = Req::new().path("sessionID", s(form, "sessionID")).path("formID", s(form, "id"));
    if unshown_question {
        req = req.query("message", json!(UNSHOWN_QUESTION));
    }
    match client.call("session.form.cancel", req).await {
        Ok(_) => {}
        Err(e) if matches!(e.tag(), Some("FormAlreadySettledError") | Some("FormNotFoundError")) => {}
        Err(_) => {
            let _ = client.call("session.interrupt", Req::new().path("sessionID", s(form, "sessionID"))).await;
        }
    }
}

fn permission_params(root: &str, cwd: &str, data: &Value, tool: Option<&Tracked>, child: Option<&Child>) -> Value {
    let tool_name = tool.map(|t| t.name.clone()).unwrap_or_else(|| s(data, "action").to_string());
    let input = tool.map(|t| t.input.clone()).or_else(|| data.get("metadata").filter(|m| m.is_object()).cloned()).unwrap_or(json!({}));
    let str_of = |k: &str| input.get(k).and_then(Value::as_str).map(String::from);
    let previews = permission_previews(&tool_name, &input, data.get("metadata"), cwd);
    let title = match canonical(&tool_name).as_str() {
        _ if previews.len() > 1 => Some(format!("{} files", previews.len())),
        "external_directory" => str_of("description").or_else(|| str_of("command")).or_else(|| str_of("parentDir")),
        "webfetch" => str_of("url"),
        "websearch" => str_of("query"),
        "grep" | "glob" => str_of("pattern"),
        "read" | "edit" | "write" | "patch" => str_of("path").or_else(|| str_of("filePath")).or_else(|| previews.first().map(|p| s(p, "path").to_string())),
        _ => None,
    };
    let prefixed = |id: &str| match child {
        Some(c) => format!("{}:{id}", c.id),
        None => id.to_string(),
    };
    let title = title.map(|t| match child.and_then(|c| c.title.as_ref()).filter(|t| !t.is_empty()) {
        Some(ct) => format!("{ct}: {t}"),
        None => t,
    });
    let call_id = prefixed(tool.map(|t| t.id.as_str()).unwrap_or(s(data, "id")));
    let mut call = pending_tool_call(&call_id, &tool_name, &input, title.as_deref().or(child.and_then(|c| c.title.as_deref())), cwd);
    let mut locs = locations(&tool_name, &input, cwd);
    if locs.as_array().is_some_and(|a| a.is_empty()) && ["read", "edit", "external_directory"].contains(&s(data, "action")) {
        let mut seen: Vec<String> = vec![];
        for r in data.get("resources").and_then(Value::as_array).cloned().unwrap_or_default() {
            let r = r.as_str().unwrap_or("").trim_end_matches("/*").to_string();
            if r.is_empty() || r.contains('*') || r.contains('?') {
                continue;
            }
            let a = absolutize(&r, cwd);
            if !seen.contains(&a) {
                seen.push(a);
            }
        }
        locs = Value::Array(seen.into_iter().map(|p| json!({"path": p})).collect());
    }
    let o = call.as_object_mut().unwrap();
    match tool {
        Some(t) => {
            o.insert("name".into(), json!(t.name));
        }
        None => {
            o.remove("name");
            o.remove("rawInput");
        }
    }
    o.insert("locations".into(), locs);
    if !previews.is_empty() {
        o.insert("content".into(), Value::Array(previews));
    }
    if let Some(c) = child {
        o.insert("_meta".into(), child_meta(c));
    }
    // A request with no `save` patterns can't be approved for good, so it offers no "Always allow" (2.4.5, #67687).
    let saves = data.get("save").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
    let mut options = vec![json!({"optionId": "once", "kind": "allow_once", "name": "Allow once"})];
    if saves {
        options.push(json!({"optionId": "always", "kind": "allow_always", "name": "Always allow"}));
    }
    options.push(json!({"optionId": "reject", "kind": "reject_once", "name": "Reject"}));
    json!({
        "sessionId": root,
        "toolCall": call,
        "options": options,
    })
}

/// `requestedSchema(form, caps)`
fn form_schema(form: &Value, caps: Caps) -> Option<Value> {
    if !caps.form_elicitation {
        return None;
    }
    let kind = form.pointer("/metadata/kind").and_then(Value::as_str)?;
    if kind != "question" && kind != "websearch.provider" {
        return None;
    }
    let fields: Vec<Value> = form.get("fields").and_then(Value::as_array).cloned().unwrap_or_default().iter().map(elicited).collect();
    if fields.iter().any(collects_secret) {
        return None;
    }
    for f in &fields {
        if s(f, "type") == "external" || f.get("when").and_then(Value::as_array).is_some_and(|w| !w.is_empty()) {
            return None;
        }
        if f.get("hidden") == Some(&json!(true)) && f.get("required") == Some(&json!(true)) && f.get("default").is_none() {
            return None;
        }
    }
    let keys: HashSet<String> = fields.iter().map(|f| s(f, "key").to_string()).collect();
    let visible: Vec<&Value> = fields.iter().filter(|f| f.get("hidden") != Some(&json!(true))).collect();
    let has_options = |f: &Value| s(f, "type") == "multiselect" || f.get("options").is_some();
    for f in &visible {
        if !matches!(s(f, "type"), "string" | "multiselect") || !has_options(f) {
            continue;
        }
        let values: HashSet<String> = f.get("options").and_then(Value::as_array).cloned().unwrap_or_default().iter().map(|o| s(o, "value").to_string()).collect();
        let defaults: Vec<String> = match f.get("default") {
            Some(Value::String(d)) => vec![d.clone()],
            Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
            _ => vec![],
        };
        if defaults.iter().any(|d| !values.contains(d)) {
            return None;
        }
        if f.get("custom") == Some(&json!(true)) {
            if f.get("required") == Some(&json!(true)) || keys.contains(&format!("{}_custom", s(f, "key"))) {
                return None;
            }
            if s(f, "type") == "multiselect" && (f.get("minItems").is_some() || f.get("maxItems").is_some()) {
                return None;
            }
        }
    }
    let mut properties = Map::new();
    let clean = |v: Value| -> Value {
        match v {
            Value::Object(o) => Value::Object(o.into_iter().filter(|(_, v)| !v.is_null()).collect()),
            v => v,
        }
    };
    for f in &visible {
        let key = s(f, "key").to_string();
        let required = f.get("required") == Some(&json!(true));
        let base = |extra: Value| {
            let mut o = json!({"title": f.get("title"), "description": f.get("description")});
            if let Value::Object(e) = extra {
                o.as_object_mut().unwrap().extend(e);
            }
            o
        };
        let string_constraints = || {
            let min = f.get("minLength").and_then(Value::as_i64);
            json!({"format": f.get("format"), "minLength": if required { Some(min.unwrap_or(0).max(1)) } else { min }, "maxLength": f.get("maxLength"), "pattern": f.get("pattern")})
        };
        let options = || -> Value {
            Value::Array(f.get("options").and_then(Value::as_array).cloned().unwrap_or_default().iter().map(|o| clean(json!({"const": o.get("value"), "title": o.get("label"), "description": o.get("description")}))).collect())
        };
        let other = |desc: &str| {
            let mut o = json!({"type": "string", "title": format!("{} (other)", f.get("title").and_then(Value::as_str).unwrap_or(&key)), "description": desc});
            if s(f, "type") == "string" {
                if let Value::Object(c) = string_constraints() {
                    o.as_object_mut().unwrap().extend(c);
                }
            }
            clean(o)
        };
        match s(f, "type") {
            "string" if !has_options(f) => {
                let mut p = base(json!({"type": "string"}));
                if let Value::Object(c) = string_constraints() {
                    p.as_object_mut().unwrap().extend(c);
                }
                p["default"] = f.get("default").cloned().unwrap_or(Value::Null);
                properties.insert(key.clone(), clean(reorder_type(p)));
            }
            "string" => {
                let p = base(json!({"type": "string", "oneOf": options(), "default": f.get("default")}));
                properties.insert(key.clone(), clean(reorder_type(p)));
                if f.get("custom") == Some(&json!(true)) {
                    properties.insert(format!("{key}_custom"), other("Type your own answer"));
                }
            }
            "multiselect" => {
                let min = f.get("minItems").and_then(Value::as_i64);
                let p = base(json!({"type": "array", "items": {"anyOf": options()}, "minItems": if required { Some(min.unwrap_or(0).max(1)) } else { min }, "maxItems": f.get("maxItems"), "default": f.get("default")}));
                properties.insert(key.clone(), clean(reorder_type(p)));
                if f.get("custom") == Some(&json!(true)) {
                    properties.insert(format!("{key}_custom"), other("Add your own answer"));
                }
            }
            "number" | "integer" => {
                let p = base(json!({"type": s(f, "type"), "minimum": f.get("minimum"), "maximum": f.get("maximum"), "default": f.get("default")}));
                properties.insert(key.clone(), clean(reorder_type(p)));
            }
            _ => {
                let p = base(json!({"type": "boolean", "default": f.get("default")}));
                properties.insert(key.clone(), clean(reorder_type(p)));
            }
        }
    }
    Some(json!({"type": "object", "properties": properties, "required": visible.iter().filter(|f| f.get("required") == Some(&json!(true))).map(|f| f.get("key")).collect::<Vec<_>>()}))
}

/// `credentialLike(field)`: the key, title, description or an option label reads like a secret.
fn credential_like(f: &Value) -> bool {
    static CREDENTIAL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)password|passphrase|secret|token|api[_ -]?key|credential|private[_ -]?key").unwrap());
    let mut texts = vec![f.get("key"), f.get("title"), f.get("description")];
    let options = f.get("options").and_then(Value::as_array);
    if matches!(s(f, "type"), "string" | "multiselect") {
        texts.extend(options.into_iter().flatten().map(|o| o.get("label")));
    }
    texts.into_iter().flatten().filter_map(Value::as_str).any(|t| CREDENTIAL.is_match(t))
}

/// `isSelect(field)`: a string or multiselect field with options.
fn is_select(f: &Value) -> bool {
    matches!(s(f, "type"), "string" | "multiselect") && (s(f, "type") == "multiselect" || f.get("options").is_some())
}

/// `elicited(field)`: a choice can't carry a secret, so a choice worded like one is still asked, without its typed
/// answer (2.4.3).
fn elicited(f: &Value) -> Value {
    if !is_select(f) || f.get("custom") != Some(&json!(true)) || !credential_like(f) {
        return f.clone();
    }
    let mut f = f.clone();
    f["custom"] = json!(false);
    f
}

/// `collectsSecret(field)`
fn collects_secret(f: &Value) -> bool {
    if s(f, "type") == "boolean" || (is_select(f) && f.get("custom") != Some(&json!(true))) {
        return false;
    }
    credential_like(f)
}

fn reorder_type(v: Value) -> Value {
    let Value::Object(mut o) = v else { return v };
    let mut out = Map::new();
    if let Some(t) = o.remove("type") {
        out.insert("type".into(), t);
    }
    out.extend(o);
    Value::Object(out)
}

/// `answer(form, response.content)`
fn form_answer(form: &Value, content: &Value) -> Option<Value> {
    let content = content.as_object()?;
    let mut out = Map::new();
    for f in form.get("fields").and_then(Value::as_array).cloned().unwrap_or_default().iter().map(elicited) {
        let key = s(&f, "key").to_string();
        let value = if s(&f, "type") != "external" && f.get("hidden") == Some(&json!(true)) {
            f.get("default").cloned()
        } else {
            let value = content.get(&key).cloned();
            let selectable = matches!(s(&f, "type"), "string" | "multiselect") && f.get("custom") == Some(&json!(true)) && (s(&f, "type") == "multiselect" || f.get("options").is_some());
            match content.get(&format!("{key}_custom")).and_then(Value::as_str).filter(|c| selectable && !c.trim().is_empty()) {
                None => value,
                Some(custom) if s(&f, "type") == "string" => Some(json!(custom)),
                Some(custom) => match value {
                    Some(Value::Array(mut a)) => {
                        a.push(json!(custom));
                        Some(Value::Array(a))
                    }
                    _ => Some(json!([custom])),
                },
            }
        };
        if let Some(v) = value.filter(|v| !v.is_null()) {
            out.insert(key, v);
        }
    }
    Some(Value::Object(out))
}

// ---------------------------------------------------------------------------------------------
// selection / catalog event subscription (`acp/sessions.ts`, `acp/catalog.ts`)

async fn watch_events(agent: Arc<Agent>) {
    let Ok(mut stream) = agent.client.subscribe().await else {
        tracing::warn!("ACP selection event stream failed");
        return;
    };
    while let Some(Ok(event)) = stream.next().await {
        let ty = s(&event, "type").to_string();
        let data = event.get("data").cloned().unwrap_or(Value::Null);
        match ty.as_str() {
            "session.model.selected" | "session.agent.selected" => {
                let sid = s(&data, "sessionID").to_string();
                let change = if ty == "session.model.selected" {
                    Change::Model(data.get("model").cloned().unwrap_or(Value::Null))
                } else {
                    Change::Mode(s(&data, "agent").to_string())
                };
                let before = {
                    let mut sessions = agent.sessions.lock();
                    let Some(a) = sessions.get_mut(&sid) else { continue };
                    if !a.echoed(&change) {
                        continue;
                    }
                    let before = (a.cwd.clone(), a.selection.clone());
                    a.selection = change.apply_to(&a.selection);
                    (before, a.selection.clone())
                };
                let ((cwd, old), new) = before;
                if let Ok(catalog) = agent.catalog(&cwd).await {
                    let (a, b) = (config_options(&catalog, &old), config_options(&catalog, &new));
                    if a != b {
                        agent.conn.update(&sid, json!({"sessionUpdate": "config_option_update", "configOptions": b}));
                    }
                }
            }
            "session.renamed" => {
                let sid = s(&data, "sessionID");
                if agent.sessions.lock().contains_key(sid) {
                    agent.conn.update(sid, json!({"sessionUpdate": "session_info_update", "title": data.get("title")}));
                }
            }
            // ACP has no goal update, so each change to a session's goal is sent as `session_info_update` metadata,
            // `null` once the goal is cleared (2.4.6, #68394).
            "rpc.opencode.goal.changed" => {
                let sid = s(&data, "sessionID");
                if agent.sessions.lock().contains_key(sid) {
                    let goal = data.get("goal").cloned().unwrap_or(Value::Null);
                    agent.conn.update(sid, json!({"sessionUpdate": "session_info_update", "_meta": {"opencode/goal": goal}}));
                }
            }
            "location.shutdown" => agent.location_shutdown(event.pointer("/location/directory").and_then(Value::as_str)),
            "model.updated" | "agent.updated" | "command.updated" | "skill.updated" | "provider.updated" => {
                let dir = event.pointer("/location/directory").and_then(Value::as_str).map(fs_resolve);
                let attached: Vec<(String, String, Selection)> = agent.sessions.lock().iter().map(|(id, a)| (id.clone(), a.cwd.clone(), a.selection.clone())).collect();
                let cwds: HashSet<String> = attached.iter().map(|(_, c, _)| c.clone()).filter(|c| dir.as_ref().is_none_or(|d| fs_resolve(c) == *d)).collect();
                for cwd in cwds {
                    let previous = agent.catalogs.lock().await.get(&fs_resolve(&cwd)).cloned();
                    let Ok(next) = agent.reload(&cwd).await else { continue };
                    let Some(previous) = previous else { continue };
                    for (id, c, sel) in attached.iter().filter(|(_, c, _)| *c == cwd) {
                        let _ = c;
                        let (a, b) = (config_options(&previous, sel), config_options(&next, sel));
                        if a != b {
                            agent.conn.update(id, json!({"sessionUpdate": "config_option_update", "configOptions": b}));
                        }
                        if previous.commands != next.commands {
                            agent.conn.update(id, json!({"sessionUpdate": "available_commands_update", "availableCommands": available_commands(&next)}));
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Handles one incoming JSON-RPC message: a request runs in its own task and is answered when done, a notification
/// cancels, a response settles the agent's own request.
fn dispatch(agent: &Arc<Agent>, msg: Value) {
    let method = msg.get("method").and_then(Value::as_str).map(String::from);
    let id = msg.get("id").cloned();
    match (method, id) {
        (Some(method), Some(id)) => {
            let agent = agent.clone();
            let params = msg.get("params").cloned().unwrap_or(json!({}));
            tokio::spawn(async move {
                let result = agent.handle(&method, params, &id).await;
                let ok = result.is_ok();
                agent.conn.respond(&id, result);
                if let Some(responded) = agent.responded.lock().remove(&id.to_string()) {
                    let _ = responded.send(true);
                }
                let after = agent.after.lock().remove(&id.to_string());
                if ok && let Some((sid, catalog)) = after {
                    agent.after_attach(&sid, &catalog);
                }
            });
        }
        (Some(method), None) => {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            match method.as_str() {
                "session/cancel" => {
                    let a = agent.clone();
                    let sid = s(&params, "sessionId").to_string();
                    tokio::spawn(async move { a.cancel_turn(&sid, false).await });
                }
                "$/cancel_request" => {
                    let rid = params.get("requestId").cloned().unwrap_or(Value::Null).to_string();
                    let sid = agent.prompt_requests.lock().get(&rid).cloned();
                    if let Some(sid) = sid {
                        let a = agent.clone();
                        tokio::spawn(async move { a.cancel_turn(&sid, false).await });
                    }
                }
                _ => {}
            }
        }
        (None, Some(id)) => {
            if let Some(n) = id.as_i64()
                && let Some(tx) = agent.conn.pending.lock().remove(&n)
            {
                let _ = tx.send(match msg.get("error") {
                    Some(e) => Err(e.clone()),
                    None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                });
            }
        }
        (None, None) => {}
    }
}

// ---------------------------------------------------------------------------------------------
// entry (`handlers/acp.ts`)

pub async fn run(global: &Global, input: &Input) -> anyhow::Result<i32> {
    if input.flag("login") {
        return Ok(crate::commands::auth::handle(
            crate::commands::auth::login_flow(global, None, None, vec![], crate::connection::Args::default()).await,
        ));
    }
    unsafe { std::env::set_var("OPENCODE_CLIENT", "acp") };
    let (standalone, endpoint) = Standalone::start(&crate::connection::startup_dir())?;
    let standalone = Arc::new(Mutex::new(standalone));
    let conn = Arc::new(Conn { out: Mutex::new(Box::new(std::io::stdout())), next_id: AtomicI64::new(0), pending: Mutex::new(HashMap::new()) });
    let agent = Agent::new(conn.clone(), Client::new(&endpoint));
    tokio::spawn(watch_events(agent.clone()));

    // stdin reader (blocking thread)
    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<Result<String, String>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = std::io::BufReader::new(stdin.lock());
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if buf.len() > MAX_MESSAGE_BYTES {
                        let _ = line_tx.send(Err(format!("incoming message exceeded the {} MiB limit", MAX_MESSAGE_BYTES / 1024 / 1024)));
                        return;
                    }
                    let line = String::from_utf8_lossy(&buf).trim().to_string();
                    if !line.is_empty() {
                        let _ = line_tx.send(Ok(line));
                    }
                }
            }
        }
    });

    let exited = {
        let standalone = standalone.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let status = standalone.lock().child_mut().try_wait();
                match status {
                    Ok(Some(s)) => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::process::ExitStatusExt;
                            if let Some(sig) = s.signal() {
                                return format!("signal {}", crate::service::signal_name(sig));
                            }
                        }
                        return format!("code {}", s.code().unwrap_or(1));
                    }
                    Ok(None) => {}
                    Err(e) => return e.to_string(),
                }
            }
        }
    };
    let read = async {
        while let Some(line) = line_rx.recv().await {
            let line = match line {
                Ok(l) => l,
                Err(e) => return Some(e),
            };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                conn.send(&json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}));
                continue;
            };
            dispatch(&agent, msg);
        }
        None
    };
    let failure = tokio::select! {
        f = read => f,
        reason = exited => Some(format!("server exited unexpectedly ({reason})")),
    };
    if let Some(f) = failure {
        crate::term::write_stderr(&format!("ocd acp: {f}\n"));
        std::process::exit(1);
    }
    std::process::exit(0);
}

#[cfg(test)]
#[path = "acp_wire.rs"]
mod wire;

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        Catalog {
            models: vec![
                json!({"providerID": "b", "id": "m2", "name": "Two", "variants": [{"id": "high"}, {"id": "x-high"}]}),
                json!({"providerID": "a", "id": "m1", "name": "One"}),
            ],
            default_model: json!({"providerID": "a", "id": "m1"}),
            modes: vec![json!({"id": "build", "name": "Build", "description": ""}), json!({"id": "plan", "name": "Plan", "description": "Plans"})],
            default_mode: "build".into(),
            commands: vec![json!({"name": "review"})],
            ..Default::default()
        }
    }

    #[test]
    fn config_options_shape() {
        let c = catalog();
        let opts = config_options(&c, &Selection { model: Some(json!({"providerID": "b", "id": "m2", "variant": "x-high"})), mode: None });
        assert_eq!(opts[0]["currentValue"], "b/m2");
        assert_eq!(opts[0]["options"][0]["value"], "a/m1");
        assert_eq!(opts[1]["id"], "effort");
        assert_eq!(opts[1]["currentValue"], "x-high");
        assert_eq!(opts[1]["options"][1], json!({"value": "x-high", "name": "X High"}));
        assert_eq!(opts[1]["options"][2]["value"], "default");
        assert_eq!(opts[2]["options"][0], json!({"value": "build", "name": "Build"}));
        assert_eq!(opts[2]["options"][1]["description"], "Plans");
        assert_eq!(available_commands(&c)[1], json!({"name": "compact", "description": "Compact the session"}));
    }

    #[test]
    fn changes() {
        let c = catalog();
        let sel = Selection::default();
        let Change::Model(m) = resolve_change(&c, &sel, "model", "b/m2/high").ok().unwrap() else { panic!() };
        assert_eq!(m, json!({"providerID": "b", "id": "m2", "variant": "high"}));
        assert_eq!(resolve_change(&c, &sel, "model", "z/q").err().unwrap().message, "Invalid params: model not found: z/q");
        assert_eq!(resolve_change(&c, &sel, "mode", "nope").err().unwrap().data, json!({"mode": "nope"}));
        assert_eq!(resolve_change(&c, &sel, "other", "x").err().unwrap().message, "Invalid params: unknown config option: other");
    }

    #[test]
    fn prompt_conversion() {
        let c = catalog();
        let blocks = vec![
            json!({"type": "text", "text": "hi"}),
            json!({"type": "text", "text": "ctx", "annotations": {"audience": ["assistant"]}}),
            json!({"type": "resource_link", "uri": "https://x/remote.png", "name": "remote.png"}),
            json!({"type": "resource", "resource": {"uri": "file:///tmp/a.rs#L3", "text": "code"}}),
        ];
        let p = prepare(&c, &blocks).ok().unwrap();
        assert_eq!(p.text, "hi\n[remote.png](https://x/remote.png)\n[/tmp/a.rs:3]\ncode");
        assert_eq!(p.synthetic, vec!["ctx"]);
        let p = prepare(&c, &[json!({"type": "text", "text": "/review  a b "})]).ok().unwrap();
        assert_eq!(p.slash, Some(("review".into(), "a b".into())));
        assert!(p.command.is_some());
        assert!(prepare(&c, &[json!({"type": "image"})]).err().unwrap().message.contains("image content has no data or uri"));
    }

    #[test]
    fn tool_shapes() {
        let call = pending_tool_call("t1", "bash", &json!({"command": "printf hello"}), None, "/workspace");
        assert_eq!(call["title"], "printf hello");
        assert_eq!(call["kind"], "execute");
        assert_eq!(call["locations"], json!([{"path": "/workspace"}]));
        assert_eq!(call["rawInput"], json!({"command": "printf hello", "cwd": "/workspace"}));
        let w = if cfg!(windows) { r"C:\w" } else { "/w" };
        let err = error_update("t", "read", &json!({"path": "a.txt"}), &json!([]), None, "boom", w);
        assert_eq!(err["content"], json!([{"type": "content", "content": {"type": "text", "text": "boom"}}]));
        assert_eq!(err["locations"], json!([{"path": std::path::Path::new(w).join("a.txt")}]));
    }

    const PATCH: &str = "*** Begin Patch\n*** Update File: b.py\n@@\n def f():\n-    x = 1\n+    x = 2\n     return x\n*** Update File: e.py\n@@\n     a = 1\n-    b = 2\n+    b = 3\n     c = 3\n*** Add File: c.txt\n+hello\n*** Delete File: gone.txt\n*** End Patch";

    fn file(file: &str, patch: &str, status: &str) -> Value {
        json!({"file": file, "patch": patch, "status": status, "additions": 1, "deletions": 1})
    }

    /// Recorded from upstream 2.1.4 `opencode acp` completing a patch call (e.py's patch is trimmed by core, so
    /// its old text is rebuilt from the patch hunks).
    #[test]
    fn completed_patch_diffs_match_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().display().to_string();
        std::fs::write(dir.path().join("b.py"), "def f():\n    x = 2\n    return x\n").unwrap();
        std::fs::write(dir.path().join("e.py"), "    a = 1\n    b = 3\n    c = 3\n").unwrap();
        std::fs::write(dir.path().join("c.txt"), "hello\n").unwrap();
        let metadata = json!({"files": [
            file("b.py", "Index: b.py\n===================================================================\n--- b.py\n+++ b.py\n@@ -1,3 +1,3 @@\n def f():\n-    x = 1\n+    x = 2\n     return x\n", "modified"),
            file("e.py", "Index: e.py\n===================================================================\n--- e.py\n+++ e.py\n@@ -1,3 +1,3 @@\n a = 1\n-b = 2\n+b = 3\n c = 3\n", "modified"),
            file("c.txt", "Index: c.txt\n===================================================================\n--- c.txt\n+++ c.txt\n@@ -0,0 +1,1 @@\n+hello\n", "added"),
            file("gone.txt", "Index: gone.txt\n===================================================================\n--- gone.txt\n+++ gone.txt\n@@ -1,1 +0,0 @@\n-bye\n", "deleted"),
        ], "truncated": false});
        let input = json!({"patchText": PATCH});
        let update = with_update("tool_call_update", completed_update("call_patch", "patch", &input, &json!([{"type": "text", "text": "Success."}]), Some(&metadata), &cwd));
        let update = with_completed_diffs(update, "patch", &input, Some(&metadata), &cwd);
        let p = |f: &str| dir.path().join(f).display().to_string();
        assert_eq!(
            update["content"],
            json!([
                {"type": "content", "content": {"type": "text", "text": "Success."}},
                {"type": "diff", "path": p("b.py"), "oldText": "def f():\n    x = 1\n    return x\n", "newText": "def f():\n    x = 2\n    return x\n"},
                {"type": "diff", "path": p("e.py"), "oldText": "    a = 1\n    b = 2\n    c = 3\n", "newText": "    a = 1\n    b = 3\n    c = 3\n"},
                {"type": "diff", "path": p("c.txt"), "oldText": null, "newText": "hello\n"},
                {"type": "diff", "path": p("gone.txt"), "oldText": "bye\n", "newText": ""},
            ])
        );
        let keys: Vec<&String> = update.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["sessionUpdate", "toolCallId", "status", "locations", "content", "rawOutput"]);
        // The same trimmed patch on an edit call has no hunks to rebuild from, so that file gets no diff.
        let edit = with_completed_diffs(with_update("tool_call_update", json!({"content": []})), "edit", &json!({}), Some(&metadata), &cwd);
        assert_eq!(edit["content"].as_array().unwrap().len(), 3);
        // One file that doesn't decode drops them all; other updates pass through.
        let bad = json!({"files": [metadata["files"][0].clone(), {"file": "x", "patch": "", "status": "renamed", "additions": 0, "deletions": 0}]});
        assert_eq!(with_completed_diffs(with_update("tool_call_update", json!({"content": []})), "edit", &json!({}), Some(&bad), &cwd)["content"], json!([]));
        assert_eq!(with_completed_diffs(json!({"sessionUpdate": "tool_call"}), "edit", &json!({}), Some(&metadata), &cwd), json!({"sessionUpdate": "tool_call"}));
    }

    // `completed-diffs.test.ts`
    #[test]
    fn leaves_a_scripts_changes_alone() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().display().to_string();
        std::fs::write(dir.path().join("a.txt"), "a\nb\nc\n").unwrap();
        let update = json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_1", "status": "completed"});
        let metadata = json!({"files": [
            {"file": "a.txt", "status": "modified", "additions": 1, "deletions": 0, "patch": "@@ -1 +1,2 @@\n a\n+b\n"},
            {"file": "a.txt", "status": "modified", "additions": 1, "deletions": 0, "patch": "@@ -1,2 +1,3 @@\n a\n b\n+c\n"},
        ]});
        assert_eq!(with_completed_diffs(update.clone(), "execute", &json!({"code": "1"}), Some(&metadata), &cwd), update);
    }

    /// Recorded from upstream 2.1.4's permission requests for the same patch and for an edit.
    #[test]
    fn permission_previews_match_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().display().to_string();
        std::fs::write(dir.path().join("b.py"), "def f():\n    x = 1\n    return x\n").unwrap();
        std::fs::write(dir.path().join("e.py"), "    a = 1\n    b = 2\n    c = 3\n").unwrap();
        std::fs::write(dir.path().join("gone.txt"), "bye\n").unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let p = |f: &str| dir.path().join(f).display().to_string();
        let tool = Tracked { session: "s".into(), id: "call_patch".into(), name: "patch".into(), input: json!({"patchText": PATCH}), metadata: json!({}) };
        let params = permission_params("root", &cwd, &json!({"id": "per", "action": "edit", "resources": []}), Some(&tool), None);
        let call = &params["toolCall"];
        assert_eq!(call["title"], "4 files");
        assert_eq!(
            call["content"],
            json!([
                {"type": "diff", "path": p("b.py"), "oldText": "def f():\n    x = 1\n    return x\n", "newText": "def f():\n    x = 2\n    return x\n"},
                {"type": "diff", "path": p("e.py"), "oldText": "    a = 1\n    b = 2\n    c = 3\n", "newText": "    a = 1\n    b = 3\n    c = 3\n"},
                {"type": "diff", "path": p("c.txt"), "oldText": null, "newText": "hello\n"},
                {"type": "diff", "path": p("gone.txt"), "oldText": "bye\n", "newText": ""},
            ])
        );
        let keys: Vec<&String> = call.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["toolCallId", "name", "title", "kind", "status", "locations", "rawInput", "content"]);

        let edit = Tracked { session: "s".into(), id: "call_edit".into(), name: "edit".into(), input: json!({"path": "a.txt", "oldString": "two", "newString": "TWO"}), metadata: json!({}) };
        let data = json!({"id": "per", "action": "edit", "resources": [], "metadata": {"files": [file("a.txt", "Index: a.txt\n===================================================================\n--- a.txt\n+++ a.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n", "modified")]}});
        let call = permission_params("root", &cwd, &data, Some(&edit), None)["toolCall"].clone();
        assert_eq!(call["title"], "a.txt");
        assert_eq!(call["content"], json!([{"type": "diff", "path": p("a.txt"), "oldText": "one\ntwo\nthree\n", "newText": "one\nTWO\nthree\n"}]));
        // A file that no longer matches its patch is left out; a missing file drops every preview.
        std::fs::write(dir.path().join("a.txt"), "changed\n").unwrap();
        assert!(permission_params("root", &cwd, &data, Some(&edit), None)["toolCall"].get("content").is_none());
        std::fs::remove_file(dir.path().join("a.txt")).unwrap();
        assert!(permission_params("root", &cwd, &data, Some(&edit), None)["toolCall"].get("content").is_none());
    }

    // permission.test.ts (2.4.5): "omits Always allow when a permission request has no save patterns"; a request with
    // save patterns keeps all three options.
    #[test]
    fn always_allow_needs_save_patterns() {
        let ids = |data: Value| -> Vec<String> {
            permission_params("root", "/w", &data, None, None)["options"].as_array().unwrap().iter().map(|o| o["optionId"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(ids(json!({"id": "perm_nosave", "action": "shell", "resources": ["*"]})), ["once", "reject"]);
        assert_eq!(ids(json!({"id": "perm_empty", "action": "shell", "resources": ["*"], "save": []})), ["once", "reject"]);
        assert_eq!(ids(json!({"id": "perm_once", "action": "shell", "resources": ["*"], "save": ["printf *"]})), ["once", "always", "reject"]);
        let options = permission_params("root", "/w", &json!({"id": "p", "action": "shell", "save": ["*"]}), None, None)["options"].clone();
        assert_eq!(
            options,
            json!([
                {"optionId": "once", "kind": "allow_once", "name": "Allow once"},
                {"optionId": "always", "kind": "allow_always", "name": "Always allow"},
                {"optionId": "reject", "kind": "reject_once", "name": "Reject"},
            ])
        );
    }

    #[test]
    fn fold_text_and_terminal() {
        let ctx = Ctx { session: "ses_1".into(), cwd: "/w".into(), start: Some("msg_1".into()), caps: Caps::default() };
        let mut st = TurnState::default();
        let ev = |ty: &str, data: Value| json!({"id": "evt_1", "type": ty, "data": data});
        assert!(fold(&mut st, &ev("session.text.delta", json!({"sessionID": "ses_1", "assistantMessageID": "msg_2", "delta": "x"})), &ctx).0.is_empty());
        fold(&mut st, &ev("session.inbox.delivered", json!({"sessionID": "ses_1", "inboxID": "msg_1"})), &ctx);
        let (out, _) = fold(&mut st, &ev("session.text.delta", json!({"sessionID": "ses_1", "assistantMessageID": "msg_2", "delta": "x"})), &ctx);
        assert!(matches!(&out[0], Out::Update(u) if u["sessionUpdate"] == "agent_message_chunk"));
        fold(&mut st, &ev("session.step.ended", json!({"sessionID": "ses_1", "finish": "stop", "tokens": {"input": 100, "output": 40, "reasoning": 7, "cache": {"read": 11, "write": 13}}})), &ctx);
        assert_eq!(st.usage_turn.unwrap().iter().sum::<i64>(), 171);
        let (_, t) = fold(&mut st, &ev("session.execution.succeeded", json!({"sessionID": "ses_1"})), &ctx);
        assert_eq!(t, Some("succeeded"));
    }

    /// turn.test.ts "shows nested and background child work and routes its permissions" (2.3.0): the turn folds the
    /// nested child's work; once it ends with `ses_background` still open, the follower takes over the same feed after
    /// the response. It sends that child's updates (none without the child capability) and asks; an ask after the
    /// child ended is not routed. The root's own turn, started by the child's report, is streamed and ends with no
    /// child open (until 2.6.7 that stopped the follower; it now follows until the next prompt).
    #[test]
    fn background_follower_after_turn() {
        let ev = |ty: &str, data: Value| json!({"id": "", "type": ty, "data": data});
        let created = |id: &str, parent: &str, title: &str| ev("session.created", json!({"sessionID": id, "parentID": parent, "title": title, "location": {"directory": "/workspace"}}));
        let started = |id: &str| ev("session.execution.started", json!({"sessionID": id}));
        let succeeded = |id: &str| ev("session.execution.succeeded", json!({"sessionID": id}));
        let asked = |sid: &str, id: &str, extra: Value| {
            let mut data = json!({"id": id, "sessionID": sid, "action": "read", "resources": ["*"], "metadata": {"command": "printf hello"}});
            data.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            ev("permission.asked", data)
        };
        let describe = |outs: Vec<Out>| -> Vec<String> {
            outs.into_iter()
                .map(|o| match o {
                    Out::Update(u) => format!("update {} {}", s(&u, "sessionUpdate"), s(&u, "toolCallId")),
                    Out::Child(c) => match s(&c, "type") {
                        "status" => format!("child {} {}", s(&c, "childSessionId"), s(&c, "status")),
                        _ => format!("child {} {}", s(&c, "childSessionId"), c.pointer("/update/sessionUpdate").and_then(Value::as_str).unwrap_or("")),
                    },
                    Out::Permission { event, child, .. } => format!("ask {} {}", event.pointer("/data/id").and_then(Value::as_str).unwrap_or(""), child.map(|c| c.id).unwrap_or_default()),
                    Out::Form { .. } => "form".into(),
                    Out::Settled(id) => format!("settled {id}"),
                })
                .collect()
        };
        for child_updates in [false, true] {
            let ctx = Ctx { session: "ses_root".into(), cwd: "/workspace".into(), start: Some("msg_in".into()), caps: Caps { child_updates, ..Default::default() } };
            let mut st = TurnState::default();
            let turn = [
                ev("session.inbox.delivered", json!({"sessionID": "ses_root", "inboxID": "msg_in"})),
                created("ses_child", "ses_root", "Explore code"),
                started("ses_child"),
                created("ses_grandchild", "ses_child", "Deeper"),
                ev("session.tool.input.started", json!({"sessionID": "ses_grandchild", "assistantMessageID": "msg_tools", "id": "call_read", "name": "read"})),
                ev("session.tool.called", json!({"sessionID": "ses_grandchild", "assistantMessageID": "msg_tools", "id": "call_read", "input": {"path": "/workspace/src/index.ts"}})),
                asked("ses_grandchild", "perm_child", json!({"source": {"type": "tool", "messageID": "msg_child", "id": "call_read"}})),
                ev("session.tool.success", json!({"sessionID": "ses_grandchild", "assistantMessageID": "msg_tools", "id": "call_read", "metadata": {}, "content": [{"type": "text", "text": "source"}]})),
                succeeded("ses_grandchild"),
                created("ses_background", "ses_root", "Research"),
                succeeded("ses_child"),
                succeeded("ses_root"),
            ];
            let mut during = vec![];
            let mut terminal = None;
            for e in &turn {
                let (outs, t) = fold(&mut st, e, &ctx);
                during.extend(describe(outs));
                terminal = terminal.or(t);
            }
            assert_eq!(terminal, Some("succeeded"));
            assert_eq!(st.open_children, HashSet::from(["ses_background".to_string()]));
            let expected: Vec<&str> = if child_updates {
                vec![
                    "child ses_child created",
                    "child ses_child running",
                    "child ses_grandchild created",
                    "child ses_grandchild tool_call",
                    "child ses_grandchild tool_call_update",
                    "ask perm_child ses_grandchild",
                    "child ses_grandchild tool_call_update",
                    "child ses_grandchild completed",
                    "child ses_background created",
                    "child ses_child completed",
                ]
            } else {
                vec![
                    "update tool_call ses_grandchild:call_read",
                    "update tool_call_update ses_grandchild:call_read",
                    "ask perm_child ses_grandchild",
                    "update tool_call_update ses_grandchild:call_read",
                ]
            };
            assert_eq!(during, expected, "child capability: {child_updates}");

            // The handoff: the follower works on a copy of the state, without a start ID, on the events after the
            // terminal.
            let mut st = TurnState { started: false, ..st.clone() };
            let follower = Ctx { start: None, ..ctx.clone() };
            let mut after = vec![];
            let mut stopped = false;
            let later = [
                started("ses_background"),
                ev("session.text.delta", json!({"sessionID": "ses_root", "assistantMessageID": "msg_root", "ordinal": 0, "delta": "root"})),
                asked("ses_background", "perm_background", json!({"metadata": {"path": "/workspace/notes.md"}})),
                ev("permission.replied", json!({"sessionID": "ses_background", "requestID": "perm_background", "reply": "once"})),
                ev("session.text.delta", json!({"sessionID": "ses_background", "assistantMessageID": "msg_background", "ordinal": 0, "delta": "late"})),
                succeeded("ses_background"),
                asked("ses_background", "perm_after_end", json!({})),
                ev("session.inbox.delivered", json!({"sessionID": "ses_root", "inboxID": "msg_report"})),
                ev("session.text.delta", json!({"sessionID": "ses_root", "assistantMessageID": "msg_reaction", "ordinal": 0, "delta": "reaction"})),
                succeeded("ses_root"),
            ];
            for e in &later {
                assert!(!stopped, "the follower stops at the root's terminal");
                let (outs, terminal) = fold(&mut st, e, &follower);
                after.extend(describe(outs));
                stopped = terminal.is_some() && st.open_children.is_empty();
            }
            assert!(stopped);
            let expected: Vec<&str> = if child_updates {
                vec![
                    "child ses_background running",
                    "ask perm_background ses_background",
                    "settled perm_background",
                    "child ses_background agent_message_chunk",
                    "child ses_background completed",
                    "update agent_message_chunk ",
                ]
            } else {
                vec!["ask perm_background ses_background", "settled perm_background", "update agent_message_chunk "]
            };
            assert_eq!(after, expected, "child capability: {child_updates}");
            assert!(!st.started);
            // A child of a followed child is followed too, but its updates are not projected for the follower.
            let child = |id: &str, turn: Option<&str>| Child { id: id.into(), parent: "ses_root".into(), depth: 1, title: None, turn_id: turn.map(String::from) };
            let mut st = TurnState { children: HashMap::from([("ses_a".into(), child("ses_a", Some("msg_in")))]), ..Default::default() };
            fold(&mut st, &created("ses_b", "ses_a", "Nested"), &follower);
            assert!(st.open_children.contains("ses_b"));
            assert_eq!(st.children["ses_b"].turn_id.as_deref(), Some("msg_in"));
            assert!(!project_child(&follower, &st.children["ses_b"]));
            assert_eq!(project_child(&ctx, &st.children["ses_b"]), !child_updates);
            assert!(!project_child(&ctx, &child("ses_old", Some("msg_older"))));
        }
    }

    fn ev(ty: &str, data: Value) -> Value {
        json!({"id": "", "type": ty, "data": data})
    }

    /// wire-fixture.ts `backgroundShell` (2.3.1): the calls of a shell the model ran in the background.
    fn background_shell(sid: &str, shell: &str) -> Vec<Value> {
        let call = format!("call_{shell}");
        vec![
            ev("session.tool.input.started", json!({"sessionID": sid, "assistantMessageID": "msg_tools", "id": call, "name": "shell"})),
            ev("session.tool.called", json!({"sessionID": sid, "assistantMessageID": "msg_tools", "id": call, "input": {"command": "build", "background": true}, "executed": false})),
            ev("session.tool.success", json!({"sessionID": sid, "assistantMessageID": "msg_tools", "id": call, "metadata": {"shellID": shell, "status": "running"}, "content": [{"type": "text", "text": "backgrounded"}], "executed": true})),
        ]
    }

    /// wire-fixture.ts `shellNotice` (2.3.1): a finished shell's notice. A background job's carries its job ID; a
    /// user's shell command's has none.
    fn shell_notice(sid: &str, inbox: &str, shell: &str, job: bool) -> Value {
        let mut metadata = json!({"source": "shell", "shellID": shell});
        if job {
            metadata["jobID"] = json!(shell);
        }
        ev("session.inbox.enqueued", json!({"sessionID": sid, "inboxID": inbox, "item": {"type": "synthetic", "payload": {"text": format!("<background-result kind=\"shell\" id=\"{shell}\" state=\"completed\">"), "metadata": metadata}, "delivery": "steer"}}))
    }

    fn delivered(sid: &str, inbox: &str) -> Value {
        ev("session.inbox.delivered", json!({"sessionID": sid, "inboxID": inbox}))
    }

    fn succeeded(sid: &str) -> Value {
        ev("session.execution.succeeded", json!({"sessionID": sid}))
    }

    fn text_delta(sid: &str, message: &str, delta: &str) -> Value {
        ev("session.text.delta", json!({"sessionID": sid, "assistantMessageID": message, "ordinal": 0, "delta": delta}))
    }

    /// Folds `events` from a fresh state; returns the state, the updates and the first terminal.
    fn fold_all(st: &mut TurnState, ctx: &Ctx, events: &[Value]) -> (Vec<Value>, Option<&'static str>) {
        let mut updates = vec![];
        let mut terminal = None;
        for e in events {
            let (outs, t) = fold(st, e, ctx);
            terminal = terminal.or(t);
            updates.extend(outs.into_iter().filter_map(|o| match o {
                Out::Update(u) => Some(u),
                _ => None,
            }));
        }
        (updates, terminal)
    }

    /// translate.test.ts (2.3.1, #64262): background shells keep the turn's work pending until their notice is
    /// delivered or cancelled; a user's shell command (no job ID) is never pending.
    #[test]
    fn background_shells_stay_pending_until_their_notice_settles() {
        let root = "ses_root";
        let ctx = Ctx { session: root.into(), cwd: "/workspace".into(), start: Some("msg_input".into()), caps: Caps::default() };
        let live = |events: Vec<Value>| [vec![delivered(root, "msg_input")], events].concat();
        let shell = || background_shell(root, "sh_bg");
        let rows: Vec<(&str, Vec<Value>, Option<&str>, bool)> = vec![
            ("keeps a background shell pending after its turn ends", live([shell(), vec![succeeded(root)]].concat()), Some("succeeded"), true),
            (
                "keeps a background shell pending until its queued notice is delivered",
                live([shell(), vec![shell_notice(root, "msg_notice", "sh_bg", true), succeeded(root)]].concat()),
                Some("succeeded"),
                true,
            ),
            (
                "settles a background shell once its notice is delivered",
                live([shell(), vec![shell_notice(root, "msg_notice", "sh_bg", true), delivered(root, "msg_notice")]].concat()),
                None,
                false,
            ),
            (
                "settles a background shell whose notice is cancelled",
                live([shell(), vec![shell_notice(root, "msg_notice", "sh_bg", true), ev("session.inbox.cancelled", json!({"sessionID": root, "inboxID": "msg_notice"}))]].concat()),
                None,
                false,
            ),
            (
                "settles a shell that exits before its call's result arrives",
                live([vec![shell_notice(root, "msg_notice", "sh_fast", true)], background_shell(root, "sh_fast"), vec![delivered(root, "msg_notice")]].concat()),
                None,
                false,
            ),
            (
                "leaves a user's shell command, whose notice waits for the next prompt, out of pending work",
                live(vec![shell_notice(root, "msg_user_shell", "sh_user", false), succeeded(root)]),
                Some("succeeded"),
                false,
            ),
            (
                "keeps a finished child's background shell pending",
                live(
                    [
                        vec![
                            ev("session.created", json!({"sessionID": "ses_child", "parentID": root, "title": "Explore", "location": {"directory": "/workspace"}})),
                            ev("session.execution.started", json!({"sessionID": "ses_child"})),
                        ],
                        background_shell("ses_child", "sh_child"),
                        vec![succeeded("ses_child"), succeeded(root)],
                    ]
                    .concat(),
                ),
                Some("succeeded"),
                true,
            ),
        ];
        for (name, events, terminal, expected) in rows {
            let mut st = TurnState::default();
            let (_, t) = fold_all(&mut st, &ctx, &events);
            assert_eq!(t, terminal, "{name}");
            assert_eq!(pending(&st), expected, "{name}");
        }
        // The shell's call itself still completes for the client.
        let mut st = TurnState::default();
        let (updates, _) = fold_all(&mut st, &ctx, &live(shell()));
        assert_eq!(updates.last().map(|u| (s(u, "sessionUpdate").to_string(), s(u, "status").to_string())), Some(("tool_call_update".into(), "completed".into())));
        assert_eq!(st.shells, HashMap::from([("sh_bg".to_string(), None)]));
    }

    /// translate.ts `recordStep`/`response` (2.3.1): a prompt's usage sums every step of its execution. A background
    /// shell that finishes within the turn adds a step only when its notice arrives after the next step took its input
    /// (the notice then wakes one more step before the execution ends); delivered with that step's input, it adds none.
    /// Either way the shell is settled by the end of the turn.
    #[test]
    fn prompt_usage_sums_the_steps_a_shell_notice_wakes() {
        let sid = "ses_root";
        let ctx = Ctx { session: sid.into(), cwd: "/workspace".into(), start: Some("msg_input".into()), caps: Caps::default() };
        let step = |finish: &str| ev("session.step.ended", json!({"sessionID": sid, "finish": finish, "tokens": {"input": 10, "output": 5, "reasoning": 0, "cache": {"read": 0, "write": 0}}}));
        let notice = || shell_notice(sid, "msg_notice", "sh_fast", true);
        let run = |events: Vec<Value>| {
            let mut st = TurnState::default();
            let events = [vec![delivered(sid, "msg_input")], background_shell(sid, "sh_fast"), vec![step("tool-calls")], events, vec![succeeded(sid)]].concat();
            let (_, terminal) = fold_all(&mut st, &ctx, &events);
            assert_eq!(terminal, Some("succeeded"));
            assert!(!pending(&st));
            st.usage_turn.unwrap()
        };
        // 2.3.1's order: the notice is queued after the second step took its input, so a third step answers it.
        let late = run(vec![notice(), step("stop"), delivered(sid, "msg_notice"), step("stop")]);
        assert_eq!(late[..2], [30, 15]);
        // Queued before the second step took its input, the notice is answered by that step.
        let early = run(vec![notice(), delivered(sid, "msg_notice"), step("stop")]);
        assert_eq!(early[..2], [20, 10]);
    }

    /// turn.test.ts "streams resumed turns after background shells finish" (2.3.1, #64262): a prompt whose turn ends
    /// with a background shell running hands off; the turn the shell's notice wakes is streamed. A second shell whose
    /// notice is queued in its own turn wakes the session after it, and that turn is streamed too. The next prompt
    /// inherits the shells of the turn before it.
    #[test]
    fn streams_turns_woken_by_background_shells() {
        let sid = "ses_root";
        let prompt = |start: &str| Ctx { session: sid.into(), cwd: "/workspace".into(), start: Some(start.into()), caps: Caps::default() };
        let turn = |inbox: &str, events: Vec<Value>| [vec![delivered(sid, inbox)], events, vec![succeeded(sid)]].concat();
        let chunks = |updates: &[Value]| -> Vec<(String, String)> {
            updates
                .iter()
                .filter(|u| s(u, "sessionUpdate") == "agent_message_chunk")
                .map(|u| (s(u, "messageId").to_string(), u.pointer("/content/text").and_then(Value::as_str).unwrap_or("").to_string()))
                .collect()
        };
        let mut streamed = vec![];

        // "first": the turn ends while its shell runs, so the prompt hands off to a follower.
        let ctx = prompt("msg_first");
        let mut st = TurnState::default();
        let (_, terminal) = fold_all(&mut st, &ctx, &turn("msg_first", background_shell(sid, "sh_first")));
        assert_eq!(terminal, Some("succeeded"));
        assert!(pending(&st));
        let follower = Ctx { start: None, ..ctx.clone() };
        let mut st = TurnState { started: false, ..st };
        let woken = [vec![shell_notice(sid, "msg_notice_first", "sh_first", true)], turn("msg_notice_first", vec![text_delta(sid, "msg_reaction_1", "first reaction")])].concat();
        let mut stopped = false;
        for e in &woken {
            assert!(!stopped, "the follower stops at the woken turn's end");
            let (updates, terminal) = fold_all(&mut st, &follower, std::slice::from_ref(e));
            streamed.extend(updates);
            stopped = terminal.is_some() && !pending(&st);
        }
        assert!(stopped);

        // "second": the next prompt inherits the (now empty) shells; its shell's notice is queued as the turn ends and
        // wakes the session afterwards.
        let mut st = inherit(&st);
        assert!(st.shells.is_empty() && !st.started);
        let ctx = prompt("msg_second");
        let (_, terminal) =
            fold_all(&mut st, &ctx, &turn("msg_second", [background_shell(sid, "sh_second"), vec![shell_notice(sid, "msg_notice_second", "sh_second", true)]].concat()));
        assert_eq!(terminal, Some("succeeded"));
        assert_eq!(st.shells, HashMap::from([("sh_second".to_string(), Some("msg_notice_second".to_string()))]));
        // A prompt taking over from the follower keeps waiting on the shell.
        assert_eq!(inherit(&st).shells, st.shells);
        let follower = Ctx { start: None, ..ctx.clone() };
        let mut st = TurnState { started: false, ..st };
        let (updates, terminal) = fold_all(&mut st, &follower, &turn("msg_notice_second", vec![text_delta(sid, "msg_reaction_2", "second reaction")]));
        streamed.extend(updates);
        assert_eq!(terminal, Some("succeeded"));
        assert!(!pending(&st));

        assert_eq!(
            chunks(&streamed),
            [("msg_reaction_1".to_string(), "first reaction".to_string()), ("msg_reaction_2".to_string(), "second reaction".to_string())]
        );
    }

    #[test]
    fn elicitation_schema_and_answer() {
        let form = json!({"id": "f", "sessionID": "ses_1", "title": "Q", "metadata": {"kind": "question"}, "fields": [
            {"key": "q0", "type": "string", "options": [{"value": "Bun", "label": "Bun"}]},
            {"key": "q1", "type": "multiselect", "custom": true, "options": [{"value": "Fast", "label": "Fast"}]},
        ]});
        let caps = Caps { form_elicitation: true, ..Default::default() };
        let schema = form_schema(&form, caps).unwrap();
        assert!(schema["properties"]["q1_custom"].is_object());
        assert!(form_schema(&form, Caps::default()).is_none());
        let a = form_answer(&form, &json!({"q0": "Bun", "q1": ["Fast"], "q1_custom": "Small"})).unwrap();
        assert_eq!(a, json!({"q0": "Bun", "q1": ["Fast", "Small"]}));
    }

    // 2.4.3 (`config-option.test.ts`, #64785)
    #[test]
    fn labels_models_with_their_providers_display_name_or_its_id() {
        let c = Catalog { provider_names: HashMap::from([("a".to_string(), "Provider A".to_string())]), ..catalog() };
        let opts = config_options(&c, &Selection::default());
        assert_eq!(opts[0]["options"], json!([{"value": "a/m1", "name": "Provider A / One"}, {"value": "b/m2", "name": "b / Two"}]));
    }

    // 2.4.3 (`prompt.test.ts`, #60434)
    #[test]
    fn offers_skills_as_commands_and_attaches_the_skill_a_prompt_names() {
        let c = Catalog { skills: vec![json!({"id": "aws", "name": "aws", "description": "AWS observability"}), json!({"id": "notes", "name": "notes"})], ..catalog() };
        assert_eq!(
            available_commands(&c),
            json!([
                {"name": "review", "description": ""},
                {"name": "compact", "description": "Compact the session"},
                {"name": "aws", "description": "AWS observability"},
                {"name": "notes", "description": ""},
            ])
        );
        let p = prepare(&c, &[json!({"type": "text", "text": "/aws check the logs"})]).ok().unwrap();
        assert!(p.command.is_none());
        assert_eq!(p.skills, vec![json!({"id": "aws"})]);
        let body = p.prompt_body(None);
        assert_eq!(body["text"], "/aws check the logs");
        assert_eq!(body["skills"], json!([{"id": "aws"}]));
        assert_eq!(body.as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "text", "files", "skills", "delivery"]);
        let p = prepare(&c, &[json!({"type": "text", "text": "aws /notes"})]).ok().unwrap();
        assert!(p.skills.is_empty());
        assert!(p.prompt_body(Some(false)).get("skills").is_none());
        assert_eq!(p.prompt_body(Some(false))["resume"], false);
    }

    // 2.4.3 (`prompt.test.ts`, #65715): a slash command's own failure message; an unknown command is the prompt's fault.
    #[test]
    fn maps_command_errors() {
        let e = classify(ClientError::Declared {
            status: 500,
            body: json!({"_tag": "CommandExecutionError", "command": "review", "message": "Usage: /review <target>"}),
        });
        assert_eq!((e.code, e.message.as_str(), &e.data), (-32603, "Internal error: Usage: /review <target>", &json!({"service": "command", "errorName": "CommandExecutionError"})));
        let e = classify(ClientError::Declared { status: 404, body: json!({"_tag": "CommandNotFoundError", "command": "nope", "message": "Command not found: nope"}) });
        assert_eq!((e.code, e.message.as_str(), &e.data), (-32602, "Invalid params: Command not found: nope", &json!({"field": "prompt"})));
    }

    // 2.4.3 (`prompt.test.ts`, #65520)
    #[test]
    fn service_failures_carry_the_providers_status_and_retry_delay() {
        let error = json!({"type": "provider.rate-limit", "message": "Rate limit reached", "status": 429, "retryAfterMs": 60000});
        let e = AcpError::service_failure("Rate limit reached", Some("session"), Some("provider.rate-limit")).with_retry_hints(&error);
        assert_eq!(e.message, "Internal error: Rate limit reached");
        assert_eq!(serde_json::to_string(&e.data).unwrap(), r#"{"service":"session","errorName":"provider.rate-limit","status":429,"retryAfterMs":60000}"#);
        let e = AcpError::service_failure("Overloaded", Some("session"), Some("provider.unavailable")).with_retry_hints(&json!({"type": "provider.unavailable", "status": 503}));
        assert_eq!(e.data, json!({"service": "session", "errorName": "provider.unavailable", "status": 503}));
    }

    // 2.4.3 (`content.test.ts`, #64687)
    #[test]
    fn attaches_an_embedded_blob_without_a_mime_type_inferring_it_from_the_name() {
        let parts = prompt_parts(&[
            json!({"type": "resource", "resource": {"uri": "mcp://context/report.pdf", "blob": "JVBERi0xLjQK"}}),
            json!({"type": "resource", "resource": {"uri": "mcp://context/blob", "blob": "AAAA"}}),
        ]);
        let files: Vec<_> = parts.iter().map(|p| match p {
            Part::File { url, filename, mime } => (url.as_str(), filename.as_str(), mime.as_str()),
            _ => panic!("expected a file"),
        }).collect();
        assert_eq!(files, [("data:application/pdf;base64,JVBERi0xLjQK", "report.pdf", "application/pdf"), ("data:application/octet-stream;base64,AAAA", "blob", "application/octet-stream")]);
        // Bun's table where it differs from mime-db, without parameters.
        assert_eq!(bun_file_type("a.ts"), "text/javascript");
        assert_eq!(bun_file_type("A.PDF"), "application/pdf");
        assert_eq!(bun_file_type("a.txt"), "text/plain");
        assert_eq!(bun_file_type("json"), "application/octet-stream");
        assert_eq!(bun_file_type(".bashrc"), "application/octet-stream");
        assert!(BUN_MIME_OVERRIDES.windows(2).all(|w| w[0].0 < w[1].0));
    }

    // 2.4.3 (`content.test.ts`, #60298)
    #[test]
    fn attaches_local_resource_links_under_every_file_uri_spelling() {
        for uri in ["file:/tmp/a.txt", "file:///tmp/a.txt"] {
            let Part::File { url, filename, mime } = resource_link_to_part(uri, Some("a.txt"), Some("text/plain")) else { panic!("expected a file") };
            assert_eq!((url.as_str(), filename.as_str(), mime.as_str()), ("file:///tmp/a.txt", "a.txt", "text/plain"));
        }
    }

    // 2.4.3 (`content.test.ts`, #59792)
    #[test]
    fn decodes_attachment_names_once() {
        let parts = prompt_parts(&[
            json!({"type": "image", "data": "", "mimeType": "image/png", "uri": "file:///tmp/photo%201.png"}),
            json!({"type": "resource", "resource": {"uri": "file:///tmp/caf%C3%A9%20%231.bin", "mimeType": "application/octet-stream", "blob": "AAAA"}}),
            json!({"type": "image", "data": "", "mimeType": "image/png", "uri": "zed:///agent/file?path=%2Ftmp%2Fodd%2520name.png"}),
        ]);
        let names: Vec<_> = parts.iter().map(|p| if let Part::File { filename, .. } = p { filename.as_str() } else { "" }).collect();
        assert_eq!(names, ["photo 1.png", "café #1.bin", "odd%20name.png"]);
        // A malformed escape keeps the name as it is; a non-Zed URL's `path` query is not a name.
        assert_eq!(filename_from_uri("https://x/a%zz.txt").as_deref(), Some("a%zz.txt"));
        assert_eq!(filename_from_uri("https://x/dir/report.pdf?path=/other.txt").as_deref(), Some("report.pdf"));
        assert_eq!(filename_from_uri("https://x/dir/").as_deref(), Some("dir"));
        let chunk = file_chunk("data:image/png;base64,AAAA", Some("photo 1.png"), "image/png").unwrap();
        assert_eq!(chunk["uri"], json!(url::Url::from_file_path(std::env::current_dir().unwrap().join("photo 1.png")).unwrap().to_string()));
        assert!(chunk["uri"].as_str().unwrap().ends_with("/photo%201.png"));
    }

    // 2.4.3 (`elicitation.test.ts`, #61283)
    #[test]
    fn asks_a_choice_worded_like_a_credential_without_its_typed_answer() {
        let caps = Caps { form_elicitation: true, ..Default::default() };
        let form = |fields: Value| json!({"id": "f", "sessionID": "ses_1", "title": "Q", "metadata": {"kind": "question"}, "fields": fields});
        let choice = |custom: bool| {
            form(json!([
                {"key": "q0", "title": "Token", "description": "Which API token should I use?", "type": "string",
                 "options": [{"value": "alpha", "label": "Alpha"}, {"value": "beta", "label": "Beta"}], "custom": custom},
                {"key": "q1", "title": "Rotate secrets?", "type": "boolean"},
            ]))
        };
        let expected = json!({"type": "object", "properties": {
            "q0": {"type": "string", "title": "Token", "description": "Which API token should I use?", "oneOf": [{"const": "alpha", "title": "Alpha"}, {"const": "beta", "title": "Beta"}]},
            "q1": {"type": "boolean", "title": "Rotate secrets?"},
        }, "required": []});
        assert_eq!(form_schema(&choice(true), caps), Some(expected.clone()));
        assert_eq!(form_schema(&choice(false), caps), Some(expected));
        // The typed answer of such a choice is not taken either.
        assert_eq!(form_answer(&choice(true), &json!({"q0": "alpha", "q0_custom": "my-token", "q1": true})), Some(json!({"q0": "alpha", "q1": true})));
        let runtime = form(json!([{"key": "q0", "title": "Runtime", "type": "string", "options": [{"value": "bun", "label": "Bun"}], "custom": true}]));
        assert!(form_schema(&runtime, caps).unwrap()["properties"].get("q0_custom").is_some());
        for fields in [
            json!([{"key": "q0", "title": "GitHub token", "type": "string"}]),
            json!([{"key": "q0", "title": "Password", "type": "string", "hidden": true, "default": ""}]),
            json!([{"key": "q0", "title": "Setup", "description": "Paste your API key", "type": "string"}]),
            json!([{"key": "q0", "title": "Token count", "type": "integer"}]),
        ] {
            assert_eq!(form_schema(&form(fields), caps), None);
        }
        // A choice whose option reads like a credential is asked now.
        assert!(form_schema(&form(json!([{"key": "q0", "title": "Setup", "type": "string", "options": [{"value": "a", "label": "Use my access token"}]}])), caps).is_some());
    }

    fn attached() -> Attached {
        Attached { cwd: "/w".into(), selection: Selection::default(), confirmed: Selection::default(), pending: vec![], scope: Arc::new(watch::channel(false).0) }
    }

    fn model(id: &str, variant: Option<&str>) -> Change {
        let mut m = json!({"providerID": "test", "id": id});
        if let Some(v) = variant {
            m["variant"] = json!(v);
        }
        Change::Model(m)
    }

    // 2.4.3 (`catalog.test.ts`, #60316): a late echo of an earlier switch leaves the newest selection alone, and
    // another client's switch still reaches this one once its own switches are echoed.
    #[test]
    fn answers_with_the_newest_selection_when_an_earlier_switchs_echo_lands_late() {
        let mut a = attached();
        for (n, change) in [(1, model("second-model", None)), (2, model("test-model", None))] {
            a.pending.push((n, change.clone()));
            a.selection = change.apply_to(&a.selection);
        }
        assert!(!a.echoed(&model("second-model", None)));
        assert_eq!(a.selection.model, Some(json!({"providerID": "test", "id": "test-model"})));
        let high = model("test-model", Some("high"));
        assert!(!high.held_by(&a.confirmed));
        a.pending.push((3, high.clone()));
        a.selection = high.apply_to(&a.selection);
        assert!(!a.echoed(&model("test-model", None)));
        assert!(!a.echoed(&high));
        assert!(a.pending.is_empty());
        assert!(a.echoed(&model("second-model", None)));
        // A missing variant is the default one; a mode echo leaves a pending model switch alone.
        assert!(model("m", None).held_by(&model("m", Some("default")).apply_to(&Selection::default())));
        a.pending.push((4, model("x", None)));
        assert!(a.echoed(&Change::Mode("plan".into())));
        assert!(!a.echoed(&model("y", None)));
    }

    // 2.4.3 (`catalog.test.ts`, #59789): a failed switch restores the selection.
    #[test]
    fn keeps_the_previous_selection_when_a_model_or_agent_switch_fails() {
        let mut a = attached();
        a.confirmed = Selection { model: Some(json!({"providerID": "test", "id": "test-model"})), mode: Some("build".into()) };
        a.selection = a.confirmed.clone();
        let high = model("test-model", Some("high"));
        a.pending.push((1, high.clone()));
        a.selection = high.apply_to(&a.selection);
        let second = model("second-model", None);
        a.pending.push((2, second.clone()));
        a.selection = second.apply_to(&a.selection);
        a.failed(2, &second);
        assert_eq!(a.selection.model, Some(json!({"providerID": "test", "id": "test-model", "variant": "high"})));
        let plan = Change::Mode("plan".into());
        a.selection = plan.apply_to(&a.selection);
        a.failed(3, &plan);
        assert_eq!(a.selection.mode.as_deref(), Some("build"));
        a.pending.clear();
        a.failed(5, &high);
        assert_eq!(a.selection.model, Some(json!({"providerID": "test", "id": "test-model"})));
    }

    // 2.4.3 (`session.test.ts`, #59406)
    #[test]
    fn links_subagent_sessions_to_their_parent_in_session_list() {
        let session = |id: &str, parent: Option<&str>| {
            let mut s = json!({"id": id, "title": format!("Session {id}"), "location": {"directory": "/workspace"}, "time": {"created": 0, "updated": 1}});
            if let Some(p) = parent {
                s["parentID"] = json!(p);
            }
            s
        };
        assert_eq!(listed_session(&session("ses_root", None)).get("_meta"), None);
        assert_eq!(
            listed_session(&session("ses_child", Some("ses_root")))["_meta"],
            json!({"opencode/child-session": {"id": "ses_child", "parentID": "ses_root", "title": "Session ses_child"}})
        );
    }

    // 2.4.3 (`prompt.test.ts`, #65616): the cost of a session's subagents, theirs included, page by page.
    #[tokio::test]
    async fn sums_the_cost_of_subagent_sessions() {
        use axum::{Router, extract::Query, routing::get};
        let sessions = [("ses_child", "ses_root", 100.0), ("ses_grandchild", "ses_child", 0.5), ("ses_second", "ses_root", 0.25), ("ses_other", "ses_none", 1000.0)];
        let app = Router::new().route(
            "/api/session",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                // One child per page, the cursor naming the parent and the position.
                let (parent, skip) = match q.get("cursor") {
                    Some(c) => {
                        let (p, n) = c.split_once(':').unwrap();
                        (p.to_string(), n.parse::<usize>().unwrap())
                    }
                    None => (q.get("parentID").cloned().unwrap_or_default(), 0),
                };
                let children: Vec<_> = sessions.iter().filter(|(_, p, _)| *p == parent).collect();
                let data: Vec<Value> = children.iter().skip(skip).take(1).map(|(id, _, cost)| json!({"id": id, "cost": cost})).collect();
                let next = (skip + 1 < children.len()).then(|| format!("{parent}:{}", skip + 1));
                axum::Json(json!({"data": data, "cursor": {"next": next}}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::new(&crate::client::Endpoint { url, password: None });
        assert_eq!(subagent_cost(&client, "ses_root".into()).await.unwrap(), 100.75);
        assert_eq!(js_number(4.0 + 100.75), json!(104.75));
        assert_eq!(js_number(4.0), json!(4));
    }
}
