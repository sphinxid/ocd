//! Code actions (`core/src/automation/code.ts`): a Code Mode program an automation runs on each trigger with no
//! model call. Since 2.4.1 (#65236) it has `fetch` too, authorized at creation like its tools.
//!
//! The tools a program calls are found statically (`tools.<path>(...)`) and authorized once at creation while the
//! user is present (permissions asked without `save`). Each run then executes under narrow `Unattended` rules: an
//! ask the rules do not settle is denied with `Permission <action> needs approval, and nobody is present to give
//! it`. A program receives `input = { state, now, runs, args, event? }` (also as globals; `event` = `{id, timestamp,
//! data}` for an event trigger) and returns nothing or
//! `{ state?, done?, send? }`.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::{Map, Value, json};

use oc_codemode::codemode::{ExecResult, ExecutionLimits};
use oc_schema::types::{Effect, PermissionRule, SessionInfo};

use super::{AutomationError, Automations, Invocation, matches_author};
use crate::permission::{AssertInput, PermissionError};

const MAX_OUTPUT_BYTES: usize = 32 * 1024;

/// `CODE_LIMITS`: 32 KB of output; no tool call cap since 2.4.1 (#65236), and no time cap since 2.6.4 (#69595): an
/// automation's own `timeout` limits a run.
pub fn code_limits() -> ExecutionLimits {
    ExecutionLimits { timeout_ms: None, max_tool_calls: None, max_output_bytes: Some(MAX_OUTPUT_BYTES as f64) }
}

/// `boundedOutput(text)`: at most 32 KB of UTF-8, cut at a character and marked with `…`.
pub fn bounded_output(text: &str) -> String {
    if text.len() <= MAX_OUTPUT_BYTES {
        return text.to_string();
    }
    let mut end = MAX_OUTPUT_BYTES - "…".len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// `handoffOutput(delivery, logs?)`: keeps the delivery visible first, including when the logs use the entire byte
/// budget.
pub fn handoff_output(delivery: &str, logs: Option<&str>) -> String {
    match logs {
        None => bounded_output(delivery),
        Some(logs) => bounded_output(&format!("{delivery}\n{logs}")),
    }
}

/// Tools that must not receive an unattended grant from an automation. Shell, renames and worktrees may (2.4.1,
/// #65217): an approval for a code action covers its own program only.
pub const FORBIDDEN_TOOLS: [&str; 6] =
    ["automation.create", "automation.update", "automation.pause", "automation.resume", "automation.delete", "opencode.session.move"];

/// `VALUE_TRUNCATED`: how Code Mode's notice ends when it replaces a value over the output limit.
fn value_truncated() -> String {
    format!("exceeds the {MAX_OUTPUT_BYTES}-byte output limit; return a smaller value]")
}

/// What one run receives.
#[derive(Debug, Clone)]
pub struct RunInput {
    /// `msg_<automation>_<run>`: the run's tool calls get `call_<messageID>_<n>`.
    pub message_id: String,
    pub state: Value,
    pub now: i64,
    pub runs: i64,
    /// The automation's `timeout`, a duration. No limit when unset.
    pub timeout: Option<String>,
    /// The event an event trigger fired on (`AutomationEvent.input`: `{id, timestamp, data}`).
    pub event: Option<Value>,
}

/// `{ send: { prompt, to?: { subagent, model? } } }`
#[derive(Debug, Clone, PartialEq)]
pub struct Send {
    pub prompt: String,
    pub subagent: Option<String>,
    /// The child's model, "providerID/modelID" or "providerID/modelID#variant" (2.4.6, #68503).
    pub model: Option<String>,
}

/// The result of one run.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// `state` is `None` when the program left it out (the stored state is kept).
    Ok { state: Option<Value>, done: bool, send: Option<Send>, output: Option<String> },
    /// `unavailable`: a tool the program names is missing from the catalog right now, so the run is skipped
    /// (2.4.3, #66422).
    Failed { error: String, output: Option<String>, unavailable: bool },
}

impl Outcome {
    fn failed(error: impl Into<String>) -> Outcome {
        Outcome::Failed { error: error.into(), output: None, unavailable: false }
    }
}

/// What a program reaches, found statically (`ProgramScan`): the tools it calls and the extension permissions its
/// globals need (`fetch` → `webfetch`; `Bun` → `read`, `edit`, `external_directory`).
#[derive(Debug, Clone, PartialEq)]
pub struct Scanned {
    pub tools: Vec<String>,
    pub actions: Vec<String>,
}

/// Script text is immutable. Only the static scan is cached (16 programs), never tool registrations or permission
/// decisions.
static SCANS: std::sync::LazyLock<parking_lot::Mutex<Vec<(String, Result<Scanned, String>)>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(Vec::new()));

/// `scan(code)`: what the program reaches, or why it cannot be an automation: it does not parse, or reaches a
/// forbidden tool.
pub fn scan(code: &str) -> Result<Scanned, String> {
    if let Some((_, cached)) = SCANS.lock().iter().find(|(c, _)| c == code) {
        return cached.clone();
    }
    let scanned = scan_program(code);
    let mut scans = SCANS.lock();
    if scans.len() == 16 {
        let _ = scans.remove(0);
    }
    scans.push((code.to_string(), scanned.clone()));
    scanned
}

fn scan_program(code: &str) -> Result<Scanned, String> {
    // Prepared as a run prepares it, so authorization at creation and every run see the same program: an input
    // block's text is never scanned as code (2.4.5, #67579).
    let prepared = oc_codemode::input_blocks::prepare(code).map_err(|d| d.message)?;
    let scanned = oc_codemode::scan::scan_program(&prepared.code, &["fetch", "Bun"], &["slice"]).map_err(|d| d.message)?;
    if let Some(path) = scanned.tools.iter().find(|p| FORBIDDEN_TOOLS.contains(&p.as_str())) {
        return Err(format!("Tool {path} cannot be used inside an automation"));
    }
    Ok(Scanned { actions: extension_actions(&scanned), tools: scanned.tools })
}

/// What a `Bun.file(...)` result is only read through.
const BUN_FILE_READ_MEMBERS: [&str; 10] = ["name", "type", "size", "lastModified", "text", "json", "bytes", "arrayBuffer", "exists", "stat"];

/// `extensionActions(scanned)`: the permissions the program's globals need. Referenced file access is approved even
/// while `full_codemode` is off, so turning it on later doesn't grant it unattended.
fn extension_actions(scanned: &oc_codemode::scan::ProgramScan) -> Vec<String> {
    let mut actions: Vec<String> = Vec::new();
    let mut add = |action: &str| {
        if !actions.iter().any(|a| a == action) {
            actions.push(action.to_string());
        }
    };
    if scanned.global("fetch").is_some() {
        add("webfetch");
    }
    let bun = scanned.global("Bun").unwrap_or_default();
    if scanned.has_module("bun") || bun.iter().any(|u| u.member.is_none()) {
        add("read");
        add("edit");
        add("external_directory");
    }
    for use_ in bun {
        let member = use_.member.as_deref();
        if matches!(member, Some("file" | "Glob")) {
            add("read");
        }
        let writes = member == Some("write")
            || (member == Some("file")
                && use_.result_members.iter().any(|m| !BUN_FILE_READ_MEMBERS.contains(&m.as_deref().unwrap_or_default())));
        if writes {
            add("edit");
        }
        if matches!(member, Some("file" | "Glob" | "write")) {
            add("external_directory");
        }
    }
    actions
}

fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|i| seen.insert(i.clone())).collect()
}

fn allow(action: &str, resource: &str) -> PermissionRule {
    PermissionRule { action: action.into(), resource: resource.into(), effect: Effect::Allow }
}

/// `Permission.Policy.scopedRules` (2.4.3): the live rules for `action` that name specific resources, in order.
fn scoped_rules(rules: &[PermissionRule], action: &str) -> Vec<PermissionRule> {
    oc_tools::policy::scoped_rules(rules, action)
}

/// `resolveCapabilities(scanned)`: the permission each registered Code Mode tool the program calls asks for, then the
/// extension permissions, deduplicated. A tool is found by its registry ID (`path` with `.` as `_`), and must be a
/// Code Mode tool at exactly that path (`Tool.codeModeTools`).
/// Fails with the path of the first tool that is not a Code Mode tool right now.
async fn resolve_capabilities(env: &crate::runner::CheckEnv, scanned: &Scanned) -> Result<Vec<String>, String> {
    let mut actions = Vec::new();
    if !scanned.tools.is_empty() {
        env.flush_mcp().await;
        let registered = env.registry.list();
        for path in &scanned.tools {
            let id = path.replace('.', "_");
            let Some((id, tool)) = registered
                .iter()
                .find(|(registered, t)| *registered == id && t.options().codemode && crate::codemode::qualified_name(t.as_ref()) == *path)
            else {
                return Err(path.clone());
            };
            actions.push(tool.options().permission.unwrap_or_else(|| id.clone()));
        }
    }
    actions.extend(scanned.actions.iter().cloned());
    Ok(dedupe(actions))
}

fn assert_input(
    session: &SessionInfo,
    agent: &str,
    invocation: Option<&Invocation>,
    action: &str,
    resources: Vec<String>,
    metadata: Option<Map<String, Value>>,
    directory: &str,
) -> AssertInput {
    AssertInput {
        id: None,
        session_id: invocation.map(|i| i.session_id.clone()).unwrap_or_else(|| session.id.clone()),
        action: action.into(),
        resources,
        save: None,
        metadata,
        source: invocation.map(|i| i.source.clone()),
        agent: Some(invocation.map(|i| i.agent.clone()).unwrap_or_else(|| agent.to_string())),
        location: Some(directory.to_string()),
    }
}

/// `authorize`: runs in the creating session's location while the user is present. Asks once for tool and extension
/// permissions (and for `execute` if none of those needed approval), without saving, so every run can be allowed
/// unattended.
pub async fn authorize(
    automations: &Automations,
    session: &SessionInfo,
    name: &str,
    trigger: &Value,
    action: &Value,
    invocation: Option<&Invocation>,
    directory: &str,
) -> Result<(), AutomationError> {
    let code = action.get("code").and_then(Value::as_str).unwrap_or_default();
    let scanned = scan(code).map_err(AutomationError::Invalid)?;
    let env = automations.env(session, directory).await?;
    if let Some(invocation) = invocation
        && !matches_author(session, env.agent.as_ref().map(|a| a.id.as_str()), invocation)
    {
        return Err(AutomationError::Invalid("Use the session's current agent for the automation".into()));
    }
    let actions = resolve_capabilities(&env, &scanned)
        .await
        .map_err(|path| AutomationError::Invalid(format!("Unknown Code Mode tool: {path}")))?;
    let app = automations.app().ok_or(AutomationError::Declined)?;
    let agent_rules = env.agent.as_ref().map(|a| a.permissions.clone()).unwrap_or_default();
    let rules = crate::permission::merge(&[&agent_rules, session.permissions.as_deref().unwrap_or(&[])]);
    // A rule scoped to some resources (`vault:*: ask`) must prompt too, not only the catch-all `*`.
    let resources = |item: &str| -> Vec<String> {
        dedupe(std::iter::once("*".to_string()).chain(scoped_rules(&rules, item).into_iter().filter(|r| r.effect == Effect::Ask).map(|r| r.resource)))
    };
    let request = |item: &str, metadata: Option<Map<String, Value>>| assert_input(session, &env.agent_id, invocation, item, resources(item), metadata, directory);
    let mut all = vec!["execute".to_string()];
    all.extend(actions.iter().cloned());
    // Fail fast on any explicit deny before asking the user to approve earlier tools.
    for item in &all {
        app.permissions.assert_not_denied(request(item, None)).await.map_err(AutomationError::from_permission)?;
    }
    // A capability's approval also covers running the program; otherwise ask to run `execute` itself.
    let mut allowed = true;
    for item in &actions {
        allowed &= app.permissions.allows(request(item, None)).await;
    }
    let mut metadata = Map::new();
    metadata.insert("automation".into(), json!(name));
    metadata.insert("trigger".into(), trigger.clone());
    metadata.insert("unattended".into(), json!(true));
    metadata.insert("code".into(), json!(code));
    metadata.insert("tools".into(), json!(scanned.tools));
    for item in if allowed { &all } else { &actions } {
        // No `save`: "always" would save a project-wide allow, while runs are allowed through Unattended.
        app.permissions.assert(request(item, Some(metadata.clone()))).await.map_err(AutomationError::from_permission)?;
    }
    Ok(())
}

/// The issue of `Schema.decodeUnknownResult(Schema.NullOr(CodeResult), { onExcessProperty: "error" })`, first one
/// only, as Effect words it.
fn issue(message: &str, path: &[&str]) -> String {
    if path.is_empty() {
        return message.to_string();
    }
    let at: String = path.iter().map(|k| format!("[{}]", Value::from(*k))).collect();
    format!("{message}\n  at {at}")
}

fn has_non_space(text: &str) -> bool {
    text.encode_utf16().any(|c| !oc_codemode::number::is_js_whitespace(c))
}

/// A struct's fields: the first excess property (in input order), else `None`.
fn excess<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    map.keys().find(|k| !keys.contains(&k.as_str())).map(String::as_str)
}

/// A non-blank string field (`Schema.String.check(Schema.isPattern(/\S/))`).
fn non_blank(map: &Map<String, Value>, key: &str, path: &[&str]) -> Result<String, String> {
    let at: Vec<&str> = path.iter().copied().chain(std::iter::once(key)).collect();
    match map.get(key) {
        None => Err(issue("Missing key", &at)),
        Some(Value::String(s)) if has_non_space(s) => Ok(s.clone()),
        Some(Value::String(_)) => Err(issue("Expected a string matching the RegExp \\S", &at)),
        Some(_) => Err(issue("Expected string", &at)),
    }
}

/// The `model` pattern of `Automation.Target` and a send's `to`, as Effect prints its RegExp source.
const MODEL_PATTERN: &str = r"^[^/#]+\/[^#]+(?:#[^#]+)?$";

/// `/^[^/#]+\/[^#]+(?:#[^#]+)?$/u`: "providerID/modelID" or "providerID/modelID#variant".
fn model_pattern(model: &str) -> bool {
    oc_tools::tools::subagent::parse_model(model).is_some()
}

/// `Automation.decodeCodeResult`: the state (if returned), `done` and the send.
pub fn decode_result(value: &Value) -> Result<(Option<Value>, bool, Option<Send>), String> {
    let map = match value {
        Value::Null => return Ok((None, false, None)),
        Value::Object(map) => map,
        _ => return Err(issue("Expected Automation.CodeResult | null", &[])),
    };
    if let Some(key) = excess(map, &["state", "done", "send"]) {
        return Err(issue("Expected no excess property", &[key]));
    }
    let done = match map.get("done") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(issue("Expected boolean", &["done"])),
    };
    let send = match map.get("send") {
        None => None,
        Some(Value::Object(send)) => {
            if let Some(key) = excess(send, &["prompt", "to"]) {
                return Err(issue("Expected no excess property", &["send", key]));
            }
            let prompt = non_blank(send, "prompt", &["send"])?;
            let (subagent, model) = match send.get("to") {
                None => (None, None),
                Some(Value::Object(to)) => {
                    if let Some(key) = excess(to, &["subagent", "model"]) {
                        return Err(issue("Expected no excess property", &["send", "to", key]));
                    }
                    let subagent = non_blank(to, "subagent", &["send", "to"])?;
                    let at = ["send", "to", "model"];
                    let model = match to.get("model") {
                        None => None,
                        Some(Value::String(model)) if model_pattern(model) => Some(model.clone()),
                        Some(Value::String(_)) => return Err(issue(&format!("Expected a string matching the RegExp {MODEL_PATTERN}"), &at)),
                        Some(_) => return Err(issue("Expected string", &at)),
                    };
                    (Some(subagent), model)
                }
                Some(_) => return Err(issue("Expected object", &["send", "to"])),
            };
            Some(Send { prompt, subagent, model })
        }
        Some(_) => return Err(issue("Expected object", &["send"])),
    };
    Ok((map.get("state").cloned(), done, send))
}

/// `run`: runs the program once under the permissions authorized at creation, in `directory`. A timeout, if set,
/// covers the program only, not plugin activation or connecting MCP servers.
pub async fn run(automations: &Automations, session: &SessionInfo, action: &Value, input: RunInput, directory: &str) -> Result<Outcome, AutomationError> {
    if !std::path::Path::new(directory).is_dir() {
        return Err(AutomationError::DirectoryNotFound(directory.to_string()));
    }
    run_once(automations, session, action, input, directory).await
}

async fn run_once(automations: &Automations, session: &SessionInfo, action: &Value, input: RunInput, directory: &str) -> Result<Outcome, AutomationError> {
    let env = automations.env(session, directory).await?;
    let Some(agent) = env.agent.clone() else { return Ok(Outcome::failed(format!("Agent not found: {}", env.agent_id))) };
    let Some(app) = automations.app() else { return Ok(Outcome::failed("Session runner is not available")) };
    let Some(engine) = automations.engine() else { return Ok(Outcome::failed("Session runner is not available")) };
    let code = action.get("code").and_then(Value::as_str).unwrap_or_default();
    let scanned = match scan(code) {
        Ok(scanned) => scanned,
        Err(error) => return Ok(Outcome::failed(error)),
    };
    let paths = scanned.tools.clone();
    let resolved = match resolve_capabilities(&env, &scanned).await {
        Ok(actions) => actions,
        Err(path) => return Ok(Outcome::Failed { error: format!("{path} unavailable"), output: None, unavailable: true }),
    };
    let mut actions = vec!["execute".to_string()];
    actions.extend(resolved);
    let rules = crate::permission::merge(&[&agent.permissions, session.permissions.as_deref().unwrap_or(&[])]);
    // Unattended rules come after the configured ones and the last match wins, so restate every scoped rule after
    // the grant: the approval stands in for the catch-all `*` only, and a scoped `ask` still needs a person.
    let unattended: Vec<PermissionRule> = actions.iter().flat_map(|item| std::iter::once(allow(item, "*")).chain(scoped_rules(&rules, item))).collect();

    // A deny added to config after creation still wins.
    let not_denied = crate::permission::unattended(unattended.clone(), async {
        for item in &actions {
            app.permissions.assert_not_denied(assert_input(session, &agent.id, None, item, vec!["*".into()], None, directory)).await?;
        }
        Ok::<(), PermissionError>(())
    })
    .await;
    if let Err(error) = not_denied {
        return Ok(Outcome::failed(error.to_string()));
    }

    let mut bindings = Map::new();
    bindings.insert("state".into(), input.state.clone());
    bindings.insert("now".into(), json!(input.now));
    bindings.insert("runs".into(), json!(input.runs));
    bindings.insert("args".into(), action.get("args").cloned().unwrap_or(Value::Null));
    if let Some(event) = &input.event {
        bindings.insert("event".into(), event.clone());
    }
    let mut globals: Vec<(String, Value)> = bindings.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    globals.push(("input".into(), Value::Object(bindings)));
    let program = crate::permission::unattended(
        unattended,
        engine.run_check(&env, session, &agent.id, &input.message_id, code, &paths, globals, &rules, code_limits()),
    );
    let limit = input.timeout.as_deref().and_then(super::time::duration_millis);
    let result = match limit {
        None => program.await,
        Some(ms) => match tokio::time::timeout(Duration::from_millis(ms.max(0.0) as u64), program).await {
            Ok(result) => result,
            Err(_) => return Ok(Outcome::failed(super::timed_out(input.timeout.as_deref().unwrap_or_default()))),
        },
    };
    let output = |logs: Option<&Vec<String>>| logs.filter(|l| !l.is_empty()).map(|l| bounded_output(&l.join("\n")));
    match result {
        ExecResult::Failure { error, logs, .. } => {
            Ok(Outcome::Failed { error: error.message, output: output(logs.as_ref()), unavailable: false })
        }
        ExecResult::Success { value, logs, truncated, .. } => {
            let output = output(logs.as_ref());
            // Logs can be cut too, so only a value replaced by Code Mode's truncation notice means the result was
            // lost (2.4.6, #68973).
            if truncated && value.as_str().is_some_and(|v| v.ends_with(&value_truncated())) {
                return Ok(Outcome::Failed {
                    error: format!("The automation's return value exceeded the {MAX_OUTPUT_BYTES}-byte output limit; return a smaller value"),
                    output,
                    unavailable: false,
                });
            }
            match decode_result(&value) {
                Err(failure) => Ok(Outcome::Failed {
                    error: format!("An automation must return nothing or {{ state?, done?, send? }}: SchemaError({failure})"),
                    output,
                    unavailable: false,
                }),
                Ok((state, done, send)) => Ok(Outcome::Ok { state, done, send, output }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(value: Value) -> String {
        decode_result(&value).unwrap_err()
    }

    /// Cases captured from 2.3.1's `Automation.decodeCodeResult` on Bun.
    #[test]
    fn decodes_code_results_like_effect() {
        assert_eq!(failure(json!("not-a-result")), "Expected Automation.CodeResult | null");
        assert_eq!(failure(json!([])), "Expected Automation.CodeResult | null");
        assert_eq!(failure(json!(true)), "Expected Automation.CodeResult | null");
        assert_eq!(failure(json!({"foo": 1})), "Expected no excess property\n  at [\"foo\"]");
        assert_eq!(failure(json!({"done": "yes"})), "Expected boolean\n  at [\"done\"]");
        assert_eq!(failure(json!({"send": {"prompt": " "}})), "Expected a string matching the RegExp \\S\n  at [\"send\"][\"prompt\"]");
        assert_eq!(failure(json!({"send": {"prompt": "x", "to": {"session": "ses_1"}}})), "Expected no excess property\n  at [\"send\"][\"to\"][\"session\"]");
        assert_eq!(failure(json!({"send": {"prompt": "x", "to": {"subagent": " "}}})), "Expected a string matching the RegExp \\S\n  at [\"send\"][\"to\"][\"subagent\"]");
        assert_eq!(failure(json!({"send": "x"})), "Expected object\n  at [\"send\"]");
        assert_eq!(failure(json!({"state": 1, "extra": true, "done": 3})), "Expected no excess property\n  at [\"extra\"]");
        assert_eq!(failure(json!({"send": {"prompt": 5}})), "Expected string\n  at [\"send\"][\"prompt\"]");
        assert_eq!(failure(json!({"send": {}})), "Missing key\n  at [\"send\"][\"prompt\"]");
        assert_eq!(failure(json!({"send": {"prompt": "x", "to": "y"}})), "Expected object\n  at [\"send\"][\"to\"]");
        assert_eq!(failure(json!({"send": 5, "done": 3})), "Expected boolean\n  at [\"done\"]");
        assert_eq!(failure(json!({"send": {"to": 1, "prompt": 5}})), "Expected string\n  at [\"send\"][\"prompt\"]");
        assert_eq!(failure(json!({"send": {"prompt": "x", "to": {}}})), "Missing key\n  at [\"send\"][\"to\"][\"subagent\"]");
        assert_eq!(failure(json!({"send": {"prompt": "\u{a0}"}})), "Expected a string matching the RegExp \\S\n  at [\"send\"][\"prompt\"]");
        assert_eq!(decode_result(&Value::Null), Ok((None, false, None)));
        assert_eq!(decode_result(&json!({"state": null})), Ok((Some(Value::Null), false, None)));
        assert_eq!(
            decode_result(&json!({"state": 1, "done": true, "send": {"prompt": "\n x", "to": {"subagent": "general"}}})),
            Ok((Some(json!(1)), true, Some(Send { prompt: "\n x".into(), subagent: Some("general".into()), model: None })))
        );
    }

    /// 2.4.6 (#68503): a send's `to.model`, cases captured from 2.4.6's `Automation.decodeCodeResult` on Bun.
    #[test]
    fn decodes_a_sends_model() {
        let pattern = "Expected a string matching the RegExp ^[^/#]+\\/[^#]+(?:#[^#]+)?$\n  at [\"send\"][\"to\"][\"model\"]";
        for model in ["", "model", "provider/", "/model", "provider/model#", "provider/model#x#y", "pro#vider/model", "a/b#c#d"] {
            assert_eq!(failure(json!({"send": {"prompt": "x", "to": {"subagent": "helper", "model": model}}})), pattern, "{model}");
        }
        assert_eq!(failure(json!({"send": {"prompt": "x", "to": {"subagent": "helper", "model": 5}}})), "Expected string\n  at [\"send\"][\"to\"][\"model\"]");
        assert_eq!(failure(json!({"send": {"prompt": "x", "to": {"subagent": "helper", "model": null}}})), "Expected string\n  at [\"send\"][\"to\"][\"model\"]");
        assert_eq!(
            failure(json!({"send": {"prompt": "x", "to": {"subagent": " ", "model": "bad"}}})),
            "Expected a string matching the RegExp \\S\n  at [\"send\"][\"to\"][\"subagent\"]"
        );
        assert_eq!(failure(json!({"send": {"prompt": "x", "to": {"model": "a/b"}}})), "Missing key\n  at [\"send\"][\"to\"][\"subagent\"]");
        assert_eq!(
            failure(json!({"send": {"prompt": "x", "to": {"subagent": "helper", "model": "a/b", "extra": 1}}})),
            "Expected no excess property\n  at [\"send\"][\"to\"][\"extra\"]"
        );
        for model in ["provider/model#low", "openrouter/openai/gpt-5#high", "a/b"] {
            assert_eq!(
                decode_result(&json!({"send": {"prompt": "triage", "to": {"subagent": "reviewer", "model": model}}})),
                Ok((None, false, Some(Send { prompt: "triage".into(), subagent: Some("reviewer".into()), model: Some(model.into()) })))
            );
        }
    }

    /// `extensionActions` (2.4.1, #65236): `fetch` needs `webfetch`; Bun's file APIs need `read`, `edit` (a write, or a
    /// file handle used for anything but reading) and `external_directory`, even while `full_codemode` is off.
    #[test]
    fn programs_ask_for_their_extension_permissions() {
        let actions = |code: &str| scan(code).unwrap().actions;
        assert_eq!(actions("return await (await fetch(args)).text()"), vec!["webfetch"]);
        assert_eq!(actions("function fetch() {}; return fetch()"), Vec::<String>::new());
        assert_eq!(actions("return Bun.file('a').text()"), vec!["read", "external_directory"]);
        assert_eq!(actions("await Bun.write('a', 'x')"), vec!["edit", "external_directory"]);
        assert_eq!(actions("Bun.file('a').slice(0, 2).writer()"), vec!["read", "edit", "external_directory"]);
        assert_eq!(actions("const f = Bun.file('a'); return f"), vec!["read", "edit", "external_directory"]);
        assert_eq!(actions("const b = require('bun'); return b"), vec!["read", "edit", "external_directory"]);
        assert_eq!(actions("const t = await tools.slack.read({}); return await fetch(t.url)"), vec!["webfetch"]);
        assert_eq!(scan("const t = await tools.slack.read({}); return t").unwrap().tools, vec!["slack.read"]);
        assert_eq!(scan("await tools.automation.pause({})").unwrap_err(), "Tool automation.pause cannot be used inside an automation");
    }

    #[test]
    fn bounds_output_in_utf8_bytes() {
        let text = "界".repeat(20_000);
        let bounded = bounded_output(&text);
        assert!(bounded.len() <= MAX_OUTPUT_BYTES);
        assert!(bounded.ends_with("界…"));
        assert_eq!(bounded_output("short"), "short");
        assert_eq!(handoff_output("Prompted ses_1", None), "Prompted ses_1");
        assert_eq!(handoff_output("Prompted ses_1", Some("log")), "Prompted ses_1\nlog");
    }
}
