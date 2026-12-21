//! `protocols/cartesia-speech.ts`: Cartesia's `/tts/bytes` (raw audio) and `/tts/sse` (base64 chunks and word
//! timestamps).

use super::{record, Audio, Mode, Output, ResponseContext, SpeechCall, SpeechEvent, SpeechParser, SpeechProtocol};
use crate::audio;
use crate::error::{classify_provider_failure, AIError, ProviderFailure};
use crate::json::{get, get_f64, get_str, merge_records, Object};
use crate::route::media::{invalid_request, FrameKind, Identity, MediaBody, MediaFrame};
use indexmap::IndexMap;
use once_cell::sync::Lazy;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.cartesia.ai";
pub const API_VERSION: &str = "2026-08-14";
pub const BYTES_PATH: &str = "/tts/bytes";
pub const SSE_PATH: &str = "/tts/sse";
const DEFAULT_SAMPLE_RATE: u64 = 44100;
const DEFAULT_BIT_RATE: u64 = 128000;

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("cartesia-speech", "Cartesia", "cartesia"));

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

/// Timestamps exist only on the SSE endpoint, so a `generate` that asks for them collects an SSE stream.
fn uses_sse(call: &SpeechCall) -> bool {
    call.mode == Mode::Stream || call.request.timestamps == Some(true)
}

fn output_format(call: &SpeechCall) -> Result<Object, AIError> {
    let request = &call.request;
    let sse = uses_sse(call);
    let format = request.format.clone().unwrap_or_else(|| if sse { "pcm".into() } else { "mp3".into() });
    let container = match format.as_str() {
        "pcm" => "raw",
        "wav" => "wav",
        "mp3" => "mp3",
        _ => {
            return Err(IDENTITY.unsupported(
                "media.format",
                format!("{} supports the pcm, wav, and mp3 formats, not \"{format}\"", IDENTITY.name),
            ));
        }
    };
    if sse && container != "raw" {
        return Err(IDENTITY.unsupported(
            "media.format",
            format!("{} streams and timestamps only raw PCM; request format \"pcm\" instead of \"{format}\"", IDENTITY.name),
        ));
    }
    let sample_rate = request.option("sampleRate").cloned().unwrap_or(json!(DEFAULT_SAMPLE_RATE));
    let mut out = Object::new();
    out.insert("container".into(), json!(container));
    if container == "mp3" {
        out.insert("sample_rate".into(), sample_rate);
        out.insert("bit_rate".into(), request.option("bitRate").cloned().unwrap_or(json!(DEFAULT_BIT_RATE)));
    } else {
        out.insert("encoding".into(), request.option("encoding").cloned().unwrap_or(json!("pcm_s16le")));
        out.insert("sample_rate".into(), sample_rate);
    }
    Ok(out)
}

impl SpeechProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn unsupported(&self) -> &[&'static str] {
        &["instructions"]
    }
    fn path(&self, call: &SpeechCall) -> String {
        if uses_sse(call) { SSE_PATH.into() } else { BYTES_PATH.into() }
    }
    fn headers(&self) -> Option<IndexMap<String, String>> {
        Some(IndexMap::from([("Cartesia-Version".to_string(), API_VERSION.to_string())]))
    }
    fn body(&self, call: &SpeechCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        let Some(voice) = request.voice.as_ref().map(|v| v.id().to_string()) else {
            return Err(invalid_request(format!("{} requires a voice id; pass it as `voice`", IDENTITY.name)));
        };
        let native = request.options_without(&["sampleRate", "bitRate", "encoding"]);
        let mut base = Object::new();
        base.insert("model_id".into(), json!(request.model.id));
        base.insert("transcript".into(), json!(request.text));
        base.insert("voice".into(), json!(voice));
        base.insert("output_format".into(), Value::Object(output_format(call)?));
        if let Some(language) = &request.language {
            base.insert("language".into(), json!(language));
        }
        if let Some(speed) = request.speed {
            base.insert("generation_config".into(), json!({ "speed": crate::json::num(speed) }));
        }
        if request.timestamps == Some(true) {
            base.insert("add_timestamps".into(), json!(true));
        }
        Ok(MediaBody::json(merge_records(&[Some(&base), Some(&native), request.body_overlay()]).unwrap_or_default()))
    }
    fn frames(&self, call: &SpeechCall, _: &MediaBody) -> FrameKind {
        if uses_sse(call) { FrameKind::Sse } else { FrameKind::Raw }
    }
    fn parser(&self) -> Box<dyn SpeechParser> {
        Box::new(Parser::default())
    }
}

#[derive(Default)]
struct Parser {
    audio: Audio,
    done: bool,
}

impl Parser {
    fn on_event(&mut self, frame: &str) -> Result<Vec<SpeechEvent>, AIError> {
        let event = record(&IDENTITY, frame)?;
        let invalid = || IDENTITY.frame_error(format!("{} sent an invalid stream event", IDENTITY.name), Some(frame.into()));
        let kind = get_str(&event, "type").ok_or_else(invalid)?;
        // A `data` field must be base64 whatever the record's type.
        let data = match get(&event, "data") {
            None => None,
            some => Some(super::base64_field(&IDENTITY, some, frame)?),
        };
        match kind {
            "chunk" if data.is_some() => Ok(self.audio.delta(data.unwrap_or_default())),
            "timestamps" if get(&event, "word_timestamps").is_some() => {
                let words = get(&event, "word_timestamps").unwrap_or(&Value::Null);
                let texts: Vec<String> = get(words, "words")
                    .and_then(Value::as_array)
                    .and_then(|a| a.iter().map(|w| w.as_str().map(String::from)).collect())
                    .ok_or_else(invalid)?;
                let numbers = |key: &str| -> Option<Vec<f64>> { get(words, key)?.as_array()?.iter().map(Value::as_f64).collect() };
                let starts = numbers("start").ok_or_else(invalid)?;
                let ends = numbers("end").ok_or_else(invalid)?;
                Ok(super::timestamps(&texts, &starts, &ends))
            }
            "done" => {
                self.done = true;
                Ok(vec![])
            }
            "error" => {
                let title = get_str(&event, "title").map(|t| format!(" ({t})")).unwrap_or_default();
                let message = get_str(&event, "message").unwrap_or("unknown error");
                let mut failure = ProviderFailure::new(format!("{} stream failed{title}: {message}", IDENTITY.name)).raw_body(frame);
                failure.status = get_f64(&event, "status_code").map(|s| s as u16);
                Err(classify_provider_failure(failure))
            }
            _ => Ok(vec![]),
        }
    }
}

impl SpeechParser for Parser {
    fn step(&mut self, frame: MediaFrame) -> Result<Vec<SpeechEvent>, AIError> {
        match frame {
            MediaFrame::Bytes(chunk) => Ok(self.audio.delta(chunk)),
            MediaFrame::Text(text) => self.on_event(&text),
        }
    }
    fn finish(&mut self, context: &ResponseContext<'_>) -> Result<Vec<SpeechEvent>, AIError> {
        if uses_sse(context.call) && !self.done {
            return Err(AIError::incomplete_stream(&IDENTITY.id, "The provider response ended unexpectedly."));
        }
        let format = output_format(context.call)?;
        let rate = format.get("sample_rate").and_then(Value::as_f64);
        let container = format.get("container").and_then(Value::as_str).unwrap_or_default();
        let described = if container == "raw" {
            let encoding = format.get("encoding").and_then(Value::as_str).unwrap_or("pcm_s16le");
            audio::pcm(encoding, rate, None)
        } else {
            audio::container(container, rate)
        };
        self.audio.finish(&IDENTITY, Output::of(described))
    }
}
