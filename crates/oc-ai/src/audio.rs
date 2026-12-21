//! What the speech and transcription protocols share: the `Usage` they report (`schema/usage.ts` as these routes fill
//! it), and Gemini's `generateContent` chunk handling (`protocols/utils/gemini-generate-content.ts`).

use crate::error::{AIError, ErrorKind};
use crate::json::Object;
use serde::Serialize;
use serde_json::{json, Value};

/// `Usage` of a speech or transcription response: token counts, the USD the provider reported it charged, per-modality
/// meters (`{input: {tokens} | {seconds}, output: ...}`), experimental units, and the provider's own record.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub non_cached_input_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<f64>,
    /// USD the provider reported it charged (`cost: {usd, source: "provider"}`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native: Option<Object>,
}

/// `{ provider: value }`, the shape of `native` metadata.
pub fn keyed(provider: &str, value: Value) -> Object {
    let mut out = Object::new();
    out.insert(provider.into(), value);
    out
}

/// `ProviderShared.tokenFlow`: a missing or zero count gets no meter, so an unused modality leaves no entry.
pub fn token_flow(input: Option<f64>, output: Option<f64>) -> Option<Value> {
    let meter = |tokens: Option<f64>| tokens.filter(|t| *t > 0.0).map(|t| json!({ "tokens": crate::json::num(t) }));
    let (input, output) = (meter(input), meter(output));
    if input.is_none() && output.is_none() {
        return None;
    }
    let mut flow = Object::new();
    if let Some(i) = input {
        flow.insert("input".into(), i);
    }
    if let Some(o) = output {
        flow.insert("output".into(), o);
    }
    Some(Value::Object(flow))
}

/// A seconds meter on the input side (`{ audio: { input: { seconds } } }`).
pub fn input_seconds(seconds: f64) -> Value {
    json!({ "input": { "seconds": crate::json::num(seconds) } })
}

/// `ProviderShared.totalTokens`.
pub fn total_tokens(input: Option<f64>, output: Option<f64>, total: Option<f64>) -> Option<f64> {
    if total.is_some() {
        return total;
    }
    if input.is_none() && output.is_none() {
        return None;
    }
    Some(input.unwrap_or(0.0) + output.unwrap_or(0.0))
}

/// `Media.Info` for a container format (`SpeechStream.container`).
pub fn container(format: &str, sample_rate: Option<f64>) -> (Option<String>, crate::media::MediaInfo) {
    let media_type = match format {
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "opus" => Some("audio/ogg"),
        "aac" => Some("audio/aac"),
        "flac" => Some("audio/flac"),
        _ => None,
    };
    (media_type.map(String::from), crate::media::MediaInfo { format: Some(format.into()), sample_rate, ..Default::default() })
}

/// `Media.Info` for headerless PCM (`SpeechStream.pcm`): one channel, the encoding and its rate.
pub fn pcm(encoding: &str, sample_rate: Option<f64>, media_type: Option<String>) -> (Option<String>, crate::media::MediaInfo) {
    let default = match encoding {
        "pcm_mulaw" => "audio/mulaw",
        "pcm_alaw" => "audio/alaw",
        _ => "audio/pcm",
    };
    (
        Some(media_type.unwrap_or_else(|| default.into())),
        crate::media::MediaInfo {
            format: Some("pcm".into()),
            encoding: Some(encoding.into()),
            sample_rate,
            channels: Some(1.0),
            ..Default::default()
        },
    )
}

/// `SpeechStream.sampleRate`: the `rate=` parameter of a media type.
pub fn sample_rate(media_type: Option<&str>) -> Option<f64> {
    static RATE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| regex::Regex::new(r"(?i)rate=(\d+)").unwrap());
    RATE.captures(media_type?).and_then(|c| c[1].parse().ok())
}

/// Gemini's `generateContent` chunk handling, shared by Google speech and transcription.
pub mod gemini {
    use super::*;
    use crate::json::{get, get_arr, get_f64, get_obj, get_str};

    /// The first candidate's finish reason, if any.
    pub fn finish_reason(chunk: &Value) -> Option<&str> {
        get_arr(chunk, "candidates")?.first().and_then(|c| get_str(c, "finishReason"))
    }

    /// The first candidate's parts.
    pub fn parts(chunk: &Value) -> Vec<&Value> {
        get_arr(chunk, "candidates")
            .and_then(|c| c.first())
            .and_then(|c| get(c, "content"))
            .and_then(|c| get_arr(c, "parts"))
            .map(|p| p.iter().collect())
            .unwrap_or_default()
    }

    /// Metadata a stream accumulates across chunks (`GeminiGenerateContent.Metadata`).
    #[derive(Debug, Clone, Default)]
    pub struct Metadata {
        pub usage: Option<Object>,
        pub finish_reason: Option<String>,
        pub model_version: Option<String>,
        pub response_id: Option<String>,
    }

    impl Metadata {
        /// `track`: the latest of each field.
        pub fn track(&mut self, chunk: &Value) {
            if let Some(u) = get_obj(chunk, "usageMetadata") {
                self.usage = Some(u.clone());
            }
            if let Some(r) = finish_reason(chunk) {
                self.finish_reason = Some(r.into());
            }
            if let Some(v) = get_str(chunk, "modelVersion") {
                self.model_version = Some(v.into());
            }
            if let Some(v) = get_str(chunk, "responseId") {
                self.response_id = Some(v.into());
            }
        }

        /// `nativeMetadata`.
        pub fn native(&self) -> Object {
            let mut google = Object::new();
            if let Some(v) = &self.finish_reason {
                google.insert("finishReason".into(), json!(v));
            }
            if let Some(v) = &self.model_version {
                google.insert("modelVersion".into(), json!(v));
            }
            if let Some(v) = &self.response_id {
                google.insert("responseId".into(), json!(v));
            }
            keyed("google", Value::Object(google))
        }
    }

    /// `decodeFrame(chunk(...))`: a frame that is not a JSON object fails as an invalid stream event.
    pub fn decode(identity: &crate::route::media::Identity, frame: &str) -> Result<Value, AIError> {
        match serde_json::from_str::<Value>(frame) {
            Ok(value @ Value::Object(_)) => Ok(value),
            _ => Err(identity.frame_error(format!("{} sent an invalid stream event", identity.name), Some(frame.into()))),
        }
    }

    /// `blocked`: the prompt feedback's block reason fails the request as filtered content.
    pub fn blocked(name: &str, chunk: &Value, frame: &str) -> Option<AIError> {
        let feedback = get(chunk, "promptFeedback")?;
        let reason = get_str(feedback, "blockReason")?;
        let detail = get_str(feedback, "blockReasonMessage").map(|m| format!(": {m}")).unwrap_or_default();
        Some(AIError::new(ErrorKind::ContentPolicy, format!("{name} blocked the request ({reason}){detail}")).with_body(frame))
    }

    const CONTENT_FILTER_REASONS: &[&str] = &[
        "IMAGE_SAFETY",
        "RECITATION",
        "SAFETY",
        "BLOCKLIST",
        "PROHIBITED_CONTENT",
        "SPII",
        "MODEL_ARMOR",
        "IMAGE_PROHIBITED_CONTENT",
        "IMAGE_RECITATION",
        "LANGUAGE",
    ];

    /// `contentFiltered`: finish reasons for which Gemini stops output on safety or policy grounds.
    pub fn content_filtered(finish_reason: Option<&str>) -> bool {
        finish_reason.is_some_and(|r| CONTENT_FILTER_REASONS.contains(&r))
    }

    /// `stopped`: an answer cut off at a safety filter or at the output token limit is not a complete result, even
    /// when part of it already arrived. A transcript's text so far rides on the error's body; audio has none.
    pub fn stopped(identity: &crate::route::media::Identity, chunk: &Value, frame: &str) -> Option<AIError> {
        let name = &identity.name;
        let reason = finish_reason(chunk);
        if content_filtered(reason) {
            return Some(
                AIError::new(ErrorKind::ContentPolicy, format!("{name} withheld its output ({})", reason.unwrap_or_default())).with_body(frame),
            );
        }
        if reason == Some("MAX_TOKENS") {
            return Some(
                AIError::new(
                    ErrorKind::InvalidProviderOutput { classification: None, route: Some(identity.id.clone()) },
                    format!("{name} stopped at its output token limit (MAX_TOKENS)"),
                )
                .with_body(frame),
            );
        }
        None
    }

    fn count(usage: &Object, key: &str) -> Option<f64> {
        usage.get(key).and_then(Value::as_f64)
    }

    /// Gemini's per-modality counts (`promptTokensDetails`, `candidatesTokensDetails`), summed for one modality;
    /// malformed lists count as absent.
    fn modality_count(list: Option<&Value>, modality: &str) -> Option<f64> {
        let items = list?.as_array()?;
        if !items.iter().all(|i| get_str(i, "modality").is_some() && get(i, "tokenCount").is_none_or(Value::is_number)) {
            return None;
        }
        Some(
            items
                .iter()
                .filter(|i| get_str(i, "modality").is_some_and(|m| m.to_lowercase() == modality))
                .map(|i| get_f64(i, "tokenCount").unwrap_or(0.0))
                .sum(),
        )
    }

    /// `GeminiGenerateContent.usage` (2.6.4, #70200): prompt tokens include tool-use prompt tokens, output includes
    /// thoughts, and the per-modality counts become image, audio and video meters.
    pub fn usage(usage: Option<&Object>) -> Option<Usage> {
        let usage = usage?;
        let prompt = crate::protocols::shared::sum_tokens(&[
            count(usage, "promptTokenCount").map(|v| v as u64),
            count(usage, "toolUsePromptTokenCount").map(|v| v as u64),
        ])
        .map(|v| v as f64);
        let cached = count(usage, "cachedContentTokenCount");
        let thoughts = count(usage, "thoughtsTokenCount");
        let visible = count(usage, "candidatesTokenCount");
        let non_cached = match (prompt, cached) {
            (None, _) => None,
            (Some(p), None) => Some(p),
            (Some(p), Some(c)) => Some((p - c).max(0.0)),
        };
        let output = visible.map(|v| v + thoughts.unwrap_or(0.0));
        let flow = |modality: &str| {
            let input = modality_count(usage.get("promptTokensDetails"), modality);
            let output = modality_count(usage.get("candidatesTokensDetails"), modality);
            token_flow(input, output)
        };
        Some(Usage {
            input_tokens: prompt,
            output_tokens: output,
            non_cached_input_tokens: non_cached,
            cache_read_input_tokens: cached,
            reasoning_tokens: thoughts,
            total_tokens: total_tokens(prompt, output, count(usage, "totalTokenCount")),
            cost: usage.get("cost").and_then(Value::as_f64).filter(|c| *c >= 0.0),
            image: flow("image"),
            audio: flow("audio"),
            video: flow("video"),
            experimental: None,
            native: Some(keyed("google", Value::Object(usage.clone()))),
        })
    }

    /// `path`: `:streamGenerateContent?alt=sse` in stream mode, `:generateContent` otherwise.
    pub fn path(model: &str, stream: bool) -> String {
        if stream { format!("/models/{model}:streamGenerateContent?alt=sse") } else { format!("/models/{model}:generateContent") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_usage_counts_tool_prompts_thoughts_and_modalities() {
        let usage = json!({
            "promptTokenCount": 10,
            "toolUsePromptTokenCount": 5,
            "cachedContentTokenCount": 3,
            "candidatesTokenCount": 7,
            "thoughtsTokenCount": 2,
            "promptTokensDetails": [{ "modality": "AUDIO", "tokenCount": 8 }, { "modality": "TEXT", "tokenCount": 2 }],
            "candidatesTokensDetails": [{ "modality": "TEXT", "tokenCount": 7 }]
        });
        let usage = gemini::usage(usage.as_object()).unwrap();
        assert_eq!(usage.input_tokens, Some(15.0));
        assert_eq!(usage.output_tokens, Some(9.0));
        assert_eq!(usage.non_cached_input_tokens, Some(12.0));
        assert_eq!(usage.reasoning_tokens, Some(2.0));
        assert_eq!(usage.total_tokens, Some(24.0));
        assert_eq!(usage.audio, Some(json!({ "input": { "tokens": 8 } })));
        assert_eq!(usage.image, None);
    }
}
