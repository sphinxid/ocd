//! `protocols/meta-video.ts` (2.6.4, #71956): Meta Muse Video's queued `/videos`, also served by OpenCode's
//! inference.

use super::{decode_doc, encode_component, failure, job_status, null_or, opt_str, unfinished, PollContext, State};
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

pub const DEFAULT_BASE_URL: &str = "https://api.meta.ai/v1";
pub const PATH: &str = "/videos";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("meta-video", "Meta Video", "meta"));

const STATUS: &[(&str, State)] =
    &[("queued", State::Running), ("in_progress", State::Running), ("completed", State::Completed), ("failed", State::Failed)];

const FAILURE: &[(&str, Failure)] =
    &[("content_policy_violation", Failure::ContentPolicy), ("invalid_request", Failure::InvalidRequest)];

/// Meta keeps a finished video for 30 days after the job ends.
const RETENTION_MS: f64 = 30.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// A Meta reference is a Files API `file_id`, except a finished Muse Video job (`video_...`), which is a `video_id`.
fn input(asset: &MediaAsset) -> Result<Value, AIError> {
    let reference = media_reference(asset, Some(&IDENTITY.provider), &IDENTITY.name)?;
    let kind = match asset.kind() {
        MediaKind::Video => "video",
        MediaKind::Audio => "audio",
        _ => "image",
    };
    Ok(match reference {
        MediaReference::Ref(id) if kind == "video" && id.starts_with("video_") => json!({ "video_id": id }),
        MediaReference::Ref(id) => json!({ "file_id": id }),
        other => json!({ format!("{kind}_url"): other.value() }),
    })
}

/// The job document. OpenCode's inference serves the same job without `model`, `size` or `seconds`, and with its own
/// billing in `usage`.
fn decode_job(response: &MediaResponse) -> Result<Value, AIError> {
    decode_doc(&IDENTITY, response, |v| {
        v.get("status").is_some_and(Value::is_string)
            && null_or(v, "id", Value::is_string)
            && null_or(v, "model", Value::is_string)
            && null_or(v, "size", Value::is_string)
            && null_or(v, "seconds", |s| s.is_string() || s.is_number())
            && null_or(v, "completed_at", Value::is_number)
            && null_or(v, "error", |e| e.is_object() && null_or(e, "code", Value::is_string) && null_or(e, "message", Value::is_string))
    })
}

fn status(response: &MediaResponse, job: &Value) -> Result<VideoStatus, AIError> {
    job_status(&IDENTITY, response, STATUS, job["status"].as_str().unwrap_or_default(), || {
        let code = job.get("error").and_then(|e| opt_str(e, "code"));
        let message = job.get("error").and_then(|e| opt_str(e, "message"));
        IDENTITY.failed(
            response,
            format!(
                "{} generation failed{}{}",
                IDENTITY.name,
                code.as_ref().map(|c| format!(" ({c})")).unwrap_or_default(),
                message.as_ref().map(|m| format!(": {m}")).unwrap_or_default()
            ),
            failure(FAILURE, code.as_deref()),
        )
    })
}

/// `seconds`, a string or a number, when it is a finite number.
fn seconds(job: &Value) -> Option<f64> {
    match job.get("seconds")? {
        Value::Number(n) => n.as_f64(),
        // `Number(s)`: blank is 0, anything else must parse whole.
        Value::String(s) if s.trim().is_empty() => Some(0.0),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|s| s.is_finite())
}

/// Meta meters seconds of video in and out and the input images, reporting zero for inputs a request didn't use;
/// OpenCode's inference reports the USD it charged as `cost` instead.
fn usage(usage: &Value) -> Option<VideoUsage> {
    let positive = |key: &str| usage.get(key).and_then(Value::as_f64).filter(|v| *v > 0.0);
    let input_seconds = positive("input_video_seconds");
    let output_seconds = positive("output_video_seconds");
    let input_images = positive("input_images");
    let cost = crate::protocols::shared::reported_billing(usage, &[]);
    if input_seconds.is_none() && output_seconds.is_none() && input_images.is_none() && cost.is_none() {
        return None;
    }
    Some(VideoUsage::Metered { input_seconds, output_seconds, input_images, cost })
}

pub struct MetaVideo;

#[async_trait]
impl VideoProtocol for MetaVideo {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }

    fn body(&self, request: &VideoRequest) -> Result<MediaBody, AIError> {
        if request.end.is_some() {
            return Err(IDENTITY.unsupported("video.end", format!("{} has no last-frame input; describe the ending instead", IDENTITY.name)));
        }
        if request.sound == Some(false) {
            return Err(IDENTITY.unsupported("video.sound", format!("{} always generates a soundtrack", IDENTITY.name)));
        }
        let is = |asset: &&MediaAsset, kind: MediaKind| asset.kind() == kind;
        // Meta has no first-frame field: the start image leads the reference images, as `@Image1`.
        let images = request
            .start
            .iter()
            .chain(request.references.iter().filter(|a| !is(a, MediaKind::Video) && !is(a, MediaKind::Audio)))
            .map(input)
            .collect::<Result<Vec<_>, _>>()?;
        let videos = request.references.iter().filter(|a| is(a, MediaKind::Video)).map(input).collect::<Result<Vec<_>, _>>()?;
        let audios = request.references.iter().filter(|a| is(a, MediaKind::Audio)).map(input).collect::<Result<Vec<_>, _>>()?;
        let mut base = Object::new();
        base.insert("model".into(), json!(request.model.id));
        base.insert("prompt".into(), json!(request.prompt));
        for (key, list) in [("reference_images", images), ("reference_videos", videos), ("reference_audios", audios)] {
            if !list.is_empty() {
                base.insert(key.into(), Value::Array(list));
            }
        }
        if let Some(d) = request.duration {
            base.insert("duration".into(), num(d));
        }
        if let Some(a) = &request.aspect {
            base.insert("ratio".into(), json!(a));
        }
        if let Some(r) = &request.resolution {
            base.insert("resolution".into(), json!(r));
        }
        Ok(MediaBody::json(
            merge_records(&[Some(&base), request.provider_options.as_ref(), request.http.as_ref().and_then(|h| h.body.as_ref())]).unwrap_or_default(),
        ))
    }

    fn decode_start(&self, response: &MediaResponse) -> Result<String, AIError> {
        let value = decode_doc(&IDENTITY, response, |v| v.get("id").is_some_and(Value::is_string) && null_or(v, "status", Value::is_string))?;
        // A status the table doesn't know keeps the ID; the next status read decides.
        let raw = value["status"].as_str().unwrap_or("queued");
        if STATUS.iter().any(|(k, _)| *k == raw) {
            job_status(&IDENTITY, response, STATUS, raw, || IDENTITY.failed(response, format!("{} generation failed", IDENTITY.name), Failure::ProviderInternal))?;
        }
        Ok(value["id"].as_str().unwrap_or_default().to_string())
    }

    fn status_path(&self, token: &str) -> String {
        format!("{PATH}/{}", encode_component(token))
    }

    fn decode_status(&self, response: &MediaResponse, _token: &str) -> Result<VideoStatus, AIError> {
        let job = decode_job(response)?;
        status(response, &job)
    }

    async fn decode_result(&self, response: &MediaResponse, context: &PollContext<'_>) -> Result<VideoResponse, AIError> {
        let job = decode_job(response)?;
        let token = context.token;
        let status = status(response, &job)?;
        if status != VideoStatus::Completed {
            let detail = job.get("error").and_then(|e| opt_str(e, "message"));
            return Err(unfinished(&IDENTITY, response, status, token, detail.as_deref()));
        }
        // The content endpoint answers the MP4 itself and only with the API key.
        let url = context.url(&format!("{PATH}/{}/content", encode_component(token)))?;
        static SIZE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+)x(\d+)$").unwrap());
        let size = opt_str(&job, "size");
        let dimensions = size.as_deref().and_then(|s| SIZE.captures(s)).and_then(|c| Some((c[1].parse::<f64>().ok()?, c[2].parse::<f64>().ok()?)));
        let seconds = seconds(&job);
        let info = (dimensions.is_some() || seconds.is_some()).then(|| MediaInfo {
            width: dimensions.map(|d| d.0),
            height: dimensions.map(|d| d.1),
            duration_seconds: seconds,
            ..Default::default()
        });
        let mut output = VideoOutput::url(&url, "video/mp4", info);
        output.expires_at = job.get("completed_at").and_then(Value::as_f64).map(|at| at * 1000.0 + RETENTION_MS);
        output.headers = context.credentials(&url).await?;
        let raw_usage = job.get("usage").filter(|u| u.is_object());
        let mut metadata = Object::new();
        metadata.insert("id".into(), json!(token));
        if let Some(m) = opt_str(&job, "model") {
            metadata.insert("model".into(), json!(m));
        }
        if let Some(s) = size {
            metadata.insert("size".into(), json!(s));
        }
        if let Some(s) = seconds {
            metadata.insert("seconds".into(), num(s));
        }
        if let Some(u) = raw_usage {
            metadata.insert("usage".into(), u.clone());
        }
        let mut provider_metadata = Object::new();
        provider_metadata.insert("meta".into(), Value::Object(metadata));
        Ok(VideoResponse { videos: vec![output], usage: raw_usage.and_then(usage), provider_metadata: Some(provider_metadata) })
    }
}

/// `MetaVideo.api` bound to a deployment. Meta has no cancel or delete endpoint for video jobs.
pub fn model(id: &str, deployment: &Deployment, provider_options: Option<Object>) -> VideoModel {
    VideoModel::from_route(Arc::new(MetaVideo), DEFAULT_BASE_URL, MediaPath::Static(PATH.into()), id, deployment, provider_options)
}
