//! `protocols/openai-transcription.ts`: OpenAI's `/audio/transcriptions`, a multipart upload answered with one JSON
//! document, or SSE `transcript.text.*` events in `stream` mode on models that stream.

use super::{
    opt, Mode, ResponseContext, RouteKind, Segment, TranscriptionCall, TranscriptionEvent, TranscriptionParser, TranscriptionProtocol,
    TranscriptionResponse, Word,
};
use crate::audio::{input_seconds, keyed, token_flow, Usage};
use crate::error::{classify_provider_failure, AIError, ProviderFailure};
use crate::image::input::{append_fields, inline_bytes, RepeatArrays};
use crate::json::{get, get_arr, get_f64, get_str, merge_records, Object};
use crate::route::media::{invalid_request, FormData, FrameKind, Identity, MediaBody, MediaFrame};
use once_cell::sync::Lazy;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const PATH: &str = "/audio/transcriptions";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("openai-transcription", "OpenAI Transcription", "openai"));

const RESERVED_FORM_FIELDS: &[&str] = &["file", "model", "prompt", "language", "response_format", "timestamp_granularities", "stream"];

struct Capabilities {
    stream: bool,
    timestamps: &'static [&'static str],
    diarize: bool,
    /// `gpt-transcribe` replaces `language` with `languages[]` and rejects both together.
    languages: bool,
}

fn capabilities(model: &str) -> Capabilities {
    let transcribe = Capabilities { stream: true, timestamps: &[], diarize: false, languages: false };
    if model.starts_with("whisper") {
        return Capabilities { stream: false, timestamps: &["segment", "word"], ..transcribe };
    }
    // OpenCode's jeff-asr answers verbose_json with word and segment times.
    if model == "jeff-asr" {
        return Capabilities { timestamps: &["segment", "word"], ..transcribe };
    }
    if model.contains("diarize") {
        return Capabilities { timestamps: &["segment"], diarize: true, ..transcribe };
    }
    if model.starts_with("gpt-transcribe") {
        return Capabilities { languages: true, ..transcribe };
    }
    transcribe
}

/// whisper-1 ignores `stream`, so its `stream` mode sends a plain request and emits only `finish`.
fn streams_events(call: &TranscriptionCall) -> bool {
    call.mode == Mode::Stream && capabilities(&call.request.model.id).stream
}

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

impl TranscriptionProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn unsupported(&self) -> &[&'static str] {
        &["speakers"]
    }
    fn path(&self, _: &TranscriptionCall) -> String {
        PATH.into()
    }
    fn body(&self, call: &TranscriptionCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        let model = capabilities(&request.model.id);
        let id = &request.model.id;
        if request.diarize == Some(true) && !model.diarize {
            return Err(IDENTITY.unsupported("media.diarize", format!("{id} does not diarize; use gpt-4o-transcribe-diarize")));
        }
        if request.prompt.is_some() && model.diarize {
            return Err(IDENTITY.unsupported("media.prompt", format!("{id} does not accept a prompt")));
        }
        if let Some(ts) = request.timestamps.as_deref()
            && ts != "none"
            && !model.timestamps.contains(&ts)
        {
            return Err(IDENTITY.unsupported("media.timestamps", format!("{id} does not return {ts} timestamps")));
        }
        // The API detects the audio format from the upload's filename extension.
        let media_type = request.audio.media_type();
        let Some(extension) = oc_util::media_type::media_type_extension(&media_type) else {
            return Err(invalid_request(format!(
                "{} cannot name a {media_type} upload; send mp3, mp4, m4a, wav, webm, ogg, or flac audio",
                IDENTITY.name
            )));
        };
        let audio = inline_bytes(&IDENTITY.id, &request.audio)?;
        let response_format = if model.diarize {
            Some("diarized_json")
        } else {
            match request.timestamps.as_deref() {
                None | Some("none") => None,
                Some(_) => Some("verbose_json"),
            }
        };
        let mut form = FormData::new();
        form.append_file("file", audio, media_type.clone(), format!("audio.{extension}"));
        let mut fields = Object::new();
        fields.insert("model".into(), json!(id));
        if !model.languages
            && let Some(language) = &request.language
        {
            fields.insert("language".into(), json!(language));
        }
        if model.languages
            && let Some(language) = &request.language
        {
            fields.insert("languages".into(), json!([language]));
        }
        if let Some(prompt) = &request.prompt {
            fields.insert("prompt".into(), json!(prompt));
        }
        if let Some(format) = response_format {
            fields.insert("response_format".into(), json!(format));
        }
        if response_format == Some("verbose_json") {
            fields.insert("timestamp_granularities".into(), json!([request.timestamps]));
        }
        // Diarizing audio longer than 30 seconds requires a chunking strategy.
        if model.diarize {
            fields.insert("chunking_strategy".into(), json!("auto"));
        }
        if streams_events(call) {
            fields.insert("stream".into(), json!(true));
        }
        let overlay = merge_records(&[request.provider_options.as_ref(), request.body_overlay()]);
        append_fields(&mut form, &fields, overlay.as_ref(), RESERVED_FORM_FIELDS, Some(RepeatArrays::KeyBrackets));
        Ok(MediaBody::Multipart(form))
    }
    fn kind(&self, call: &TranscriptionCall) -> RouteKind<'_> {
        RouteKind::Stream {
            frames: if streams_events(call) { FrameKind::Sse } else { FrameKind::Document },
            parser: Box::new(Parser { streamed: streams_events(call), segments: vec![], transcript: None }),
        }
    }
}

struct Parser {
    streamed: bool,
    segments: Vec<Segment>,
    transcript: Option<Value>,
}

fn invalid(frame: &str) -> AIError {
    IDENTITY.frame_error(format!("{} sent an invalid stream event", IDENTITY.name), Some(frame.into()))
}

fn segment(value: &Value, frame: &str) -> Result<Segment, AIError> {
    let text = get_str(value, "text").ok_or_else(|| invalid(frame))?;
    let start = get_f64(value, "start").ok_or_else(|| invalid(frame))?;
    let end = get_f64(value, "end").ok_or_else(|| invalid(frame))?;
    let speaker = match get(value, "speaker") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid(frame)),
    };
    Ok(Segment { text: text.trim().to_string(), start_seconds: start, end_seconds: end, speaker })
}

/// The transcript document's shape (`Transcript`): `text` is required, the rest optional but typed.
fn transcript(value: Value, frame: &str) -> Result<Value, AIError> {
    if get_str(&value, "text").is_none() {
        return Err(invalid(frame));
    }
    if let Some(segments) = get(&value, "segments") {
        let items = segments.as_array().ok_or_else(|| invalid(frame))?;
        for item in items {
            segment(item, frame)?;
        }
    }
    if let Some(words) = get(&value, "words") {
        let items = words.as_array().ok_or_else(|| invalid(frame))?;
        for item in items {
            if get_str(item, "word").is_none() || get_f64(item, "start").is_none() || get_f64(item, "end").is_none() {
                return Err(invalid(frame));
            }
        }
    }
    Ok(value)
}

fn usage(value: Option<&Value>) -> Option<Usage> {
    let value = value?;
    match get_str(value, "type") {
        Some("duration") => Some(Usage {
            audio: get_f64(value, "seconds").map(input_seconds),
            native: Some(keyed("openai", value.clone())),
            ..Default::default()
        }),
        Some("tokens") => Some(Usage {
            input_tokens: get_f64(value, "input_tokens"),
            output_tokens: get_f64(value, "output_tokens"),
            total_tokens: get_f64(value, "total_tokens"),
            audio: token_flow(get(value, "input_token_details").and_then(|d| get_f64(d, "audio_tokens")), None),
            native: Some(keyed("openai", value.clone())),
            ..Default::default()
        }),
        _ => None,
    }
}

impl Parser {
    fn on_event(&mut self, frame: &str) -> Result<Vec<TranscriptionEvent>, AIError> {
        let event: Value = serde_json::from_str(frame).map_err(|_| invalid(frame))?;
        match get_str(&event, "type") {
            None => Err(invalid(frame)),
            Some("error") => {
                let message = get_str(&event, "message")
                    .or_else(|| get(&event, "error").and_then(|e| get_str(e, "message")))
                    .unwrap_or("unknown error");
                Err(classify_provider_failure(ProviderFailure::new(format!("{} stream failed: {message}", IDENTITY.name)).raw_body(frame)))
            }
            Some("transcript.text.done") => {
                self.transcript = Some(transcript(event, frame)?);
                Ok(vec![])
            }
            Some("transcript.text.delta") => {
                let delta = get_str(&event, "delta").ok_or_else(|| invalid(frame))?;
                Ok(if delta.is_empty() { vec![] } else { vec![TranscriptionEvent::TextDelta(delta.into())] })
            }
            Some("transcript.text.segment") => {
                let next = segment(&event, frame)?;
                self.segments.push(next.clone());
                Ok(vec![TranscriptionEvent::Segment(next)])
            }
            // OpenAI may add stream event types; frames of other types are ignored.
            Some(_) => Ok(vec![]),
        }
    }
}

impl TranscriptionParser for Parser {
    fn step(&mut self, frame: MediaFrame) -> Result<Vec<TranscriptionEvent>, AIError> {
        let text = match frame {
            MediaFrame::Text(text) => text,
            MediaFrame::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        };
        if self.streamed {
            return self.on_event(&text);
        }
        let value: Value = serde_json::from_str(&text).map_err(|_| invalid(&text))?;
        self.transcript = Some(transcript(value, &text)?);
        Ok(vec![])
    }
    fn finish(&mut self, _: &ResponseContext<'_>) -> Result<Vec<TranscriptionEvent>, AIError> {
        let Some(transcript) = self.transcript.take() else {
            return Err(AIError::incomplete_stream(&IDENTITY.id, "The provider response ended unexpectedly."));
        };
        let segments = match get_arr(&transcript, "segments") {
            Some(items) => items.iter().filter_map(|s| segment(s, "").ok()).collect(),
            None => std::mem::take(&mut self.segments),
        };
        let words = get_arr(&transcript, "words").map(|items| {
            items
                .iter()
                .map(|w| Word {
                    text: get_str(w, "word").unwrap_or_default().into(),
                    start_seconds: get_f64(w, "start").unwrap_or(0.0),
                    end_seconds: get_f64(w, "end").unwrap_or(0.0),
                    speaker: None,
                    confidence: None,
                })
                .collect()
        });
        let language = get_str(&transcript, "language")
            .or_else(|| get_arr(&transcript, "languages").and_then(|l| l.first()).and_then(|l| get_str(l, "code")))
            .map(str::to_lowercase);
        Ok(vec![TranscriptionEvent::Finish(TranscriptionResponse {
            text: get_str(&transcript, "text").unwrap_or_default().into(),
            segments: if segments.is_empty() { None } else { Some(segments) },
            words,
            language,
            duration_seconds: opt(&transcript, "duration").and_then(Value::as_f64),
            usage: usage(opt(&transcript, "usage")),
            native: None,
        })])
    }
}
