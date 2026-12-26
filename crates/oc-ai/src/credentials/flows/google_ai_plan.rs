//! Google AI plan sign-in (`packages/core/src/plugin/provider/google-ai-plan.ts`): "Sign in with Google (AI Ultra)".
//!
//! A loopback authorization-code sign-in with PKCE and an OpenID `nonce`, whose tokens Google binds to a device key
//! with DPoP (RFC 9449): the code exchange and every refresh carry a proof signed by the key stored with the credential.
//! Sign-in refreshes once right away, so a bad key or proof fails at once. A refresh retries once for Google's nonce
//! (`use_dpop_nonce`) and once for a clock ahead of Google's (`invalid_dpop_proof`, with the response's `Date`).
//! Removal revokes the refresh token (no proof). The IDs are plan-neutral; only the display strings name the plan.
//!
//! The plugin's session hooks live here too as plain functions: requests go to the per-user quota endpoint with a
//! bearer token, Google's plan, allowance and burst errors are rewritten into Google's copy, and transient errors
//! get Google's two retries.

use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{Received, await_deferred, bind};
use crate::credentials::callback::{Handler, Once, Request, Response};
use crate::credentials::dpop::{self, Key};
use crate::credentials::form::FormAnswer;
use crate::credentials::http::FlowContext;
use crate::credentials::integration::{AuthorizeResult, FlowError, FlowResult, OAuthMethod, OAuthMethodInfo, SubmitFn};
use crate::credentials::page::{self, CallbackPageOptions};
use crate::credentials::pkce;
use crate::credentials::redirect::{self, Params};
use crate::credentials::{Clock, KvStore, OAuthValue, system_clock};
use crate::route::transport::{WireRequest, WireResponse};

pub const PLUGIN_ID: &str = "opencode.provider.google-ai-plan";
pub const PROVIDER_ID: &str = "google-ai-plan";
pub const INTEGRATION_ID: &str = "google-ai-plan";
pub const METHOD_ID: &str = "google";
pub const PLAN: &str = "Google AI Ultra";
pub const NAME: &str = "Google AI Ultra plan";
pub const LABEL: &str = "Sign in with Google (AI Ultra)";
pub const PLANS_URL: &str = "https://ai.dev/ultra";
/// Google's guide to using the plan in other apps.
pub const GUIDE_URL: &str = "https://ai.dev/connect";
/// Google's allowlisted Desktop app client. Desktop client secrets are not confidential (RFC 8252), but /token needs it.
pub const CLIENT_ID: &str = "680186431664-n77kagmc2shlutibutg718vdv027dpl1.apps.googleusercontent.com";
pub const CLIENT_SECRET: &str = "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";
pub const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
pub const QUOTA_SCOPE: &str = "https://www.googleapis.com/auth/generative-language.peruserquota";
pub const BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const MODEL_PACKAGE: &str = "@opencode/ai/providers/google/interactions";
/// Google sends a refresh token only with fresh consent, so a sign-in that got none asks for consent next time.
pub const RECONSENT_KEY: &str = "google-ai-plan-reconsent";
/// Shown while signing in (2.6.4, #69536): the plan's requests follow Google's Unpaid Services Terms.
pub const NOTICE: &str = "Requests on your Google AI Ultra plan follow Google's Unpaid Services Terms: Google logs prompts, code and responses to improve its models, including through human review. https://ai.google.dev/gemini-api/terms#unpaid-services";
pub const INSTRUCTIONS: &str = "Complete Google sign-in in your browser.";
/// The release models with Google's official names, Google's default first. Other IDs fail on the per-user quota
/// endpoint.
pub const MODELS: [(&str, &str); 6] = [
    ("gemini-helium", "Gemini Helium"),
    ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
    ("gemini-4-neon", "Gemini 4 Neon"),
    ("gemini-4-carbon", "Gemini 4 Carbon"),
    ("gemini-3.5-flash-lite", "Gemini 3.5 Flash-Lite"),
    ("gemini-flash-lite-latest", "Gemini Flash-Lite Latest"),
];
/// Google's recommended default for new sessions (2.6.7, #73058).
pub const DEFAULT_MODEL: &str = "gemini-helium";
/// The `google` integration's name and key label beside the plan sign-in (Google's naming).
pub const GEMINI_API_KEY: &str = "Gemini API key";

/// `GoogleAIPlanPlugin`'s OAuth method. `token_url` and `revoke_url` are Google's; tests point them at a local mock.
pub struct GoogleAiPlan {
    pub ctx: FlowContext,
    /// The plugin's storage (`ctx.storage`), where the reconsent flag lives.
    pub storage: Arc<dyn KvStore>,
    pub token_url: String,
    pub revoke_url: String,
    pub clock: Clock,
}

impl GoogleAiPlan {
    pub fn new(ctx: FlowContext, storage: Arc<dyn KvStore>) -> Self {
        Self { ctx, storage, token_url: TOKEN_URL.into(), revoke_url: REVOKE_URL.into(), clock: system_clock() }
    }

    fn client(&self) -> Client {
        Client { http: self.ctx.http.clone(), token_url: self.token_url.clone(), clock: self.clock.clone() }
    }
}

/// What the token requests need.
#[derive(Clone)]
struct Client {
    http: reqwest::Client,
    token_url: String,
    clock: Clock,
}

/// The stored sign-in metadata (`Metadata`): the account and the device key with Google's latest DPoP nonce.
#[derive(Debug, Clone, PartialEq)]
pub struct Metadata {
    pub email: Option<String>,
    pub sub: String,
    pub dpop_key: Key,
    pub dpop_nonce: Option<String>,
}

impl Metadata {
    /// `decodeMetadata`: `sub` and a P-256 `dpopKey` are required; other members are dropped.
    pub fn decode(value: Option<&Map<String, Value>>) -> Option<Self> {
        let value = value?;
        let optional = |name: &str| match value.get(name) {
            None => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => None,
        };
        Some(Metadata {
            email: optional("email")?,
            sub: value.get("sub")?.as_str()?.to_string(),
            dpop_key: Key::decode(value.get("dpopKey")?)?,
            dpop_nonce: optional("dpopNonce")?,
        })
    }

    pub fn encode(&self) -> Map<String, Value> {
        let mut out = Map::new();
        if let Some(email) = &self.email {
            out.insert("email".into(), json!(email));
        }
        out.insert("sub".into(), json!(self.sub));
        out.insert("dpopKey".into(), self.dpop_key.to_json());
        if let Some(nonce) = &self.dpop_nonce {
            out.insert("dpopNonce".into(), json!(nonce));
        }
        out
    }
}

/// `Tokens`: a token response.
#[derive(Debug, Clone, PartialEq)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: f64,
    id_token: Option<String>,
    scope: Option<String>,
}

fn optional_string(object: &Map<String, Value>, name: &str) -> Option<Option<String>> {
    match object.get(name) {
        None => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => None,
    }
}

fn decode_tokens(text: &str) -> Option<Tokens> {
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    Some(Tokens {
        access_token: object.get("access_token")?.as_str()?.to_string(),
        refresh_token: optional_string(object, "refresh_token")?,
        expires_in: object.get("expires_in")?.as_f64()?,
        id_token: optional_string(object, "id_token")?,
        scope: optional_string(object, "scope")?,
    })
}

/// A `google.rpc.QuotaFailure` violation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Violation {
    pub quota_id: Option<String>,
    /// `String(quotaValue)`.
    pub quota_value: Option<String>,
}

/// An `error.details` entry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Detail {
    pub kind: Option<String>,
    pub retry_delay: Option<String>,
    pub violations: Option<Vec<Violation>>,
}

/// The decoded `error` member of an error body (`decodeError`).
#[derive(Debug, Clone, PartialEq)]
pub enum ErrorBody {
    Code(String),
    Status { message: Option<String>, details: Option<Vec<Detail>> },
}

/// `decodeError(text)?.error`: `{error: string | {message?, details?}}`, with every declared member of the right type.
pub fn decode_error(text: &str) -> Option<ErrorBody> {
    let value: Value = serde_json::from_str(text).ok()?;
    match value.as_object()?.get("error")? {
        Value::String(code) => Some(ErrorBody::Code(code.clone())),
        Value::Object(error) => {
            let message = optional_string(error, "message")?;
            let details = match error.get("details") {
                None => None,
                Some(Value::Array(items)) => Some(items.iter().map(decode_detail).collect::<Option<Vec<_>>>()?),
                Some(_) => return None,
            };
            Some(ErrorBody::Status { message, details })
        }
        _ => None,
    }
}

fn decode_detail(value: &Value) -> Option<Detail> {
    let object = value.as_object()?;
    let violations = match object.get("violations") {
        None => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|item| {
                    let item = item.as_object()?;
                    let quota_value = match item.get("quotaValue") {
                        None => None,
                        Some(Value::String(s)) => Some(s.clone()),
                        Some(Value::Number(n)) => Some(crate::json::js_string(&Value::Number(n.clone()))),
                        Some(_) => return None,
                    };
                    Some(Violation { quota_id: optional_string(item, "quotaId")?, quota_value })
                })
                .collect::<Option<Vec<_>>>()?,
        ),
        Some(_) => return None,
    };
    Some(Detail {
        kind: optional_string(object, "@type")?,
        retry_delay: optional_string(object, "retryDelay")?,
        violations,
    })
}

/// What one token request returned (`post`).
#[derive(Debug, Clone, Default)]
struct Posted {
    status: u16,
    tokens: Option<Tokens>,
    /// A string `error` (an OAuth error code).
    error: Option<String>,
    /// The `DPoP-Nonce` response header.
    nonce: Option<String>,
    /// The response's `Date`, in Unix seconds.
    server_time: Option<i64>,
}

/// A proof's inputs besides the URL.
#[derive(Debug, Clone)]
struct ProofInput {
    key: Key,
    jti: String,
    nonce: Option<String>,
    iat: Option<i64>,
}

impl Client {
    /// `post(http, form, proof)`: a token request with a DPoP proof and the client's credentials.
    async fn post(&self, form: &[(&str, &str)], proof: &ProofInput) -> FlowResult<Posted> {
        let iat = proof.iat.unwrap_or_else(|| ((self.clock)() / 1000) as i64);
        let signed = dpop::proof(&dpop::Proof {
            key: &proof.key,
            url: &self.token_url,
            jti: &proof.jti,
            iat,
            nonce: proof.nonce.as_deref(),
        })
        .map_err(FlowError::new)?;
        let mut pairs: Vec<(&str, &str)> = form.to_vec();
        pairs.push(("client_id", CLIENT_ID));
        pairs.push(("client_secret", CLIENT_SECRET));
        let response = self
            .http
            .post(&self.token_url)
            .header("DPoP", signed)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(pkce::form_encode(&pairs))
            .send()
            .await
            .map_err(|_| FlowError::new("Couldn't reach Google. Check your connection and try again."))?;
        let status = response.status().as_u16();
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let nonce = header("dpop-nonce");
        let server_time = header("date").and_then(|date| js_date_parse(&date)).map(|ms| (ms / 1000.0).floor() as i64);
        let text = response.text().await.unwrap_or_default();
        let error = match decode_error(&text) {
            Some(ErrorBody::Code(code)) => Some(code),
            _ => None,
        };
        Ok(Posted { status, tokens: if status == 200 { decode_tokens(&text) } else { None }, error, nonce, server_time })
    }

    /// `refresh(http, value)`.
    async fn refresh(&self, value: OAuthValue) -> FlowResult<OAuthValue> {
        let Some(metadata) = Metadata::decode(value.metadata.as_ref()) else {
            return Err(FlowError::new(format!("Sign in again to keep using your {NAME}.")));
        };
        let form = [("grant_type", "refresh_token"), ("refresh_token", value.refresh.as_str())];
        let mut proof = ProofInput { key: metadata.dpop_key.clone(), jti: random(24), nonce: metadata.dpop_nonce.clone(), iat: None };
        let mut result = self.post(&form, &proof).await?;
        // Two rejections are fixed by retrying once each, in either order. A stale nonce (and none at all after
        // sign-in, since sign-in and refresh use separate nonces) gets `use_dpop_nonce` with a fresh nonce. A clock
        // more than 10s ahead of Google's gets `invalid_dpop_proof`; the retry takes the proof time from `Date`.
        for _ in 0..2 {
            let fresh = result.nonce.clone().filter(|n| !n.is_empty() && proof.nonce.as_ref() != Some(n));
            if result.error.as_deref() == Some("use_dpop_nonce")
                && let Some(nonce) = fresh
            {
                proof.nonce = Some(nonce);
            } else if result.error.as_deref() == Some("invalid_dpop_proof")
                && proof.iat.is_none()
                && let Some(time) = result.server_time
            {
                proof.iat = Some(time);
            } else {
                break;
            }
            proof.jti = random(24);
            result = self.post(&form, &proof).await?;
        }
        if matches!(result.error.as_deref(), Some("invalid_grant" | "unauthorized_client")) {
            return Err(FlowError::new(format!("Your {NAME} sign-in expired. Run /connect to sign in with Google again.")));
        }
        let Some(tokens) = result.tokens else { return Err(failed(&result)) };
        let metadata = Metadata { dpop_nonce: result.nonce.or(proof.nonce), ..metadata };
        Ok(OAuthValue {
            method_id: value.method_id,
            access: tokens.access_token,
            refresh: tokens.refresh_token.unwrap_or(value.refresh),
            expires: expires_at((self.clock)(), tokens.expires_in),
            metadata: Some(metadata.encode()),
        })
    }

    /// `signIn(...)`: exchanges the code (the proof's `jti` is the code's hash; a code is single-use, so this is never
    /// retried), checks the tokens and the identity, then refreshes once right away.
    async fn sign_in(&self, storage: &dyn KvStore, code: &str, redirect: &str, verifier: &str, nonce: &str, key: Key) -> FlowResult<OAuthValue> {
        let form = [("grant_type", "authorization_code"), ("code", code), ("code_verifier", verifier), ("redirect_uri", redirect)];
        let proof = ProofInput { key: key.clone(), jti: pkce::base64url(&Sha256::digest(code.as_bytes())), nonce: None, iat: None };
        let result = self.post(&form, &proof).await?;
        let Some(tokens) = result.tokens.clone() else { return Err(failed(&result)) };
        let Some(refresh) = tokens.refresh_token else {
            let _ = storage.set(RECONSENT_KEY, json!(true)).await;
            return Err(FlowError::new("Google didn't return a refresh token. Sign in again to approve access."));
        };
        let Some(id_token) = tokens.id_token else {
            return Err(FlowError::new("Google didn't return the expected tokens. Sign in again."));
        };
        if !tokens.scope.as_deref().is_some_and(|scope| scope.split(' ').any(|s| s == QUOTA_SCOPE)) {
            return Err(FlowError::new("Google didn't grant access to your plan. Sign in again and approve access."));
        }
        let now = (self.clock)();
        let claims = id_token
            .split('.')
            .nth(1)
            .and_then(pkce::base64url_decode)
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|claims| decode_claims(&claims));
        let valid = claims.as_ref().is_some_and(|claims| {
            ["https://accounts.google.com", "accounts.google.com"].contains(&claims.iss.as_str())
                && claims.aud == CLIENT_ID
                && claims.nonce.as_deref() == Some(nonce)
                && claims.exp * 1000.0 >= now as f64 - 60_000.0
        });
        let Some(claims) = claims.filter(|_| valid) else {
            return Err(FlowError::new("Google returned an unexpected identity. Sign in again."));
        };
        // Google's guidance: refresh once right away, so a bad key or proof fails here instead of an hour later.
        let metadata = Metadata { email: claims.email, sub: claims.sub, dpop_key: key, dpop_nonce: None };
        let credential = self
            .refresh(OAuthValue {
                method_id: METHOD_ID.into(),
                access: tokens.access_token,
                refresh,
                expires: expires_at(now, tokens.expires_in),
                metadata: Some(metadata.encode()),
            })
            .await?;
        let _ = storage.set(RECONSENT_KEY, json!(false)).await;
        Ok(credential)
    }
}

struct Claims {
    iss: String,
    aud: String,
    exp: f64,
    sub: String,
    email: Option<String>,
    nonce: Option<String>,
}

fn decode_claims(value: &Value) -> Option<Claims> {
    let object = value.as_object()?;
    Some(Claims {
        iss: object.get("iss")?.as_str()?.to_string(),
        aud: object.get("aud")?.as_str()?.to_string(),
        exp: object.get("exp")?.as_f64()?,
        sub: object.get("sub")?.as_str()?.to_string(),
        email: optional_string(object, "email")?,
        nonce: optional_string(object, "nonce")?,
    })
}

fn failed(result: &Posted) -> FlowError {
    FlowError::new(format!(
        "Google sign-in failed: {}",
        result.error.clone().unwrap_or_else(|| format!("HTTP {}", result.status))
    ))
}

fn expires_at(now: u64, expires_in: f64) -> u64 {
    (now as f64 + expires_in * 1000.0).max(0.0) as u64
}

/// `OauthLoopback.random(bytes)`.
fn random(bytes: usize) -> String {
    pkce::base64url(&pkce::random_bytes(bytes))
}

/// `Date.parse(value)`: epoch ms.
fn js_date_parse(value: &str) -> Option<f64> {
    crate::js_date::parse(value).filter(|ms| !ms.is_nan())
}

/// `callbackError(params)`: the state is checked before (a mismatch is ignored, not an error).
pub fn callback_error(request: &impl Params) -> Option<String> {
    if request.param("error").as_deref() == Some("access_denied") {
        return Some("Google sign-in was cancelled.".into());
    }
    if request.has_param("error") {
        return Some("Google sign-in didn't finish. Try again.".into());
    }
    if request.param("code").is_some_and(|code| !code.trim().is_empty()) { None } else { Some("Missing authorization code".into()) }
}

fn options() -> CallbackPageOptions<'static> {
    CallbackPageOptions::provider(NAME)
}

#[async_trait]
impl OAuthMethod for GoogleAiPlan {
    fn integration_id(&self) -> String {
        INTEGRATION_ID.into()
    }

    fn info(&self) -> OAuthMethodInfo {
        OAuthMethodInfo::new(METHOD_ID, LABEL)
    }

    async fn authorize(&self, _answer: FormAnswer, scope: CancellationToken) -> FlowResult<AuthorizeResult> {
        let reconsent = self.storage.get(RECONSENT_KEY).await.ok().flatten() == Some(json!(true));
        let nonce = random(32);
        let key = dpop::key();
        let pkce = pkce::base64_pkce(32);
        let state = pkce::random_state();
        let (once, rx) = Once::<FlowResult<Received<String>>>::new();
        // `OauthLoopback.codeFlow` with a custom `error`: a pasted redirect passes the same check.
        let submit: SubmitFn = {
            let (once, state) = (once.clone(), state.clone());
            Arc::new(move |text: String| {
                let result = redirect::pasted(&text, &state).map(|(params, _)| {
                    once.complete(match callback_error(&params) {
                        Some(error) => Err(FlowError::new(error)),
                        None => Ok(Received::pasted(params.param("code").unwrap_or_default())),
                    });
                });
                Box::pin(async move { result })
            })
        };
        let expected = state.clone();
        let handler: Handler = Arc::new(move |request: Request| {
            let once = once.clone();
            let state = expected.clone();
            Box::pin(async move {
                if request.method != "GET" || request.path != "/oauth2callback" {
                    return Some(Response::new(404, ""));
                }
                // A stray request (a stale tab, a prefetch) must not end the sign-in, so only a matching state settles
                // it.
                if request.param("state").as_deref() != Some(state.as_str()) {
                    return Some(Response::new(400, "Invalid OAuth state"));
                }
                if let Some(error) = callback_error(&request) {
                    once.complete(Err(FlowError::new(error.clone())));
                    return Some(Response::html(400, super::refused_page(super::declined(&request, &state), &error, &options())));
                }
                let (responder, response) = tokio::sync::oneshot::channel();
                let code = request.param("code").unwrap_or_default();
                if !once.complete(Ok(Received { value: code, responder: Some(responder) })) {
                    return Some(Response::new(409, "OAuth callback already received"));
                }
                response.await.ok()
            })
        });
        let bound = bind("127.0.0.1", 0, None).await?;
        let port = bound.port;
        bound.serve(handler, scope);
        let redirect = format!("http://127.0.0.1:{port}/oauth2callback");
        let scopes = format!("openid email profile {QUOTA_SCOPE}");
        let mut query = vec![
            ("client_id", CLIENT_ID),
            ("redirect_uri", redirect.as_str()),
            ("response_type", "code"),
            ("scope", scopes.as_str()),
            ("access_type", "offline"),
            ("code_challenge", pkce.challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", state.as_str()),
            ("nonce", nonce.as_str()),
        ];
        // Google's guidance: omit prompt, unless the last sign-in came back without a refresh token.
        if reconsent {
            query.push(("prompt", "consent"));
        }
        let url = format!("{AUTHORIZE_URL}?{}", pkce::form_encode(&query));
        let client = self.client();
        let storage = self.storage.clone();
        let callback = async move {
            let Received { value: code, responder } = await_deferred(rx).await?;
            let result = client.sign_in(storage.as_ref(), &code, &redirect, &pkce.verifier, &nonce, key).await;
            let page = match &result {
                Ok(_) => Response::html(200, page::success(&options())),
                Err(error) => Response::html(400, page::error(&error.message, &options())),
            };
            Received::<()>::respond(responder, page);
            result
        };
        Ok(AuthorizeResult::auto(url, INSTRUCTIONS, callback).with_submit(submit).with_notice(NOTICE))
    }

    fn can_refresh(&self) -> bool {
        true
    }

    async fn refresh(&self, value: OAuthValue) -> FlowResult<OAuthValue> {
        self.client().refresh(value).await
    }

    fn can_revoke(&self) -> bool {
        true
    }

    /// Disconnect Google Account: Google's /revoke takes the refresh token without a DPoP proof. Removal waits on this,
    /// so it gives up after 5 seconds; the local credential is removed either way.
    async fn revoke(&self, value: OAuthValue) -> FlowResult<()> {
        let send = async {
            let response = self
                .ctx
                .http
                .post(&self.revoke_url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(pkce::form_encode(&[("token", value.refresh.as_str())]))
                .send()
                .await
                .map_err(|e| FlowError::new(e.to_string()))?;
            match response.status().as_u16() {
                200 => Ok(()),
                status => Err(FlowError::new(format!("Google revoke failed: HTTP {status}"))),
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), send).await.unwrap_or_else(|_| Err(FlowError::new("TimeoutError")))
    }

    fn label(&self, value: &OAuthValue) -> Option<String> {
        Metadata::decode(value.metadata.as_ref())?.email
    }
}

// ---------------------------------------------------------------------------------------------
// Session hooks
// ---------------------------------------------------------------------------------------------

/// The `http.request` hook: the Google package sends the token as an API key; the per-user quota endpoint takes it as
/// a bearer token and rejects keys. Google attributes traffic by a plain `<harness>/<semver>` User-Agent.
pub fn rewrite_request(request: &mut WireRequest, version: &str) {
    let token = request.headers.shift_remove("x-goog-api-key");
    if let Ok(mut url) = url::Url::parse(&request.url) {
        if let Some(path) = url.path().strip_suffix("/interactions") {
            let path = format!("{path}/interactions:createPerUserQuota");
            url.set_path(&path);
        }
        request.url = url.to_string();
    }
    if let Some(token) = token {
        request.headers.insert("authorization".into(), format!("Bearer {token}"));
    }
    request.headers.insert("user-agent".into(), format!("opencode/{}", semver(version).unwrap_or("0.0.0")));
}

/// `/^\d+\.\d+\.\d+/`: the version (its leading semver) when it starts like one.
fn semver(version: &str) -> Option<&str> {
    static PATTERN: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+").unwrap());
    PATTERN.is_match(version).then_some(version)
}

/// Whether the `http.response` hook reads a response with this status.
pub fn rewrites(status: u16) -> bool {
    matches!(status, 400 | 402 | 403 | 429)
}

/// Copy from Google's partner guide. The monthly allowance is shared by every model, so its message never suggests
/// switching models or upgrading.
pub const BURST: &str = "Google is limiting requests right now. Retrying shortly.";

pub fn unavailable() -> String {
    format!("This model or feature isn't available on the {NAME}. Switch to another Gemini model or use a Gemini API key.")
}

/// The `http.response` hook: Google's plan, allowance and burst errors become Google's copy. A 402 is a quota error,
/// which is shown once and not retried; a per-minute 429 keeps its headers, so the request waits Retry-After (15
/// seconds, or the time the message gives, without one) and runs again. `None` leaves the response as it is.
pub fn rewrite_response(response: &WireResponse) -> Option<WireResponse> {
    let status = response.status;
    if !rewrites(status) {
        return None;
    }
    let text = response.body.as_deref().unwrap_or("");
    let error = decode_error(text)?;
    let (message, details) = match error {
        ErrorBody::Code(message) => (message, vec![]),
        ErrorBody::Status { message, details } => (message.unwrap_or_default(), details.unwrap_or_default()),
    };
    let ends = |detail: &Detail, suffix: &str| detail.kind.as_deref().is_some_and(|k| k.ends_with(suffix));
    let violations: Vec<Violation> = details
        .iter()
        .filter(|d| ends(d, "google.rpc.QuotaFailure"))
        .flat_map(|d| d.violations.clone().unwrap_or_default())
        .collect();
    let header = |name: &str| response.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    let delay = details.iter().find(|d| ends(d, "google.rpc.RetryInfo")).and_then(|d| d.retry_delay.clone()).unwrap_or_default();
    let wait = [retry_after(header("retry-after")), retry_in(&delay), retry_in(&message)]
        .into_iter()
        .find(|w| *w != 0.0 && !w.is_nan())
        .unwrap_or(0.0);
    let copy = if status == 429 { Some(describe_limit(&message, &violations, wait)) } else { describe(status, &message, text) }?;
    let keep = copy == BURST;
    let mut headers: IndexMap<String, String> = if keep {
        response.headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.clone())).collect()
    } else {
        IndexMap::new()
    };
    if keep && !headers.contains_key("retry-after") {
        let seconds = wait.ceil();
        let seconds = if seconds == 0.0 || seconds.is_nan() { 15.0 } else { seconds };
        headers.insert("retry-after".into(), crate::json::js_string(&json!(seconds)));
    }
    if !headers.contains_key("content-type") {
        headers.insert("content-type".into(), "application/json".into());
    }
    Some(WireResponse {
        status: if keep { 429 } else { 402 },
        status_text: String::new(),
        headers,
        body: Some(json!({ "error": { "message": copy } }).to_string()),
    })
}

fn regex(pattern: &'static str) -> Regex {
    Regex::new(pattern).expect("pattern")
}

/// Google's three 429s: a model or feature the plan doesn't include (zero quota, or an upgrade request with no retry
/// time), the monthly allowance (its message, a non-minute quota, or a reset 5+ minutes away) and a per-minute burst.
/// Google may send a short default Retry-After with the allowance, so only 5+ minutes counts as a reset time.
pub fn describe_limit(message: &str, violations: &[Violation], wait: f64) -> String {
    let allowance_id = |id: Option<&str>| regex("Month|Per30Days|Week|PerDay").is_match(id.unwrap_or(""));
    let allowance = regex(r"(?i)reached (?:your monthly|today's) .*?(?:allowance|limit)").is_match(message);
    let sanitized = regex(
        r"(?i)rate limit exceeded(?: for model \S+)? \((?:limit: ([0-9]+) )?(?:tokens|requests|usage|allowance) per (?:month|day)\)",
    )
    .captures(message);
    let violation = violations.iter().find(|v| allowance_id(v.quota_id.as_deref())).or(violations.first());
    let upgrade_only = regex(r"(?i)please upgrade your tier").is_match(message)
        && !regex(r"(?i)please retry in").is_match(message)
        && wait <= 0.0;
    let zero = sanitized.as_ref().and_then(|c| c.get(1)).is_some_and(|m| m.as_str() == "0");
    let quota_zero = violation.and_then(|v| v.quota_value.as_deref()) == Some("0");
    if zero || (!allowance && (quota_zero || upgrade_only)) {
        return unavailable();
    }
    if !allowance && sanitized.is_none() && !allowance_id(violation.and_then(|v| v.quota_id.as_deref())) && wait < 300.0 {
        return BURST.into();
    }
    let reset = if wait >= 300.0 { format!(" It resets in {}.", duration(wait)) } else { String::new() };
    format!(
        "You've reached your monthly {PLAN} allowance in third-party apps.{reset} Switch to a Gemini API key (https://aistudio.google.com/apikey) or wait for it to reset. Learn more: {GUIDE_URL}"
    )
}

/// The 400, 402 and 403 copy. Scope, disabled-API and client errors are configuration problems, not plan
/// eligibility; the reason can sit in `error.details`, so the whole body is checked.
pub fn describe(status: u16, message: &str, body: &str) -> Option<String> {
    if status == 400 {
        if regex(r"(?i)not supported for per-user quota|(?:isn't|aren't) supported for this request").is_match(message) {
            return Some(unavailable());
        }
        return regex(r"(?i)location is not supported|not available in your current location").is_match(message).then(|| {
            "Gemini API access isn't available in your region. See https://ai.google.dev/gemini-api/docs/available-regions.".into()
        });
    }
    if regex(r"(?i)scope|SERVICE_DISABLED|serviceusage|oauth client is not authorized").is_match(body) {
        return None;
    }
    Some(format!("Your Google account doesn't have an eligible {NAME}. Upgrade to {PLAN} at {PLANS_URL} or use a Gemini API key."))
}

/// `retryAfter(value)`: seconds or an HTTP date (seconds from now, at least 0); 0 when absent or unreadable.
pub fn retry_after(value: Option<&str>) -> f64 {
    let Some(value) = value.filter(|v| !v.is_empty()) else { return 0.0 };
    let trimmed = value.trim();
    let seconds = if trimmed.is_empty() { Some(0.0) } else { trimmed.parse::<f64>().ok().filter(|s| s.is_finite()) };
    if let Some(seconds) = seconds {
        return seconds;
    }
    match js_date_parse(value) {
        Some(date) => ((date - crate::credentials::now_ms() as f64) / 1000.0).max(0.0),
        None => 0.0,
    }
}

/// `retryIn(text)`: Google can put the reset time in RetryInfo ("19104s") or the message ("Please retry in 5h18m24s").
pub fn retry_in(text: &str) -> f64 {
    let pattern = regex(r"(?i)^((?:[0-9]+(?:\.[0-9]+)?[hms])+)$|retry in ((?:[0-9]+(?:\.[0-9]+)?[hms])+)");
    let Some(captures) = pattern.captures(text.trim()) else { return 0.0 };
    let Some(value) = captures.get(1).or(captures.get(2)) else { return 0.0 };
    regex(r"(?i)([0-9]+(?:\.[0-9]+)?)([hms])")
        .captures_iter(value.as_str())
        .map(|part| {
            let amount: f64 = part[1].parse().unwrap_or(0.0);
            let unit = match part[2].to_ascii_lowercase().as_str() {
                "h" => 3600.0,
                "m" => 60.0,
                _ => 1.0,
            };
            amount * unit
        })
        .sum()
}

/// `duration(seconds)`: `3d 5h`, `5h 18m` or `12m`.
pub fn duration(seconds: f64) -> String {
    let total = (seconds / 60.0).round().max(1.0) as u64;
    if total >= 1440 {
        return format!("{}d {}h", total / 1440, (total % 1440) / 60);
    }
    if total >= 60 { format!("{}h {}m", total / 60, total % 60) } else { format!("{total}m") }
}

/// The transient-error `retry` hook: admitted requests are charged even when they fail, so a 503 or 504 that would be
/// retried gets Google's two retries, 2s then 4s. `attempt` is the attempt about to run: 2 is the first retry.
pub fn transient_retry(status: Option<u16>, attempt: u32, decision: &Value) -> Option<Value> {
    if decision.get("retry").and_then(Value::as_bool) != Some(true) || !matches!(status, Some(503 | 504)) {
        return None;
    }
    Some(if attempt > 3 { json!({ "retry": false }) } else { json!({ "retry": true, "delay": 2000u64 << (attempt.saturating_sub(2)) }) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_as_google_writes_them() {
        assert_eq!(duration(277_200.0), "3d 5h");
        assert_eq!(duration(3600.0), "1h 0m");
        assert_eq!(duration(19_104.0), "5h 18m");
        assert_eq!(duration(10.0), "1m");
        assert_eq!(retry_in("19104s"), 19_104.0);
        assert_eq!(retry_in("Please retry in 5h18m24s or upgrade"), 19_104.0);
        assert_eq!(retry_in("1.5s"), 1.5);
        assert_eq!(retry_in("Resource exhausted."), 0.0);
        assert_eq!(retry_after(Some("15")), 15.0);
        assert_eq!(retry_after(Some("Tue, 01 Dec 2020 12:00:00 GMT")), 0.0);
        assert_eq!(retry_after(None), 0.0);
    }

    #[test]
    fn transient_errors_get_two_retries() {
        let retry = json!({"retry": true, "delay": 1000});
        assert_eq!(transient_retry(Some(503), 2, &retry), Some(json!({"retry": true, "delay": 2000})));
        assert_eq!(transient_retry(Some(504), 3, &retry), Some(json!({"retry": true, "delay": 4000})));
        assert_eq!(transient_retry(Some(503), 4, &retry), Some(json!({"retry": false})));
        assert_eq!(transient_retry(Some(500), 2, &retry), None);
        assert_eq!(transient_retry(Some(503), 2, &json!({"retry": false})), None);
    }

    #[test]
    fn requests_go_to_the_per_user_quota_endpoint_with_a_bearer() {
        let mut request = WireRequest {
            url: "https://generativelanguage.googleapis.com/v1beta/interactions?alt=sse".into(),
            method: "POST".into(),
            headers: [("x-goog-api-key".to_string(), "access-token".to_string()), ("content-type".into(), "application/json".into())]
                .into_iter()
                .collect(),
            body: Some("{}".into()),
        };
        rewrite_request(&mut request, "1.2.3-beta");
        assert_eq!(request.url, "https://generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota?alt=sse");
        assert_eq!(request.headers.get("authorization").map(String::as_str), Some("Bearer access-token"));
        assert!(!request.headers.contains_key("x-goog-api-key"));
        assert_eq!(request.headers.get("user-agent").map(String::as_str), Some("opencode/1.2.3-beta"));
        assert_eq!(request.body.as_deref(), Some("{}"));
        let mut other = WireRequest { url: "https://example.com/v1/models".into(), ..request.clone() };
        rewrite_request(&mut other, "local");
        assert_eq!(other.url, "https://example.com/v1/models");
        assert_eq!(other.headers.get("user-agent").map(String::as_str), Some("opencode/0.0.0"));
    }
}
