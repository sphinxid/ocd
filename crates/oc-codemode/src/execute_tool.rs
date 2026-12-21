//! The `execute` tool as the agent sees it: name, description, input schema, result formatting, and progress
//! rows. Port of `packages/core/src/codemode/tool.ts` (the parts that do not depend on core's tool registry).

use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};

use crate::codemode::ExecResult;
use crate::host::{CallResult, ExtensionInvocation, HostValue, ToolInvocation};

pub const NAME: &str = "execute";

/// Invariant model-facing guidance; the changing tool catalog is delivered through the catalog instructions. Scripts
/// have the calling session's ID as the `sessionID` global (2.6.4, #70429).
pub const DESCRIPTION: &str = concat!(
    "Run JavaScript in a confined Code Mode runtime to script tool calls and HTTP requests and compose their results.\n",
    "Send plain JavaScript exactly as written: no code fence, JSON or other wrapper.\n",
    "The `sessionID` global is the calling session's ID.\n",
    "Each call is a fresh program; nothing carries over from earlier calls.\n",
    "`fetch` does HTTP. No imports, direct filesystem access or timers (no `setTimeout` or sleep). All other external access is via `tools`.\n",
    "Inside `execute`, call only tools listed in the Code Mode catalog instructions or returned by `search`, via `tools` with their exact paths and signatures; ignore tools shown outside that catalog, which this runtime lacks. Don't infer or normalize names; keep bracket notation like `tools.<namespace>[\"tool-name\"](input)`.\n",
    "Prefer an explicit `return`; if omitted, the final top-level expression becomes the result.\n",
    "Await every call whose completion matters; pending calls are interrupted when the script ends. Do as much as you can in one script: independent calls together with `Promise.allSettled`, dependent steps in order."
);

/// The description with `full_codemode`: the runtime also has Bun's file APIs, a script runs as a job that moves to
/// the background after its timeout, and input blocks are described (`description(true, false, false)`: 2.6.4 says
/// the model will be notified, #69949, #70518; the `wait` wording is `codemode_wait`'s, opt-in only).
pub const FULL_DESCRIPTION: &str = concat!(
    "Run JavaScript in a confined Code Mode runtime to work with files and data, script tool calls and HTTP requests, and compose results.\n",
    "Send plain JavaScript exactly as written: no code fence, JSON or other wrapper.\n",
    "The `sessionID` global is the calling session's ID.\n",
    "Each call is a fresh program; nothing carries over from earlier calls.\n",
    "`fetch` does HTTP; `Bun.file`, `Bun.write` and `Bun.Glob` replace Node's `fs`. No imports or timers (no `setTimeout` or sleep). All other external access is via `tools`.\n",
    "Inside `execute`, call only tools listed in the Code Mode catalog instructions or returned by `search`, via `tools` with their exact paths and signatures; ignore tools shown outside that catalog, which this runtime lacks. Don't infer or normalize names; keep bracket notation like `tools.<namespace>[\"tool-name\"](input)`.\n",
    "Prefer an explicit `return`; if omitted, the final top-level expression becomes the result.\n",
    "Await every call whose completion matters; pending calls are interrupted when the script ends. Do as much as you can in one script: independent calls together with `Promise.allSettled`, dependent steps in order.\n",
    "If a script is still running after its timeout (2 minutes by default), it moves to the background and keeps going; `background: true` starts it there. You will be notified when it finishes. Don't poll, sleep, or run it again.\n",
    "Put multi-line text in an input block and read it as `inputs.<name>`; nothing in it needs escaping. Pick a tag absent from the text and close with a line of just that tag, not a comment; for a trailing newline, leave an empty line before it.\n",
    "// @input: readme <<'END'\n",
    "Run `npm run ${task}` from C:\\work\\app\n",
    "END\n",
    "await tools.write({ path: \"README.md\", content: inputs.readme })\n",
    "A multi-line command works the same way: `tools.shell({ command: inputs.cmd })`."
);

/// The line `codemode_repl` puts in place of "Each call is a fresh program; ..." when the REPL applies.
/// (2.6.4's text; the second line is part of it.)
pub const REPL_LINE: &str = "Persistent REPL: top-level variables, functions and classes persist across calls (redeclarable, no `globalThis` needed).\nReturned values and logs enter conversation context; variables stay in the REPL. Keep intermediate results in variables, process them programmatically, and return only what you need for the next decision. Inspect stored results in subsequent calls instead of repeating work.";

const FRESH_LINE: &str = "Each call is a fresh program; nothing carries over from earlier calls.";

/// `description(full, repl)` (2.4.6): [`description`], where the REPL (`codemode_repl`, which needs full Code Mode)
/// says that top-level bindings persist instead of that each call is fresh.
pub fn description_for(full: bool, repl: bool) -> String {
    description_with(full, repl, false)
}

/// Full Code Mode's background line without `wait` (`description(true, _, false)`).
const BACKGROUND_LINE: &str = "If a script is still running after its timeout (2 minutes by default), it moves to the background and keeps going; `background: true` starts it there. You will be notified when it finishes. Don't poll, sleep, or run it again.";

/// The background line once `wait` is offered (2.6.4, `codemode_wait`, opt-in only).
pub const WAIT_BACKGROUND_LINE: &str = "If a script is still running after its timeout (2 minutes by default), it moves to the background and keeps going; `background: true` starts it there. Until it finishes, do other work, or call the top-level `wait` tool when you have nothing else to do to block and get its result. Don't poll, sleep, or run it again.";

/// `description(full, repl, wait)` (2.6.4): [`description_for`], where `wait` (`waitOffered`, which needs full Code
/// Mode) says to call the top-level `wait` tool rather than that the model will be notified.
pub fn description_with(full: bool, repl: bool, wait: bool) -> String {
    let text = description(full);
    let text = if full && repl { text.replacen(FRESH_LINE, REPL_LINE, 1) } else { text.to_string() };
    if full && wait { text.replacen(BACKGROUND_LINE, WAIT_BACKGROUND_LINE, 1) } else { text }
}

/// The model-facing description: [`FULL_DESCRIPTION`] with `full_codemode`, else [`DESCRIPTION`].
pub fn description(full: bool) -> &'static str {
    if full { FULL_DESCRIPTION } else { DESCRIPTION }
}

/// The default wait of a full Code Mode script before it moves to the background (`BLOCK_TIMEOUT`, 2 minutes).
pub const BLOCK_TIMEOUT_MS: u64 = 2 * 60 * 1_000;

/// `FullInput` (2.4.5): `CodeMode.Input` with the shell tool's `timeout` (a positive integer, in ms) and `background`,
/// only with `full_codemode`, where every script runs as a job.
pub fn full_input_schema() -> Json {
    json!({
        "type": "object",
        "properties": {
            "code": { "type": "string" },
            "timeout": {
                "type": "integer",
                "exclusiveMinimum": 0,
                "description": format!("Optional time in milliseconds to wait for the script before moving it to the background (default {BLOCK_TIMEOUT_MS}). The script keeps running in the background after that; it is never stopped. With `background: true` the call returns immediately instead.")
            },
            "background": {
                "type": "boolean",
                "description": "Start the script in the background and return its job ID at once, for work you don't need to wait on."
            }
        },
        "required": ["code"],
        "additionalProperties": false
    })
}

/// The input schema: [`full_input_schema`] with `full_codemode`, else [`input_schema`].
pub fn input_schema_for(full: bool) -> Json {
    if full { full_input_schema() } else { input_schema() }
}

/// `{ code: string }` (`CodeMode.Input`).
pub fn input_schema() -> Json {
    json!({
        "type": "object",
        "properties": { "code": { "type": "string" } },
        "required": ["code"],
        "additionalProperties": false
    })
}

/// A file part collected from nested tool results (`data:` URIs), re-emitted after the text output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecuteFile {
    pub data: String,
    pub mime: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallStatus {
    Running,
    Completed,
    Error,
    /// A call the program stopped waiting for: a sibling of a failed call, or one still pending when the script
    /// ends or is stopped (2.5.1, #68000). Not a failure: the Failed-call line counts only errors.
    Interrupted,
}

/// One progress row: a nested tool call (or a listed extension call such as `fetch`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecuteCall {
    pub tool: String,
    pub status: CallStatus,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub input: Option<Map<String, Json>>,
    /// The call's own metadata (without `files`), so a client shows the row as it would the call made directly
    /// (2.5.1, #69288). A row with metadata has the call's full input, not the capped copy. The model's copy of the
    /// rows (`ExecuteOutput.toolCalls`) leaves it out.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub metadata: Option<Map<String, Json>>,
}

/// The `execute` tool's structured output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecuteOutput {
    pub output: String,
    #[serde(rename = "toolCalls")]
    pub tool_calls: Vec<ExecuteCall>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<bool>,
    pub files: Vec<ExecuteFile>,
}

// Compact JSON: indentation adds tokens on every later step without helping the model. Clients pretty-print it
// (`format_execute_output`).
fn format_value(value: &Json) -> String {
    match value {
        Json::String(s) => s.clone(),
        other => crate::data::stringify(other, ""),
    }
}

/// `formatExecuteOutput` (`@opencode/util/execute-output`): an `execute` output for display. The result (compact
/// JSON for structured values) is followed by optional "Warnings:" and "Logs:" sections; a JSON result comes back
/// indented as `json` (as `JSON.stringify(JSON.parse(result), null, 2)` prints it), the sections as `rest`, and
/// `text` joins them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormattedOutput {
    pub json: Option<String>,
    pub rest: Option<String>,
    pub text: String,
}

pub fn format_execute_output(output: &str) -> FormattedOutput {
    let end = ["\n\nWarnings:\n", "\n\nLogs:\n"].iter().filter_map(|m| output.find(m)).min();
    let result = end.map_or(output, |end| &output[..end]);
    let rest = end.map(|end| {
        output[end..].trim_matches(|c: char| (c as u32) < 0x10000 && crate::number::is_js_whitespace(c as u16)).to_string()
    });
    let json = indented_json(result);
    let shown = json.as_deref().unwrap_or(result);
    let text = match &rest {
        None => shown.to_string(),
        Some(rest) => format!("{shown}\n\n{rest}"),
    };
    FormattedOutput { json, rest, text }
}

fn indented_json(text: &str) -> Option<String> {
    if !text.starts_with('{') && !text.starts_with('[') {
        return None;
    }
    let parsed = crate::stdlib::json::parse_json(&crate::value::JsStr::from(text)).ok()?;
    Some(crate::data::stringify(&parsed_json(&parsed), "  "))
}

/// A parsed JSON value as host JSON with a JS object's key order (integer-like keys first, a repeated key keeping
/// its first place and last value); lone surrogates stay marked so they print as `\udXXX` escapes.
fn parsed_json(parsed: &crate::stdlib::json::Parsed) -> Json {
    use crate::stdlib::json::Parsed;
    match parsed {
        Parsed::Null => Json::Null,
        Parsed::Bool(b) => Json::Bool(*b),
        Parsed::Number(n) => serde_json::Number::from_f64(*n).map(Json::Number).unwrap_or(Json::Null),
        Parsed::String(s) => Json::String(crate::data::marked_string(s.units())),
        Parsed::Array(items) => Json::Array(items.iter().map(parsed_json).collect()),
        Parsed::Object(entries) => {
            let mut unique: indexmap::IndexMap<String, Json> = indexmap::IndexMap::new();
            for (key, value) in entries {
                unique.insert(crate::data::marked_string(key.units()), parsed_json(value));
            }
            Json::Object(crate::data::js_ordered(unique.into_iter().collect()))
        }
    }
}

/// The text output of an execution: the value (strings verbatim, else compact JSON) or the error message plus
/// suggestions not already contained, then `Warnings:` and `Logs:` sections.
pub fn format_result(result: &ExecResult) -> String {
    format_result_with(result, &[])
}

/// [`format_result`] with the execution's progress rows: a script stopped by a tool failure also names the call that
/// failed (2.4.3, #67075), and a failed script lists the calls that already ran (2.6.4, #69795).
pub fn format_result_with(result: &ExecResult, calls: &[ExecuteCall]) -> String {
    let output = match result {
        ExecResult::Success { value, .. } => format_value(value),
        ExecResult::Failure { error, .. } => {
            let mut parts = vec![error.message.clone()];
            for hint in error.suggestions.iter().flatten() {
                if !error.message.contains(hint.as_str()) {
                    parts.push(hint.clone());
                }
            }
            if error.kind == crate::interp::errors::DiagnosticKind::ToolFailure {
                parts.extend(failed_call(calls));
            }
            parts.extend(ran_calls(calls));
            js_trim(&parts.join("\n")).to_string()
        }
    };
    let warnings = match result {
        ExecResult::Success { warnings: Some(w), .. } if !w.is_empty() => Some(format!(
            "Warnings:\n{}",
            w.iter().map(|d| format!("- [{}] {}", d.kind.as_str(), d.message)).collect::<Vec<_>>().join("\n")
        )),
        _ => None,
    };
    let logs = match result.logs() {
        Some(l) if !l.is_empty() => Some(format!("Logs:\n{}", l.join("\n"))),
        _ => None,
    };
    // A program that only logs returns undefined (sent as null); a "null" line before its logs says nothing (2.3.1).
    let output = match result {
        ExecResult::Success { value: Json::Null, .. } if warnings.is_some() || logs.is_some() => None,
        _ => Some(output),
    };
    [output, warnings, logs].into_iter().flatten().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n")
}

/// `failedCall`: which call failed, only when one of several calls failed: the row is then the one that stopped the
/// script, and a single call needs no pointing out.
fn failed_call(calls: &[ExecuteCall]) -> Vec<String> {
    let failed: Vec<&ExecuteCall> = calls.iter().filter(|call| call.status == CallStatus::Error).collect();
    if failed.len() != 1 || calls.len() < 2 {
        return Vec::new();
    }
    vec![String::new(), format!("Failed call: {}", call_line(failed[0], 300))]
}

/// The calls a failed script lists.
const RAN_CALLS_SHOWN: usize = 10;

/// `ranCalls`: what already ran, whatever stopped the script, since a failed script's earlier calls aren't undone and
/// rerunning it would repeat them. The latest calls are closest to the failure, so those are the ones listed (2.6.4,
/// #69795).
fn ran_calls(calls: &[ExecuteCall]) -> Vec<String> {
    let ran: Vec<&ExecuteCall> =
        calls.iter().filter(|call| matches!(call.status, CallStatus::Completed | CallStatus::Interrupted)).collect();
    if ran.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![String::new(), "Tool calls that already ran; a failed script doesn't undo them:".to_string()];
    if ran.len() > RAN_CALLS_SHOWN {
        lines.push(format!("- … {} earlier calls", ran.len() - RAN_CALLS_SHOWN));
    }
    for call in &ran[ran.len().saturating_sub(RAN_CALLS_SHOWN)..] {
        let interrupted = if call.status == CallStatus::Interrupted { " (interrupted; it may have partly run)" } else { "" };
        lines.push(format!("- {}{interrupted}", call_line(call, 150)));
    }
    lines
}

/// `callLine`: `tool(input)`, the compact JSON input cut to `limit` UTF-16 units and an ellipsis.
fn call_line(call: &ExecuteCall, limit: usize) -> String {
    let input = crate::data::stringify(&Json::Object(call.input.clone().unwrap_or_default()), "");
    let units = crate::data::marked_units(&input);
    let shown = if units.len() > limit { format!("{}…", crate::data::marked_string(head_units(&units, limit))) } else { input };
    format!("{}({shown})", call.tool)
}

/// `TextBoundary.head`: the first `limit` UTF-16 code units, without a high surrogate whose pair the limit cut off.
fn head_units(units: &[u16], limit: usize) -> &[u16] {
    if units.len() <= limit {
        return units;
    }
    let cut = if (0xD800..=0xDBFF).contains(&units[limit - 1]) { limit - 1 } else { limit };
    &units[..cut]
}

// Rows are display only, since the tools already got the full input: each string keeps a head, and once one script's
// rows hold the budget, long strings keep a short preview (2.4.3, #66816).
const ROW_STRING_CHARS: usize = 16_000;
const ROW_BUDGET_CHARS: usize = 1_000_000;
const ROW_PREVIEW_CHARS: usize = 200;

/// `capInput`: a row's input with each string capped, counting what the script's rows already hold in `shown`.
fn cap_input(input: Map<String, Json>, shown: &mut usize) -> Map<String, Json> {
    fn cap(value: Json, shown: &mut usize) -> Json {
        match value {
            Json::String(text) => {
                let limit = if *shown < ROW_BUDGET_CHARS { ROW_STRING_CHARS } else { ROW_PREVIEW_CHARS };
                let units = crate::data::marked_units(&text);
                *shown += units.len().min(limit);
                if units.len() > limit {
                    // `value.slice(0, limit)`: a cut pair keeps its lone half, as JavaScript's slice does.
                    Json::String(format!("{}… [{} more chars]", crate::data::marked_string(&units[..limit]), units.len() - limit))
                } else {
                    Json::String(text)
                }
            }
            Json::Array(items) => Json::Array(items.into_iter().map(|item| cap(item, shown)).collect()),
            Json::Object(fields) => Json::Object(fields.into_iter().map(|(key, item)| (key, cap(item, shown))).collect()),
            other => other,
        }
    }
    input.into_iter().map(|(key, value)| (key, cap(value, shown))).collect()
}

/// `rowMetadata`: a call's metadata as its row keeps it. Edits leave out their diffs (`files`), which the execute
/// call lists in its own `files`; nothing else left is no metadata.
fn row_metadata(metadata: Option<&Map<String, Json>>) -> Option<Map<String, Json>> {
    let rest: Map<String, Json> =
        metadata?.iter().filter(|(key, _)| key.as_str() != "files").map(|(k, v)| (k.clone(), v.clone())).collect();
    if rest.is_empty() { None } else { Some(rest) }
}

/// `JSON.stringify(value).length`: UTF-16 code units of the compact JSON text.
fn js_length(value: &Json) -> usize {
    crate::data::marked_units(&crate::data::stringify(value, "")).len()
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c as u32) < 0x10000 && crate::number::is_js_whitespace(c as u16))
}

/// What a progress row shows for a tool input: objects as themselves (none when empty), other values wrapped as
/// `{ input }`, nothing for null/undefined.
pub fn display_input(input: Option<&Json>) -> Option<Map<String, Json>> {
    match input {
        None | Some(Json::Null) => None,
        Some(Json::Object(m)) => {
            if m.is_empty() {
                None
            } else {
                Some(m.clone())
            }
        }
        Some(other) => {
            let mut m = Map::new();
            m.insert("input".into(), other.clone());
            Some(m)
        }
    }
}

/// `String(value)` for what a fetch `init.method` may hold.
pub fn js_string(value: &HostValue) -> String {
    match value {
        HostValue::Undefined => "undefined".into(),
        HostValue::Null => "null".into(),
        HostValue::Bool(b) => b.to_string(),
        HostValue::Number(n) => crate::number::to_string(*n),
        HostValue::String(s) | HostValue::Url(s) => s.clone(),
        HostValue::Array(items) | HostValue::WithRaw(items, _) => items
            .iter()
            .map(|item| match item {
                HostValue::Undefined | HostValue::Null => String::new(),
                item => js_string(item),
            })
            .collect::<Vec<_>>()
            .join(","),
        HostValue::RegExp { source, flags } => format!("/{source}/{flags}"),
        HostValue::Error { name, message, .. } => match (name.is_empty(), message.is_empty()) {
            (_, true) => name.clone(),
            (true, false) => message.clone(),
            (false, false) => format!("{name}: {message}"),
        },
        _ => "[object Object]".into(),
    }
}

/// What to show for a `fetch` call: its method (uppercased, default GET) and URL.
pub fn fetch_display(args: &[HostValue]) -> Map<String, Json> {
    let url = match args.first() {
        Some(HostValue::String(s)) | Some(HostValue::Url(s)) => s.clone(),
        Some(HostValue::Undefined) | None => "undefined".into(),
        Some(HostValue::Null) => "null".into(),
        Some(HostValue::Number(n)) => crate::number::to_string(*n),
        Some(HostValue::Bool(b)) => b.to_string(),
        Some(_) => "[object Object]".into(),
    };
    // `String(init.method).toUpperCase()` whenever a method is given, even one that isn't a string (2.4.5, #68313).
    let method = match args.get(1).and_then(|init| init.field("method")) {
        None | Some(HostValue::Undefined) => "GET".into(),
        Some(m) => js_string(m).to_uppercase(),
    };
    let mut out = Map::new();
    out.insert("method".into(), Json::String(method));
    out.insert("url".into(), Json::String(url));
    out
}

/// Progress rows in start order; hooks find their row again by call id. Hosts call these from their
/// `tool_before`/`tool_after`/`extension_before`/`extension_after` hooks and forward `rows()` as progress.
#[derive(Default)]
pub struct ProgressRows {
    inner: Mutex<(Vec<ExecuteCall>, Vec<(u64, usize)>, usize)>,
}

impl ProgressRows {
    pub fn new() -> Self {
        Self::default()
    }
    fn start(&self, id: u64, mut entry: ExecuteCall) -> Vec<ExecuteCall> {
        let mut inner = self.inner.lock().unwrap();
        let index = inner.0.len();
        inner.1.push((id, index));
        if let Some(input) = entry.input.take() {
            entry.input = Some(cap_input(input, &mut inner.2));
        }
        inner.0.push(entry);
        inner.0.clone()
    }
    fn settle(&self, id: u64, result: &CallResult) -> Option<Vec<ExecuteCall>> {
        let mut inner = self.inner.lock().unwrap();
        let index = inner.1.iter().find(|(i, _)| *i == id).map(|(_, idx)| *idx)?;
        inner.0[index].status = match result {
            CallResult::Success(_) => CallStatus::Completed,
            CallResult::Interrupted => CallStatus::Interrupted,
            CallResult::Failure(_) => CallStatus::Error,
        };
        Some(inner.0.clone())
    }
    /// A nested call finished with this metadata: its row keeps it (without `files`, which the execute call lists
    /// itself) and shows `input`, the call's full input, in place of the capped copy. Both count toward the rows'
    /// budget, since every update resends them; past it, the row keeps no metadata (2.5.1, #69288). Returns whether
    /// the call had metadata to keep: upstream then publishes the rows, whether or not its row took it.
    pub fn attach_metadata(&self, id: u64, metadata: Option<&Map<String, Json>>, input: Option<&Json>) -> bool {
        let Some(metadata) = row_metadata(metadata) else { return false };
        let mut inner = self.inner.lock().unwrap();
        let Some(index) = inner.1.iter().find(|(i, _)| *i == id).map(|(_, idx)| *idx) else { return true };
        let args = display_input(input);
        let size = js_length(&Json::Object(metadata.clone())) + js_length(&Json::Object(args.clone().unwrap_or_default()));
        if inner.2 + size > ROW_BUDGET_CHARS {
            return true;
        }
        inner.2 += size;
        let row = &mut inner.0[index];
        row.metadata = Some(metadata);
        if args.is_some() {
            row.input = args;
        }
        true
    }
    /// `tool.before`: adds a running row; returns the rows to publish.
    pub fn tool_started(&self, call: &ToolInvocation) -> Vec<ExecuteCall> {
        self.start(
            call.id,
            ExecuteCall {
                tool: call.name.clone(),
                status: CallStatus::Running,
                input: display_input(call.input.as_ref()),
                metadata: None,
            },
        )
    }
    /// `tool.after` / `extension.after`: flips the row's status; `None` when the call had no row.
    pub fn settled(&self, id: u64, result: &CallResult) -> Option<Vec<ExecuteCall>> {
        self.settle(id, result)
    }
    /// The execution was interrupted: calls still running settle as interrupted, as their `tool.after` would see
    /// the interruption (2.5.1, #68000). Returns whether a row changed.
    pub fn interrupt_running(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let mut changed = false;
        for row in inner.0.iter_mut().filter(|row| row.status == CallStatus::Running) {
            row.status = CallStatus::Interrupted;
            changed = true;
        }
        changed
    }
    /// `extension.before`: only listed extension functions (`fetch`) get a row.
    pub fn extension_started(&self, call: &ExtensionInvocation) -> Option<Vec<ExecuteCall>> {
        match call.name.as_str() {
            "fetch" => Some(self.start(
                call.id,
                ExecuteCall {
                    tool: call.name.clone(),
                    status: CallStatus::Running,
                    input: Some(fetch_display(&call.args)),
                    metadata: None,
                },
            )),
            _ => None,
        }
    }
    /// `extension.before` for a call the host shows under a tool name of its own (Code Mode's `Bun` calls show as the
    /// file tool they stand in for).
    pub fn extension_row(&self, id: u64, tool: String, input: Map<String, Json>) -> Vec<ExecuteCall> {
        self.start(id, ExecuteCall { tool, status: CallStatus::Running, input: Some(input), metadata: None })
    }
    pub fn rows(&self) -> Vec<ExecuteCall> {
        self.inner.lock().unwrap().0.clone()
    }
}

/// Assembles the execute tool's output from an execution result, progress rows, and collected files. A row's
/// metadata is for clients, which read it from the execute call's metadata, so the output's rows leave it out.
pub fn output(result: &ExecResult, tool_calls: Vec<ExecuteCall>, files: Vec<ExecuteFile>) -> ExecuteOutput {
    ExecuteOutput {
        output: format_result_with(result, &tool_calls),
        tool_calls: tool_calls.into_iter().map(|call| ExecuteCall { metadata: None, ..call }).collect(),
        error: if result.ok() { None } else { Some(true) },
        files,
    }
}

/// Splits `data:<mime>;base64,<data>` file URIs out of a tool result's content (core's `outputFiles`).
pub fn output_file(uri: &str, mime: &str, name: Option<&str>) -> Option<ExecuteFile> {
    let prefix = format!("data:{mime};base64,");
    uri.strip_prefix(&prefix).map(|data| ExecuteFile {
        data: data.to_string(),
        mime: mime.to_string(),
        name: name.map(String::from),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp::errors::{Diagnostic, DiagnosticKind};

    #[test]
    fn formats_success_and_failure() {
        let ok = ExecResult::Success {
            value: json!({"a": [1, 2]}),
            warnings: Some(vec![Diagnostic::new(DiagnosticKind::ExecutionFailure, "boom")]),
            logs: Some(vec!["hello".into()]),
            truncated: false,
            tool_calls: vec![],
        };
        assert_eq!(
            format_result(&ok),
            "{\"a\":[1,2]}\n\nWarnings:\n- [ExecutionFailure] boom\n\nLogs:\nhello"
        );
        let err = ExecResult::Failure {
            error: Diagnostic {
                kind: DiagnosticKind::UnknownTool,
                message: "Unknown tool 'x'.".into(),
                location: None,
                suggestions: Some(vec!["Use search to find available tools.".into()]),
            },
            logs: None,
            truncated: false,
            tool_calls: vec![],
        };
        assert_eq!(format_result(&err), "Unknown tool 'x'.\nUse search to find available tools.");
        let s = ExecResult::Success { value: json!("text"), warnings: None, logs: None, truncated: false, tool_calls: vec![] };
        assert_eq!(format_result(&s), "text");
    }

    // packages/util/src/execute-output.test.ts
    #[test]
    fn indents_a_json_result() {
        let indented = "{\n  \"a\": 1,\n  \"b\": [\n    2\n  ]\n}";
        assert_eq!(
            format_execute_output("{\"a\":1,\"b\":[2]}"),
            FormattedOutput { json: Some(indented.into()), rest: None, text: indented.into() }
        );
    }

    #[test]
    fn indents_a_json_result_followed_by_warnings_and_logs() {
        assert_eq!(
            format_execute_output("[\"x\"]\n\nWarnings:\n- [unhandled] boom\n\nLogs:\nhi"),
            FormattedOutput {
                json: Some("[\n  \"x\"\n]".into()),
                rest: Some("Warnings:\n- [unhandled] boom\n\nLogs:\nhi".into()),
                text: "[\n  \"x\"\n]\n\nWarnings:\n- [unhandled] boom\n\nLogs:\nhi".into(),
            }
        );
    }

    #[test]
    fn leaves_other_results_as_they_are() {
        assert_eq!(
            format_execute_output("exit 0\nok\n\nLogs:\nhi"),
            FormattedOutput { json: None, rest: Some("Logs:\nhi".into()), text: "exit 0\nok\n\nLogs:\nhi".into() }
        );
        assert_eq!(format_execute_output("{not json"), FormattedOutput { json: None, rest: None, text: "{not json".into() });
    }

    #[test]
    fn indents_like_javascript() {
        // JSON.parse then JSON.stringify(_, null, 2): integer keys first, a repeated key keeps its first place and
        // last value, numbers in JS form, lone surrogates escaped.
        let out = format_execute_output("{\"b\":1,\"2\":1e21,\"1\":1.50,\"b\":\"\\ud800\",\"e\":{},\"f\":[]}");
        assert_eq!(
            out.json.as_deref(),
            Some("{\n  \"1\": 1.5,\n  \"2\": 1e+21,\n  \"b\": \"\\ud800\",\n  \"e\": {},\n  \"f\": []\n}")
        );
    }

    // tool-execute.test.ts (2.6.4): the local agent CLI no longer cuts descriptions at 2,048 characters (#71009); the
    // longest variant, full Code Mode with the REPL, stays within the default MCP client budget.
    #[test]
    fn every_description_fits_4096_characters() {
        let longest = description_for(true, true);
        assert!(longest.contains("Persistent REPL"), "{longest}");
        for (full, repl) in [(false, false), (true, false), (true, true)] {
            let text = description_for(full, repl);
            assert!(text.encode_utf16().count() <= 4096, "{full} {repl}: {}", text.chars().count());
            assert!(text.contains("\nThe `sessionID` global is the calling session's ID.\n"), "{text}");
        }
        assert_eq!(description_for(false, true), DESCRIPTION);
    }

    /// tool.ts (2.6.4, `codemode_wait`): with `wait` offered, full Code Mode's background line points at the top-level
    /// `wait` tool; the plain description, which has no background line, doesn't change.
    #[test]
    fn wait_description() {
        assert!(FULL_DESCRIPTION.contains(BACKGROUND_LINE));
        let waited = description_with(true, false, true);
        assert_eq!(waited, FULL_DESCRIPTION.replace(BACKGROUND_LINE, WAIT_BACKGROUND_LINE));
        assert!(!waited.contains("You will be notified when it finishes"));
        assert!(description_with(true, true, true).contains("Persistent REPL") && description_with(true, true, true).contains(WAIT_BACKGROUND_LINE));
        assert_eq!(description_with(false, false, true), DESCRIPTION);
        assert_eq!(description_with(true, false, false), FULL_DESCRIPTION);
        assert!(description_with(true, true, true).encode_utf16().count() <= 4096);
    }

    #[test]
    fn display_inputs() {
        assert_eq!(display_input(Some(&json!({}))), None);
        assert_eq!(display_input(Some(&json!(5))).unwrap()["input"], json!(5));
        let method = |m: HostValue| fetch_display(&[HostValue::str("https://x"), HostValue::Object(vec![("method".into(), m)])])["method"].clone();
        assert_eq!(method(HostValue::Number(200.0)), "200");
        assert_eq!(method(HostValue::Null), "NULL");
        assert_eq!(method(HostValue::Object(vec![])), "[OBJECT OBJECT]");
        assert_eq!(method(HostValue::Undefined), "GET");
        let d = fetch_display(&[HostValue::str("https://x"), HostValue::Object(vec![("method".into(), HostValue::str("post"))])]);
        assert_eq!(Json::Object(d), json!({"method": "POST", "url": "https://x"}));
    }
}
