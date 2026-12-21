//! `protocols/google-transcription.ts`: Gemini transcribe models over `generateContent` or
//! `streamGenerateContent?alt=sse`, with the transcript in `audioTranscription` parts.

use super::{Mode, ResponseContext, RouteKind, Segment, TranscriptionCall, TranscriptionEvent, TranscriptionParser, TranscriptionProtocol, TranscriptionResponse, Word};
use crate::audio::gemini;
use crate::error::AIError;
use crate::json::{get, get_str, merge_records, Object};
use crate::media::{MediaKind, MediaSource};
use crate::route::media::{require_inline, FrameKind, Identity, MediaBody, MediaFrame};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("google-transcription", "Google Transcription", "google"));
static SECONDS: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\d+(\.\d+)?s$").unwrap());
static HTTP: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^https?://").unwrap());

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

/// `GeminiGenerateContent.mediaPart`: an http(s) video URL or this provider's file handle as `fileData`, anything
/// else inline.
fn media_part(asset: &crate::media::MediaAsset) -> Result<Value, AIError> {
    let file_uri = match &asset.source {
        MediaSource::Url { url, .. } if asset.kind() == MediaKind::Video && HTTP.is_match(url) => Some(url.clone()),
        MediaSource::Ref { provider, id, .. } if provider == "google" => Some(id.clone()),
        _ => None,
    };
    if let Some(uri) = file_uri {
        return Ok(json!({ "fileData": { "mimeType": asset.media_type(), "fileUri": uri } }));
    }
    let inline = require_inline(&IDENTITY.id, asset)?;
    Ok(json!({ "inlineData": { "mimeType": inline.mime, "data": inline.base64 } }))
}

impl TranscriptionProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn unsupported(&self) -> &[&'static str] {
        &["prompt", "speakers"]
    }
    fn path(&self, call: &TranscriptionCall) -> String {
        gemini::path(&call.request.model.id, call.mode == Mode::Stream)
    }
    fn body(&self, call: &TranscriptionCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        // General Gemini models ignore `audioTranscriptionConfig` and answer the audio conversationally.
        if !request.model.id.contains("transcribe") {
            return Err(IDENTITY.unsupported(
                "transcription.model",
                format!("{} is not a transcription model; use a transcribe model such as gemini-3.5-transcribe", request.model.id),
            ));
        }
        let mut transcription = Object::new();
        if let Some(language) = &request.language {
            transcription.insert("languageCodes".into(), json!([language]));
        }
        // Parts carry no offsets of their own, so segment times come from word offsets.
        let diarize = request.diarize == Some(true);
        if diarize || matches!(request.timestamps.as_deref(), Some("word" | "segment")) {
            transcription.insert("wordTimestamp".into(), json!(true));
        }
        if diarize {
            transcription.insert("diarization".into(), json!(true));
        }
        let mut config = Object::new();
        config.insert("audioTranscriptionConfig".into(), Value::Object(transcription));
        let config = merge_records(&[Some(&config), request.provider_options.as_ref()]).unwrap_or_default();
        let mut body = Object::new();
        body.insert("contents".into(), json!([{ "role": "user", "parts": [media_part(&request.audio)?] }]));
        body.insert("generationConfig".into(), Value::Object(config));
        Ok(MediaBody::json(merge_records(&[Some(&body), request.body_overlay()]).unwrap_or_default()))
    }
    fn kind(&self, call: &TranscriptionCall) -> RouteKind<'_> {
        RouteKind::Stream {
            frames: if call.mode == Mode::Stream { FrameKind::Sse } else { FrameKind::Document },
            parser: Box::<Parser>::default(),
        }
    }
}

#[derive(Default)]
struct Parser {
    metadata: gemini::Metadata,
    text: String,
    segments: Vec<Segment>,
    words: Vec<Word>,
}

fn invalid(frame: &str) -> AIError {
    IDENTITY.frame_error(format!("{} sent an invalid stream event", IDENTITY.name), Some(frame.into()))
}

fn seconds(value: Option<&Value>, frame: &str) -> Result<f64, AIError> {
    let text = value.and_then(Value::as_str).filter(|s| SECONDS.is_match(s)).ok_or_else(|| invalid(frame))?;
    text.trim_end_matches('s').parse().map_err(|_| invalid(frame))
}

/// One `audioTranscription` part: a whole speaker turn, with word times when asked for.
fn turn(part: &Value, frame: &str) -> Result<(String, Vec<Word>, Option<Segment>), AIError> {
    let text = get_str(part, "text").ok_or_else(|| invalid(frame))?.to_string();
    let label = match get(part, "speakerLabel") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid(frame)),
    };
    let mut words = Vec::new();
    if let Some(items) = get(part, "words") {
        for word in items.as_array().ok_or_else(|| invalid(frame))? {
            let speaker = match get(word, "speakerLabel") {
                None => label.clone(),
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err(invalid(frame)),
            };
            words.push(Word {
                text: get_str(word, "word").ok_or_else(|| invalid(frame))?.into(),
                start_seconds: seconds(get(word, "startOffset"), frame)?,
                end_seconds: seconds(get(word, "endOffset"), frame)?,
                speaker,
                confidence: None,
            });
        }
    }
    let segment = match (words.first(), words.last()) {
        (Some(first), Some(last)) => {
            Some(Segment { text: text.clone(), start_seconds: first.start_seconds, end_seconds: last.end_seconds, speaker: label })
        }
        _ => None,
    };
    Ok((text, words, segment))
}

impl TranscriptionParser for Parser {
    fn step(&mut self, frame: MediaFrame) -> Result<Vec<TranscriptionEvent>, AIError> {
        let frame = match frame {
            MediaFrame::Text(text) => text,
            MediaFrame::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        };
        let chunk = gemini::decode(&IDENTITY, &frame)?;
        if let Some(error) = gemini::blocked(&IDENTITY.name, &chunk, &frame) {
            return Err(error);
        }
        let mut turns = Vec::new();
        for part in gemini::parts(&chunk) {
            if let Some(item) = get(part, "audioTranscription") {
                turns.push(turn(item, &frame)?);
            }
        }
        let segments: Vec<Segment> = turns.iter().filter_map(|(_, _, s)| s.clone()).collect();
        for (_, words, _) in &turns {
            self.words.extend(words.iter().cloned());
        }
        self.segments.extend(segments.iter().cloned());
        // Each part is one whole speaker turn without surrounding whitespace, so turns join with a space.
        let text = turns.iter().map(|(t, _, _)| t.as_str()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ");
        let delta = if text.is_empty() || self.text.is_empty() { text } else { format!(" {text}") };
        if let Some(error) = gemini::stopped(&IDENTITY, &chunk, &frame) {
            return Err(error);
        }
        self.metadata.track(&chunk);
        self.text.push_str(&delta);
        let mut events = Vec::new();
        if !delta.is_empty() {
            events.push(TranscriptionEvent::TextDelta(delta));
        }
        events.extend(segments.into_iter().map(TranscriptionEvent::Segment));
        Ok(events)
    }
    fn finish(&mut self, _: &ResponseContext<'_>) -> Result<Vec<TranscriptionEvent>, AIError> {
        if self.metadata.finish_reason.is_none() {
            return Err(AIError::incomplete_stream(&IDENTITY.id, "The provider response ended unexpectedly."));
        }
        Ok(vec![TranscriptionEvent::Finish(TranscriptionResponse {
            text: std::mem::take(&mut self.text),
            segments: if self.segments.is_empty() { None } else { Some(std::mem::take(&mut self.segments)) },
            words: if self.words.is_empty() { None } else { Some(std::mem::take(&mut self.words)) },
            language: None,
            duration_seconds: None,
            usage: gemini::usage(self.metadata.usage.as_ref()),
            native: Some(self.metadata.native()),
        })])
    }
}
