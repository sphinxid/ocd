//! `protocols/google-interactions-images.ts` (2.6.4, #69944): Google image models on the Interactions API, as a
//! background Interaction that is polled until it finishes.

use super::input::ref_id;
use super::{ImageJob, ImageModel, ImageProtocol, ImageRequest, ImageResponse, RouteInput};
use crate::error::AIError;
use crate::interactions_job as job;
use crate::json::{merge_records, Object};
use crate::media::MediaAsset;
use crate::protocols::google_interactions::media_content;
use crate::route::media::{invalid_request, Deployment, Identity, MediaBody, MediaPath, MediaResponse};
use crate::video::{encode_component, unfinished, PollContext, VideoStatus};
use async_trait::async_trait;
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use std::sync::Arc;

pub const DEFAULT_BASE_URL: &str = crate::protocols::google_interactions::DEFAULT_BASE_URL;
pub const PATH: &str = "/interactions";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("google-interactions-images", "Google Interactions Images", "google"));

/// The Interactions image protocol; `key` names the `native` namespace its results carry (`google`, or `vertex`
/// for Google Vertex).
pub struct GoogleInteractionsImages {
    pub key: String,
}

/// A provider-options asset in its JSON form (`Media.Asset` or a `data:` URL string).
fn asset(value: &Value) -> Option<MediaAsset> {
    if let Some(s) = value.as_str() {
        return crate::media::parse_data_url(s);
    }
    serde_json::from_value(value.clone()).ok()
}

fn content(asset: &MediaAsset, provider: &str) -> Result<Value, AIError> {
    if let Some(uri) = ref_id(asset, provider) {
        return Ok(json!({ "type": "image", "uri": uri, "mime_type": asset.media_type() }));
    }
    media_content(asset)
}

/// `buildResponseFormat`: aspect and resolution as the image entry's defaults; explicit entry values win.
fn response_format(request: &ImageRequest, native: Option<&Value>) -> Value {
    // Google names the half tier `512` and rejects `0.5K`.
    let size = request.resolution.as_ref().map(|r| r.to_uppercase()).map(|r| if r == "0.5K" { "512".to_string() } else { r });
    let mut base = Object::new();
    base.insert("type".into(), json!("image"));
    if let Some(a) = &request.aspect {
        base.insert("aspect_ratio".into(), json!(a));
    }
    if let Some(s) = size {
        base.insert("image_size".into(), json!(s));
    }
    match native {
        Some(Value::Array(entries)) => Value::Array(
            entries
                .iter()
                .map(|entry| match entry.as_object() {
                    Some(o) if o.get("type").and_then(Value::as_str) == Some("image") => {
                        Value::Object(merge_records(&[Some(&base), Some(o)]).unwrap_or_else(|| base.clone()))
                    }
                    _ => entry.clone(),
                })
                .collect(),
        ),
        other => Value::Object(merge_records(&[Some(&base), other.and_then(Value::as_object)]).unwrap_or(base)),
    }
}

/// `buildMediaInputs`: the input images, `images[0]` tagged `base_image` when a mask comes without an explicit base
/// tag, then the mask.
fn media_inputs(request: &ImageRequest, mask: Option<&MediaAsset>, annotations: Option<&Value>) -> Result<Vec<Value>, AIError> {
    if mask.is_some() && request.images.is_empty() {
        return Err(invalid_request("A Google Interactions image mask requires at least one input image"));
    }
    let lists: Vec<Vec<Value>> = annotations
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|l| l.as_array().cloned().unwrap_or_default()).collect())
        .unwrap_or_default();
    let has_base = lists.iter().flatten().any(|item| item.get("reference_type").and_then(Value::as_str) == Some("base_image"));
    let mut items = vec![];
    for (index, image) in request.images.iter().enumerate() {
        let mut item = content(image, &request.model.provider)?;
        let mut tagged = lists.get(index).cloned().unwrap_or_default();
        if mask.is_some() && !has_base && index == 0 {
            tagged.insert(0, json!({ "type": "image_metadata", "reference_type": "base_image" }));
        }
        if !tagged.is_empty() {
            item["annotations"] = Value::Array(tagged);
        }
        items.push(item);
    }
    if let Some(mask) = mask {
        let mut item = content(mask, &request.model.provider)?;
        item["annotations"] = json!([{ "type": "image_metadata", "reference_type": "mask" }]);
        items.push(item);
    }
    Ok(items)
}

impl ImageProtocol for GoogleInteractionsImages {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }

    fn body(&self, request: &ImageRequest) -> Result<MediaBody, AIError> {
        if let Some(n) = request.n.filter(|n| *n > 1) {
            return Err(IDENTITY.unsupported(
                "media.n",
                format!("{} generates one image per request; call it once per image instead of n={n}", IDENTITY.name),
            ));
        }
        let mut native = request.provider_options.clone().unwrap_or_default();
        let mask = native.shift_remove("mask");
        let annotations = native.shift_remove("imageAnnotations");
        let format = native.shift_remove("response_format");
        let mask = mask.as_ref().and_then(asset);
        let mut input = media_inputs(request, mask.as_ref(), annotations.as_ref())?;
        // Task modes such as `upscale` reject text parts with HTTP 400, so an empty prompt sends no text block.
        if !request.prompt.is_empty() {
            input.push(json!({ "type": "text", "text": request.prompt }));
        }
        let mut base = Object::new();
        base.insert("model".into(), json!(request.model.id));
        if !input.is_empty() {
            base.insert("input".into(), Value::Array(input));
        }
        // Background execution answers at once and avoids the 300 s header timeout of 4K/8K or multi-layer images;
        // Google requires `store: true` for background interactions and chaining.
        base.insert("background".into(), json!(true));
        base.insert("store".into(), json!(true));
        base.insert("response_format".into(), response_format(request, format.as_ref()));
        Ok(MediaBody::json(
            merge_records(&[Some(&base), Some(&native), request.http.as_ref().and_then(|h| h.body.as_ref())]).unwrap_or_default(),
        ))
    }

    fn decode(&self, response: &MediaResponse, _request: &ImageRequest, _body: &MediaBody) -> Result<ImageResponse, AIError> {
        Err(IDENTITY.invalid(response, format!("{} is a queued route; its result is read by job ID", IDENTITY.name)))
    }

    fn job(&self) -> Option<&dyn ImageJob> {
        Some(self)
    }
}

#[async_trait]
impl ImageJob for GoogleInteractionsImages {
    fn decode_start(&self, response: &MediaResponse) -> Result<(String, VideoStatus), AIError> {
        job::decode_start(&IDENTITY, response)
    }

    fn status_path(&self, token: &str) -> String {
        format!("{PATH}/{}", encode_component(token))
    }

    fn decode_status(&self, response: &MediaResponse, _token: &str) -> Result<VideoStatus, AIError> {
        let decoded = job::decode(&IDENTITY, response)?;
        job::status(&IDENTITY, response, &decoded)
    }

    async fn decode_result(&self, response: &MediaResponse, context: &PollContext<'_>) -> Result<ImageResponse, AIError> {
        let decoded = job::decode(&IDENTITY, response)?;
        let status = job::status(&IDENTITY, response, &decoded)?;
        if status != VideoStatus::Completed {
            return Err(unfinished(&IDENTITY, response, status, context.token, None));
        }
        let raw = decoded["status"].as_str().unwrap_or_default();
        let (codes, messages) = job::reported(&decoded);
        // Only `model_output` steps hold final outputs (in z-order for layer decomposition); `thought` steps are left
        // out.
        let contents = job::model_outputs(&decoded);
        let assets = job::decode_assets(&IDENTITY, response, &contents, "image", context, context.provider).await?;
        let text: Vec<&str> = contents
            .iter()
            .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|c| c.get("text").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()))
            .collect();
        let text = (!text.is_empty()).then(|| text.join("\n"));
        if assets.is_empty() {
            if job::blocked(&codes) {
                return Err(IDENTITY.content_policy(
                    response,
                    format!("{} withheld its images{}", IDENTITY.name, if messages.is_empty() { String::new() } else { format!(": {}", messages.join("\n")) }),
                ));
            }
            return Err(IDENTITY.invalid(
                response,
                format!("{} {raw} without an image{}", IDENTITY.name, text.as_ref().map(|t| format!(": {t}")).unwrap_or_default()),
            ));
        }
        let usage = decoded.get("usage").filter(|u| u.is_object()).and_then(|u| job::to_usage(u, &self.key));
        let mut metadata = Object::new();
        metadata.insert("interactionId".into(), decoded["id"].clone());
        if let Some(m) = decoded.get("model").and_then(Value::as_str) {
            metadata.insert("model".into(), json!(m));
        }
        metadata.insert("status".into(), json!(raw));
        if let Some(t) = text {
            metadata.insert("text".into(), json!(t));
        }
        let mut native = Object::new();
        native.insert(self.key.clone(), Value::Object(metadata));
        let headers = if assets.iter().any(|a| a.headers.is_some()) { assets.iter().map(|a| a.headers.clone()).collect() } else { vec![] };
        Ok(ImageResponse {
            images: assets.into_iter().map(|a| a.asset).collect(),
            usage,
            provider_metadata: Some(native),
            warnings: None,
            headers,
        })
    }

    fn cancel(&self, token: &str) -> Option<(&'static str, String)> {
        Some(("POST", format!("{}/cancel", self.status_path(token))))
    }
}

/// `GoogleInteractionsImages.api` bound to a deployment. `provider` is the model's provider (`google` or
/// `google-vertex`), whose refs are passed back as URIs; `key` the `native` namespace.
pub fn model(id: &str, deployment: &Deployment, provider: &str, key: &str, provider_options: Option<Object>) -> ImageModel {
    ImageModel::from_route(
        RouteInput {
            protocol: Arc::new(GoogleInteractionsImages { key: key.to_string() }),
            provider: Some(provider.to_string()),
            path: MediaPath::Static(PATH.into()),
            base_url: Some(DEFAULT_BASE_URL.into()),
            headers: None,
        },
        id,
        deployment,
        provider_options,
    )
}
