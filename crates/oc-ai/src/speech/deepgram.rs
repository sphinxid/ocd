//! `protocols/deepgram-speech.ts`: Deepgram's `/v1/speak`, raw audio with the model and format in the query.

use super::{Audio, Output, ResponseContext, SpeechCall, SpeechEvent, SpeechParser, SpeechProtocol};
use crate::audio;
use crate::error::AIError;
use crate::json::{merge_records, Object};
use crate::media::MediaInfo;
use crate::route::media::{FrameKind, Identity, MediaBody, MediaFrame};
use once_cell::sync::Lazy;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.deepgram.com";
pub const PATH: &str = "/v1/speak";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("deepgram-speech", "Deepgram", "deepgram"));

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

fn format_of(format: &str) -> Option<(&'static str, Option<&'static str>)> {
    Some(match format {
        "mp3" => ("mp3", None),
        "wav" => ("linear16", Some("wav")),
        "pcm" => ("linear16", Some("none")),
        "opus" => ("opus", None),
        "flac" => ("flac", None),
        "aac" => ("aac", None),
        _ => return None,
    })
}

/// The encoding and container: provider options win over the request's format.
fn audio_format(call: &SpeechCall) -> (Option<String>, Option<String>) {
    let request = &call.request;
    let format = request.format.as_deref().and_then(format_of);
    (
        request.option_str("encoding").map(String::from).or(format.map(|f| f.0.to_string())),
        request.option_str("container").map(String::from).or(format.and_then(|f| f.1.map(String::from))),
    )
}

/// `MediaInput.query`: scalars and scalar arrays only.
pub(crate) fn query(route: &str, values: &Object) -> Result<crate::route::media::Query, AIError> {
    let scalar = |v: &Value| matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_));
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => crate::json::js_string(other),
    };
    let mut out = crate::route::media::Query::new();
    for (key, value) in values {
        if value.is_null() {
            continue;
        }
        match value {
            v if scalar(v) => {
                out.insert(key.clone(), vec![text(v)]);
            }
            Value::Array(items) if items.iter().all(scalar) => {
                out.insert(key.clone(), items.iter().map(text).collect());
            }
            _ => return Err(crate::route::media::invalid_request(format!("{route} cannot send \"{key}\" as a query parameter"))),
        }
    }
    Ok(out)
}

impl SpeechProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn unsupported(&self) -> &[&'static str] {
        &["voice", "language", "instructions"]
    }
    fn path(&self, _: &SpeechCall) -> String {
        PATH.into()
    }
    fn body(&self, call: &SpeechCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        if request.timestamps == Some(true) {
            return Err(IDENTITY.unsupported("media.timestamps", format!("{} does not return timestamps", IDENTITY.name)));
        }
        if let Some(format) = request.format.as_deref()
            && format_of(format).is_none()
            && request.option("encoding").is_none()
        {
            return Err(IDENTITY.unsupported(
                "media.format",
                format!("{} has no encoding for format \"{format}\"; pass native.encoding", IDENTITY.name),
            ));
        }
        let mut values = request.options_without(&["encoding", "container", "sampleRate", "bitRate"]);
        values.insert("model".into(), json!(request.model.id));
        let (encoding, container) = audio_format(call);
        values.insert("encoding".into(), encoding.map(Value::from).unwrap_or(Value::Null));
        values.insert("container".into(), container.map(Value::from).unwrap_or(Value::Null));
        values.insert("sample_rate".into(), request.option("sampleRate").cloned().unwrap_or(Value::Null));
        values.insert("bit_rate".into(), request.option("bitRate").cloned().unwrap_or(Value::Null));
        values.insert("speed".into(), request.speed.map(crate::json::num).unwrap_or(Value::Null));
        let query = query(&IDENTITY.id, &values)?;
        let mut text = Object::new();
        text.insert("text".into(), json!(request.text));
        let body = merge_records(&[Some(&text), request.body_overlay()]).unwrap_or_default();
        Ok(MediaBody::Json { value: body, query: Some(query) })
    }
    fn frames(&self, _: &SpeechCall, _: &MediaBody) -> FrameKind {
        FrameKind::Raw
    }
    fn parser(&self) -> Box<dyn SpeechParser> {
        Box::new(Parser::default())
    }
}

#[derive(Default)]
struct Parser {
    audio: Audio,
}

impl SpeechParser for Parser {
    fn step(&mut self, frame: MediaFrame) -> Result<Vec<SpeechEvent>, AIError> {
        match frame {
            MediaFrame::Bytes(chunk) => Ok(self.audio.delta(chunk)),
            MediaFrame::Text(text) => Ok(self.audio.delta(text.into_bytes().into())),
        }
    }
    fn finish(&mut self, context: &ResponseContext<'_>) -> Result<Vec<SpeechEvent>, AIError> {
        let media_type = context.header("content-type").map(String::from);
        let (encoding, container) = audio_format(context.call);
        // Deepgram wraps raw encodings in WAV unless `container` is `none`, and defaults their sample rate per encoding.
        let headerless = match encoding.as_deref().unwrap_or("") {
            "linear16" => Some(("pcm_s16le", 24000.0)),
            "mulaw" => Some(("pcm_mulaw", 8000.0)),
            "alaw" => Some(("pcm_alaw", 8000.0)),
            _ => None,
        };
        let container = container.or(headerless.map(|_| "wav".to_string()));
        let described = match headerless {
            Some((pcm, default_rate)) if container.as_deref() == Some("none") => {
                let rate = audio::sample_rate(media_type.as_deref())
                    .or(context.call.request.option_f64("sampleRate"))
                    .unwrap_or(default_rate);
                audio::pcm(pcm, Some(rate), media_type.clone())
            }
            // Deepgram's default encoding is MP3; WAV is a container around any encoding.
            _ => {
                let format = if container.as_deref() == Some("wav") { "wav".to_string() } else { encoding.unwrap_or_else(|| "mp3".into()) };
                (media_type.clone(), MediaInfo { format: Some(format), ..Default::default() })
            }
        };
        let request_id = context.header("dg-request-id").map(String::from);
        let model_name = context.header("dg-model-name").map(String::from);
        let native = if request_id.is_none() && model_name.is_none() {
            None
        } else {
            let mut deepgram = Object::new();
            if let Some(id) = request_id {
                deepgram.insert("requestId".into(), json!(id));
            }
            if let Some(name) = model_name {
                deepgram.insert("modelName".into(), json!(name));
            }
            Some(crate::audio::keyed("deepgram", Value::Object(deepgram)))
        };
        self.audio.finish(
            &IDENTITY,
            Output { usage: super::header_usage("inputCharacters", context.header("dg-char-count")), native, ..Output::of(described) },
        )
    }
}
