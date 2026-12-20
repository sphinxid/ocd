//! `protocols/google-interactions-video.ts`: Omni video as a background Google Interaction.

use super::{encode_component, unfinished, PollContext};
use super::{VideoModel, VideoOutput, VideoProtocol, VideoRequest, VideoResponse, VideoStatus, VideoUsage};
use crate::error::AIError;
use crate::interactions_job as job;
use crate::json::{merge_records, Object};
use crate::media::MediaAsset;
use crate::protocols::google_interactions::media_content;
use crate::route::media::{Deployment, Identity, MediaBody, MediaPath, MediaResponse};
use async_trait::async_trait;
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use std::sync::Arc;

pub const DEFAULT_BASE_URL: &str = crate::protocols::google_interactions::DEFAULT_BASE_URL;
pub const PATH: &str = "/interactions";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("google-interactions-video", "Google Interactions Video", "google"));

/// Omni has no role field for media: it reads one image as the start frame and two as start and end. The task hint
/// pins that reading when only frames, or only references, are sent; with both, the prompt decides.
fn task(request: &VideoRequest) -> Option<&'static str> {
    let frames = request.start.is_some() || request.end.is_some();
    let references = !request.references.is_empty();
    match (frames, references) {
        (true, false) => Some("image_to_video"),
        (false, true) => Some("reference_to_video"),
        _ => None,
    }
}

pub struct GoogleInteractionsVideo;

#[async_trait]
impl VideoProtocol for GoogleInteractionsVideo {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }

    fn body(&self, request: &VideoRequest) -> Result<MediaBody, AIError> {
        if request.end.is_some() && request.start.is_none() {
            return Err(IDENTITY.unsupported("video.end", format!("{} reads a lone image as the start frame; send start too", IDENTITY.name)));
        }
        let assets: Vec<&MediaAsset> = request.start.iter().chain(request.end.iter()).chain(request.references.iter()).collect();
        let mut input = assets.into_iter().map(media_content).collect::<Result<Vec<_>, _>>()?;
        input.push(json!({ "type": "text", "text": request.prompt }));
        let mut format = Object::new();
        // `auto` follows the input image, which Omni expresses by leaving the ratio out.
        if let Some(a) = request.aspect.as_deref().filter(|a| *a != "auto") {
            format.insert("aspect_ratio".into(), json!(a));
        }
        if let Some(r) = &request.resolution {
            format.insert("resolution".into(), json!(r.to_lowercase()));
        }
        if let Some(d) = request.duration {
            format.insert("duration".into(), json!(format!("{}s", crate::json::js_string(&crate::json::num(d)))));
        }
        let mut base = Object::new();
        base.insert("model".into(), json!(request.model.id));
        base.insert("input".into(), Value::Array(input));
        base.insert("background".into(), json!(true));
        if !format.is_empty() {
            let mut response_format = Object::new();
            response_format.insert("type".into(), json!("video"));
            response_format.extend(format);
            base.insert("response_format".into(), Value::Object(response_format));
        }
        if let Some(t) = task(request) {
            base.insert("generation_config".into(), json!({ "video_config": { "task": t } }));
        }
        Ok(MediaBody::json(
            merge_records(&[Some(&base), request.provider_options.as_ref(), request.http.as_ref().and_then(|h| h.body.as_ref())]).unwrap_or_default(),
        ))
    }

    fn decode_start(&self, response: &MediaResponse) -> Result<String, AIError> {
        // Google has already started (and charges for) a job it gave an ID, so a status this table doesn't know yet
        // reads as running: the ID is kept, and the next status read decides.
        job::decode_start(&IDENTITY, response).map(|(id, _)| id)
    }

    fn status_path(&self, token: &str) -> String {
        format!("{PATH}/{}", encode_component(token))
    }

    fn decode_status(&self, response: &MediaResponse, _token: &str) -> Result<VideoStatus, AIError> {
        let decoded = job::decode(&IDENTITY, response)?;
        job::status(&IDENTITY, response, &decoded)
    }

    async fn decode_result(&self, response: &MediaResponse, context: &PollContext<'_>) -> Result<VideoResponse, AIError> {
        let decoded = job::decode(&IDENTITY, response)?;
        let raw = decoded["status"].as_str().unwrap_or_default();
        let status = job::status(&IDENTITY, response, &decoded)?;
        if status != VideoStatus::Completed {
            return Err(unfinished(&IDENTITY, response, status, context.token, None));
        }
        let (codes, messages) = job::reported(&decoded);
        let contents = job::model_outputs(&decoded);
        // A Files API URI downloads only with the API key, so it comes back as a URL carrying the route's
        // credentials (2.6.4, #69887); other URIs stay Google references that can be passed back as input.
        let videos: Vec<VideoOutput> = job::decode_assets(&IDENTITY, response, &contents, "video", context, &IDENTITY.provider)
            .await?
            .into_iter()
            .map(|d| VideoOutput { headers: d.headers, ..VideoOutput::new(d.asset) })
            .collect();
        if videos.is_empty() {
            if job::blocked(&codes) {
                return Err(IDENTITY.content_policy(
                    response,
                    format!("{} withheld the video{}", IDENTITY.name, if messages.is_empty() { String::new() } else { format!(": {}", messages.join("\n")) }),
                ));
            }
            return Err(IDENTITY.invalid(response, format!("{} {raw} without a video", IDENTITY.name)));
        }
        let usage = decoded.get("usage").filter(|u| u.is_object()).and_then(|u| job::to_usage(u, "google")).map(VideoUsage::Tokens);
        let mut metadata = Object::new();
        metadata.insert("interactionId".into(), decoded["id"].clone());
        if let Some(m) = decoded.get("model").and_then(Value::as_str) {
            metadata.insert("model".into(), json!(m));
        }
        metadata.insert("status".into(), json!(raw));
        let mut provider_metadata = Object::new();
        provider_metadata.insert("google".into(), Value::Object(metadata));
        Ok(VideoResponse { videos, usage, provider_metadata: Some(provider_metadata) })
    }

    fn cancel(&self, token: &str) -> Option<(&'static str, String)> {
        Some(("POST", format!("{}/cancel", self.status_path(token))))
    }
}

/// `GoogleInteractionsVideo.model`.
pub fn model(id: &str, deployment: &Deployment, provider_options: Option<Object>) -> VideoModel {
    VideoModel::from_route(Arc::new(GoogleInteractionsVideo), DEFAULT_BASE_URL, MediaPath::Static(PATH.into()), id, deployment, provider_options)
}
