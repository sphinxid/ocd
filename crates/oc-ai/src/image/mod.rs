//! Image generation (`packages/ai/src/image.ts`, `image-client.ts`, `media-model.ts`).
//!
//! An [`ImageModel`] carries its route: one protocol (`openai-images`, `google-images`, ...) composed with an
//! endpoint, auth and deployment headers. [`generate`] runs the request through it, the call core's
//! `Generate.image` makes: an inline route answers at once, a queued one (`interactions-images`) is submitted and
//! polled until it finishes. [`status`], [`result`] and [`cancel`] read or stop a queued job by ID; `stream` is not
//! ported: nothing in ocd calls it.

pub mod alibaba;
pub mod cloudflare;
pub mod google;
pub mod google_interactions;
pub mod input;
pub mod meta;
pub mod minimax;
pub mod openai;
pub mod sizing;
pub mod xai;
pub mod zai;

use crate::error::AIError;
use crate::json::{merge_records, Object};
use crate::media::MediaAsset;
use crate::route::auth::Auth;
use crate::route::media::{self, Deployment, Identity, MediaBody, MediaEndpoint, MediaPath, MediaResponse};
use crate::types::HttpOptions;
use crate::video::{self, JobRoute, PollContext, VideoStatus};
use indexmap::IndexMap;
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// `MediaUsage` of kind `tokens` (`tokenUsage`); the other kinds have no image protocol that reports them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TokenUsage {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub total: Option<f64>,
    pub details: Option<Object>,
}

/// `tokenUsage(counts)`: a usage without any count is no usage.
pub fn token_usage(input: Option<f64>, output: Option<f64>, total: Option<f64>, details: Option<Object>) -> Option<TokenUsage> {
    if input.is_none() && output.is_none() && total.is_none() {
        return None;
    }
    Some(TokenUsage { input, output, total, details })
}

/// `Image.Request` after `Image.request(...)`.
#[derive(Clone)]
pub struct ImageRequest {
    pub model: ImageModel,
    pub prompt: String,
    /// Edit sources or style/subject references, in order.
    pub images: Vec<MediaAsset>,
    pub n: Option<i64>,
    pub aspect: Option<String>,
    /// Size tier: `1K` is about as many pixels as 1024x1024 at the requested aspect, `2K` as 2048x2048.
    pub resolution: Option<String>,
    pub provider_options: Option<Object>,
    pub http: Option<HttpOptions>,
}

impl ImageRequest {
    pub fn new(model: ImageModel, prompt: impl Into<String>) -> Self {
        Self { model, prompt: prompt.into(), images: vec![], n: None, aspect: None, resolution: None, provider_options: None, http: None }
    }
    /// A string provider option (`providerOptions.<key>` when it is a string).
    pub fn option_str(&self, key: &str) -> Option<&str> {
        self.provider_options.as_ref()?.get(key)?.as_str()
    }
    pub fn option(&self, key: &str) -> Option<&Value> {
        self.provider_options.as_ref()?.get(key)
    }
}

/// `Image.Response`.
#[derive(Debug, Clone, Default)]
pub struct ImageResponse {
    pub images: Vec<MediaAsset>,
    pub usage: Option<TokenUsage>,
    pub provider_metadata: Option<Object>,
    /// What the caller should know about the result, such as images the provider withheld from a batch (2.6.4,
    /// #69491).
    pub warnings: Option<Vec<String>>,
    /// The headers a download of each `url` image sends, by index (`Media.url(url, {headers})`): result URLs that only
    /// download with the route's own credentials. Empty when no image needs any.
    pub headers: Vec<Option<IndexMap<String, String>>>,
}

/// One image protocol: how a request becomes its body and how a response becomes an [`ImageResponse`]
/// (`MediaProtocol.Inline`; the streamed OpenAI protocol answers `generate` with one document).
pub trait ImageProtocol: Send + Sync {
    fn identity(&self) -> &Identity;
    /// Common request fields this protocol cannot lower; the route rejects them before `body` runs.
    fn unsupported(&self) -> &'static [&'static str] {
        &[]
    }
    fn body(&self, request: &ImageRequest) -> Result<MediaBody, AIError>;
    fn decode(&self, response: &MediaResponse, request: &ImageRequest, body: &MediaBody) -> Result<ImageResponse, AIError>;
    /// A queued protocol's job calls (`MediaProtocol.queued`); inline protocols have none.
    fn job(&self) -> Option<&dyn ImageJob> {
        None
    }
}

/// The job half of a queued image protocol: the submit's job ID, then status and result reads by ID and the cancel
/// call (`MediaProtocol.queued` `start.decode`, `job` and `cancel`).
#[async_trait::async_trait]
pub trait ImageJob: Send + Sync {
    /// The job ID and the status the submit reported.
    fn decode_start(&self, response: &MediaResponse) -> Result<(String, VideoStatus), AIError>;
    fn status_path(&self, token: &str) -> String;
    fn decode_status(&self, response: &MediaResponse, token: &str) -> Result<VideoStatus, AIError>;
    async fn decode_result(&self, response: &MediaResponse, context: &PollContext<'_>) -> Result<ImageResponse, AIError>;
    fn cancel(&self, token: &str) -> Option<(&'static str, String)>;
}

/// A protocol composed with one deployment (`MediaRoute.inline` / `stream` via `composeRoute`).
pub struct ImageRoute {
    pub protocol: Arc<dyn ImageProtocol>,
    /// `route.protocol.provider`: the protocol's own, or the host a factory attributes models to.
    pub provider: String,
    pub endpoint: MediaEndpoint<ImageRequest>,
    pub auth: Arc<dyn Auth>,
    /// Deployment headers applied before transport authentication.
    pub headers: Option<IndexMap<String, String>>,
}

/// `ImageModel`: ids, the configured route and deployment overlays.
#[derive(Clone)]
pub struct ImageModel {
    pub id: String,
    pub provider: String,
    pub route: Arc<ImageRoute>,
    pub http: Option<HttpOptions>,
    /// Defaults under each request's `providerOptions`.
    pub provider_options: Option<Object>,
}

impl std::fmt::Debug for ImageModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageModel")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("route", &self.route.protocol.identity().id)
            .finish()
    }
}

/// `MediaModel.RouteInput`: a protocol plus its canonical base URL and start path.
pub struct RouteInput {
    pub protocol: Arc<dyn ImageProtocol>,
    /// Overrides the protocol's provider (an OpenAI-compatible host).
    pub provider: Option<String>,
    pub path: MediaPath<ImageRequest>,
    pub base_url: Option<String>,
    /// Headers the protocol requires on every call; deployment headers win.
    pub headers: Option<IndexMap<String, String>>,
}

impl ImageModel {
    /// `ImageModel.fromRoute(route, input)`.
    pub fn from_route(route: RouteInput, id: &str, deployment: &Deployment, provider_options: Option<Object>) -> Self {
        let provider = route.provider.clone().unwrap_or_else(|| route.protocol.identity().provider.clone());
        let headers = match (&route.headers, &deployment.headers) {
            (None, None) => None,
            (a, b) => {
                let mut merged = a.clone().unwrap_or_default();
                for (k, v) in b.iter().flatten() {
                    merged.insert(k.clone(), v.clone());
                }
                Some(merged)
            }
        };
        let endpoint = MediaEndpoint {
            base_url: deployment.base_url.clone().or(route.base_url.clone()),
            path: route.path,
            query: IndexMap::new(),
        };
        Self {
            id: id.to_string(),
            provider: provider.clone(),
            route: Arc::new(ImageRoute { protocol: route.protocol, provider, endpoint, auth: deployment.auth.clone(), headers }),
            http: deployment.http.clone(),
            provider_options,
        }
    }
}

fn present(request: &ImageRequest, fields: &[&str]) -> Vec<&'static str> {
    let mut out = vec![];
    for field in fields {
        let set = match *field {
            "images" => !request.images.is_empty(),
            "n" => request.n.is_some(),
            "aspect" => request.aspect.is_some(),
            "resolution" => request.resolution.is_some(),
            _ => false,
        };
        if set {
            out.push(match *field {
                "images" => "images",
                "n" => "n",
                "aspect" => "aspect",
                _ => "resolution",
            });
        }
    }
    out
}

/// The request as the protocol sees it: route and model HTTP overlays merged under the request's own, and the
/// model's provider options under the request's.
pub fn resolve(request: &ImageRequest) -> ImageRequest {
    let route_http = request.model.route.headers.clone().map(HttpOptions::headers);
    let http = HttpOptions::merge(&[route_http.as_ref(), request.model.http.as_ref(), request.http.as_ref()]);
    let provider_options = merge_records(&[request.model.provider_options.as_ref(), request.provider_options.as_ref()]);
    ImageRequest { http, provider_options, ..request.clone() }
}

/// The body the route would send for this request (tests and wire fixtures).
pub fn body(request: &ImageRequest) -> Result<MediaBody, AIError> {
    let route = &request.model.route;
    let identity = route.protocol.identity();
    media::reject_unsupported(&identity.id, &route.provider, &present(request, route.protocol.unsupported()))?;
    route.protocol.body(&resolve(request))
}

/// How a queued generation is awaited (`Generation.Polling`): a status read every `interval` until `timeout`.
#[derive(Debug, Clone, Copy)]
pub struct Polling {
    pub interval: Duration,
    pub timeout: Duration,
}

impl Default for Polling {
    fn default() -> Self {
        Self { interval: Duration::from_secs(5), timeout: Duration::from_secs(600) }
    }
}

/// `Image.generate`: the inline call, or a queued route's submit and wait (`MediaRoute.generate`).
pub async fn generate(client: &reqwest::Client, request: ImageRequest) -> Result<ImageResponse, AIError> {
    generate_with(client, request, Polling::default(), None).await
}

/// [`generate`] with the wait's polling, counting every HTTP request it starts in `requests` (core retries only an
/// attempt that never got past its first request, so a paid background job is never submitted twice).
pub async fn generate_with(
    client: &reqwest::Client,
    request: ImageRequest,
    poll: Polling,
    requests: Option<&AtomicUsize>,
) -> Result<ImageResponse, AIError> {
    let count = || {
        if let Some(r) = requests {
            r.fetch_add(1, Ordering::SeqCst);
        }
    };
    let route = request.model.route.clone();
    let identity = route.protocol.identity();
    media::reject_unsupported(&identity.id, &route.provider, &present(&request, route.protocol.unsupported()))?;
    let resolved = resolve(&request);
    let body = route.protocol.body(&resolved)?;
    count();
    let response = media::submit(client, &route.endpoint, route.auth.as_ref(), resolved.http.as_ref(), &resolved, &body).await?;
    let Some(job) = route.protocol.job() else { return route.protocol.decode(&response, &resolved, &body) };
    let (token, started) = job.decode_start(&response)?;
    wait(client, &request.model, job, &token, started, poll, &count).await
}

/// `Generation.wait`: poll a started job until it reaches a terminal status, then read the result. A wait that is
/// dropped (aborted) before the job ends asks the provider to stop it, at most 5 seconds and ignoring errors (2.6.4,
/// #70298).
async fn wait(
    client: &reqwest::Client,
    model: &ImageModel,
    job: &dyn ImageJob,
    token: &str,
    started: VideoStatus,
    poll: Polling,
    count: &(dyn Fn() + Sync),
) -> Result<ImageResponse, AIError> {
    let route = model.route.job();
    let http = exchange(model);
    let running = matches!(started, VideoStatus::Running(_));
    let mut guard = CancelOnDrop { call: None };
    if running && let Some((method, path)) = job.cancel(token) {
        guard.call = Some((client.clone(), route.clone(), method, path, http.clone()));
    }
    let finish = async {
        // The first status read follows the submit at once; later ones are `interval` apart.
        if running {
            loop {
                count();
                let response = video::get(client, &route, &job.status_path(token), http.as_ref()).await?;
                if !matches!(job.decode_status(&response, token)?, VideoStatus::Running(_)) {
                    break;
                }
                tokio::time::sleep(poll.interval).await;
            }
        }
        // A terminal job is never cancelled. Non-completed terminal states also go through the result read, so the
        // route surfaces its provider failure. Queued image jobs read their result where they read their status.
        guard.call = None;
        count();
        let response = video::get(client, &route, &job.status_path(token), http.as_ref()).await?;
        let context = PollContext { token, provider: &model.provider, client, route: &route, http: http.as_ref() };
        job.decode_result(&response, &context).await
    };
    let outcome = tokio::time::timeout(poll.timeout, finish).await;
    // Only an abort cancels: a wait that times out leaves the job running, as upstream's does.
    guard.call = None;
    match outcome {
        Ok(result) => result,
        Err(_) => Err(AIError::new(
            crate::error::ErrorKind::Timeout { timeout_ms: Some(poll.timeout.as_millis() as f64) },
            format!("Generation {token} did not finish within {}", format_duration(poll.timeout)),
        )),
    }
}

/// `Duration.format`: `"10m"`, `"1m 30s"`, `"250ms"`.
pub(crate) fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis == 0 && duration.subsec_nanos() == 0 {
        return "0".into();
    }
    let parts = [
        (millis / 86_400_000, "d"),
        (millis / 3_600_000 % 24, "h"),
        (millis / 60_000 % 60, "m"),
        (millis / 1000 % 60, "s"),
        (millis % 1000, "ms"),
        ((duration.subsec_nanos() % 1_000_000) as u128, "ns"),
    ];
    parts.iter().filter(|(n, _)| *n != 0).map(|(n, unit)| format!("{n}{unit}")).collect::<Vec<_>>().join(" ")
}

const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// The best-effort cancel of a wait dropped before its job ended (`bestEffortCancel`).
struct CancelOnDrop {
    call: Option<(reqwest::Client, JobRoute, &'static str, String, Option<HttpOptions>)>,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some((client, route, method, path, http)) = self.call.take() else { return };
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        handle.spawn(async move {
            let _ = tokio::time::timeout(CANCEL_TIMEOUT, video::call(&client, &route, method, &path, http.as_ref())).await;
        });
    }
}

/// Route and model overlays every follow-up call of a job shares (`transport.exchange(model)`).
fn exchange(model: &ImageModel) -> Option<HttpOptions> {
    let route_http = model.route.headers.clone().map(HttpOptions::headers);
    HttpOptions::merge(&[route_http.as_ref(), model.http.as_ref()])
}

impl ImageRoute {
    pub fn job(&self) -> JobRoute {
        JobRoute { base_url: self.endpoint.base_url.clone(), query: self.endpoint.query.clone(), auth: self.auth.clone() }
    }
}

fn job_of<'a>(model: &'a ImageModel, operation: &str) -> Result<&'a dyn ImageJob, AIError> {
    model.route.protocol.job().ok_or_else(|| {
        AIError::unsupported(
            operation,
            format!("{}/{} is not a queued image route", model.provider, model.route.protocol.identity().id),
            Some(&model.provider),
            Some(&model.route.protocol.identity().id),
        )
    })
}

/// `Image.start`: submit a queued generation and return the provider's job ID at once. Never retried; an inline
/// route has no job to start.
pub async fn start(client: &reqwest::Client, request: ImageRequest) -> Result<String, AIError> {
    let job = job_of(&request.model, "image.start")?;
    let route = request.model.route.clone();
    media::reject_unsupported(&route.protocol.identity().id, &route.provider, &present(&request, route.protocol.unsupported()))?;
    let resolved = resolve(&request);
    let body = route.protocol.body(&resolved)?;
    let response = media::submit(client, &route.endpoint, route.auth.as_ref(), resolved.http.as_ref(), &resolved, &body).await?;
    job.decode_start(&response).map(|(token, _)| token)
}

/// `Image.status`: one status read for a job ID.
pub async fn status(client: &reqwest::Client, model: &ImageModel, id: &str) -> Result<VideoStatus, AIError> {
    let job = job_of(model, "image.status")?;
    let response = video::get(client, &model.route.job(), &job.status_path(id), exchange(model).as_ref()).await?;
    job.decode_status(&response, id)
}

/// `Image.result`: the finished images; fails while the job is still running, or with the provider's reason when it
/// failed.
pub async fn result(client: &reqwest::Client, model: &ImageModel, id: &str) -> Result<ImageResponse, AIError> {
    let job = job_of(model, "image.result")?;
    let route = model.route.job();
    let http = exchange(model);
    let response = video::get(client, &route, &job.status_path(id), http.as_ref()).await?;
    let context = PollContext { token: id, provider: &model.provider, client, route: &route, http: http.as_ref() };
    job.decode_result(&response, &context).await
}

/// `Image.cancel`: ask the provider to stop the job.
pub async fn cancel(client: &reqwest::Client, model: &ImageModel, id: &str) -> Result<(), AIError> {
    let job = job_of(model, "image.cancel")?;
    let Some((method, path)) = job.cancel(id) else {
        return Err(AIError::unsupported(
            "image.cancel",
            format!("{}/{} has no way to cancel an image generation", model.provider, model.route.protocol.identity().id),
            Some(&model.provider),
            Some(&model.route.protocol.identity().id),
        ));
    };
    video::call(client, &model.route.job(), method, &path, exchange(model).as_ref()).await.map(|_| ())
}

/// `asset.materialize()` + `base64()`: an output image as inline base64 with its media type. URL results are
/// downloaded, and the type of a downloaded image comes from its bytes when the URL didn't declare it.
pub async fn materialize(client: &reqwest::Client, asset: &MediaAsset) -> Result<(String, String), AIError> {
    materialize_with(client, asset, None).await
}

/// [`materialize`] with the download headers the result gave a `url` image ([`ImageResponse::headers`]).
pub async fn materialize_with(
    client: &reqwest::Client,
    asset: &MediaAsset,
    headers: Option<&IndexMap<String, String>>,
) -> Result<(String, String), AIError> {
    use crate::media::MediaSource;
    use base64::Engine;
    match &asset.source {
        MediaSource::Base64 { data, media_type } => Ok((data.clone(), media_type.clone())),
        MediaSource::Bytes { data, media_type } => Ok((base64::engine::general_purpose::STANDARD.encode(data), media_type.clone())),
        MediaSource::Url { url, media_type, .. } => {
            let data = media::download(client, url, headers).await?;
            let materialized = MediaAsset::bytes(data, media_type.as_deref());
            let mime = materialized.media_type();
            let MediaSource::Bytes { data, .. } = materialized.source else { unreachable!() };
            Ok((base64::engine::general_purpose::STANDARD.encode(data), mime))
        }
        MediaSource::Ref { provider, id, .. } => Err(AIError::invalid_request(format!("Cannot materialize provider ref {provider}:{id}"))),
    }
}
