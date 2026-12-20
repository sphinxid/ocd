//! `protocols/utils/interactions-job.ts` (2.6.4, #70225): the background Google Interaction that the Interactions
//! image and video protocols share: its document, the status table, failures, the model's outputs, the assets they
//! carry and the usage.

use crate::error::AIError;
use crate::image::input::decoded_asset;
use crate::image::TokenUsage;
use crate::json::Object;
use crate::media::MediaAsset;
use crate::protocols::gemini::content_filtered;
use crate::route::media::{total_tokens, Failure, Identity, MediaResponse};
use crate::video::{decode_doc, failure, job_status, null_or, opt_num, PollContext, State, VideoStatus};
use indexmap::IndexMap;
use serde_json::Value;

/// `incomplete`, `idle`, `requires_action` and `budget_exceeded` are terminal; the result read decides whether media
/// came back. `queued` waits for off-peak capacity (flex tier). `requires_continuation` stays running.
pub const STATUS: &[(&str, State)] = &[
    ("queued", State::Running),
    ("in_progress", State::Running),
    ("requires_continuation", State::Running),
    ("requires_action", State::Completed),
    ("completed", State::Completed),
    ("incomplete", State::Completed),
    ("idle", State::Completed),
    ("budget_exceeded", State::Completed),
    ("failed", State::Failed),
    ("cancelled", State::Cancelled),
];

/// Interaction error codes are documented as a URI or status name; the last segment carries the canonical Google status.
pub const FAILURE: &[(&str, Failure)] = &[
    ("INVALID_ARGUMENT", Failure::InvalidRequest),
    ("FAILED_PRECONDITION", Failure::InvalidRequest),
    ("OUT_OF_RANGE", Failure::InvalidRequest),
    ("PERMISSION_DENIED", Failure::Authentication),
    ("UNAUTHENTICATED", Failure::Authentication),
    ("RESOURCE_EXHAUSTED", Failure::RateLimit),
];

fn error_code(code: Option<&str>) -> Option<String> {
    let last = code?.split('/').next_back()?.trim().to_uppercase().replace('-', "_");
    if last.is_empty() { None } else { Some(last) }
}

pub fn blocked(codes: &[String]) -> bool {
    codes.iter().any(|c| c == "CONTENT_BLOCKED" || content_filtered(c))
}

/// The error codes and messages the interaction reports.
pub fn reported(decoded: &Value) -> (Vec<String>, Vec<String>) {
    let errors: Vec<Value> = decoded.get("errors").and_then(Value::as_array).cloned().unwrap_or_default();
    let codes = errors.iter().filter_map(|e| error_code(e.get("code").and_then(Value::as_str))).collect();
    let messages =
        errors.iter().filter_map(|e| e.get("message").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty()).map(String::from)).collect();
    (codes, messages)
}

/// The `Interaction` document, its schema checked.
pub fn decode(identity: &Identity, response: &MediaResponse) -> Result<Value, AIError> {
    let content_ok = |c: &Value| {
        c.get("type").is_some_and(Value::is_string)
            && null_or(c, "data", Value::is_string)
            && null_or(c, "uri", Value::is_string)
            && null_or(c, "mime_type", Value::is_string)
            && null_or(c, "text", Value::is_string)
    };
    decode_doc(identity, response, |v| {
        v.get("id").is_some_and(Value::is_string)
            && v.get("status").is_some_and(Value::is_string)
            && null_or(v, "model", Value::is_string)
            && null_or(v, "usage", Value::is_object)
            && null_or(v, "steps", |steps| {
                steps.as_array().is_some_and(|a| {
                    a.iter().all(|s| {
                        s.get("type").is_some_and(Value::is_string) && null_or(s, "content", |c| c.as_array().is_some_and(|items| items.iter().all(content_ok)))
                    })
                })
            })
            && null_or(v, "errors", |e| {
                e.as_array().is_some_and(|a| a.iter().all(|x| null_or(x, "code", Value::is_string) && null_or(x, "message", Value::is_string)))
            })
    })
}

/// `jobStatus`: a failed interaction carries its errors, blocked ones as a content-policy rejection.
pub fn status(identity: &Identity, response: &MediaResponse, decoded: &Value) -> Result<VideoStatus, AIError> {
    job_status(identity, response, STATUS, decoded["status"].as_str().unwrap_or_default(), || {
        let (codes, messages) = reported(decoded);
        let message = format!(
            "{} generation failed{}{}",
            identity.name,
            if codes.is_empty() { String::new() } else { format!(" ({})", codes.join(", ")) },
            if messages.is_empty() { String::new() } else { format!(": {}", messages.join("\n")) }
        );
        if blocked(&codes) {
            return identity.content_policy(response, message);
        }
        identity.failed(response, message, failure(FAILURE, codes.first().map(String::as_str)))
    })
}

/// `decodeStart`: the interaction's ID and status. Google has already started (and charges for) a job it gave an ID,
/// so a status this table doesn't know yet reads as running: the ID is kept, and the next status read decides.
pub fn decode_start(identity: &Identity, response: &MediaResponse) -> Result<(String, VideoStatus), AIError> {
    let decoded = decode(identity, response)?;
    let id = decoded["id"].as_str().unwrap_or_default().to_string();
    let raw = decoded["status"].as_str().unwrap_or_default();
    if !STATUS.iter().any(|(k, _)| *k == raw) {
        return Ok((id, VideoStatus::running()));
    }
    Ok((id, status(identity, response, &decoded)?))
}

/// `modelOutputs`: only `model_output` steps hold final outputs (in z-order for layer decomposition); `thought` steps
/// are left out.
pub fn model_outputs(decoded: &Value) -> Vec<Value> {
    decoded
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| s.get("type").and_then(Value::as_str) == Some("model_output"))
        .flat_map(|s| s.get("content").and_then(Value::as_array).cloned().unwrap_or_default())
        .collect()
}

/// One decoded output: the asset, and for a URL the headers its download needs.
pub struct Decoded {
    pub asset: MediaAsset,
    pub headers: Option<IndexMap<String, String>>,
}

/// `decodeAssets`: the `kind` outputs as assets. Inline data decodes; an http(s) URI (the Files API's
/// `files/{id}:download?alt=media`, which downloads only with the route's own credentials) becomes a URL with those
/// credentials; any other URI stays a reference to `ref_provider`.
pub async fn decode_assets(
    identity: &Identity,
    response: &MediaResponse,
    contents: &[Value],
    kind: &str,
    context: &PollContext<'_>,
    ref_provider: &str,
) -> Result<Vec<Decoded>, AIError> {
    let mut out = vec![];
    for (index, content) in contents.iter().filter(|c| c.get("type").and_then(Value::as_str) == Some(kind)).enumerate() {
        let media_type = content.get("mime_type").and_then(Value::as_str);
        let label = format!("{} {kind} {index}", identity.name);
        if let Some(data) = content.get("data").and_then(Value::as_str).filter(|d| !d.is_empty()) {
            let invalid = |message: String| identity.invalid(response, message);
            out.push(Decoded { asset: decoded_asset(&invalid, &label, data, media_type)?, headers: None });
            continue;
        }
        if let Some(uri) = content.get("uri").and_then(Value::as_str).filter(|u| !u.is_empty()) {
            let http = uri.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
                || uri.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"));
            if http {
                let headers = context.credentials(uri).await?;
                out.push(Decoded { asset: MediaAsset::url(uri, media_type.map(String::from)), headers });
            } else {
                out.push(Decoded { asset: MediaAsset::reference(ref_provider.to_string(), uri, media_type.map(String::from)), headers: None });
            }
            continue;
        }
        let what = if kind == "image" { "an image" } else { "a video" };
        return Err(identity.invalid(response, format!("{} returned {what} without data or a URI", identity.name)));
    }
    Ok(out)
}

/// `toUsage`: `total_output_tokens` leaves out thinking, so the output adds it back to match `Usage`'s inclusive
/// contract. The raw record stays under `key`.
pub fn to_usage(usage: &Value, key: &str) -> Option<TokenUsage> {
    let input = opt_num(usage, "total_input_tokens");
    let thoughts = opt_num(usage, "total_thought_tokens");
    let output = match (opt_num(usage, "total_output_tokens"), thoughts) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
    };
    let mut details = Object::new();
    if let Some(t) = thoughts {
        details.insert("reasoningTokens".into(), crate::json::num(t));
    }
    if let Some(c) = opt_num(usage, "total_cached_tokens") {
        details.insert("cacheReadInputTokens".into(), crate::json::num(c));
    }
    details.insert(key.into(), usage.clone());
    crate::image::token_usage(input, output, total_tokens(input, output, opt_num(usage, "total_tokens")), Some(details))
}
