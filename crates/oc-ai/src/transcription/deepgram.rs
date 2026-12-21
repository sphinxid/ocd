//! `protocols/deepgram-transcription.ts`: Deepgram's `/v1/listen`, the audio URL as JSON or inline audio as the raw
//! body, options in the query, answered with one document.

use super::{speaker_turns, InlineDecode, RouteKind, Segment, TranscriptionCall, TranscriptionProtocol, TranscriptionResponse, Word};
use crate::audio::{input_seconds, keyed, Usage};
use crate::error::AIError;
use crate::image::input::inline_bytes;
use crate::json::{get, get_arr, get_f64, get_str, merge_records, Object};
use crate::route::media::{invalid_request, Identity, MediaBody, MediaResponse};
use crate::speech::deepgram::query;
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.deepgram.com";
pub const PATH: &str = "/v1/listen";

static IDENTITY: Lazy<Identity> = Lazy::new(|| Identity::new("deepgram-transcription", "Deepgram", "deepgram"));

pub struct Protocol;

pub fn protocol() -> Protocol {
    Protocol
}

fn query_of(call: &TranscriptionCall) -> Result<crate::route::media::Query, AIError> {
    let request = &call.request;
    let mut base = Object::new();
    base.insert("model".into(), json!(request.model.id));
    base.insert("smart_format".into(), json!(true));
    if let Some(language) = &request.language {
        base.insert("language".into(), json!(language));
    }
    // Deepgram assumes English unless asked to detect, unlike the other routes' auto-detection.
    if request.language.is_none() {
        base.insert("detect_language".into(), json!(true));
    }
    // `diarize=true` is deprecated in favor of choosing a diarization model.
    if request.diarize == Some(true) {
        base.insert("diarize_model".into(), json!("latest"));
    }
    if request.diarize == Some(true) || request.timestamps.as_deref() == Some("segment") {
        base.insert("utterances".into(), json!(true));
    }
    let values = merge_records(&[Some(&base), request.provider_options.as_ref()]).unwrap_or_default();
    query(&IDENTITY.id, &values)
}

impl TranscriptionProtocol for Protocol {
    fn identity(&self) -> &Identity {
        &IDENTITY
    }
    fn unsupported(&self) -> &[&'static str] {
        &["prompt", "speakers"]
    }
    fn path(&self, _: &TranscriptionCall) -> String {
        PATH.into()
    }
    fn body(&self, call: &TranscriptionCall) -> Result<MediaBody, AIError> {
        let request = &call.request;
        if let Some(url) = request.audio.url_value() {
            let mut body = Object::new();
            body.insert("url".into(), json!(url));
            let body = merge_records(&[Some(&body), request.body_overlay()]).unwrap_or_default();
            return Ok(MediaBody::Json { value: body, query: Some(query_of(call)?) });
        }
        if request.body_overlay().is_some() {
            return Err(invalid_request(format!("{} sends inline audio as the raw body, so http.body cannot apply", IDENTITY.name)));
        }
        let audio = inline_bytes(&IDENTITY.id, &request.audio)?;
        Ok(MediaBody::Binary { value: audio, content_type: request.audio.media_type(), query: Some(query_of(call)?) })
    }
    fn kind(&self, _: &TranscriptionCall) -> RouteKind<'_> {
        RouteKind::Inline(self)
    }
}

#[derive(Deserialize)]
struct WordIn {
    word: String,
    start: f64,
    end: f64,
    confidence: Option<f64>,
    speaker: Option<f64>,
    punctuated_word: Option<String>,
}

fn speaker(value: Option<f64>) -> Option<String> {
    value.map(|v| crate::json::js_string(&crate::json::num(v)))
}

fn word_text(word: &WordIn) -> &str {
    word.punctuated_word.as_deref().unwrap_or(&word.word)
}

fn words(value: Option<&Value>) -> Result<Option<Vec<WordIn>>, ()> {
    match value {
        None => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|_| ()),
    }
}

impl InlineDecode for Protocol {
    fn decode(&self, response: &MediaResponse, _: &TranscriptionCall) -> Result<TranscriptionResponse, AIError> {
        let value: Value = IDENTITY.decode_json(response)?;
        let shape = || IDENTITY.invalid(response, format!("{} returned an invalid response", IDENTITY.name));
        let channels = get(&value, "results").and_then(|r| get_arr(r, "channels")).ok_or_else(shape)?;
        let channel = channels.first();
        let alternative = channel.and_then(|c| get_arr(c, "alternatives")).and_then(|a| a.first());
        let Some(alternative) = alternative else {
            return Err(IDENTITY.invalid(response, format!("{} returned no transcript", IDENTITY.name)));
        };
        let text = get_str(alternative, "transcript").ok_or_else(shape)?.to_string();
        let metadata = get(&value, "metadata");
        let duration = metadata.and_then(|m| get_f64(m, "duration"));
        let request_id = metadata.and_then(|m| get_str(m, "request_id")).map(String::from);
        // Utterances split on pauses, not speakers: the v2 diarizer labels a whole utterance with one speaker even when
        // its words change speaker, so segments split each utterance at speaker changes.
        let segments = match get(&value, "results").and_then(|r| get(r, "utterances")) {
            None => None,
            Some(list) => {
                let list = list.as_array().ok_or_else(shape)?;
                let mut out = Vec::new();
                for utterance in list {
                    let utterance_words = words(get(utterance, "words")).map_err(|_| shape())?.unwrap_or_default();
                    if utterance_words.is_empty() {
                        out.push(Segment {
                            text: get_str(utterance, "transcript").ok_or_else(shape)?.into(),
                            start_seconds: get_f64(utterance, "start").ok_or_else(shape)?,
                            end_seconds: get_f64(utterance, "end").ok_or_else(shape)?,
                            speaker: speaker(get_f64(utterance, "speaker")),
                        });
                        continue;
                    }
                    for turn in speaker_turns(&utterance_words, |w| w.speaker.map(f64::to_bits)) {
                        out.push(Segment {
                            text: turn.iter().map(|w| word_text(w)).collect::<Vec<_>>().join(" "),
                            start_seconds: turn[0].start,
                            end_seconds: turn[turn.len() - 1].end,
                            speaker: speaker(turn[0].speaker),
                        });
                    }
                }
                Some(out)
            }
        };
        let words = words(get(alternative, "words")).map_err(|_| shape())?.map(|items| {
            items
                .iter()
                .map(|w| Word {
                    text: word_text(w).into(),
                    start_seconds: w.start,
                    end_seconds: w.end,
                    speaker: speaker(w.speaker),
                    confidence: w.confidence,
                })
                .collect()
        });
        Ok(TranscriptionResponse {
            text,
            segments,
            words,
            language: channel.and_then(|c| get_str(c, "detected_language")).map(str::to_lowercase),
            duration_seconds: duration,
            usage: duration.map(|d| Usage { audio: Some(input_seconds(d)), ..Default::default() }),
            native: request_id.map(|id| keyed("deepgram", json!({ "requestId": id }))),
        })
    }
}
