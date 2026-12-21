//! `protocols/google-speech.ts`: Gemini TTS models over `generateContent` (one document) or
//! `streamGenerateContent?alt=sse`, with the audio in `inlineData` parts.

use super::{record, Audio, Mode, Output, ResponseContext, SpeechCall, SpeechEvent, SpeechParser, SpeechProtocol};
use crate::audio::{self, gemini};
use crate::error::AIError;
use crate::json::{get, get_str, merge_records, Object};
use crate::route::media::{FrameKind, Identity, MediaBody, MediaFrame};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEFAULT_SAMPLE_RATE: f64 = 24000.0;

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("google-speech", "Google Speech", "google"));
static GEMINI_38_TTS: Lazy<Regex> = Lazy::new(|| Regex::new(r"^gemini-3\.8-.*-tts(?:-|$)").unwrap());

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

impl SpeechProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn unsupported(&self) -> &[&'static str] {
        &["instructions", "speed"]
    }
    fn path(&self, call: &SpeechCall) -> String {
        gemini::path(&call.request.model.id, call.mode == Mode::Stream)
    }
    fn body(&self, call: &SpeechCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        if request.timestamps == Some(true) {
            return Err(IDENTITY.unsupported("media.timestamps", format!("{} does not return timestamps", IDENTITY.name)));
        }
        if request.format.as_deref() == Some("pcm") && call.mode == Mode::Generate && GEMINI_38_TTS.is_match(&request.model.id) {
            return Err(IDENTITY.unsupported(
                "media.format",
                format!("{} returns WAV by default for Gemini 3.8 TTS unary requests; omit the format to accept it", IDENTITY.name),
            ));
        }
        if request.format.as_deref().is_some_and(|f| f != "pcm") {
            return Err(IDENTITY.unsupported(
                "media.format",
                format!("{} only accepts raw PCM as an explicit format; omit it to accept the provider's default output", IDENTITY.name),
            ));
        }
        let mut speech = Object::new();
        if let Some(voice) = &request.voice {
            speech.insert("voiceConfig".into(), json!({ "prebuiltVoiceConfig": { "voiceName": voice.id() } }));
        }
        if let Some(language) = &request.language {
            speech.insert("languageCode".into(), json!(language));
        }
        let mut config = Object::new();
        config.insert("responseModalities".into(), json!(["AUDIO"]));
        config.insert("speechConfig".into(), Value::Object(speech));
        let config = merge_records(&[Some(&config), request.provider_options.as_ref()]).unwrap_or_default();
        let mut body = Object::new();
        body.insert("contents".into(), json!([{ "role": "user", "parts": [{ "text": request.text }] }]));
        body.insert("generationConfig".into(), Value::Object(config));
        Ok(MediaBody::json(merge_records(&[Some(&body), request.body_overlay()]).unwrap_or_default()))
    }
    fn frames(&self, call: &SpeechCall, _: &MediaBody) -> FrameKind {
        // `generateContent` answers with one document shaped exactly like a streamed chunk.
        if call.mode == Mode::Stream { FrameKind::Sse } else { FrameKind::Document }
    }
    fn parser(&self) -> Box<dyn SpeechParser> {
        Box::new(Parser::default())
    }
}

#[derive(Default)]
struct Parser {
    audio: Audio,
    metadata: gemini::Metadata,
    mime_type: Option<String>,
}

impl SpeechParser for Parser {
    fn step(&mut self, frame: MediaFrame) -> Result<Vec<SpeechEvent>, AIError> {
        let frame = match frame {
            MediaFrame::Text(text) => text,
            MediaFrame::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        };
        let chunk = record(&IDENTITY, &frame)?;
        if let Some(error) = gemini::blocked(&IDENTITY.name, &chunk, &frame) {
            return Err(error);
        }
        let mut inline = Vec::new();
        for part in gemini::parts(&chunk) {
            let Some(data) = get(part, "inlineData") else { continue };
            let mime = get_str(data, "mimeType")
                .ok_or_else(|| IDENTITY.frame_error(format!("{} sent an invalid stream event", IDENTITY.name), Some(frame.clone())))?;
            let bytes = super::base64_field(&IDENTITY, get(data, "data"), &frame)?;
            inline.push((mime.to_string(), bytes));
        }
        self.metadata.track(&chunk);
        if self.mime_type.is_none() {
            self.mime_type = inline.first().map(|(m, _)| m.clone());
        }
        let events = inline.into_iter().flat_map(|(_, bytes)| self.audio.delta(bytes)).collect();
        if let Some(error) = gemini::stopped(&IDENTITY, &chunk, &frame) {
            return Err(error);
        }
        Ok(events)
    }
    fn finish(&mut self, context: &ResponseContext<'_>) -> Result<Vec<SpeechEvent>, AIError> {
        let Some(reason) = self.metadata.finish_reason.clone() else {
            return Err(AIError::incomplete_stream(&IDENTITY.id, "The provider response ended unexpectedly."));
        };
        let rate = audio::sample_rate(self.mime_type.as_deref()).unwrap_or(DEFAULT_SAMPLE_RATE);
        let wav = self.mime_type.as_deref().and_then(|m| m.split(';').next()).map(|m| m.trim().to_lowercase()).as_deref() == Some("audio/wav");
        let described = if wav {
            audio::container("wav", Some(rate))
        } else {
            let declared = self.mime_type.clone().unwrap_or_else(|| format!("audio/L16;codec=pcm;rate={rate}"));
            audio::pcm("pcm_s16le", Some(rate), Some(declared))
        };
        if context.call.request.format.as_deref() == Some("pcm") && described.1.format.as_deref() != Some("pcm") {
            return Err(IDENTITY.frame_error(
                format!("Google Speech returned {} instead of the requested raw PCM", described.1.format.clone().unwrap_or_default()),
                None,
            ));
        }
        self.audio.finish(
            &IDENTITY,
            Output {
                usage: gemini::usage(self.metadata.usage.as_ref()),
                native: Some(self.metadata.native()),
                detail: Some(format!("finish reason: {reason}")),
                ..Output::of(described)
            },
        )
    }
}
