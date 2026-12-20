//! `protocols/minimax-video.ts`: MiniMax video on its `/v2` API. 2.4.5 (#67698) dropped the legacy Hailuo `/v1` API;
//! every model, Hailuo and the `*-01` series included, goes to `/v2`.

use super::{decode_doc, encode_component, job_status, null_or, opt_num, opt_str, unfinished, PollContext, State};
use super::{VideoModel, VideoOutput, VideoProtocol, VideoRequest, VideoResponse, VideoStatus, VideoUsage};
use crate::error::AIError;
use crate::json::{merge_records, num, Object};
use crate::media::{MediaAsset, MediaInfo, MediaKind};
use crate::route::media::{media_reference, Deployment, Failure, Identity, MediaBody, MediaPath, MediaReference, MediaResponse};
use async_trait::async_trait;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::Arc;

/// The API host without a version; video is served under `/v2`.
pub const DEFAULT_BASE_URL: &str = "https://api.minimax.io";
pub const PATH: &str = "/v2/video_generation";
pub const STATUS_PATH: &str = "/v2/query/video_generation";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("minimax-video", "MiniMax Video", "minimax"));

const STATUS: &[(&str, State)] = &[
    ("queued", State::Running),
    ("running", State::Running),
    ("succeeded", State::Completed),
    ("failed", State::Failed),
    ("cancelled", State::Cancelled),
    ("expired", State::Expired),
];


// Error codes from https://platform.minimax.io/docs/api-reference/errorcode; unknown codes are provider-side.
const FAILURE: &[(&str, Failure)] = &[
    ("1002", Failure::RateLimit),
    ("1004", Failure::Authentication),
    ("1039", Failure::RateLimit),
    ("2013", Failure::InvalidRequest),
    ("2049", Failure::Authentication),
];
const INSUFFICIENT_BALANCE: f64 = 1008.0;
// 1026 flags the input and 1027 the generated video.
const CONTENT_POLICY: &[&str] = &["1026", "1027"];

/// A provider error code: a string or a number, as JavaScript's `String(code)` prints it.
fn code_string(code: &Value) -> Option<String> {
    match code {
        Value::String(s) => Some(s.clone()),
        Value::Number(_) => Some(crate::json::js_string(code)),
        _ => None,
    }
}

fn failed(identity: &Identity, response: &MediaResponse, name: &str, code: Option<String>, detail: Option<String>) -> AIError {
    let message = format!(
        "{name} generation failed{}{}",
        code.as_ref().map(|c| format!(" ({c})")).unwrap_or_default(),
        detail.as_ref().map(|d| format!(": {d}")).unwrap_or_default()
    );
    if let Some(c) = &code {
        if CONTENT_POLICY.contains(&c.as_str()) {
            return identity.content_policy(response, message);
        }
        if c.trim().parse::<f64>().ok() == Some(INSUFFICIENT_BALANCE) {
            return identity.quota_exceeded(response, message);
        }
    }
    identity.failed(response, message, super::failure(FAILURE, code.as_deref()))
}

/// H3 takes URLs, data URIs and `mm_file://{file_id}` references to MiniMax files.
fn media_url(asset: &MediaAsset) -> Result<String, AIError> {
    Ok(match media_reference(asset, Some(&IDENTITY.provider), &IDENTITY.name)? {
        MediaReference::Ref(id) => format!("mm_file://{id}"),
        other => other.value().to_string(),
    })
}

fn item(asset: &MediaAsset, role: &str) -> Result<Value, AIError> {
    let url = media_url(asset)?;
    let kind = match asset.kind() {
        MediaKind::Video => "video_url",
        MediaKind::Audio => "audio_url",
        _ => "image_url",
    };
    let mut out = Object::new();
    out.insert("type".into(), json!(kind));
    out.insert(kind.into(), json!({ "url": url }));
    out.insert("role".into(), json!(role));
    Ok(Value::Object(out))
}

fn reference(asset: &MediaAsset) -> Result<Value, AIError> {
    item(
        asset,
        match asset.kind() {
            MediaKind::Video => "reference_video",
            MediaKind::Audio => "reference_audio",
            _ => "reference_image",
        },
    )
}

/// MiniMax spells resolutions in uppercase (`480P`, `768P`, `2K`).
fn resolution(request: &VideoRequest) -> Option<String> {
    request.resolution.as_ref().map(|r| r.to_uppercase())
}

fn task_ok(v: &Value) -> bool {
    null_or(v, "id", Value::is_string)
        && null_or(v, "model", Value::is_string)
        && null_or(v, "status", Value::is_string)
        && null_or(v, "error", Value::is_object)
        && null_or(v, "content", Value::is_object)
        && null_or(v, "resolution", Value::is_string)
        && null_or(v, "duration", Value::is_number)
        && null_or(v, "ratio", Value::is_string)
        && null_or(v, "usage", Value::is_object)
}

/// The H3 task, which `response_format: "flat"` moves from `task` to the top level.
fn decode_task(response: &MediaResponse) -> Result<Value, AIError> {
    let value = decode_doc(&IDENTITY, response, |v| task_ok(v) && null_or(v, "task", |t| t.is_object() && task_ok(t)))?;
    Ok(match value.get("task") {
        Some(task) if task.is_object() => task.clone(),
        _ => value,
    })
}

/// `jobStatus`: a task without a status is invalid; a failed one carries the provider's failure.
fn status(response: &MediaResponse, task: &Value) -> Result<VideoStatus, AIError> {
    let Some(raw) = task.get("status").and_then(Value::as_str) else {
        return Err(IDENTITY.invalid(response, format!("{} returned a task without a status", IDENTITY.name)));
    };
    job_status(&IDENTITY, response, STATUS, raw, || {
        let error = task.get("error").cloned().unwrap_or(Value::Null);
        failed(&IDENTITY, response, &IDENTITY.name, error.get("code").and_then(code_string), opt_str(&error, "message"))
    })
}

pub struct MiniMaxVideo;

#[async_trait]
impl VideoProtocol for MiniMaxVideo {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }

    fn body(&self, request: &VideoRequest) -> Result<MediaBody, AIError> {
        // H3 always generates a soundtrack and has no field for `sound`, so it isn't sent.
        let mut content = vec![json!({ "type": "text", "text": request.prompt })];
        if let Some(start) = &request.start {
            content.push(item(start, "first_frame")?);
        }
        if let Some(end) = &request.end {
            content.push(item(end, "last_frame")?);
        }
        for r in &request.references {
            content.push(reference(r)?);
        }
        // H3 rejects a t2va (text-only) request without a concrete `ratio`, so `auto` and unset default to `16:9`.
        let ratio = match request.aspect.as_deref() {
            None | Some("auto") if content.len() == 1 => Some("16:9".to_string()),
            Some("auto") => Some("adaptive".to_string()),
            other => other.map(String::from),
        };
        let mut base = Object::new();
        base.insert("model".into(), json!(request.model.id));
        base.insert("content".into(), Value::Array(content));
        if let Some(r) = resolution(request) {
            base.insert("resolution".into(), json!(r));
        }
        if let Some(d) = request.duration {
            base.insert("duration".into(), num(d));
        }
        if let Some(r) = ratio {
            base.insert("ratio".into(), json!(r));
        }
        Ok(MediaBody::json(
            merge_records(&[Some(&base), request.provider_options.as_ref(), request.http.as_ref().and_then(|h| h.body.as_ref())]).unwrap_or_default(),
        ))
    }

    fn decode_start(&self, response: &MediaResponse) -> Result<String, AIError> {
        let value = decode_doc(&IDENTITY, response, |v| v.get("task_id").is_some_and(Value::is_string))?;
        Ok(value["task_id"].as_str().unwrap_or_default().to_string())
    }

    fn status_path(&self, token: &str) -> String {
        format!("{STATUS_PATH}/{}", encode_component(token))
    }

    fn decode_status(&self, response: &MediaResponse, _token: &str) -> Result<VideoStatus, AIError> {
        let task = decode_task(response)?;
        status(response, &task)
    }

    async fn decode_result(&self, response: &MediaResponse, context: &PollContext<'_>) -> Result<VideoResponse, AIError> {
        let task = decode_task(response)?;
        let token = context.token;
        let status = status(response, &task)?;
        if status != VideoStatus::Completed {
            return Err(unfinished(&IDENTITY, response, status, token, None));
        }
        let content = task.get("content").cloned().unwrap_or(Value::Null);
        let Some(url) = opt_str(&content, "url") else {
            return Err(IDENTITY.invalid(response, format!("{} completed without a video URL", IDENTITY.name)));
        };
        let duration = opt_num(&task, "duration");
        let usage = task.get("usage").filter(|u| u.is_object()).cloned();
        let total = usage.as_ref().and_then(|u| u.get("total_seconds")).and_then(Value::as_f64);
        let mut metadata = Object::new();
        metadata.insert("taskId".into(), json!(token));
        for (key, field) in [("model", "model"), ("resolution", "resolution"), ("ratio", "ratio")] {
            if let Some(v) = opt_str(&task, field) {
                metadata.insert(key.into(), json!(v));
            }
        }
        if let Some(u) = usage {
            metadata.insert("usage".into(), u);
        }
        let mut provider_metadata = Object::new();
        provider_metadata.insert("minimax".into(), Value::Object(metadata));
        Ok(VideoResponse {
            // The URL is time-limited without a documented window; reading the result again returns a fresh one.
            videos: vec![VideoOutput::url(&url, "video/mp4", duration.map(|d| MediaInfo { duration_seconds: Some(d), ..Default::default() }))],
            usage: total.map(VideoUsage::Seconds),
            provider_metadata: Some(provider_metadata),
        })
    }

    // Cancels a queued task; MiniMax rejects it once the task is running.
    fn cancel(&self, token: &str) -> Option<(&'static str, String)> {
        Some(("DELETE", format!("{PATH}/{}", encode_component(token))))
    }
}

/// H3 and later models on the v2 API.
pub fn h3_model(id: &str, deployment: &Deployment, provider_options: Option<Object>) -> VideoModel {
    VideoModel::from_route(Arc::new(MiniMaxVideo), DEFAULT_BASE_URL, MediaPath::Static(PATH.into()), id, deployment, provider_options)
}

/// Every model uses the v2 API.
pub fn model(id: &str, deployment: &Deployment, provider_options: Option<Object>) -> VideoModel {
    h3_model(id, deployment, provider_options)
}

/// Video paths carry their own `/v2`, so video drops the version a shared `baseURL` carries for the other APIs.
pub fn video_base_url(base: &str) -> String {
    static VERSION: Lazy<Regex> = Lazy::new(|| Regex::new(r"(/v1)?/*$").unwrap());
    VERSION.replace(base, "").into_owned()
}
