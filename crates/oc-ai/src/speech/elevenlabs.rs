//! `protocols/elevenlabs-speech.ts`: ElevenLabs `text-to-speech/{voice}` (`/stream`, `/with-timestamps`), raw
//! audio or base64 records with character alignment.

use super::{record, Audio, Mode, Output, ResponseContext, SpeechCall, SpeechEvent, SpeechParser, SpeechProtocol};
use crate::audio;
use crate::error::AIError;
use crate::json::{get, merge_records, Object};
use crate::route::media::{invalid_request, FrameKind, Identity, MediaBody, MediaFrame};
use once_cell::sync::Lazy;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.elevenlabs.io";
pub const PATH: &str = "/v1/text-to-speech";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("elevenlabs-speech", "ElevenLabs", "elevenlabs"));

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

/// The output format: `outputFormat`, else the default for the request's format. WAV is served only by the
/// non-streaming endpoints.
fn output_format(call: &SpeechCall) -> Result<String, AIError> {
    let request = &call.request;
    let default = match request.format.as_deref().unwrap_or("mp3") {
        "mp3" => Some("mp3_44100_128"),
        "pcm" => Some("pcm_24000"),
        "wav" => Some("wav_24000"),
        "opus" => Some("opus_48000_64"),
        _ => None,
    };
    let Some(format) = request.option_str("outputFormat").map(String::from).or(default.map(String::from)) else {
        return Err(IDENTITY.unsupported(
            "media.format",
            format!(
                "{} has no default output format for \"{}\"; pass native.outputFormat",
                IDENTITY.name,
                request.format.clone().unwrap_or_default()
            ),
        ));
    };
    if call.mode == Mode::Stream && format.starts_with("wav_") {
        return Err(IDENTITY.unsupported(
            "media.format",
            format!("{} streams mp3, pcm, opus, ulaw, and alaw but not \"{format}\"; use generate for WAV", IDENTITY.name),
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
    fn path(&self, call: &SpeechCall) -> String {
        let voice = call.request.voice.as_ref().map(|v| v.id().to_string()).unwrap_or_default();
        format!(
            "{PATH}/{}{}{}",
            crate::protocols::bedrock_converse::sigv4::encode_uri_component(&voice),
            if call.mode == Mode::Stream { "/stream" } else { "" },
            if call.request.timestamps == Some(true) { "/with-timestamps" } else { "" }
        )
    }
    fn body(&self, call: &SpeechCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        if request.voice.is_none() {
            return Err(invalid_request(format!("{} requires a voice id; pass it as `voice`", IDENTITY.name)));
        }
        let native = request.options_without(&["outputFormat"]);
        let mut base = Object::new();
        base.insert("text".into(), json!(request.text));
        base.insert("model_id".into(), json!(request.model.id));
        if let Some(language) = &request.language {
            base.insert("language_code".into(), json!(language));
        }
        if let Some(speed) = request.speed {
            base.insert("voice_settings".into(), json!({ "speed": crate::json::num(speed) }));
        }
        let merged = merge_records(&[Some(&base), Some(&native), request.body_overlay()]).unwrap_or_default();
        let mut query = crate::route::media::Query::new();
        query.insert("output_format".into(), vec![output_format(call)?]);
        Ok(MediaBody::Json { value: merged, query: Some(query) })
    }
    fn frames(&self, call: &SpeechCall, _: &MediaBody) -> FrameKind {
        match (call.request.timestamps == Some(true), call.mode) {
            (false, _) => FrameKind::Raw,
            (true, Mode::Stream) => FrameKind::Lines,
            (true, Mode::Generate) => FrameKind::Document,
        }
    }
    fn parser(&self) -> Box<dyn SpeechParser> {
        Box::new(Parser::default())
    }
}

#[derive(Default)]
struct Parser {
    audio: Audio,
}

fn numbers(value: Option<&Value>) -> Option<Vec<f64>> {
    value?.as_array()?.iter().map(Value::as_f64).collect()
}

impl Parser {
    fn on_record(&mut self, frame: &str) -> Result<Vec<SpeechEvent>, AIError> {
        let item = record(&IDENTITY, frame)?;
        let invalid = || IDENTITY.frame_error(format!("{} sent an invalid stream event", IDENTITY.name), Some(frame.into()));
        let chunk = super::base64_field(&IDENTITY, get(&item, "audio_base64"), frame)?;
        let mut events = self.audio.delta(chunk);
        match get(&item, "alignment") {
            None | Some(Value::Null) => {}
            Some(alignment) => {
                let characters: Vec<String> = get(alignment, "characters")
                    .and_then(Value::as_array)
                    .and_then(|a| a.iter().map(|c| c.as_str().map(String::from)).collect())
                    .ok_or_else(invalid)?;
                let starts = numbers(get(alignment, "character_start_times_seconds")).ok_or_else(invalid)?;
                let ends = numbers(get(alignment, "character_end_times_seconds")).ok_or_else(invalid)?;
                events.extend(super::timestamps(&characters, &starts, &ends));
            }
        }
        Ok(events)
    }
}

/// `describeOutput`: `codec_rate[_bitrate]`.
fn describe(format: &str) -> (Option<String>, crate::media::MediaInfo) {
    let mut parts = format.split('_');
    let codec = parts.next().unwrap_or(format);
    let rate = parts.next().map(|r| r.parse::<f64>().unwrap_or(f64::NAN));
    let encoding = match codec {
        "pcm" => Some("pcm_s16le"),
        "ulaw" => Some("pcm_mulaw"),
        "alaw" => Some("pcm_alaw"),
        _ => None,
    };
    match encoding {
        Some(encoding) => audio::pcm(encoding, rate, None),
        None => audio::container(codec, rate),
    }
}

impl SpeechParser for Parser {
    fn step(&mut self, frame: MediaFrame) -> Result<Vec<SpeechEvent>, AIError> {
        match frame {
            MediaFrame::Bytes(chunk) => Ok(self.audio.delta(chunk)),
            MediaFrame::Text(text) => self.on_record(&text),
        }
    }
    fn finish(&mut self, context: &ResponseContext<'_>) -> Result<Vec<SpeechEvent>, AIError> {
        let described = describe(&output_format(context.call)?);
        let request_id = context.header("request-id").map(String::from);
        self.audio.finish(
            &IDENTITY,
            Output {
                // `character-cost` is billed credits, not a character count.
                usage: super::header_usage("planCredits", context.header("character-cost")),
                native: request_id.map(|id| crate::audio::keyed("elevenlabs", json!({ "requestId": id }))),
                ..Output::of(described)
            },
        )
    }
}
