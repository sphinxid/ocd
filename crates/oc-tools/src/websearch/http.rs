//! Shared HTTP helpers: `tool/http-body.ts` (`collectBoundedResponseBody`) and
//! `plugin/websearch/mcp.ts` (single JSON-RPC `tools/call` POST, JSON or SSE response).

use super::ProviderError;
use futures::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;

/// MCP response cap (`WebSearchMcp.MAX_RESPONSE_BYTES`).
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;
pub(crate) const TIMEOUT: Duration = Duration::from_secs(25);

pub(crate) fn transport_error(method: &str, url: &str, error: &reqwest::Error) -> ProviderError {
    ProviderError::new(format!("Transport: {error} ({method} {url})"))
}

/// Fail on non-2xx (`HttpClient.filterStatusOk`).
pub(crate) fn check_status(response: &reqwest::Response, method: &str, url: &str) -> Result<(), ProviderError> {
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(());
    }
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Err(ProviderError::status(status, method, url, retry_after))
}

/// `collectBoundedResponseBody`: declared Content-Length over the cap fails early, streamed
/// overflow fails while reading.
pub(crate) async fn collect_bounded(
    response: reqwest::Response,
    maximum: usize,
    too_large: impl Fn() -> ProviderError,
    method: &str,
    url: &str,
) -> Result<Vec<u8>, ProviderError> {
    let declared = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|size| size > maximum as u64) {
        return Err(too_large());
    }
    let mut body = Vec::with_capacity(maximum.min(declared.map(|d| d as usize).filter(|d| *d > 0).unwrap_or(64 * 1024)));
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport_error(method, url, &e))?;
        if chunk.is_empty() {
            continue;
        }
        if body.len() + chunk.len() > maximum {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// `WebSearchMcp.parseResponse`: the body is a JSON-RPC response either directly or as the data of an SSE event
/// (2.6.4: complete events, so data split across `data:` lines joins). A server may send notifications and requests ahead of the response on the same stream, so only a
/// message with an `id` and no `method` answers the call: its `error` fails the call with the error's message, and its
/// `result` must pass `decode`. Anything else is skipped. `Ok(None)` when nothing matched.
pub fn parse_response<T>(body: &str, decode: impl Fn(&Value) -> Result<T, String>) -> Result<Option<T>, String> {
    let parse = |payload: &str| -> Result<Option<T>, String> {
        let trimmed = payload.trim();
        if !trimmed.starts_with('{') {
            return Ok(None);
        }
        let Ok(Value::Object(message)) = serde_json::from_str::<Value>(trimmed) else { return Ok(None) };
        if !message.contains_key("id") || message.contains_key("method") {
            return Ok(None);
        }
        if let Some(Value::Object(error)) = message.get("error") {
            return Err(error.get("message").and_then(Value::as_str).unwrap_or("MCP request failed").to_string());
        }
        let Some(result) = message.get("result") else { return Ok(None) };
        decode(result).map(Some)
    };
    let trimmed = body.trim();
    if !trimmed.is_empty()
        && let Some(direct) = parse(trimmed)?
    {
        return Ok(Some(direct));
    }
    // Some providers close the body without the final event delimiter.
    for data in sse_events(&format!("{body}\n\n")) {
        if let Some(found) = parse(&data)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// The data of each complete Server-Sent Event in `body` (Effect's `Sse.makeParser`, 2.6.4): lines end at CR, LF or
/// CRLF; an event's `data` fields join with newlines (one space after the colon is dropped); a blank line ends the
/// event, and an event without data is skipped.
pub fn sse_events(body: &str) -> Vec<String> {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut events = Vec::new();
    let mut data = String::new();
    let mut rest = body;
    while let Some(end) = rest.find(['\r', '\n']) {
        let line = &rest[..end];
        let skip = if rest[end..].starts_with("\r\n") { 2 } else { 1 };
        rest = &rest[end + skip..];
        if line.is_empty() {
            if !data.is_empty() {
                data.pop();
                events.push(std::mem::take(&mut data));
            }
            continue;
        }
        let (field, value) = match line.find(':') {
            Some(colon) => {
                let value = &line[colon + 1..];
                (&line[..colon], value.strip_prefix(' ').unwrap_or(value))
            }
            None => (line, ""),
        };
        if field == "data" {
            data.push_str(value);
            data.push('\n');
        }
    }
    events
}

/// `WebSearchMcp.call`.
pub(crate) async fn mcp_call<T>(
    client: &reqwest::Client,
    url: &str,
    tool: &str,
    arguments: Value,
    headers: &[(&str, String)],
    decode: impl Fn(&Value) -> Result<T, String>,
) -> Result<Option<T>, ProviderError> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let mut request = client
        .post(url)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    for (k, v) in oc_util::trace::headers() {
        request = request.header(k, v);
    }
    let request = request.body(serde_json::to_vec(&body).unwrap_or_default());
    let run = async {
        let response = request.send().await.map_err(|e| transport_error("POST", url, &e))?;
        check_status(&response, "POST", url)?;
        let bytes = collect_bounded(
            response,
            MAX_RESPONSE_BYTES,
            || ProviderError::new(format!("{tool} response exceeded {MAX_RESPONSE_BYTES} bytes")),
            "POST",
            url,
        )
        .await?;
        let text = String::from_utf8_lossy(&bytes);
        // MCP servers report tool failures, such as an exhausted keyless quota, as a 200 response with `isError`.
        if let Some(texts) = parse_response(&text, tool_status).map_err(ProviderError::new)?.flatten() {
            let message = texts.join("\n");
            return Err(ProviderError::tool(if message.is_empty() { format!("{tool} returned an error") } else { message }));
        }
        parse_response(&text, decode).map_err(ProviderError::new)
    };
    match tokio::time::timeout(TIMEOUT, run).await {
        Ok(result) => result,
        Err(_) => Err(ProviderError::new(format!("{tool} request timed out"))),
    }
}

/// `ToolStatus` (`{isError?: boolean, content?: Array<{text?: string}>}`): the non-empty texts of a failed call, `None`
/// for one that didn't fail.
fn tool_status(result: &Value) -> Result<Option<Vec<String>>, String> {
    let object = result.as_object().ok_or("Expected object")?;
    let failed = match object.get("isError") {
        None => false,
        Some(Value::Bool(failed)) => *failed,
        Some(_) => return Err("[\"isError\"]\n  Expected boolean".into()),
    };
    let mut texts = vec![];
    match object.get("content") {
        None => {}
        Some(Value::Array(items)) => {
            for item in items {
                match item.as_object().ok_or("[\"content\"]\n  Expected object")?.get("text") {
                    None => {}
                    Some(Value::String(text)) => {
                        if !text.is_empty() {
                            texts.push(text.clone());
                        }
                    }
                    Some(_) => return Err("[\"text\"]\n  Expected string".into()),
                }
            }
        }
        Some(_) => return Err("[\"content\"]\n  Expected array".into()),
    }
    Ok(failed.then_some(texts))
}

/// Validate `{content: Array<{type:"text", text: string}>}` and return the first non-empty text.
pub(crate) fn first_text_content(result: &Value) -> Result<Option<String>, String> {
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| "[\"content\"]\n  Expected array".to_string())?;
    for item in content {
        let object = item.as_object().ok_or("Expected object")?;
        if object.get("type").and_then(Value::as_str) != Some("text") {
            return Err("[\"type\"]\n  Expected \"text\"".into());
        }
        if !object.get("text").is_some_and(Value::is_string) {
            return Err("[\"text\"]\n  Expected string".into());
        }
    }
    Ok(content
        .iter()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .find(|text| !text.is_empty())
        .map(str::to_string))
}

/// `NullOr(String).pipe(optional)` field: absent/null → None, string → Some, else error.
pub(crate) fn optional_string(object: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("[\"{key}\"]\n  Expected string | null")),
    }
}

pub(crate) fn required_string(object: &serde_json::Map<String, Value>, key: &str) -> Result<String, String> {
    match object.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("[\"{key}\"]\n  Expected string")),
        None => Err(format!("[\"{key}\"]\n  Missing key")),
    }
}
