//! `protocols/openai-speech.ts`: OpenAI's `/audio/speech`, raw audio or (in `stream` mode, on models that support it)
//! SSE `speech.audio.delta` events. OpenCode's inference and OpenAI-compatible hosts speak it too.

use super::{record, Audio, Mode, Output, ResponseContext, SpeechCall, SpeechEvent, SpeechParser, SpeechProtocol};
use crate::audio::{self, keyed, token_flow, Usage};
use crate::error::AIError;
use crate::json::{get, get_f64, get_str, merge_records, Object};
use crate::route::media::{FrameKind, Identity, MediaBody, MediaFrame};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const PATH: &str = "/audio/speech";
/// `pcm` is raw 24 kHz, 16-bit signed little-endian mono samples without a header.
const PCM_SAMPLE_RATE: f64 = 24000.0;
const FORMATS: &[&str] = &["mp3", "opus", "aac", "flac", "wav", "pcm"];

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("openai-speech", "OpenAI Speech", "openai"));

/// `sse` is not supported for `tts-1` or `tts-1-hd`; those models stream the raw audio body instead.
static TTS1: Lazy<Regex> = Lazy::new(|| Regex::new(r"^tts-1(-hd)?(-|$)").unwrap());

fn supports_sse(model: &str) -> bool {
    !TTS1.is_match(model)
}

/// OpenAI's protocol rejects `language`; OpenCode's inference, which accepts it, drops it from the list.
pub struct Protocol {
    unsupported: &'static [&'static str],
}

/// OpenAI's own: `language` is unsupported.
pub fn protocol() -> Protocol {
    Protocol { unsupported: &["language"] }
}

/// OpenCode's inference: every common field is sent.
pub fn opencode_protocol() -> Protocol {
    Protocol { unsupported: &[] }
}

fn is_sse(body: &MediaBody) -> bool {
    body.json_value().and_then(|b| b.get("stream_format")).and_then(Value::as_str) == Some("sse")
}

fn put(out: &mut Object, key: &str, value: Option<Value>) {
    if let Some(v) = value {
        out.insert(key.into(), v);
    }
}

impl SpeechProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn unsupported(&self) -> &[&'static str] {
        self.unsupported
    }
    fn path(&self, _: &SpeechCall) -> String {
        PATH.into()
    }
    fn body(&self, call: &SpeechCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        // Not in `unsupported`: that list would also reject `timestamps: false`, which asks for nothing.
        if request.timestamps == Some(true) {
            return Err(IDENTITY.unsupported("media.timestamps", format!("{} does not return timestamps", IDENTITY.name)));
        }
        if let Some(format) = request.format.as_deref().filter(|f| !FORMATS.contains(f)) {
            return Err(IDENTITY.unsupported(
                "media.format",
                format!("{} supports the mp3, opus, aac, flac, wav, and pcm formats, not \"{format}\"", IDENTITY.name),
            ));
        }
        let mut base = Object::new();
        base.insert("model".into(), json!(request.model.id));
        base.insert("input".into(), json!(request.text));
        put(&mut base, "voice", request.voice.as_ref().map(|v| v.to_json()));
        put(&mut base, "instructions", request.instructions.as_ref().map(|v| json!(v)));
        put(&mut base, "response_format", request.format.as_ref().map(|v| json!(v)));
        put(&mut base, "speed", request.speed.map(crate::json::num));
        put(&mut base, "language", request.language.as_ref().map(|v| json!(v)));
        if call.mode == Mode::Stream && supports_sse(&request.model.id) {
            base.insert("stream_format".into(), json!("sse"));
        }
        let merged = merge_records(&[Some(&base), request.provider_options.as_ref(), request.body_overlay()]).unwrap_or_default();
        Ok(MediaBody::json(merged))
    }
    fn frames(&self, _: &SpeechCall, body: &MediaBody) -> FrameKind {
        if is_sse(body) { FrameKind::Sse } else { FrameKind::Raw }
    }
    fn parser(&self) -> Box<dyn SpeechParser> {
        Box::new(Parser::default())
    }
}

#[derive(Default)]
struct Parser {
    audio: Audio,
    done: bool,
    usage: Option<Usage>,
}

impl Parser {
    fn on_event(&mut self, frame: &str) -> Result<Vec<SpeechEvent>, AIError> {
        let event = record(&IDENTITY, frame)?;
        let invalid = || IDENTITY.frame_error(format!("{} sent an invalid stream event", IDENTITY.name), Some(frame.into()));
        match get_str(&event, "type") {
            None => Err(invalid()),
            Some("speech.audio.delta") => {
                let chunk = super::base64_field(&IDENTITY, get(&event, "audio"), frame)?;
                Ok(self.audio.delta(chunk))
            }
            Some("speech.audio.done") => {
                self.done = true;
                self.usage = match get(&event, "usage") {
                    None => None,
                    Some(Value::Object(usage)) => {
                        let count = |key: &str| get_f64(&Value::Object(usage.clone()), key);
                        let output = count("output_tokens");
                        Some(Usage {
                            input_tokens: count("input_tokens"),
                            output_tokens: output,
                            total_tokens: count("total_tokens"),
                            audio: token_flow(None, output),
                            native: Some(keyed("openai", Value::Object(usage.clone()))),
                            ..Default::default()
                        })
                    }
                    Some(_) => return Err(invalid()),
                };
                Ok(vec![])
            }
            // OpenAI may add stream event types; frames of other types are ignored.
            Some(_) => Ok(vec![]),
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
        if is_sse(context.body) && !self.done {
            return Err(AIError::incomplete_stream(&IDENTITY.id, "The provider response ended unexpectedly."));
        }
        // The sent body reflects provider-option and `http.body` overrides of `format`.
        let sent = context.body.json_value().and_then(|b| b.get("response_format")).and_then(Value::as_str);
        let format = sent.unwrap_or("mp3");
        let described = if format == "pcm" { audio::pcm("pcm_s16le", Some(PCM_SAMPLE_RATE), None) } else { audio::container(format, None) };
        self.audio.finish(&IDENTITY, Output { usage: self.usage.take(), ..Output::of(described) })
    }
}
