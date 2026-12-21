//! `protocols/xai-speech.ts`: xAI's `/tts`, raw audio, or a JSON document with per-character times when
//! timestamps are asked for.

use super::{record, Audio, Output, ResponseContext, SpeechCall, SpeechEvent, SpeechParser, SpeechProtocol};
use crate::audio;
use crate::error::AIError;
use crate::json::{get, get_arr, merge_records, Object};
use crate::route::media::{FrameKind, Identity, MediaBody, MediaFrame};
use once_cell::sync::Lazy;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
pub const PATH: &str = "/tts";
/// xAI's default sample rate, which its PCM and WAV use unless `sampleRate` names another.
const DEFAULT_SAMPLE_RATE: f64 = 24000.0;
const CODECS: &[&str] = &["mp3", "wav", "pcm", "mulaw", "alaw"];

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("xai-speech", "xAI Speech", "xai"));

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

fn codec(call: &SpeechCall) -> Result<String, AIError> {
    let format = call.request.format.clone().unwrap_or_else(|| "mp3".into());
    if !CODECS.contains(&format.as_str()) {
        return Err(IDENTITY.unsupported(
            "media.format",
            format!("{} supports the mp3, wav, pcm, mulaw, and alaw formats, not \"{format}\"", IDENTITY.name),
        ));
    }
    Ok(format)
}

impl SpeechProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn unsupported(&self) -> &[&'static str] {
        &["instructions"]
    }
    fn path(&self, _: &SpeechCall) -> String {
        PATH.into()
    }
    fn body(&self, call: &SpeechCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        let native = request.options_without(&["sampleRate", "bitRate"]);
        let format = codec(call)?;
        let mut output = Object::new();
        output.insert("codec".into(), json!(format));
        output.insert("sample_rate".into(), request.option("sampleRate").cloned().unwrap_or(json!(DEFAULT_SAMPLE_RATE as u64)));
        if format == "mp3"
            && let Some(rate) = request.option("bitRate")
        {
            output.insert("bit_rate".into(), rate.clone());
        }
        let mut base = Object::new();
        base.insert("text".into(), json!(request.text));
        base.insert("voice_id".into(), json!(request.voice.as_ref().map(|v| v.id().to_string()).unwrap_or_else(|| "eve".into())));
        base.insert("language".into(), json!(request.language.clone().unwrap_or_else(|| "auto".into())));
        base.insert("output_format".into(), Value::Object(output));
        if let Some(speed) = request.speed {
            base.insert("speed".into(), crate::json::num(speed));
        }
        if request.timestamps == Some(true) {
            base.insert("with_timestamps".into(), json!(true));
        }
        let merged = merge_records(&[Some(&base), Some(&native), request.body_overlay()]).unwrap_or_default();
        Ok(MediaBody::json(merged))
    }
    fn frames(&self, call: &SpeechCall, _: &MediaBody) -> FrameKind {
        if call.request.timestamps == Some(true) { FrameKind::Document } else { FrameKind::Raw }
    }
    fn parser(&self) -> Box<dyn SpeechParser> {
        Box::new(Parser::default())
    }
}

#[derive(Default)]
struct Parser {
    audio: Audio,
}

impl Parser {
    fn on_document(&mut self, frame: &str) -> Result<Vec<SpeechEvent>, AIError> {
        let document = record(&IDENTITY, frame)?;
        let invalid = || IDENTITY.frame_error(format!("{} sent an invalid stream event", IDENTITY.name), Some(frame.into()));
        let chunk = super::base64_field(&IDENTITY, get(&document, "audio"), frame)?;
        let mut events = self.audio.delta(chunk);
        let Some(times) = get(&document, "audio_timestamps") else { return Ok(events) };
        let chars: Vec<String> = get_arr(times, "graph_chars")
            .ok_or_else(invalid)?
            .iter()
            .map(|c| c.as_str().map(String::from).ok_or_else(invalid))
            .collect::<Result<_, _>>()?;
        let pairs = get_arr(times, "graph_times").ok_or_else(invalid)?;
        let mut starts = Vec::new();
        let mut ends = Vec::new();
        for pair in pairs {
            let pair = pair.as_array().ok_or_else(invalid)?;
            starts.push(pair.first().and_then(Value::as_f64).unwrap_or(0.0));
            ends.push(pair.get(1).and_then(Value::as_f64).unwrap_or(0.0));
        }
        events.extend(super::timestamps(&chars, &starts, &ends));
        Ok(events)
    }
}

impl SpeechParser for Parser {
    fn step(&mut self, frame: MediaFrame) -> Result<Vec<SpeechEvent>, AIError> {
        match frame {
            MediaFrame::Bytes(chunk) => Ok(self.audio.delta(chunk)),
            MediaFrame::Text(text) => self.on_document(&text),
        }
    }
    fn finish(&mut self, context: &ResponseContext<'_>) -> Result<Vec<SpeechEvent>, AIError> {
        let format = codec(context.call)?;
        let rate = context.call.request.option_f64("sampleRate").unwrap_or(DEFAULT_SAMPLE_RATE);
        let encoding = match format.as_str() {
            "pcm" => Some("pcm_s16le"),
            "mulaw" => Some("pcm_mulaw"),
            "alaw" => Some("pcm_alaw"),
            _ => None,
        };
        let described = match encoding {
            Some(encoding) => audio::pcm(encoding, Some(rate), None),
            None => audio::container(&format, Some(rate)),
        };
        self.audio.finish(&IDENTITY, Output::of(described))
    }
}
