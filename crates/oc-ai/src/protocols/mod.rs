//! Wire protocols: request lowering and stream raising.

pub mod cloud_env;
pub mod lifecycle;
pub mod partial_json;
pub mod options;
pub mod shared;
pub mod tool_stream;

pub mod anthropic_messages;
pub mod bedrock_converse;
pub mod cohere_chat;
pub mod gemini;
pub mod google_interactions;
pub mod mistral_chat;
pub mod open_responses;
pub mod open_responses_channel;
pub mod openai_chat;
pub mod openai_chat_variants;
pub mod openai_freeform;
pub mod openai_responses;
pub mod responses_variants;

use crate::error::AIError;
use crate::route::framing::Frame;
use crate::types::{LLMEvent, LLMRequest};
use serde_json::Value;

/// Output of one parser step.
#[derive(Debug, Default)]
pub struct Step {
    pub events: Vec<LLMEvent>,
    /// The frame was terminal: stop consuming after it (`protocol.stream.terminal`).
    pub terminal: bool,
}

impl Step {
    pub fn events(events: Vec<LLMEvent>) -> Self {
        Self { events, terminal: false }
    }
    pub fn terminal(events: Vec<LLMEvent>) -> Self {
        Self { events, terminal: true }
    }
}

/// Streaming state machine for one response.
pub trait StreamParser: Send {
    /// Decode and handle one frame.
    fn step(&mut self, frame: &Frame) -> Result<Step, AIError>;
    /// Flush at end of the framed stream.
    fn on_halt(&mut self) -> Result<Vec<LLMEvent>, AIError> {
        Ok(vec![])
    }
    /// The transport starts another request for the same response (Gemini and Google Interactions continuation):
    /// the events that close the previous request's open blocks.
    fn next_request(&mut self) -> Result<Vec<LLMEvent>, AIError> {
        Ok(vec![])
    }
}

/// The semantic API contract of one model server family.
pub trait Protocol: Send + Sync {
    fn id(&self) -> &str;
    /// Lower the (compiled) request to the provider-native JSON body.
    fn body(&self, request: &LLMRequest) -> Result<Value, AIError>;
    /// Create the stream parser for one response.
    fn parser(&self, request: &LLMRequest) -> Box<dyn StreamParser>;
    /// Whether `body` lowers `Message::effort` markers.
    fn supports_effort_updates(&self, _request: &LLMRequest) -> bool {
        false
    }
    /// Tool schema sanitizer for every model on this protocol (`"gemini"`, `"moonshot"`).
    fn sanitizer(&self) -> Option<&'static str> {
        None
    }
    /// `nativeKeys` (2.6.4, #69839): the provider options this API types. `body` maps each to its own field or
    /// drops one it has no field for; [`with_native`] sends every other key as written. `None` for an API that
    /// reads its options itself (the AI SDK bridge), which sends nothing more.
    fn native_keys(&self) -> Option<Vec<&'static str>> {
        None
    }
    /// `nativeField`: the body field unknown provider options merge into, instead of the top level.
    fn native_field(&self) -> Option<&'static str> {
        None
    }
}

/// The typed provider options of each API family (`nativeKeys`, 2.6.4).
pub mod native_keys {
    /// Open Responses (`OpenResponsesOptions.Options`).
    pub const OPEN_RESPONSES: &[&str] = &[
        "store",
        "metadata",
        "safetyIdentifier",
        "streamOptions",
        "topLogprobs",
        "reasoningEffort",
        "reasoningSummary",
        "include",
        "textVerbosity",
        "serviceTier",
        "truncation",
        "allowedTools",
        "maxToolCalls",
        "parallelToolCalls",
    ];
    /// What Chat Completions adds to the Open Responses options.
    pub const OPENAI_CHAT: &[&str] = &["contextManagement", "reasoningMode", "reasoningContext"];
    /// What OpenAI Responses adds.
    pub const OPENAI_RESPONSES: &[&str] = &["reasoningMode", "reasoningContext", "contextManagement", "experimental"];
    pub const ANTHROPIC_MESSAGES: &[&str] = &[
        "contextManagement",
        "thinking",
        "effort",
        "service_tier",
        "serviceTier",
        "speed",
        "metadata",
        "container",
        "inference_geo",
        "inferenceGeo",
        "cache_control",
        "cacheControl",
        "output_config",
        "outputConfig",
    ];
    pub const BEDROCK_CONVERSE: &[&str] = &["thinking", "effort", "serviceTier", "outputFormat", "guardrail", "requestMetadata"];
    pub const COHERE_CHAT: &[&str] = &["thinking"];
    pub const GEMINI: &[&str] = &["cachedContent", "safetySettings", "serviceTier", "thinkingConfig"];
    pub const GOOGLE_INTERACTIONS: &[&str] =
        &["previousInteractionId", "store", "thinkingLevel", "thinkingSummaries", "serviceTier", "safetySettings"];
    pub const MISTRAL_CHAT: &[&str] = &[
        "safePrompt",
        "documentImageLimit",
        "documentPageLimit",
        "parallelToolCalls",
        "reasoningEffort",
        "promptMode",
        "promptCacheKey",
    ];

    /// The Chat Completions keys plus `extra`.
    pub fn chat(extra: &[&'static str]) -> Vec<&'static str> {
        join(&[OPEN_RESPONSES, OPENAI_CHAT, extra])
    }
    /// The Open Responses keys plus `extra`.
    pub fn responses(extra: &[&'static str]) -> Vec<&'static str> {
        join(&[OPEN_RESPONSES, extra])
    }
    pub fn join(parts: &[&[&'static str]]) -> Vec<&'static str> {
        parts.iter().flat_map(|p| p.iter().copied()).collect()
    }
}

/// `Protocol.withNative` (2.6.4, #69839): `body` with the request's untyped provider options merged under it; a
/// field `body` already has wins a collision, and nested records merge. Null options are left out, as upstream
/// leaves out undefined ones.
pub fn with_native(protocol: &dyn Protocol, request: &LLMRequest, body: Value) -> Value {
    let Some(typed) = protocol.native_keys() else { return body };
    let unknown: crate::json::Object = request
        .provider_options
        .iter()
        .flatten()
        .filter(|(key, value)| !value.is_null() && !typed.contains(&key.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if unknown.is_empty() {
        return body;
    }
    let Value::Object(record) = body else { return body };
    let merged = match protocol.native_field() {
        None => crate::json::merge_records(&[Some(&unknown), Some(&record)]).unwrap_or_default(),
        Some(field) => {
            let inner = record.get(field).and_then(Value::as_object);
            let nested = crate::json::merge_records(&[Some(&unknown), inner]).unwrap_or_default();
            let mut record = record;
            record.insert(field.to_string(), Value::Object(nested));
            record
        }
    };
    Value::Object(merged)
}

/// Lower a compiled request: the protocol's body, then [`with_native`] (`Protocol.withNative(protocol, request,
/// body.from(request))`).
pub fn lower(protocol: &dyn Protocol, request: &LLMRequest) -> Result<Value, AIError> {
    Ok(with_native(protocol, request, protocol.body(request)?))
}

/// `"<provider>/<api>"` label used in stream diagnostics (`label(model)`, 2.4.5 names the API, not the route).
pub fn route_label(request: &LLMRequest) -> String {
    format!("{}/{}", request.model.provider, request.model.route.api_name())
}

/// Decode a JSON text frame; failure → `Invalid <label> stream event`.
pub fn decode_json_frame(route: &str, label: &str, frame: &Frame) -> Result<Value, AIError> {
    match frame {
        Frame::Json(v) => Ok(v.clone()),
        Frame::Text(text) => serde_json::from_str::<Value>(text)
            .map_err(|e| AIError::invalid_output(route, format!("Invalid {label} stream event")).with_body(text.clone()).with_cause(e)),
    }
}
