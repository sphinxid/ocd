//! `protocols/elevenlabs-transcription.ts`: ElevenLabs `/v1/speech-to-text`, a multipart upload (or `source_url`)
//! answered with one document of word, spacing and audio-event tokens.

use super::{speaker_turns, InlineDecode, RouteKind, Segment, TranscriptionCall, TranscriptionProtocol, TranscriptionRequest, TranscriptionResponse, Word};
use crate::audio::{input_seconds, keyed, Usage};
use crate::error::AIError;
use crate::image::input::{append_fields, inline_bytes, RepeatArrays};
use crate::json::{merge_records, Object};
use crate::route::media::{FormData, Identity, MediaBody, MediaResponse};
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.elevenlabs.io";
pub const PATH: &str = "/v1/speech-to-text";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("elevenlabs-transcription", "ElevenLabs Transcription", "elevenlabs"));

const RESERVED_FORM_FIELDS: &[&str] = &["file", "cloud_storage_url", "source_url", "model_id", "language_code", "diarize", "num_speakers"];

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

/// Speaker turns are the only segments ElevenLabs can produce, and `num_speakers` only applies to diarization.
fn diarizes(request: &TranscriptionRequest) -> bool {
    request.diarize == Some(true) || request.timestamps.as_deref() == Some("segment") || request.speakers.is_some()
}

fn validate(request: &TranscriptionRequest, overlay: &Object) -> Result<(), AIError> {
    // Webhook requests return 202 with no transcript; the result arrives at a configured webhook instead.
    if overlay.get("webhook") == Some(&Value::Bool(true)) {
        return Err(IDENTITY.unsupported("transcription.webhook", format!("{} does not deliver to webhooks", IDENTITY.name)));
    }
    // Separate multichannel output replaces the transcript with one transcript per channel.
    if overlay.get("use_multi_channel") == Some(&Value::Bool(true))
        && overlay.get("multichannel_output_style").and_then(Value::as_str) != Some("combined")
    {
        return Err(IDENTITY.unsupported(
            "transcription.multichannel",
            format!("{} returns a single transcript; set multichannel_output_style: \"combined\" to merge channels", IDENTITY.name),
        ));
    }
    if overlay.get("timestamps_granularity").and_then(Value::as_str) == Some("none")
        && (request.timestamps.as_deref() == Some("word") || diarizes(request))
    {
        return Err(IDENTITY.unsupported(
            "media.timestamps",
            format!("{} cannot return word timestamps or speaker turns with timestamps_granularity: \"none\"", IDENTITY.name),
        ));
    }
    Ok(())
}

impl TranscriptionProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn unsupported(&self) -> &[&'static str] {
        &["prompt"]
    }
    fn path(&self, _: &TranscriptionCall) -> String {
        PATH.into()
    }
    fn body(&self, call: &TranscriptionCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        let overlay = merge_records(&[request.provider_options.as_ref(), request.body_overlay()]).unwrap_or_default();
        validate(request, &overlay)?;
        let mut form = FormData::new();
        let url = request.audio.url_value().map(String::from);
        if url.is_none() {
            let media_type = request.audio.media_type();
            let name = oc_util::media_type::media_type_extension(&media_type).map(|e| format!("audio.{e}")).unwrap_or_else(|| "audio".into());
            let audio = inline_bytes(&IDENTITY.id, &request.audio)?;
            form.append_file("file", audio, media_type, name);
        }
        let mut fields = Object::new();
        fields.insert("model_id".into(), json!(request.model.id));
        // `cloud_storage_url` is deprecated in favor of `source_url`, which accepts any hosted audio or video URL.
        if let Some(url) = url {
            fields.insert("source_url".into(), json!(url));
        }
        if let Some(language) = &request.language {
            fields.insert("language_code".into(), json!(language));
        }
        if diarizes(request) {
            fields.insert("diarize".into(), json!(true));
        }
        if let Some(speakers) = request.speakers {
            fields.insert("num_speakers".into(), json!(speakers));
        }
        append_fields(&mut form, &fields, Some(&overlay), RESERVED_FORM_FIELDS, Some(RepeatArrays::Key));
        Ok(MediaBody::Multipart(form))
    }
    fn kind(&self, _: &TranscriptionCall) -> RouteKind<'_> {
        RouteKind::Inline(self)
    }
}

/// `type` is `word`, `spacing` (the whitespace between words), or `audio_event` (`(laughter)`).
#[derive(Deserialize)]
struct Token {
    text: String,
    #[serde(rename = "type")]
    kind: String,
    start: Option<f64>,
    end: Option<f64>,
    speaker_id: Option<String>,
    logprob: Option<f64>,
}

impl Token {
    fn timed(&self) -> Option<(f64, f64)> {
        if self.kind != "word" {
            return None;
        }
        Some((self.start?, self.end?))
    }
}

#[derive(Deserialize)]
struct Transcript {
    language_code: Option<String>,
    text: String,
    words: Option<Vec<Token>>,
    transcription_id: Option<String>,
    audio_duration_secs: Option<f64>,
}

/// Turn text keeps the provider's own spacing tokens, so languages written without spaces are not re-spaced.
fn turns(tokens: &[Token]) -> Vec<Segment> {
    let spoken: Vec<&Token> = tokens.iter().filter(|t| t.kind == "word" || t.kind == "spacing").collect();
    speaker_turns(&spoken, |t| t.speaker_id.clone())
        .into_iter()
        .filter_map(|turn| {
            let timed: Vec<(f64, f64)> = turn.iter().filter_map(|t| t.timed()).collect();
            let (first, last) = (timed.first()?, timed.last()?);
            Some(Segment {
                text: turn.iter().map(|t| t.text.as_str()).collect::<String>().trim().to_string(),
                start_seconds: first.0,
                end_seconds: last.1,
                speaker: turn[0].speaker_id.clone(),
            })
        })
        .collect()
}

impl InlineDecode for Protocol {
    fn decode(&self, response: &MediaResponse, call: &TranscriptionCall) -> Result<TranscriptionResponse, AIError> {
        let transcript: Transcript = IDENTITY.decode_json(response)?;
        let tokens = transcript.words.unwrap_or_default();
        let duration = transcript.audio_duration_secs;
        let words = tokens
            .iter()
            .filter_map(|t| {
                let (start, end) = t.timed()?;
                Some(Word {
                    text: t.text.clone(),
                    start_seconds: start,
                    end_seconds: end,
                    speaker: t.speaker_id.clone(),
                    confidence: t.logprob.map(f64::exp),
                })
            })
            .collect();
        Ok(TranscriptionResponse {
            text: transcript.text,
            segments: diarizes(&call.request).then(|| turns(&tokens)),
            words: Some(words),
            language: transcript.language_code.map(|l| l.to_lowercase()),
            duration_seconds: duration,
            usage: duration.map(|d| Usage { audio: Some(input_seconds(d)), ..Default::default() }),
            native: transcript.transcription_id.map(|id| keyed("elevenlabs", json!({ "transcriptionId": id }))),
        })
    }
}
