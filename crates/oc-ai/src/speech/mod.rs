//! Speech (`packages/ai/src/speech.ts`, the `stream` media route of `route/media.ts`, and
//! `protocols/utils/speech-stream.ts`).
//!
//! A [`SpeechModel`] carries one streamed protocol (`openai-speech`, `google-speech`, `xai-speech`,
//! `elevenlabs-speech`, `deepgram-speech`, `cartesia-speech`) composed with an endpoint, auth and deployment headers.
//! [`open`] submits a request and hands back its events as the response arrives, the call core's `Generate.speech`
//! makes; [`generate`] runs the same request in `generate` mode and folds the events into one [`SpeechResponse`].

pub mod cartesia;
pub mod deepgram;
pub mod elevenlabs;
pub mod google;
pub mod openai;
pub mod xai;

use crate::audio::Usage;
use crate::error::{AIError, HttpContext};
use crate::json::{merge_records, Object};
use crate::media::{MediaAsset, MediaInfo};
use crate::route::auth::Auth;
use crate::route::media::{self, Deployment, FrameKind, Identity, MediaBody, MediaEndpoint, MediaFrame, MediaPath};
use crate::types::HttpOptions;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::StreamExt;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// `Speech.Voice`: a provider-native name or voice id, or `{ id }` for an OpenAI custom voice.
#[derive(Debug, Clone, PartialEq)]
pub enum Voice {
    Name(String),
    Custom { id: String },
}

impl Voice {
    /// `SpeechStream.voiceID`.
    pub fn id(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Custom { id } => id,
        }
    }
    /// The voice as JSON: a string, or `{ "id": ... }`.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Name(name) => json!(name),
            Self::Custom { id } => json!({ "id": id }),
        }
    }
}

/// `MediaProtocol.Mode`: `stream` hands back events as they arrive; `generate` collects them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Stream,
    Generate,
}

/// `Speech.Request` after `Speech.request(...)`.
#[derive(Clone)]
pub struct SpeechRequest {
    pub model: SpeechModel,
    pub text: String,
    pub voice: Option<Voice>,
    /// `mp3`, `wav`, `pcm`, `opus`, `aac`, `flac`, or a provider's own.
    pub format: Option<String>,
    pub speed: Option<f64>,
    pub language: Option<String>,
    pub instructions: Option<String>,
    pub timestamps: Option<bool>,
    pub provider_options: Option<Object>,
    pub http: Option<HttpOptions>,
}

impl SpeechRequest {
    pub fn new(model: SpeechModel, text: impl Into<String>) -> Self {
        Self {
            model,
            text: text.into(),
            voice: None,
            format: None,
            speed: None,
            language: None,
            instructions: None,
            timestamps: None,
            provider_options: None,
            http: None,
        }
    }
    pub fn option(&self, key: &str) -> Option<&Value> {
        self.provider_options.as_ref()?.get(key).filter(|v| !v.is_null())
    }
    pub fn option_f64(&self, key: &str) -> Option<f64> {
        self.option(key).and_then(Value::as_f64)
    }
    pub fn option_str(&self, key: &str) -> Option<&str> {
        self.option(key).and_then(Value::as_str)
    }
    /// The provider options without the keys a protocol maps to fields of its own.
    pub fn options_without(&self, keys: &[&str]) -> Object {
        self.provider_options
            .as_ref()
            .map(|o| o.iter().filter(|(k, _)| !keys.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    }
    /// The `http.body` overlay.
    pub fn body_overlay(&self) -> Option<&Object> {
        self.http.as_ref().and_then(|h| h.body.as_ref())
    }
}

/// `MediaProtocol.Addressed<Request>`: the request with the model's overlays merged, and the mode it is sent in.
#[derive(Clone)]
pub struct SpeechCall {
    pub request: SpeechRequest,
    pub mode: Mode,
}

/// `Speech.Timestamp`: characters on ElevenLabs and xAI, words on Cartesia.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Timestamp {
    pub text: String,
    pub start_seconds: f64,
    pub end_seconds: f64,
}

/// `Speech.Event`.
#[derive(Debug, Clone, PartialEq)]
pub enum SpeechEvent {
    AudioDelta(Bytes),
    Timestamps(Vec<Timestamp>),
    /// `audio` is every delta concatenated.
    Finish { audio: MediaAsset, usage: Option<Usage>, native: Option<Object> },
}

/// `Speech.Response`.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechResponse {
    pub audio: MediaAsset,
    pub timestamps: Option<Vec<Timestamp>>,
    pub usage: Option<Usage>,
    pub native: Option<Object>,
}

/// `MediaProtocol.ResponseContext`: what `finish` reads besides its state.
pub struct ResponseContext<'a> {
    pub call: &'a SpeechCall,
    pub body: &'a MediaBody,
    pub http: &'a HttpContext,
}

impl ResponseContext<'_> {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.http.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

/// One streamed speech protocol (`MediaProtocol.Streamed`).
pub trait SpeechProtocol: Send + Sync {
    fn identity(&self) -> &Identity;
    /// Common request fields this protocol cannot lower; the route rejects them before `body` runs.
    fn unsupported(&self) -> &[&'static str] {
        &[]
    }
    /// The endpoint path (Gemini's names the model and mode, ElevenLabs' the voice).
    fn path(&self, call: &SpeechCall) -> String;
    fn body(&self, call: &SpeechCall) -> Result<MediaBody, AIError>;
    /// How the response body is framed.
    fn frames(&self, call: &SpeechCall, body: &MediaBody) -> FrameKind;
    /// Parser state, fresh for each response.
    fn parser(&self) -> Box<dyn SpeechParser>;
    /// Headers the protocol sends on every call (`Cartesia-Version`); deployment headers win.
    fn headers(&self) -> Option<IndexMap<String, String>> {
        None
    }
}

/// One response's parser: `step` per frame, then `finish` emits exactly one terminal event or fails.
pub trait SpeechParser: Send {
    fn step(&mut self, frame: MediaFrame) -> Result<Vec<SpeechEvent>, AIError>;
    fn finish(&mut self, context: &ResponseContext<'_>) -> Result<Vec<SpeechEvent>, AIError>;
}

/// `SpeechStream.Audio`: the chunks so far.
#[derive(Debug, Default)]
pub struct Audio {
    chunks: Vec<Bytes>,
}

/// What [`Audio::finish`] describes the clip with.
#[derive(Debug, Default)]
pub struct Output {
    pub media_type: Option<String>,
    pub info: MediaInfo,
    pub usage: Option<Usage>,
    pub native: Option<Object>,
    pub detail: Option<String>,
}

impl Output {
    pub fn of((media_type, info): (Option<String>, MediaInfo)) -> Self {
        Self { media_type, info, ..Default::default() }
    }
}

impl Audio {
    /// `SpeechStream.delta`: empty chunks (keep-alive records) emit nothing.
    pub fn delta(&mut self, chunk: Bytes) -> Vec<SpeechEvent> {
        if chunk.is_empty() {
            return vec![];
        }
        self.chunks.push(chunk.clone());
        vec![SpeechEvent::AudioDelta(chunk)]
    }

    /// `SpeechStream.finish`: a declared media type wins over sniffing, since headerless PCM can start with bytes
    /// that look like an MPEG frame sync.
    pub fn finish(&self, identity: &Identity, output: Output) -> Result<Vec<SpeechEvent>, AIError> {
        if self.chunks.is_empty() {
            let detail = output.detail.map(|d| format!(" ({d})")).unwrap_or_default();
            return Err(identity.frame_error(format!("The provider returned no audio{detail}"), None));
        }
        let data: Vec<u8> = self.chunks.iter().flat_map(|c| c.iter().copied()).collect();
        let mut audio = MediaAsset::bytes(data, output.media_type.as_deref());
        audio.info = Some(output.info);
        Ok(vec![SpeechEvent::Finish { audio, usage: output.usage, native: output.native }])
    }
}

/// `SpeechStream.timestamps`.
pub fn timestamps(texts: &[String], starts: &[f64], ends: &[f64]) -> Vec<SpeechEvent> {
    if texts.is_empty() {
        return vec![];
    }
    vec![SpeechEvent::Timestamps(
        texts
            .iter()
            .enumerate()
            .map(|(i, text)| Timestamp {
                text: text.clone(),
                start_seconds: starts.get(i).copied().unwrap_or(0.0),
                end_seconds: ends.get(i).copied().unwrap_or(0.0),
            })
            .collect(),
    )]
}

/// `SpeechStream.headerUsage`: a non-negative number in a response header, as an experimental unit.
pub fn header_usage(unit: &str, value: Option<&str>) -> Option<Usage> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let amount: f64 = trimmed.parse().ok()?;
    if !amount.is_finite() || amount < 0.0 {
        return None;
    }
    let mut experimental = Object::new();
    experimental.insert(unit.into(), crate::json::num(amount));
    Some(Usage { experimental: Some(experimental), ..Default::default() })
}

/// Decode a base64 field of a stream record, failing as an invalid stream event.
pub(crate) fn base64_field(identity: &Identity, value: Option<&Value>, frame: &str) -> Result<Bytes, AIError> {
    use base64::Engine;
    let invalid = || identity.frame_error(format!("{} sent an invalid stream event", identity.name), Some(frame.into()));
    let text = value.and_then(Value::as_str).ok_or_else(invalid)?;
    base64::engine::general_purpose::STANDARD.decode(text).map(Bytes::from).map_err(|_| invalid())
}

/// Parse a stream record as a JSON object, failing as an invalid stream event.
pub(crate) fn record(identity: &Identity, frame: &str) -> Result<Value, AIError> {
    match serde_json::from_str::<Value>(frame) {
        Ok(value @ Value::Object(_)) => Ok(value),
        _ => Err(identity.frame_error(format!("{} sent an invalid stream event", identity.name), Some(frame.into()))),
    }
}

/// A protocol composed with one deployment (`MediaRoute.stream` via `composeRoute`).
pub struct SpeechRoute {
    pub protocol: Arc<dyn SpeechProtocol>,
    /// `route.protocol.provider`: the protocol's own, or the host a factory attributes models to.
    pub provider: String,
    pub base_url: Option<String>,
    pub auth: Arc<dyn Auth>,
    /// The protocol's headers with the deployment's on top.
    pub headers: Option<IndexMap<String, String>>,
}

/// `SpeechModel`: ids, the configured route and deployment overlays.
#[derive(Clone)]
pub struct SpeechModel {
    pub id: String,
    pub provider: String,
    pub route: Arc<SpeechRoute>,
    pub http: Option<HttpOptions>,
    /// Defaults under each request's provider options.
    pub provider_options: Option<Object>,
}

impl std::fmt::Debug for SpeechModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpeechModel")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("route", &self.route.protocol.identity().id)
            .finish()
    }
}

/// Merge protocol headers under deployment headers.
pub(crate) fn merged_headers(protocol: Option<IndexMap<String, String>>, deployment: &Option<IndexMap<String, String>>) -> Option<IndexMap<String, String>> {
    match (protocol, deployment) {
        (None, None) => None,
        (a, b) => {
            let mut merged = a.unwrap_or_default();
            for (k, v) in b.iter().flatten() {
                merged.insert(k.clone(), v.clone());
            }
            Some(merged)
        }
    }
}

impl SpeechModel {
    /// `MediaModel.fromRoute`: the protocol at `base_url` (the deployment's, else the protocol's default).
    pub fn from_route(
        protocol: Arc<dyn SpeechProtocol>,
        provider: Option<&str>,
        default_base_url: Option<&str>,
        id: &str,
        deployment: &Deployment,
        provider_options: Option<Object>,
    ) -> Self {
        let provider = provider.map(String::from).unwrap_or_else(|| protocol.identity().provider.clone());
        let headers = merged_headers(protocol.headers(), &deployment.headers);
        Self {
            id: id.into(),
            provider: provider.clone(),
            route: Arc::new(SpeechRoute {
                protocol,
                provider,
                base_url: deployment.base_url.clone().or(default_base_url.map(String::from)),
                auth: deployment.auth.clone(),
                headers,
            }),
            http: deployment.http.clone(),
            provider_options,
        }
    }
}

/// `SpeechRequestSchema`: a speed must be a finite number greater than 0.
fn validate(request: &SpeechRequest) -> Result<(), AIError> {
    match request.speed {
        Some(speed) if !speed.is_finite() || speed <= 0.0 => {
            Err(AIError::invalid_request(format!("Expected a finite number greater than 0, got {speed}\n  at [\"speed\"]")))
        }
        _ => Ok(()),
    }
}

fn present(request: &SpeechRequest, fields: &[&'static str]) -> Vec<&'static str> {
    fields
        .iter()
        .copied()
        .filter(|field| match *field {
            "voice" => request.voice.is_some(),
            "format" => request.format.is_some(),
            "speed" => request.speed.is_some(),
            "language" => request.language.is_some(),
            "instructions" => request.instructions.is_some(),
            "timestamps" => request.timestamps.is_some(),
            _ => false,
        })
        .collect()
}

/// The request as the protocol sees it: route and model HTTP overlays merged under the request's own, and the model's
/// provider options under the request's.
pub fn resolve(request: &SpeechRequest) -> SpeechRequest {
    let route_http = request.model.route.headers.clone().map(HttpOptions::headers);
    let http = HttpOptions::merge(&[route_http.as_ref(), request.model.http.as_ref(), request.http.as_ref()]);
    let provider_options = merge_records(&[request.model.provider_options.as_ref(), request.provider_options.as_ref()]);
    SpeechRequest { http, provider_options, ..request.clone() }
}

/// The body the route would send for this request in `mode` (tests and wire fixtures).
pub fn body(request: &SpeechRequest, mode: Mode) -> Result<MediaBody, AIError> {
    let route = &request.model.route;
    media::reject_unsupported(&route.protocol.identity().id, &route.provider, &present(request, route.protocol.unsupported()))?;
    route.protocol.body(&SpeechCall { request: resolve(request), mode })
}

/// A speech response as it arrives.
pub type SpeechEvents = BoxStream<'static, Result<SpeechEvent, AIError>>;

/// `MediaRoute.stream` `events`: submit the request in `mode`, then parse its response frame by frame. A request the
/// provider rejects fails here, before any event; a failure while the body streams is an error item carrying the
/// response's HTTP context.
pub async fn open(client: &reqwest::Client, request: SpeechRequest, mode: Mode, requests: Option<&AtomicUsize>) -> Result<SpeechEvents, AIError> {
    validate(&request)?;
    let route = request.model.route.clone();
    let protocol = route.protocol.clone();
    media::reject_unsupported(&protocol.identity().id, &route.provider, &present(&request, protocol.unsupported()))?;
    let call = SpeechCall { request: resolve(&request), mode };
    let body = protocol.body(&call)?;
    let endpoint: MediaEndpoint<SpeechCall> =
        MediaEndpoint { base_url: route.base_url.clone(), path: MediaPath::Static(protocol.path(&call)), query: IndexMap::new() };
    let prepared = media::prepare(&endpoint, route.auth.as_ref(), call.request.http.as_ref(), &call, &body).await?;
    if let Some(r) = requests {
        r.fetch_add(1, Ordering::SeqCst);
    }
    let response = media::execute_stream(client, &prepared).await?;
    let http = response.http.clone();
    let kind = protocol.frames(&call, &body);
    let mut frames = media::frames(response.body, kind);
    let mut parser = protocol.parser();
    let events = async_stream::stream! {
        while let Some(frame) = frames.next().await {
            let step = frame.and_then(|frame| parser.step(frame));
            match step {
                Ok(events) => {
                    for event in events {
                        yield Ok(event);
                    }
                }
                Err(error) => {
                    yield Err(error.with_http(Some(http.clone())));
                    return;
                }
            }
        }
        let context = ResponseContext { call: &call, body: &body, http: &http };
        match parser.finish(&context) {
            Ok(events) => {
                for event in events {
                    yield Ok(event);
                }
            }
            Err(error) => yield Err(error.with_http(Some(http.clone()))),
        }
    };
    Ok(events.boxed())
}

/// `collectSpeechResponse`: fold a finished stream into its response.
pub fn collect(events: Vec<SpeechEvent>) -> Result<SpeechResponse, AIError> {
    let mut timestamps = Vec::new();
    let mut finish = None;
    for event in events {
        match event {
            SpeechEvent::Timestamps(items) => timestamps.extend(items),
            SpeechEvent::Finish { audio, usage, native } if finish.is_none() => finish = Some((audio, usage, native)),
            _ => {}
        }
    }
    let Some((audio, usage, native)) = finish else {
        return Err(AIError::incomplete_stream("speech", "The speech stream completed without a finish event"));
    };
    Ok(SpeechResponse { audio, timestamps: if timestamps.is_empty() { None } else { Some(timestamps) }, usage, native })
}

/// `Speech.generate`: the same request in `generate` mode, collected.
pub async fn generate(client: &reqwest::Client, request: SpeechRequest) -> Result<SpeechResponse, AIError> {
    let mut stream = open(client, request, Mode::Generate, None).await?;
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event?);
    }
    collect(events)
}

/// `Speech.stream`.
pub async fn stream(client: &reqwest::Client, request: SpeechRequest) -> Result<SpeechEvents, AIError> {
    open(client, request, Mode::Stream, None).await
}
