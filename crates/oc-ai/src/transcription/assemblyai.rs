//! `protocols/assemblyai-transcription.ts`: AssemblyAI's queued `/v2/transcript` jobs. `/v2/transcript` takes only a
//! URL, so inline audio is uploaded to `/v2/upload` first.

use super::{opt, QueuedJob, RouteKind, Segment, TranscriptionCall, TranscriptionProtocol, TranscriptionRequest, TranscriptionResponse, Word};
use crate::audio::{input_seconds, keyed, Usage};
use crate::error::AIError;
use crate::image::input::inline_bytes;
use crate::json::{get_arr, get_f64, get_str, merge_records, Object};
use crate::media::{MediaAsset, MediaSource};
use crate::route::media::{media_reference, Identity, MediaBody, MediaResponse};
use crate::video::{job_status, State, VideoStatus};
use once_cell::sync::Lazy;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.assemblyai.com";
pub const PATH: &str = "/v2/transcript";
pub const UPLOAD_PATH: &str = "/v2/upload";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("assemblyai-transcription", "AssemblyAI", "assemblyai"));

const STATUS: &[(&str, State)] =
    &[("queued", State::Running), ("processing", State::Running), ("completed", State::Completed), ("error", State::Failed)];

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

impl TranscriptionProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn path(&self, _: &TranscriptionCall) -> String {
        PATH.into()
    }
    fn body(&self, call: &TranscriptionCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        let audio = media_reference(&request.audio, Some(&IDENTITY.provider), &IDENTITY.name)?;
        let mut base = Object::new();
        base.insert("audio_url".into(), json!(audio.value()));
        base.insert("speech_models".into(), json!([request.model.id]));
        if let Some(language) = &request.language {
            base.insert("language_code".into(), json!(language));
        }
        if request.language.is_none() {
            base.insert("language_detection".into(), json!(true));
        }
        if let Some(prompt) = &request.prompt {
            base.insert("prompt".into(), json!(prompt));
        }
        // Turn-level `utterances`, the only segments AssemblyAI returns, and `speakers_expected` require speaker labels.
        if request.diarize == Some(true) || request.timestamps.as_deref() == Some("segment") || request.speakers.is_some() {
            base.insert("speaker_labels".into(), json!(true));
        }
        if let Some(speakers) = request.speakers {
            base.insert("speakers_expected".into(), json!(speakers));
        }
        let merged = merge_records(&[Some(&base), request.provider_options.as_ref(), request.body_overlay()]).unwrap_or_default();
        Ok(MediaBody::json(merged))
    }
    fn kind(&self, _: &TranscriptionCall) -> RouteKind<'_> {
        RouteKind::Queued(self)
    }
    fn queued(&self) -> Option<&dyn QueuedJob> {
        Some(self)
    }
}

/// The transcript document (`Transcript`): `id` and `status` are required strings.
fn transcript(response: &MediaResponse) -> Result<Value, AIError> {
    let value: Value = IDENTITY.decode_json(response)?;
    if get_str(&value, "id").is_none() || get_str(&value, "status").is_none() {
        return Err(IDENTITY.invalid(response, format!("{} returned an invalid response", IDENTITY.name)));
    }
    Ok(value)
}

fn status(response: &MediaResponse, value: &Value) -> Result<VideoStatus, AIError> {
    let raw = get_str(value, "status").unwrap_or_default();
    job_status(&IDENTITY, response, STATUS, raw, || {
        let detail = opt(value, "error").and_then(Value::as_str).map(|e| format!(": {e}")).unwrap_or_default();
        IDENTITY.failed(response, format!("{} transcription failed{detail}", IDENTITY.name), crate::route::media::Failure::ProviderInternal)
    })
}

fn seconds(milliseconds: f64) -> f64 {
    milliseconds / 1000.0
}

impl QueuedJob for Protocol {
    fn upload(&self, request: &TranscriptionRequest) -> Result<Option<(String, MediaBody)>, AIError> {
        if !matches!(request.audio.source, MediaSource::Bytes { .. } | MediaSource::Base64 { .. }) {
            return Ok(None);
        }
        let audio = inline_bytes(&IDENTITY.id, &request.audio)?;
        Ok(Some((UPLOAD_PATH.into(), MediaBody::Binary { value: audio, content_type: "application/octet-stream".into(), query: None })))
    }
    fn uploaded(&self, request: TranscriptionRequest, response: &MediaResponse) -> Result<TranscriptionRequest, AIError> {
        let value: Value = IDENTITY.decode_json(response)?;
        let Some(url) = get_str(&value, "upload_url") else {
            return Err(IDENTITY.invalid(response, format!("{} returned an invalid response", IDENTITY.name)));
        };
        let audio = MediaAsset::url(url, Some(request.audio.media_type()));
        Ok(TranscriptionRequest { audio, ..request })
    }
    fn decode_start(&self, response: &MediaResponse) -> Result<(String, VideoStatus), AIError> {
        let value = transcript(response)?;
        let id = get_str(&value, "id").unwrap_or_default().to_string();
        // A start status the table doesn't know reads as running: the job exists, and its polls settle it (#70194).
        if !STATUS.iter().any(|(k, _)| Some(*k) == get_str(&value, "status")) {
            return Ok((id, VideoStatus::running()));
        }
        Ok((id, status(response, &value)?))
    }
    fn status_path(&self, token: &str) -> String {
        format!("{PATH}/{}", crate::protocols::bedrock_converse::sigv4::encode_uri_component(token))
    }
    fn decode_status(&self, response: &MediaResponse, _: &str) -> Result<VideoStatus, AIError> {
        let value = transcript(response)?;
        status(response, &value)
    }
    fn decode_result(&self, response: &MediaResponse, token: &str) -> Result<TranscriptionResponse, AIError> {
        let value = transcript(response)?;
        let state = status(response, &value)?;
        if !matches!(state, VideoStatus::Completed) {
            return Err(crate::video::unfinished(&IDENTITY, response, state, token, None));
        }
        let duration = opt(&value, "audio_duration").and_then(Value::as_f64);
        let segments = opt(&value, "utterances").and_then(Value::as_array).map(|items| {
            items
                .iter()
                .map(|u| Segment {
                    text: get_str(u, "text").unwrap_or_default().into(),
                    start_seconds: seconds(get_f64(u, "start").unwrap_or(0.0)),
                    end_seconds: seconds(get_f64(u, "end").unwrap_or(0.0)),
                    speaker: opt(u, "speaker").and_then(Value::as_str).map(String::from),
                })
                .collect()
        });
        let words = opt(&value, "words").and_then(|_| get_arr(&value, "words")).map(|items| {
            items
                .iter()
                .map(|w| Word {
                    text: get_str(w, "text").unwrap_or_default().into(),
                    start_seconds: seconds(get_f64(w, "start").unwrap_or(0.0)),
                    end_seconds: seconds(get_f64(w, "end").unwrap_or(0.0)),
                    speaker: opt(w, "speaker").and_then(Value::as_str).map(String::from),
                    confidence: opt(w, "confidence").and_then(Value::as_f64),
                })
                .collect()
        });
        let mut native = Object::new();
        native.insert("transcriptId".into(), json!(get_str(&value, "id").unwrap_or_default()));
        if let Some(model) = opt(&value, "speech_model_used").and_then(Value::as_str) {
            native.insert("speechModel".into(), json!(model));
        }
        Ok(TranscriptionResponse {
            text: opt(&value, "text").and_then(Value::as_str).unwrap_or_default().into(),
            segments,
            words,
            language: opt(&value, "language_code").and_then(Value::as_str).map(str::to_lowercase),
            duration_seconds: duration,
            usage: duration.map(|d| Usage { audio: Some(input_seconds(d)), ..Default::default() }),
            native: Some(keyed("assemblyai", Value::Object(native))),
        })
    }
}
