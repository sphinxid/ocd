//! Shared support for replaying upstream recordings (see `tests/fixtures/upstream/README.md`).
#![allow(dead_code)]

pub mod ext;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use oc_codemode::host::{CallResult, Host, ToolCallError, ToolInvocation};
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use oc_codemode::tool_schema::ToolSchema;
use serde_json::{Map, Value as Json};

/// The recorded corpus the replay tests read by default: `OC_CODEMODE_CORPUS=2.3.0` (or `2.3.1`) switches every test
/// that calls `fixtures()` to that opencode recording (`tests/fixtures/upstream-2.3.0/`); unset (or `2.2`) keeps the
/// 2.2 recording (`tests/fixtures/upstream/`, upstream 2.2.2 plus the 2.2.7 edits).
pub fn fixtures() -> PathBuf {
    corpus(&std::env::var("OC_CODEMODE_CORPUS").unwrap_or_default())
}

/// A recorded corpus by its upstream version: `""`/`"2.2"` (`upstream/`) or e.g. `"2.3.0"` (`upstream-2.3.0/`).
pub fn corpus(version: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    match version {
        "" | "2.2" => dir.join("upstream"),
        other => dir.join(format!("upstream-{other}")),
    }
}

/// The program's `bindings` (`runtime.execute(code, bindings)`), in their recorded order.
pub fn bindings_of(record: &Json) -> Vec<(String, Json)> {
    match record.get("bindings") {
        Some(Json::Object(m)) => m.iter().map(|(k, v)| (k.clone(), decode(v).unwrap_or(Json::Null))).collect(),
        _ => Vec::new(),
    }
}

pub fn read_jsonl(path: &std::path::Path) -> Vec<Json> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(&sanitize_surrogates(l)).expect("jsonl"))
        .collect()
}

/// Replaces lone-surrogate `\uXXXX` escapes (valid in JS JSON, invalid for serde) with U+FFFD, which is also what
/// the Rust side produces when such strings cross to the host.
pub fn sanitize_surrogates(line: &str) -> String {
    let b = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let hex_at = |i: usize| -> Option<u16> {
        if i + 6 <= b.len() && b[i] == b'\\' && b[i + 1] == b'u' {
            u16::from_str_radix(std::str::from_utf8(&b[i + 2..i + 6]).ok()?, 16).ok()
        } else {
            None
        }
    };
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] == b'\\' {
            out.push_str("\\\\");
            i += 2;
            continue;
        }
        if let Some(u) = hex_at(i) {
            if (0xD800..0xDC00).contains(&u) {
                if let Some(low) = hex_at(i + 6)
                    && (0xDC00..0xE000).contains(&low)
                {
                    out.push_str(&line[i..i + 12]);
                    i += 12;
                    continue;
                }
                out.push_str("\\ufffd");
                i += 6;
                continue;
            }
            if (0xDC00..0xE000).contains(&u) {
                out.push_str("\\ufffd");
                i += 6;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Decodes the recorder's markers into plain JSON (`$undefined` → None).
pub fn decode(value: &Json) -> Option<Json> {
    match value {
        Json::Object(m) if m.len() == 1 && m.contains_key("$undefined") => None,
        Json::Object(m) if m.len() == 1 && m.contains_key("$number") => Some(match m["$number"].as_str() {
            Some("-0") => Json::from(0),
            _ => Json::Null,
        }),
        Json::Object(m) => {
            let mut out = Map::new();
            for (k, v) in m {
                if let Some(v) = decode(v) {
                    out.insert(k.clone(), v);
                }
            }
            Some(Json::Object(out))
        }
        Json::Array(a) => Some(Json::Array(a.iter().map(|v| decode(v).unwrap_or(Json::Null)).collect())),
        other => Some(other.clone()),
    }
}

/// JSON equality of our result `a` with a recorded one `b`, numbers compared as f64. A diagnostic recorded before
/// 2.4.5 is compared as `older_diagnostic_eq` does.
pub fn json_eq(a: &Json, b: &Json) -> bool {
    json_eq_in(a, b, true)
}

/// JSON equality with numbers compared as f64, for recordings of 2.4.5 and later: diagnostics as they read.
pub fn json_eq_strict(a: &Json, b: &Json) -> bool {
    json_eq_in(a, b, false)
}

fn json_eq_in(a: &Json, b: &Json, older: bool) -> bool {
    match (a, b) {
        (Json::Number(x), Json::Number(y)) => x.as_f64() == y.as_f64(),
        (Json::Array(x), Json::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_eq_in(p, q, older)),
        (Json::Object(x), Json::Object(y)) if older && older_diagnostic(y) && diagnostic(x) => older_diagnostic_eq(x, y),
        (Json::Object(x), Json::Object(y)) => {
            x.len() == y.len()
                && x.iter().zip(y.iter()).all(|((k1, v1), (k2, v2))| {
                    (k1 == k2 || reworded(k1) == reworded(k2)) && json_eq_in(v1, v2, older)
                })
        }
        (Json::String(x), Json::String(y)) => x == y || reworded(x) == reworded(y),
        _ => a == b,
    }
}

fn diagnostic(m: &Map<String, Json>) -> bool {
    m.get("kind").is_some_and(Json::is_string) && m.get("message").is_some_and(Json::is_string)
}

/// A diagnostic as recordings before 2.4.5 have it: no stack lines in its message.
fn older_diagnostic(m: &Map<String, Json>) -> bool {
    diagnostic(m) && !m["message"].as_str().unwrap_or_default().contains("\n    at ")
}

/// 2.4.5 (psychoscript 0.11.0) writes a failure like a JavaScript stack: `Type: message` and `    at` lines, where
/// earlier versions appended ` (line L, col C)`, wrote a thrown value as `Uncaught: value`, and gave tool and host
/// failures no `Error: ` and no location (nor a thrown Error object any). Our diagnostic matches an older one when
/// the message reads the same once the stack lines, the old location suffix and those prefixes are set aside, and it
/// has the recorded location, if the recording has one; every other field must be identical.
fn older_diagnostic_eq(ours: &Map<String, Json>, old: &Map<String, Json>) -> bool {
    let fields = |m: &Map<String, Json>| -> Vec<String> {
        m.keys().filter(|k| *k != "message" && (*k != "location" || old.contains_key("location"))).cloned().collect()
    };
    let (mine, theirs) = (fields(ours), fields(old));
    if mine.len() != theirs.len()
        || !mine.iter().all(|k| old.get(k).is_some_and(|v| json_eq_in(&ours[k], v, true)))
    {
        return false;
    }
    let (a, b) = (older_text(ours["message"].as_str().unwrap()), older_text(old["message"].as_str().unwrap()));
    a == b
        || a.strip_prefix("Error: ") == Some(b.as_str())
        || a.replacen("promise: Error: ", "promise: ", 1) == b
        || (a == "Error" && b.is_empty())
}

/// A diagnostic message without its stack lines, the old ` (line L, col C)` suffix, or the old `Uncaught: `.
fn older_text(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    for (i, line) in message.split('\n').enumerate() {
        if i > 0 && line.starts_with("    at ") {
            continue;
        }
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    let mut text = out.replace("Uncaught: ", "Uncaught ");
    // ` (line 12, col 3)`, wherever it stands (an unhandled-rejection warning quotes the message).
    while let Some(at) = text.find(" (line ") {
        let rest = &text[at + " (line ".len()..];
        let Some(close) = rest.find(')') else { break };
        let inner = &rest[..close];
        let well_formed = inner.split_once(", col ").is_some_and(|(l, c)| {
            !l.is_empty() && !c.is_empty() && l.bytes().all(|b| b.is_ascii_digit()) && c.bytes().all(|b| b.is_ascii_digit())
        });
        if !well_formed {
            break;
        }
        text.replace_range(at..at + " (line ".len() + close + 1, "");
    }
    reworded(&text)
}

/// The texts 2.4.1 reworded when it moved the language to the `psychoscript` package, and the ones 2.4.3 reworded with
/// psychoscript 0.3.0, as they read in recordings of earlier versions: the supported-syntax summary (0.3.0 drops
/// BigInt from it), `new.target is not supported.` for a `MetaProperty`, the well-known symbols' names
/// (`Symbol(Symbol.iterator)` since 0.3.0), the three import errors (#64587), and the two texts 2.4.5 reworded with
/// psychoscript 0.11.0 (a period after `Cannot convert a symbol to a number`, `TextDecoder.decode` naming
/// ArrayBuffer, and the value depth limit of 256 rather than 32 in its messages). Older corpora are compared as if
/// recorded with these texts; everything else they hold must still match.
pub fn reworded(text: &str) -> String {
    const SUMMARY: &str = "Unsupported: private class members and custom Symbols.";
    let mut text = text
        .replace("Unsupported: private class members, BigInt, and custom Symbols.", SUMMARY)
        .replace("Unsupported: classes, getters/setters, BigInt, and custom Symbols. Use plain functions and data objects instead.", SUMMARY)
        .replace("Unsupported: classes, BigInt, and custom Symbols. Use plain functions and data objects instead.", SUMMARY)
        .replace(
            &format!("Syntax 'MetaProperty' is not supported. {}", oc_codemode::interp::errors::SUPPORTED_SYNTAX_MESSAGE),
            "new.target is not supported.",
        )
        .replace("Symbol(codemode.iterator)", "Symbol(Symbol.iterator)")
        .replace("Symbol(codemode.async-iterator)", "Symbol(Symbol.asyncIterator)")
        .replace("Symbol(psychoscript.iterator)", "Symbol(Symbol.iterator)")
        .replace("Symbol(psychoscript.async-iterator)", "Symbol(Symbol.asyncIterator)")
        // 2.4.5 (psychoscript 0.11.0).
        .replace("Cannot convert a symbol to a number.", "Cannot convert a symbol to a number")
        .replace("TextDecoder.decode expects an ArrayBuffer or a Uint8Array,", "TextDecoder.decode expects a Uint8Array,")
        .replace("the maximum value depth of 256.", "the maximum value depth of 32.")
        .replace("the maximum depth of 256.", "the maximum depth of 32.");
    const OLD: &str = "\": it isn't available here, where packages and files can't be loaded.";
    while let Some(at) = text.find(OLD) {
        let Some(open) = text[..at].rfind("Cannot import \"") else { break };
        let spec = text[open + "Cannot import \"".len()..at].to_string();
        let mut end = at + OLD.len();
        if text[end..].starts_with(" Use the provided globals.") {
            end += " Use the provided globals.".len();
        }
        let why = if spec.starts_with('.') || spec.starts_with('/') || spec.starts_with("file:") {
            "local files can't be imported."
        } else if oc_codemode::interp::modules::is_runtime_module(&spec) {
            "this runtime doesn't provide it."
        } else {
            "packages can't be installed here."
        };
        text.replace_range(at..end, &format!("\": {why}"));
    }
    before_2_6_4(&text)
}

/// A parse error as recordings before 2.6.4 (psychoscript 0.20.0) have it: without the code frame after its location,
/// and with acorn's bare "Unexpected token" where 2.6.4 names the token as V8 does.
pub fn before_2_6_4(text: &str) -> String {
    static FRAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\n\n(?:  *\d+ \| [^\n]*\n)?> *\d+ \| [^\n]*\n  *\| [^\n]*\^$").unwrap()
    });
    static TOKEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"SyntaxError: Unexpected (?:end of input|string|template string|number|token '[^']+'|identifier '[^']+')\. Code must be plain JavaScript",
        )
        .unwrap()
    });
    let text = FRAME.replace(text, "");
    TOKEN.replace_all(&text, "SyntaxError: Unexpected token. Code must be plain JavaScript").into_owned()
}

pub fn schema_of(record: &Json) -> ToolSchema {
    match record["kind"].as_str() {
        Some("json") => ToolSchema::Json(record["schema"].clone()),
        _ => {
            let document = match &record["document"] {
                Json::Object(d) => Some((
                    d.get("schema").cloned().unwrap_or(Json::Null),
                    d.get("definitions").and_then(|x| x.as_object().cloned()).unwrap_or_default(),
                )),
                _ => None,
            };
            ToolSchema::Document { document, empty_document: record.get("emptyDocument").cloned() }
        }
    }
}

/// Flattens a recorded trie into declaration-ordered entries.
pub fn tree_entries(tree: &Json) -> Vec<ToolEntry> {
    fn walk(node: &Json, path: &mut Vec<String>, out: &mut Vec<ToolEntry>) {
        if let Some(ns) = node.get("namespace") {
            out.push(ToolEntry::Namespace {
                path: path.join("."),
                description: ns.get("description").and_then(|d| d.as_str()).map(String::from),
            });
        }
        if let Some(tool) = node.get("tool") {
            out.push(ToolEntry::Tool(ToolDef {
                path: path.join("."),
                description: tool["description"].as_str().unwrap_or("").to_string(),
                input: schema_of(&tool["input"]),
                freeform: tool["freeform"].as_bool().unwrap_or(false),
                output: if tool["output"].is_null() { None } else { Some(schema_of(&tool["output"])) },
            }));
        }
        if let Some(Json::Array(children)) = node.get("children") {
            for child in children {
                path.push(child[0].as_str().unwrap().to_string());
                walk(&child[1], path, out);
                path.pop();
            }
        }
    }
    let mut out = Vec::new();
    walk(tree, &mut Vec::new(), &mut out);
    out
}

/// A host that replays recorded tool behaviour. Where the recording has it (2.3.1), it also checks each argument as it
/// reached the tool's input decoding (`json`, after crossing as a host copy) against what ocd hands it.
pub struct ReplayHost {
    decodes: Mutex<VecDeque<(String, Json)>>,
    settles: Mutex<Vec<(String, Json, bool)>>,
    pub after: Mutex<Vec<(String, String)>>,
    crossed: Mutex<Vec<String>>,
}

impl ReplayHost {
    pub fn new(record: &Json) -> ReplayHost {
        let events = record["events"].as_array().cloned().unwrap_or_default();
        let name_of = |id: &Json| {
            events
                .iter()
                .find(|e| e["type"] == "call" && &e["id"] == id)
                .and_then(|e| e["name"].as_str())
                .unwrap_or("")
                .to_string()
        };
        let mut decodes = VecDeque::new();
        let mut settles = Vec::new();
        for e in &events {
            match e["type"].as_str() {
                Some("decode") => decodes.push_back((name_of(&e["id"]), e.clone())),
                Some("settle") if e["toolRan"] == Json::Bool(true) => settles.push((name_of(&e["id"]), e.clone(), false)),
                _ => {}
            }
        }
        ReplayHost {
            decodes: Mutex::new(decodes),
            settles: Mutex::new(settles),
            after: Mutex::new(Vec::new()),
            crossed: Mutex::new(Vec::new()),
        }
    }

    /// Arguments that reached a tool differently from the recording.
    pub fn crossing_mismatches(&self) -> Vec<String> {
        self.crossed.lock().unwrap().clone()
    }
}

impl Host for ReplayHost {
    fn decode_input(&self, path: &str, input: Option<Json>) -> Result<Option<Json>, String> {
        let mut decodes = self.decodes.lock().unwrap();
        let Some(i) = decodes.iter().position(|(n, _)| n == path) else { return Ok(input) };
        let (_, e) = decodes.remove(i).unwrap();
        if let Some(json) = e.get("json") {
            let recorded = decode(json);
            let same = match (&recorded, &input) {
                (Some(a), Some(b)) => json_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            if !same {
                self.crossed.lock().unwrap().push(format!(
                    "\n     {path} received {} where upstream's got {}",
                    input.as_ref().map(|v| v.to_string()).unwrap_or("undefined".into()),
                    recorded.map(|v| v.to_string()).unwrap_or("undefined".into())
                ));
            }
        }
        if e["ok"] == Json::Bool(true) {
            return Ok(decode(&e["input"]));
        }
        let message = e["error"].as_str().unwrap_or("");
        let prefix = format!("Invalid input for tool '{path}': ");
        Err(message.strip_prefix(&prefix).unwrap_or(message).to_string())
    }

    fn call(&self, path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        let event = {
            let mut settles = self.settles.lock().unwrap();
            let found = settles.iter().position(|(n, _, used)| n == path && !used);
            found.map(|i| {
                settles[i].2 = true;
                settles[i].1.clone()
            })
        };
        let _ = input;
        let path = path.to_string();
        Box::pin(async move {
            let Some(e) = event else { return Err(ToolCallError::Failure(format!("replay: no recorded call for {path}"))) };
            let sync = e["sync"] == Json::Bool(true);
            if !sync {
                tokio::time::sleep(std::time::Duration::from_millis(e["toolMs"].as_u64().unwrap_or(0).min(50) + 1)).await;
            }
            match e["outcome"].as_str() {
                Some("success") => Ok(decode(&e["value"])),
                Some("invalidOutput") => {
                    let message = e["error"].as_str().unwrap_or("");
                    let prefix = format!("Invalid output from tool '{path}': ");
                    Err(ToolCallError::InvalidOutput(message.strip_prefix(&prefix).unwrap_or(message).to_string()))
                }
                Some("interrupted") => futures::future::pending().await,
                _ => Err(ToolCallError::Failure(e["error"].as_str().unwrap_or("").to_string())),
            }
        })
    }

    fn tool_after(&self, call: &ToolInvocation, result: &CallResult) {
        self.after.lock().unwrap().push((call.name.clone(), result.status().to_string()));
    }
}

pub fn limits_of(record: &Json) -> oc_codemode::codemode::ExecutionLimits {
    let l = &record["limits"];
    oc_codemode::codemode::ExecutionLimits {
        timeout_ms: l.get("timeoutMs").and_then(|v| v.as_f64()),
        max_tool_calls: l.get("maxToolCalls").and_then(|v| v.as_f64()),
        max_output_bytes: l.get("maxOutputBytes").and_then(|v| v.as_f64()),
    }
}

pub fn host_arc(record: &Json) -> Arc<ReplayHost> {
    Arc::new(ReplayHost::new(record))
}
