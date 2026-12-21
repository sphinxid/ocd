//! Claude Code messages → AI SDK `LanguageModelV3StreamPart`s (`language-model/convert-claude-stream.ts`),
//! with usage accounting (`usage.ts`) and failure detection (`claude-agent-error.ts`).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::convert;
use super::js;

fn s<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn top_level(message: &Value) -> bool {
    message.get("parent_tool_use_id").is_none_or(Value::is_null)
}

// ---------------------------------------------------------------------------------------------
// Usage (`usage.ts`)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy)]
struct Counts {
    input: f64,
    read: f64,
    write: f64,
    output: f64,
    reasoning: f64,
}

#[derive(Debug, Default)]
pub struct Usage {
    messages: Vec<(String, Counts)>,
    last: Option<String>,
    /// The last call's `cache_creation` breakdown, which tells idle compaction the cache write lifetime (2.6.4).
    creation: Option<Value>,
}

fn count(usage: &Value, key: &str) -> f64 {
    usage.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

impl Usage {
    pub fn update(&mut self, id: &str, usage: &Value) {
        let index = match self.messages.iter().position(|(k, _)| k == id) {
            Some(index) => index,
            None => {
                self.messages.push((id.to_string(), Counts::default()));
                self.last = Some(id.to_string());
                self.creation = None;
                self.messages.len() - 1
            }
        };
        // The final delta often omits the breakdown sent with message_start.
        if self.last.as_deref() == Some(id)
            && let Some(creation) = usage.get("cache_creation").filter(|c| !c.is_null())
        {
            self.creation = Some(creation.clone());
        }
        let counts = &mut self.messages[index].1;
        counts.input = counts.input.max(count(usage, "input_tokens"));
        counts.read = counts.read.max(count(usage, "cache_read_input_tokens"));
        counts.write = counts.write.max(count(usage, "cache_creation_input_tokens"));
        counts.output = counts.output.max(count(usage, "output_tokens"));
        let thinking = usage.get("output_tokens_details").map(|d| count(d, "thinking_tokens")).unwrap_or(0.0);
        counts.reasoning = counts.reasoning.max(thinking);
    }

    /// Result usage sums the whole turn; only apply it when there was a single model call.
    pub fn result(&mut self, usage: &Value) {
        if self.messages.len() <= 1 {
            let id = self.last.clone().unwrap_or_else(|| "result".into());
            self.update(&id, usage);
        }
    }

    pub fn snapshot(&self) -> Value {
        let output: f64 = self.messages.iter().map(|(_, c)| c.output).sum();
        let reasoning: f64 = self.messages.iter().map(|(_, c)| c.reasoning).sum();
        // Context occupancy is the last API call's input, not the sum of repeated contexts.
        let last = self.last.as_ref().and_then(|l| self.messages.iter().find(|(k, _)| k == l)).map(|(_, c)| *c);
        let mut input = Map::new();
        if let Some(c) = last {
            input.insert("total".into(), num(c.input + c.read + c.write));
            input.insert("noCache".into(), num(c.input));
            input.insert("cacheRead".into(), num(c.read));
            input.insert("cacheWrite".into(), num(c.write));
        }
        let mut out = json!({
            "inputTokens": input,
            "outputTokens": { "total": num(output), "reasoning": num(reasoning), "text": num(output - reasoning) },
        });
        if let Some(creation) = &self.creation {
            out["raw"] = json!({ "cache_creation": creation });
        }
        out
    }
}

fn num(value: f64) -> Value {
    oc_ai::json::num(value)
}

// ---------------------------------------------------------------------------------------------
// Errors (`claude-agent-error.ts`)
// ---------------------------------------------------------------------------------------------

/// Keeps request-local diagnostics until the terminal result. A usage warning alone is not a failed
/// request, and Claude Code owns any retries before this result.
#[derive(Debug, Default)]
pub struct Failure {
    code: Option<String>,
    rejected: Option<Value>,
}

/// `new Date(seconds * 1000).toISOString()`.
/// `new Date(seconds * 1000).toLocaleString(undefined, { timeZoneName: "short" })` (2.4.5, #67876): the reset time in
/// local time, like the local agent CLI's own limit text, formatted as Bun's `Intl` does in its default locale.
fn local_time(seconds: f64) -> String {
    use oc_codemode::stdlib::date_format::{format, DATE_TIME_OPTIONS};
    use oc_codemode::value::Value as Js;
    let options: Vec<Js> =
        DATE_TIME_OPTIONS.iter().map(|name| if *name == "timeZoneName" { Js::str("short") } else { Js::Undefined }).collect();
    format(seconds * 1000.0, "toLocaleString", &[], &options).unwrap_or_else(|_| iso(seconds))
}

fn iso(seconds: f64) -> String {
    let ms = (seconds * 1000.0) as i64;
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default()
}

/// A failed request (`ClaudeAgentError.Failure`): its message, whether a plan or rate limit refused it, and how long
/// until the refused usage window resets, when the local agent CLI reported one (2.5.1, #69369).
#[derive(Debug, Clone, PartialEq)]
pub struct Failed {
    pub message: String,
    pub limited: bool,
    pub retry_after_ms: Option<f64>,
    /// The rejected usage window the local agent CLI reported, as JSON, so plugins can read it without parsing the
    /// message (2.6.4, #72241).
    pub body: Option<String>,
}

impl Failure {
    pub fn check(&mut self, message: &Value) -> Option<String> {
        self.failed(message).map(|f| f.message)
    }

    /// [`Failure::check`] with whether a limit refused the request (2.4.1).
    pub fn failed(&mut self, message: &Value) -> Option<Failed> {
        let kind = s(message, "type").unwrap_or_default();
        if kind == "rate_limit_event" {
            let info = message.get("rate_limit_info").cloned().unwrap_or(Value::Null);
            self.rejected = (s(&info, "status") == Some("rejected")).then_some(info);
        }
        if kind == "assistant"
            && top_level(message)
            && let Some(error) = message.get("error").filter(|e| js_truthy(e))
        {
            self.code = Some(error.as_str().map(String::from).unwrap_or_else(|| js::stringify(error)));
        }
        if kind != "result" {
            return None;
        }
        let success = s(message, "subtype") == Some("success");
        let status = if success { message.get("api_error_status").and_then(Value::as_f64) } else { None };
        let http_error = status.is_some_and(|s| s >= 400.0);
        let is_error = message.get("is_error").is_some_and(js_truthy);
        if success && !is_error && !http_error {
            return None;
        }
        let result = if success {
            message.get("result").map(|v| v.as_str().map(String::from).unwrap_or_else(|| js::stringify(v))).unwrap_or_default()
        } else {
            message
                .get("errors")
                .and_then(Value::as_array)
                .map(|e| e.iter().map(|v| v.as_str().map(String::from).unwrap_or_else(|| js::stringify(v))).collect::<Vec<_>>().join("\n"))
                .unwrap_or_default()
        }
        .replace("Please run /login", "Run `claude auth login` in a terminal");
        let failure = match status {
            Some(status) if status >= 500.0 => {
                let lead = if status == 529.0 {
                    "Anthropic is overloaded (529).".to_string()
                } else {
                    format!("Anthropic returned HTTP {}.", js::number(status))
                };
                format!("{lead} Claude Code exhausted its retries. Try again shortly.")
            }
            _ => result,
        };
        let code = self.code.as_deref();
        let limited = code == Some("rate_limit") || (self.rejected.is_some() && status == Some(429.0));
        let window = self.rejected.as_ref().and_then(|r| s(r, "rateLimitType")).map(|t| t.replace('_', " "));
        let limit = if limited && failure.is_empty() {
            format!("Claude Code subscription limit reached{}.", window.filter(|w| !w.is_empty()).map(|w| format!(" ({w})")).unwrap_or_default())
        } else {
            failure
        };
        let resets = self.rejected.as_ref().and_then(|r| r.get("resetsAt")).and_then(Value::as_f64).filter(|v| *v != 0.0);
        let reset = match (limited, resets) {
            (true, Some(at)) => format!(" Resets at {}.", local_time(at)),
            _ => String::new(),
        };
        let text = format!("{limit}{reset}");
        let retry_after_ms = match (limited, resets) {
            (true, Some(at)) => Some((at * 1000.0 - oc_schema::id::now_ms() as f64).ceil().max(0.0)),
            _ => None,
        };
        let body = self.rejected.as_ref().filter(|_| limited).map(js::stringify);
        if !text.is_empty() {
            return Some(Failed { message: text, limited, retry_after_ms, body });
        }
        let message = if let Some(status) = status.filter(|s| *s != 0.0) {
            format!("Claude Code could not finish its reply (HTTP {})", js::number(status))
        } else {
            "Claude Code could not finish its reply".into()
        };
        Some(Failed { message, limited, retry_after_ms: None, body: None })
    }
}

fn js_truthy(value: &Value) -> bool {
    oc_ai::json::truthy(value)
}

/// A spent plan as an `AIError` with a `QuotaExceeded` reason (2.5.1, #69369), the shape the AI SDK route passes
/// through as it is: clients read the failure's kind and its reset from the error instead of its text, and quota
/// failures are never retried, which matters because the wait can be days.
pub fn quota_shape(message: &str, retry_after_ms: Option<f64>, body: Option<&str>) -> Value {
    let mut shape = json!({ "kind": "quota", "message": message });
    if let Some(ms) = retry_after_ms {
        shape["retryAfterMs"] = num(ms);
    }
    if let Some(body) = body {
        shape["body"] = json!(body);
    }
    shape
}

/// The sidecar's `errorShape` of a plain `Error(message)` (`kind: "unknown"`), as the AI SDK route
/// classifies thrown and streamed errors.
pub fn error_shape(message: &str) -> Value {
    json!({ "kind": "unknown", "message": if message.trim().is_empty() { "Provider request failed" } else { message }, "data": {}, "cause": format!("Error: {message}") })
}

// ---------------------------------------------------------------------------------------------
// Stream conversion
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Block {
    Text,
    Reasoning,
}

/// `ConvertClaudeStream.make(tools)`.
pub struct Converter {
    tools: Vec<Value>,
    usage: Usage,
    failure: Failure,
    streamed: HashSet<String>,
    blocks: HashMap<i64, Block>,
    message_id: String,
    called_tools: bool,
    metadata: Option<Value>,
    /// The latest `rate_limit_event`'s info: plugins read plan usage from step metadata instead of polling
    /// Anthropic for it.
    rate_limit: Option<Value>,
}

impl Converter {
    pub fn new(tools: Vec<Value>) -> Converter {
        Converter {
            tools,
            usage: Usage::default(),
            failure: Failure::default(),
            streamed: HashSet::new(),
            blocks: HashMap::new(),
            message_id: String::new(),
            called_tools: false,
            metadata: None,
            rate_limit: None,
        }
    }

    /// A finish part with the rate limit as `providerMetadata["claude-agent"].rateLimit`, when one was reported.
    fn finish(&self, reason: Value) -> Value {
        let mut part = Map::new();
        part.insert("type".into(), json!("finish"));
        part.insert("finishReason".into(), reason);
        part.insert("usage".into(), self.usage.snapshot());
        if let Some(info) = self.rate_limit.as_ref().filter(|i| js_truthy(i)) {
            part.insert("providerMetadata".into(), json!({ super::PROVIDER_ID: { "rateLimit": info } }));
        }
        Value::Object(part)
    }

    fn with_metadata(&self, mut part: Map<String, Value>) -> Value {
        if let Some(metadata) = &self.metadata {
            part.insert("providerMetadata".into(), metadata.clone());
        }
        Value::Object(part)
    }

    pub fn convert(&mut self, message: &Value) -> Vec<Value> {
        let mut parts = vec![];
        if let Some(error) = self.failure.failed(message) {
            if error.limited {
                return vec![json!({ "type": "error", "error": quota_shape(&error.message, error.retry_after_ms, error.body.as_deref()) })];
            }
            return vec![json!({ "type": "error", "error": error_shape(&error.message) })];
        }
        let kind = s(message, "type").unwrap_or_default();
        if kind == "rate_limit_event" {
            self.rate_limit = message.get("rate_limit_info").cloned();
        }
        if kind == "stream_event" && top_level(message) {
            let event = message.get("event").cloned().unwrap_or(Value::Null);
            let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
            let id = || format!("{}:{}", self.message_id, index);
            match s(&event, "type").unwrap_or_default() {
                "message_start" => {
                    let start = event.get("message").cloned().unwrap_or(Value::Null);
                    self.message_id = s(&start, "id").unwrap_or_default().to_string();
                    self.metadata = None;
                    self.streamed.insert(self.message_id.clone());
                    self.usage.update(&self.message_id.clone(), start.get("usage").unwrap_or(&Value::Null));
                    let mut part = Map::new();
                    part.insert("type".into(), json!("response-metadata"));
                    part.insert("id".into(), json!(self.message_id));
                    if let Some(model) = start.get("model") {
                        part.insert("modelId".into(), model.clone());
                    }
                    parts.push(Value::Object(part));
                }
                "content_block_start" => {
                    let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                    let id = id();
                    match s(&block, "type") {
                        Some("text") => {
                            self.blocks.insert(index, Block::Text);
                            parts.push(json!({ "type": "text-start", "id": id }));
                            if let Some(text) = s(&block, "text").filter(|t| !t.is_empty()) {
                                parts.push(json!({ "type": "text-delta", "id": id, "delta": text }));
                            }
                        }
                        Some("thinking") => {
                            self.blocks.insert(index, Block::Reasoning);
                            parts.push(json!({ "type": "reasoning-start", "id": id }));
                            if let Some(text) = s(&block, "thinking").filter(|t| !t.is_empty()) {
                                parts.push(json!({ "type": "reasoning-delta", "id": id, "delta": text }));
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_delta" => {
                    let delta = event.get("delta").cloned().unwrap_or(Value::Null);
                    match s(&delta, "type") {
                        Some("text_delta") => {
                            parts.push(json!({ "type": "text-delta", "id": id(), "delta": delta.get("text").cloned().unwrap_or(Value::Null) }))
                        }
                        Some("thinking_delta") => {
                            if let Some(text) = s(&delta, "thinking").filter(|t| !t.is_empty()) {
                                parts.push(json!({ "type": "reasoning-delta", "id": id(), "delta": text }));
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    if let Some(block) = self.blocks.remove(&index) {
                        let mut part = Map::new();
                        part.insert("type".into(), json!(if block == Block::Text { "text-end" } else { "reasoning-end" }));
                        part.insert("id".into(), json!(id()));
                        parts.push(self.with_metadata(part));
                    }
                }
                "message_delta" => self.usage.update(&self.message_id.clone(), event.get("usage").unwrap_or(&Value::Null)),
                // Must match the session's tool boundary, or OpenCode's step ends without a finish event.
                "message_stop" if self.called_tools => parts.push(self.finish(json!({ "unified": "tool-calls", "raw": "tool_use" }))),
                _ => {}
            }
        }
        if kind == "assistant" && top_level(message) {
            // Synthetic API errors are diagnostics, not assistant answers.
            if message.get("error").is_some_and(js_truthy) {
                return parts;
            }
            let body = message.get("message").cloned().unwrap_or(Value::Null);
            let uuid = s(message, "uuid").unwrap_or_default().to_string();
            let mut meta = Map::new();
            meta.insert("sessionID".into(), message.get("session_id").cloned().unwrap_or(Value::Null));
            meta.insert("messageID".into(), json!(uuid));
            self.metadata = Some(json!({ super::PROVIDER_ID: meta }));
            let api_id = s(&body, "id").unwrap_or_default().to_string();
            self.usage.update(&api_id, body.get("usage").unwrap_or(&Value::Null));
            let content = body.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
            for block in &content {
                if s(block, "type") != Some("tool_use") {
                    continue;
                }
                let Some(name) = convert::original(s(block, "name").unwrap_or_default(), &self.tools) else { continue };
                self.called_tools = true;
                let mut part = Map::new();
                part.insert("type".into(), json!("tool-call"));
                part.insert("toolCallId".into(), block.get("id").cloned().unwrap_or(Value::Null));
                part.insert("toolName".into(), json!(name));
                part.insert("input".into(), json!(js::stringify(block.get("input").unwrap_or(&Value::Null))));
                parts.push(self.with_metadata(part));
            }
            // Complete assistant messages repeat the streamed content. Only use them when nothing was streamed.
            if !self.streamed.contains(&api_id) {
                for (i, block) in content.iter().enumerate() {
                    let id = format!("{uuid}:{i}");
                    match s(block, "type") {
                        Some("text") => {
                            parts.push(json!({ "type": "text-start", "id": id }));
                            parts.push(json!({ "type": "text-delta", "id": id, "delta": block.get("text").cloned().unwrap_or(Value::Null) }));
                            let mut end = Map::new();
                            end.insert("type".into(), json!("text-end"));
                            end.insert("id".into(), json!(id));
                            parts.push(self.with_metadata(end));
                        }
                        Some("thinking") => {
                            parts.push(json!({ "type": "reasoning-start", "id": id }));
                            parts
                                .push(json!({ "type": "reasoning-delta", "id": id, "delta": block.get("thinking").cloned().unwrap_or(Value::Null) }));
                            parts.push(json!({ "type": "reasoning-end", "id": id }));
                        }
                        _ => {}
                    }
                }
            }
        }
        if kind == "result" {
            if message.get("num_turns").and_then(Value::as_f64) == Some(1.0) {
                self.usage.result(message.get("usage").unwrap_or(&Value::Null));
            }
            let stop = s(message, "stop_reason");
            let mut reason = Map::new();
            reason.insert("unified".into(), json!(if stop == Some("max_tokens") { "length" } else { "stop" }));
            if let Some(raw) = message.get("stop_reason").filter(|v| !v.is_null()) {
                reason.insert("raw".into(), raw.clone());
            }
            parts.push(self.finish(Value::Object(reason)));
        }
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(extra: Value) -> Value {
        let mut base = json!({ "type": "result", "subtype": "success", "is_error": false, "result": "", "num_turns": 1, "stop_reason": "end_turn", "usage": {} });
        for (k, v) in extra.as_object().unwrap() {
            base[k] = v.clone();
        }
        base
    }

    #[test]
    fn login_text_points_at_the_cli() {
        let mut f = Failure::default();
        let error = f.check(&result(json!({ "is_error": true, "result": "Invalid API key · Please run /login" })));
        assert_eq!(error.as_deref(), Some("Invalid API key · Run `claude auth login` in a terminal"));
    }

    #[test]
    fn server_errors_and_limits() {
        let mut f = Failure::default();
        assert_eq!(
            f.check(&result(json!({ "is_error": true, "api_error_status": 529 }))).as_deref(),
            Some("Anthropic is overloaded (529). Claude Code exhausted its retries. Try again shortly.")
        );
        let mut f = Failure::default();
        f.check(
            &json!({ "type": "rate_limit_event", "rate_limit_info": { "status": "rejected", "rateLimitType": "five_hour", "resetsAt": 1792213800 } }),
        );
        assert_eq!(
            f.check(&result(json!({ "is_error": true, "api_error_status": 429 }))).as_deref(),
            Some(format!("Claude Code subscription limit reached (five hour). Resets at {}.", local_time(1792213800.0)).as_str())
        );
        let mut f = Failure::default();
        f.check(&json!({ "type": "assistant", "parent_tool_use_id": null, "error": "billing_error", "message": {} }));
        assert_eq!(
            f.check(&result(json!({ "is_error": true, "result": "Credit balance is too low" }))).as_deref(),
            Some("Credit balance is too low")
        );
        let mut f = Failure::default();
        assert_eq!(f.check(&result(json!({ "is_error": true }))).as_deref(), Some("Claude Code could not finish its reply"));
        let mut f = Failure::default();
        assert_eq!(
            f.check(&json!({ "type": "result", "subtype": "error_during_execution", "errors": ["a", "b"], "is_error": true })).as_deref(),
            Some("a\nb")
        );
        let mut f = Failure::default();
        assert!(f.check(&result(json!({ "result": "ok" }))).is_none());
    }

    // error.test.ts "a rejected weekly window gives its reset date, while allowed windows do not fail": a later
    // allowed window clears the rejection, so a 429 is not known to be the plan's limit.
    #[test]
    fn a_429_without_a_rejected_window_is_not_a_quota_error() {
        let window = json!({ "type": "rate_limit_event", "rate_limit_info": { "status": "rejected", "rateLimitType": "seven_day_sonnet", "resetsAt": 1792800000 } });
        let mut convert = Converter::new(vec![]);
        convert.convert(&window);
        convert.convert(&json!({ "type": "rate_limit_event", "rate_limit_info": { "status": "allowed", "overageStatus": "rejected" } }));
        let parts = convert.convert(&result(json!({ "is_error": true, "result": "Weekly limit reached.", "api_error_status": 429 })));
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["error"]["kind"], "unknown");
        assert!(!parts[0]["error"]["message"].as_str().unwrap().contains("Resets at"));
    }

    // error.test.ts "a spent plan is a quota error that carries the wait until its window resets" (2.5.1, #69369).
    #[test]
    fn a_spent_plan_is_a_quota_error_that_carries_the_wait_until_its_window_resets() {
        let spent = |resets_at: Option<f64>, assistant_error: bool, text: &str| {
            let mut convert = Converter::new(vec![]);
            if let Some(at) = resets_at {
                convert.convert(&json!({ "type": "rate_limit_event", "rate_limit_info": { "status": "rejected", "rateLimitType": "five_hour", "resetsAt": at } }));
            }
            if assistant_error {
                convert.convert(&json!({ "type": "assistant", "parent_tool_use_id": null, "error": "rate_limit", "message": {} }));
            }
            let status = if assistant_error { Value::Null } else { json!(429) };
            let parts = convert.convert(&result(json!({ "is_error": true, "result": text, "api_error_status": status })));
            assert_eq!(parts.len(), 1);
            assert_eq!(parts[0]["type"], "error");
            let error = oc_ai::aisdk::error_from_shape(&parts[0]["error"], oc_ai::error::TransportOperation::Read);
            assert_eq!(error.kind.tag(), "QuotaExceeded");
            error
        };
        let retry_after = |error: &oc_ai::AIError| match error.kind {
            oc_ai::ErrorKind::QuotaExceeded { retry_after_ms } => retry_after_ms,
            _ => unreachable!(),
        };
        let hour = 3_600.0;
        let now = (oc_schema::id::now_ms() / 1000) as f64;

        // The reset is an hour away; the bounds only allow for the time this test takes to run.
        let waiting = spent(Some(now + hour), false, "");
        assert!(waiting.message.starts_with("Claude Code subscription limit reached (five hour). Resets at "), "{}", waiting.message);
        let ms = retry_after(&waiting).unwrap();
        assert!(ms > (hour - 60.0) * 1000.0 && ms <= hour * 1000.0, "{ms}");

        // A window that has already reset leaves nothing to wait for.
        assert_eq!(retry_after(&spent(Some(now - hour), true, "Weekly limit reached.")), Some(0.0));

        // The local agent CLI names the limit without reporting its window, so there is no reset to carry.
        let unknown = spent(None, true, "Weekly limit reached.");
        assert_eq!(unknown.message, "Weekly limit reached.");
        assert_eq!(retry_after(&unknown), None);

        // The session error is `provider.quota` with the wait.
        let session = crate::errors::from_ai(&waiting);
        assert_eq!(session.kind, "provider.quota");
        assert!(session.retry_after_ms.is_some_and(|ms| ms > 0));
        // Plugins read the refused window and its reset from the session error instead of the message text (2.6.4).
        let body = session.response.as_ref().map(|r| r.body.clone()).unwrap_or_default();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({ "status": "rejected", "rateLimitType": "five_hour", "resetsAt": (now + hour) as i64 })
        );
        assert!(crate::errors::from_ai(&unknown).response.is_none());
    }

    #[test]
    fn usage_takes_the_last_call_input_and_sums_output() {
        let mut u = Usage::default();
        u.update("a", &json!({ "input_tokens": 2, "cache_read_input_tokens": 10, "cache_creation_input_tokens": 5, "output_tokens": 20 }));
        u.update("a", &json!({ "output_tokens": 30, "output_tokens_details": { "thinking_tokens": 4 } }));
        u.update("b", &json!({ "input_tokens": 3, "cache_read_input_tokens": 1, "output_tokens": 7 }));
        u.result(&json!({ "input_tokens": 999 }));
        assert_eq!(
            u.snapshot(),
            json!({ "inputTokens": { "total": 4, "noCache": 3, "cacheRead": 1, "cacheWrite": 0 }, "outputTokens": { "total": 37, "reasoning": 4, "text": 33 } })
        );
    }

    /// 2.6.4 (#71266, `sessions.test.ts`): the last call's `cache_creation` breakdown rides along as `raw`, kept when the
    /// final delta omits it and dropped when a new call starts without one.
    #[test]
    fn usage_keeps_the_last_calls_cache_creation_breakdown() {
        let creation = json!({ "ephemeral_1h_input_tokens": 5, "ephemeral_5m_input_tokens": 0 });
        let mut u = Usage::default();
        u.update("a", &json!({ "input_tokens": 2, "cache_creation_input_tokens": 5, "cache_creation": creation }));
        u.update("a", &json!({ "output_tokens": 30 }));
        assert_eq!(u.snapshot()["raw"], json!({ "cache_creation": creation }));
        u.update("b", &json!({ "input_tokens": 3, "cache_creation": null }));
        assert_eq!(u.snapshot().get("raw"), None);
    }
}
