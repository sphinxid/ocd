//! Transcription (`packages/ai/src/transcription.ts` and the `inline`, `stream` and `queued` media routes of
//! `route/media.ts`).
//!
//! A [`TranscriptionModel`] carries one protocol composed with an endpoint, auth and deployment headers: an inline one
//! answers the request at once (`deepgram-transcription`, `elevenlabs-transcription`), a streamed one parses its
//! response frame by frame (`openai-transcription`, `google-transcription`), and a queued one is submitted and polled
//! (`assemblyai-transcription`). [`generate`] runs any of them to one [`TranscriptionResponse`], the call core's
//! `Generate.transcription` makes. `start`, `status`, `result` and `cancel` of queued routes are not ported: nothing
//! in ocd calls them.

pub mod assemblyai;
pub mod deepgram;
pub mod elevenlabs;
pub mod google;
pub mod openai;

use crate::audio::Usage;
use crate::error::{AIError, ErrorKind, HttpContext};
use crate::image::Polling;
use crate::json::{merge_records, Object};
use crate::media::MediaAsset;
use crate::route::auth::Auth;
use crate::route::media::{self, Deployment, FrameKind, Identity, MediaBody, MediaEndpoint, MediaFrame, MediaPath, MediaResponse};
use crate::types::HttpOptions;
use crate::video::{self, JobRoute, VideoStatus};
use futures::StreamExt;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub use crate::speech::Mode;

/// `Transcription.Request` after `Transcription.request(...)`.
#[derive(Clone)]
pub struct TranscriptionRequest {
    pub model: TranscriptionModel,
    pub audio: MediaAsset,
    pub language: Option<String>,
    pub prompt: Option<String>,
    /// `none`, `segment` or `word`. Routes that cannot produce the granularity fail typed; they may return more.
    pub timestamps: Option<String>,
    pub diarize: Option<bool>,
    pub speakers: Option<u64>,
    pub provider_options: Option<Object>,
    pub http: Option<HttpOptions>,
}

impl TranscriptionRequest {
    pub fn new(model: TranscriptionModel, audio: MediaAsset) -> Self {
        Self {
            model,
            audio,
            language: None,
            prompt: None,
            timestamps: None,
            diarize: None,
            speakers: None,
            provider_options: None,
            http: None,
        }
    }
    /// The `http.body` overlay.
    pub fn body_overlay(&self) -> Option<&Object> {
        self.http.as_ref().and_then(|h| h.body.as_ref())
    }
}

/// The request with the model's overlays merged, and the mode it is sent in.
#[derive(Clone)]
pub struct TranscriptionCall {
    pub request: TranscriptionRequest,
    pub mode: Mode,
}

/// `Transcription.Segment`: speaker labels are provider-native (`A`, `0`, `spk:0`, `speaker_0`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Segment {
    pub text: String,
    pub start_seconds: f64,
    pub end_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
}

/// `Transcription.Word`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Word {
    pub text: String,
    pub start_seconds: f64,
    pub end_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

/// `Transcription.Response`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TranscriptionResponse {
    pub text: String,
    pub segments: Option<Vec<Segment>>,
    pub words: Option<Vec<Word>>,
    /// Provider-native language as detected or echoed, lowercased but not normalized.
    pub language: Option<String>,
    pub duration_seconds: Option<f64>,
    pub usage: Option<Usage>,
    pub native: Option<Object>,
}

/// `Transcription.Event`.
#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptionEvent {
    /// Transcript text since the previous delta.
    TextDelta(String),
    Segment(Segment),
    Finish(TranscriptionResponse),
}

/// What a streamed protocol's `finish` reads besides its state.
pub struct ResponseContext<'a> {
    pub call: &'a TranscriptionCall,
    pub body: &'a MediaBody,
    pub http: &'a HttpContext,
}

/// One streamed response's parser.
pub trait TranscriptionParser: Send {
    fn step(&mut self, frame: MediaFrame) -> Result<Vec<TranscriptionEvent>, AIError>;
    fn finish(&mut self, context: &ResponseContext<'_>) -> Result<Vec<TranscriptionEvent>, AIError>;
}

/// A queued protocol's calls (`MediaProtocol.queued`): an optional upload before the submit, the submit's job, and
/// status and result reads by job ID.
pub trait QueuedJob: Send + Sync {
    /// `start.prepare`: the upload to send first (path and body), if the request needs one.
    fn upload(&self, request: &TranscriptionRequest) -> Result<Option<(String, MediaBody)>, AIError>;
    /// The request with the uploaded audio in place.
    fn uploaded(&self, request: TranscriptionRequest, response: &MediaResponse) -> Result<TranscriptionRequest, AIError>;
    /// The job ID and the status the submit reported.
    fn decode_start(&self, response: &MediaResponse) -> Result<(String, VideoStatus), AIError>;
    fn status_path(&self, token: &str) -> String;
    fn decode_status(&self, response: &MediaResponse, token: &str) -> Result<VideoStatus, AIError>;
    fn decode_result(&self, response: &MediaResponse, token: &str) -> Result<TranscriptionResponse, AIError>;
}

/// An inline protocol's response decoder.
pub trait InlineDecode: Send + Sync {
    fn decode(&self, response: &MediaResponse, call: &TranscriptionCall) -> Result<TranscriptionResponse, AIError>;
}

/// How a protocol answers.
pub enum RouteKind<'a> {
    /// One response document (`MediaProtocol.inline`).
    Inline(&'a dyn InlineDecode),
    /// A framed response parsed as it arrives (`MediaProtocol.stream`).
    Stream { frames: FrameKind, parser: Box<dyn TranscriptionParser> },
    /// A submitted job (`MediaProtocol.queued`).
    Queued(&'a dyn QueuedJob),
}

/// One transcription protocol.
pub trait TranscriptionProtocol: Send + Sync {
    fn identity(&self) -> &Identity;
    /// Common request fields this protocol cannot lower; the route rejects them before `body` runs.
    fn unsupported(&self) -> &[&'static str] {
        &[]
    }
    fn path(&self, call: &TranscriptionCall) -> String;
    fn body(&self, call: &TranscriptionCall) -> Result<MediaBody, AIError>;
    fn kind(&self, call: &TranscriptionCall) -> RouteKind<'_>;
    /// The queued calls, for routes that run as background jobs (`start`, `status`, `result`).
    fn queued(&self) -> Option<&dyn QueuedJob> {
        None
    }
}

/// A protocol composed with one deployment.
pub struct TranscriptionRoute {
    pub protocol: Arc<dyn TranscriptionProtocol>,
    pub provider: String,
    pub base_url: Option<String>,
    pub auth: Arc<dyn Auth>,
    pub headers: Option<IndexMap<String, String>>,
}

impl TranscriptionRoute {
    pub fn job(&self) -> JobRoute {
        JobRoute { base_url: self.base_url.clone(), query: IndexMap::new(), auth: self.auth.clone() }
    }
}

/// `TranscriptionModel`: ids, the configured route and deployment overlays.
#[derive(Clone)]
pub struct TranscriptionModel {
    pub id: String,
    pub provider: String,
    pub route: Arc<TranscriptionRoute>,
    pub http: Option<HttpOptions>,
    pub provider_options: Option<Object>,
}

impl std::fmt::Debug for TranscriptionModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranscriptionModel")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("route", &self.route.protocol.identity().id)
            .finish()
    }
}

impl TranscriptionModel {
    /// `MediaModel.fromRoute`: the protocol at `base_url` (the deployment's, else the protocol's default).
    pub fn from_route(
        protocol: Arc<dyn TranscriptionProtocol>,
        provider: Option<&str>,
        default_base_url: Option<&str>,
        id: &str,
        deployment: &Deployment,
        provider_options: Option<Object>,
    ) -> Self {
        let provider = provider.map(String::from).unwrap_or_else(|| protocol.identity().provider.clone());
        let headers = crate::speech::merged_headers(None, &deployment.headers);
        Self {
            id: id.into(),
            provider: provider.clone(),
            route: Arc::new(TranscriptionRoute {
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

/// `TranscriptionRequestSchema`: a speaker count must be greater than 0.
fn validate(request: &TranscriptionRequest) -> Result<(), AIError> {
    match request.speakers {
        Some(0) => Err(AIError::invalid_request("Expected a value greater than 0, got 0\n  at [\"speakers\"]")),
        _ => Ok(()),
    }
}

fn present(request: &TranscriptionRequest, fields: &[&'static str]) -> Vec<&'static str> {
    fields
        .iter()
        .copied()
        .filter(|field| match *field {
            "language" => request.language.is_some(),
            "prompt" => request.prompt.is_some(),
            "timestamps" => request.timestamps.is_some(),
            "diarize" => request.diarize.is_some(),
            "speakers" => request.speakers.is_some(),
            _ => false,
        })
        .collect()
}

/// The request as the protocol sees it: route and model HTTP overlays merged under the request's own, and the model's
/// provider options under the request's.
pub fn resolve(request: &TranscriptionRequest) -> TranscriptionRequest {
    let route_http = request.model.route.headers.clone().map(HttpOptions::headers);
    let http = HttpOptions::merge(&[route_http.as_ref(), request.model.http.as_ref(), request.http.as_ref()]);
    let provider_options = merge_records(&[request.model.provider_options.as_ref(), request.provider_options.as_ref()]);
    TranscriptionRequest { http, provider_options, ..request.clone() }
}

/// The body the route would send for this request in `mode` (tests and wire fixtures). Queued routes' uploads are
/// not sent.
pub fn body(request: &TranscriptionRequest, mode: Mode) -> Result<MediaBody, AIError> {
    let route = &request.model.route;
    media::reject_unsupported(&route.protocol.identity().id, &route.provider, &present(request, route.protocol.unsupported()))?;
    route.protocol.body(&TranscriptionCall { request: resolve(request), mode })
}

async fn post(
    route: &TranscriptionRoute,
    path: String,
    call: &TranscriptionCall,
    body: &MediaBody,
    count: &(dyn Fn() + Sync),
) -> Result<crate::route::media::MediaCall, AIError> {
    let endpoint: MediaEndpoint<TranscriptionCall> = MediaEndpoint { base_url: route.base_url.clone(), path: MediaPath::Static(path), query: IndexMap::new() };
    let prepared = media::prepare(&endpoint, route.auth.as_ref(), call.request.http.as_ref(), call, body).await?;
    count();
    Ok(prepared)
}

/// `collectTranscriptionResponse`.
pub fn collect(events: Vec<TranscriptionEvent>) -> Result<TranscriptionResponse, AIError> {
    events
        .into_iter()
        .find_map(|e| match e {
            TranscriptionEvent::Finish(response) => Some(response),
            _ => None,
        })
        .ok_or_else(|| AIError::incomplete_stream("transcription", "The transcription stream completed without a finish event"))
}

/// `Transcription.generate`.
pub async fn generate(client: &reqwest::Client, request: TranscriptionRequest) -> Result<TranscriptionResponse, AIError> {
    generate_with(client, request, Polling::default(), None).await
}

/// `Transcription.stream`: the events of one transcription. Routes that don't stream answer with their finish only.
/// The events are read to the end before this returns.
pub async fn stream(client: &reqwest::Client, request: TranscriptionRequest) -> Result<Vec<TranscriptionEvent>, AIError> {
    run(client, request, Mode::Stream, Polling::default(), None).await
}

/// [`generate`] with a queued route's polling, counting every HTTP request it starts in `requests` (core retries only
/// an attempt that never got past its first request, so a paid background job is never submitted twice).
pub async fn generate_with(
    client: &reqwest::Client,
    request: TranscriptionRequest,
    poll: Polling,
    requests: Option<&AtomicUsize>,
) -> Result<TranscriptionResponse, AIError> {
    collect(run(client, request, Mode::Generate, poll, requests).await?)
}

async fn run(
    client: &reqwest::Client,
    request: TranscriptionRequest,
    mode: Mode,
    poll: Polling,
    requests: Option<&AtomicUsize>,
) -> Result<Vec<TranscriptionEvent>, AIError> {
    let count = || {
        if let Some(r) = requests {
            r.fetch_add(1, Ordering::SeqCst);
        }
    };
    validate(&request)?;
    let route = request.model.route.clone();
    let protocol = route.protocol.clone();
    media::reject_unsupported(&protocol.identity().id, &route.provider, &present(&request, protocol.unsupported()))?;
    let mut call = TranscriptionCall { request: resolve(&request), mode };
    let kind = protocol.kind(&call);
    if let RouteKind::Queued(job) = &kind
        && let Some((path, upload)) = job.upload(&call.request)?
    {
        let prepared = post(&route, path, &call, &upload, &count).await?;
        let response = media::execute(client, &prepared).await?;
        call.request = job.uploaded(call.request, &response)?;
    }
    let body = protocol.body(&call)?;
    let prepared = post(&route, protocol.path(&call), &call, &body, &count).await?;
    match kind {
        RouteKind::Inline(decode) => {
            let response = media::execute(client, &prepared).await?;
            Ok(vec![TranscriptionEvent::Finish(decode.decode(&response, &call)?)])
        }
        RouteKind::Stream { frames, mut parser } => {
            let response = media::execute_stream(client, &prepared).await?;
            let http = response.http.clone();
            let mut frames = media::frames(response.body, frames);
            let mut events = Vec::new();
            while let Some(frame) = frames.next().await {
                let frame = frame.map_err(|e| e.with_http(Some(http.clone())))?;
                events.extend(parser.step(frame).map_err(|e| e.with_http(Some(http.clone())))?);
            }
            let context = ResponseContext { call: &call, body: &body, http: &http };
            events.extend(parser.finish(&context).map_err(|e| e.with_http(Some(http.clone())))?);
            Ok(events)
        }
        RouteKind::Queued(job) => {
            let response = media::execute(client, &prepared).await?;
            let (token, started) = job.decode_start(&response)?;
            Ok(vec![TranscriptionEvent::Finish(wait(client, &route, &call, job, &token, started, poll, &count).await?)])
        }
    }
}

/// `Generation.wait`: poll a started job until it reaches a terminal status, then read the result.
#[allow(clippy::too_many_arguments)]
async fn wait(
    client: &reqwest::Client,
    route: &TranscriptionRoute,
    call: &TranscriptionCall,
    job: &dyn QueuedJob,
    token: &str,
    started: VideoStatus,
    poll: Polling,
    count: &(dyn Fn() + Sync),
) -> Result<TranscriptionResponse, AIError> {
    let job_route = route.job();
    // Polls reuse the route and model overlays and the request's own (`submitted.exchange`).
    let http = call.request.http.clone().map(|h| HttpOptions { body: None, ..h });
    let finish = async {
        if matches!(started, VideoStatus::Running(_)) {
            loop {
                count();
                let response = video::get(client, &job_route, &job.status_path(token), http.as_ref()).await?;
                if !matches!(job.decode_status(&response, token)?, VideoStatus::Running(_)) {
                    break;
                }
                tokio::time::sleep(poll.interval).await;
            }
        }
        count();
        let response = video::get(client, &job_route, &job.status_path(token), http.as_ref()).await?;
        job.decode_result(&response, token)
    };
    match tokio::time::timeout(poll.timeout, finish).await {
        Ok(result) => result,
        Err(_) => Err(AIError::new(
            ErrorKind::Timeout { timeout_ms: Some(poll.timeout.as_millis() as f64) },
            format!("Generation {token} did not finish within {}", crate::image::format_duration(poll.timeout)),
        )),
    }
}

/// Speaker turns: runs of consecutive items with the same speaker (`SpeakerTurns.group`).
pub fn speaker_turns<T, K: PartialEq>(items: &[T], speaker: impl Fn(&T) -> K) -> Vec<Vec<&T>> {
    let mut turns: Vec<Vec<&T>> = Vec::new();
    for item in items {
        match turns.last_mut() {
            Some(last) if speaker(last[0]) == speaker(item) => last.push(item),
            _ => turns.push(vec![item]),
        }
    }
    turns
}

/// An optional field that may be `null` (`optionalNull`).
pub(crate) fn opt<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|v| !v.is_null())
}

/// `notQueued`: `start`, `status`, `result` and `cancel` need a queued route.
fn not_queued(model: &TranscriptionModel, operation: &str) -> AIError {
    let route = model.route.protocol.identity().id.clone();
    AIError::unsupported(
        &format!("transcription.{operation}"),
        format!("{}/{route} is not a queued route; use generate or stream", model.route.provider),
        Some(&model.route.provider),
        Some(&route),
    )
}

/// Polls and reads reuse the route and model overlays (`submitted.exchange`), without a body.
fn exchange(model: &TranscriptionModel) -> Option<HttpOptions> {
    let route_http = model.route.headers.clone().map(HttpOptions::headers);
    HttpOptions::merge(&[route_http.as_ref(), model.http.as_ref()]).map(|h| HttpOptions { body: None, ..h })
}

/// `Transcription.start`: upload and submit on a queued route and return the job ID at once; nothing polls. Inline
/// and stream routes fail as unsupported.
pub async fn start(client: &reqwest::Client, request: TranscriptionRequest) -> Result<String, AIError> {
    let route = request.model.route.clone();
    let protocol = route.protocol.clone();
    let Some(job) = protocol.queued() else { return Err(not_queued(&request.model, "start")) };
    validate(&request)?;
    media::reject_unsupported(&protocol.identity().id, &route.provider, &present(&request, protocol.unsupported()))?;
    let mut call = TranscriptionCall { request: resolve(&request), mode: Mode::Generate };
    if let Some((path, upload)) = job.upload(&call.request)? {
        let prepared = post(&route, path, &call, &upload, &|| {}).await?;
        let response = media::execute(client, &prepared).await?;
        call.request = job.uploaded(call.request, &response)?;
    }
    let body = protocol.body(&call)?;
    let prepared = post(&route, protocol.path(&call), &call, &body, &|| {}).await?;
    let response = media::execute(client, &prepared).await?;
    Ok(job.decode_start(&response)?.0)
}

/// `Transcription.status`: one status read of a job.
pub async fn status(client: &reqwest::Client, model: &TranscriptionModel, id: &str) -> Result<VideoStatus, AIError> {
    let Some(job) = model.route.protocol.queued() else { return Err(not_queued(model, "status")) };
    let response = video::get(client, &model.route.job(), &job.status_path(id), exchange(model).as_ref()).await?;
    job.decode_status(&response, id)
}

/// `Transcription.result`: the finished transcript; fails while the job is still running, or with the provider's
/// reason when it failed.
pub async fn result(client: &reqwest::Client, model: &TranscriptionModel, id: &str) -> Result<TranscriptionResponse, AIError> {
    let Some(job) = model.route.protocol.queued() else { return Err(not_queued(model, "result")) };
    let response = video::get(client, &model.route.job(), &job.status_path(id), exchange(model).as_ref()).await?;
    job.decode_result(&response, id)
}

/// `Transcription.cancel`: no transcription route has a cancel call.
pub async fn cancel(_client: &reqwest::Client, model: &TranscriptionModel, _id: &str) -> Result<(), AIError> {
    if model.route.protocol.queued().is_none() {
        return Err(not_queued(model, "cancel"));
    }
    let route = model.route.protocol.identity().id.clone();
    Err(AIError::unsupported(
        "transcription.cancel",
        format!("{}/{route} has no way to cancel a transcription generation", model.route.provider),
        Some(&model.route.provider),
        Some(&route),
    ))
}
