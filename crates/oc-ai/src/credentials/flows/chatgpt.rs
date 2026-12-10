//! ChatGPT token sharing (`packages/core/src/plugin/provider/chatgpt.ts`, spec §6.4.1).

use super::{Received, await_deferred, bind};
use crate::credentials::callback::{Handler, Once, Request, Response};
use crate::credentials::redirect::{self, Params};
use crate::credentials::form::FormAnswer;
use crate::credentials::http::{FlowContext, str_field};
use crate::credentials::integration::{AuthorizeResult, FlowError, FlowResult, OAuthMethod, OAuthMethodInfo};
use crate::credentials::kv::KvStore;
use crate::credentials::page::{self, CallbackPageOptions};
use crate::credentials::pkce::{self, Pkce};
use crate::credentials::{CredentialValue, Metadata, OAuthValue, now_ms};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// First-time sign-in registers a user-owned client; OpenAI returns its issued client ID on the callback.
pub const REGISTRATION_CLIENT_ID: &str = "dynamic_agent_client";
pub const AGENT_NAME: &str = "OpenCode";
pub const ISSUER: &str = "https://auth.openai.com";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const TOKEN_SHARING_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const INTEGRATION_ID: &str = "openai";
pub const METHOD_ID: &str = "chatgpt-token-sharing";
pub const LABEL: &str = "Sign in with ChatGPT";
/// Plugin storage key of the persistent `urn:uuid:` agent host id.
pub const HOST_ID_KEY: &str = "chatgpt-agent-host-id";
/// Plugin storage key of the clients whose refresh token OpenAI rejected (`expiredKey`). Signing in while the active
/// connection is one of these reconnects it.
pub const EXPIRED_KEY: &str = "chatgpt-expired-clients";
pub const INSTRUCTIONS: &str = "Complete authorization in your browser. This window will close automatically.";

/// Error codes in a response body that forbid session retries (`nonRetryableSharingCodes`).
pub const NON_RETRYABLE_SHARING_CODES: &[&str] = &[
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_workplace_individual_usage_limit_exceeded",
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "chatpass_v2_scope_not_authorized",
    "chatpass_v2_invalid_authorization_context",
];

/// The metadata of a ChatGPT token-sharing credential (`Metadata`): its issued client, the scopes it got and the
/// account's email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInMetadata {
    pub client_id: String,
    pub scopes: Option<Vec<String>>,
    /// Preselects the account when it reconnects; goes away with the credential on logout.
    pub email: Option<String>,
}

impl SignInMetadata {
    pub fn client(client_id: impl Into<String>) -> Self {
        Self { client_id: client_id.into(), scopes: None, email: None }
    }
}

/// The metadata of the active ChatGPT credential, if any.
pub type SavedClientId = Arc<dyn Fn() -> futures::future::BoxFuture<'static, Option<SignInMetadata>> + Send + Sync>;

/// A [`SavedClientId`] that never has an active credential.
pub fn no_saved_client_id() -> SavedClientId {
    Arc::new(|| Box::pin(async { None }))
}

/// `decodeMetadata`: `{clientID: string, scopes?: string[], email?: string, models?: RemoteModel[]}`.
pub fn decode_metadata(metadata: Option<&serde_json::Map<String, serde_json::Value>>) -> Option<SignInMetadata> {
    let metadata = metadata?;
    let scopes = match metadata.get("scopes") {
        None => None,
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => {
            Some(items.iter().filter_map(|s| s.as_str().map(String::from)).collect())
        }
        Some(_) => return None,
    };
    let email = match metadata.get("email") {
        None => None,
        Some(Value::String(email)) => Some(email.clone()),
        Some(_) => return None,
    };
    if let Some(models) = metadata.get("models")
        && !models.as_array().is_some_and(|a| a.iter().all(Value::is_object))
    {
        return None;
    }
    Some(SignInMetadata { client_id: metadata.get("clientID")?.as_str()?.to_string(), scopes, email })
}

/// `expiredClients`: the stored list of expired clients; anything but a list of strings counts as none.
pub async fn expired_clients(storage: &dyn KvStore) -> Vec<String> {
    match storage.get(EXPIRED_KEY).await {
        Ok(Some(Value::Array(items))) if items.iter().all(Value::is_string) => {
            items.iter().filter_map(|s| s.as_str().map(String::from)).collect()
        }
        _ => vec![],
    }
}

/// The client id of the `openai` integration's **active connection** (chatgpt.ts:218-237): the
/// connection `Integration.connection.active` picks (stored credentials first, then env-var
/// connections), resolved (an expiring OAuth token is refreshed; a failed refresh means none). Only
/// a ChatGPT token-sharing OAuth credential has one; an env-var or API-key connection has none.
pub fn active_connection_client_id(integrations: std::sync::Weak<crate::credentials::integration::Integrations>) -> SavedClientId {
    Arc::new(move || {
        let integrations = integrations.clone();
        Box::pin(async move {
            let integrations = integrations.upgrade()?;
            let connection = integrations.active(INTEGRATION_ID).await.ok().flatten()?;
            match integrations.resolve(&connection).await.ok().flatten()? {
                CredentialValue::Oauth { method_id, metadata, .. } if method_id == METHOD_ID => decode_metadata(metadata.as_ref()),
                _ => None,
            }
        })
    })
}

pub struct ChatGptTokenSharing {
    pub ctx: FlowContext,
    pub storage: Arc<dyn KvStore>,
    pub saved_client_id: SavedClientId,
    pub issuer: String,
    pub jwks_url: String,
}

impl ChatGptTokenSharing {
    pub fn new(ctx: FlowContext, storage: Arc<dyn KvStore>, saved_client_id: SavedClientId) -> Self {
        Self {
            ctx,
            storage,
            saved_client_id,
            issuer: ISSUER.into(),
            jwks_url: format!("{ISSUER}/.well-known/jwks.json"),
        }
    }

    fn token_url(&self) -> String {
        format!("{}/api/accounts/oauth/token", self.issuer)
    }

    async fn host_id(&self) -> FlowResult<String> {
        let stored = self.storage.get(HOST_ID_KEY).await.map_err(|e| FlowError::new(e.to_string()))?;
        if let Some(Value::String(id)) = stored {
            return Ok(id);
        }
        let id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
        self.storage.set(HOST_ID_KEY, json!(id)).await.map_err(|e| FlowError::new(e.to_string()))?;
        Ok(id)
    }
}

/// Authorize URL (`authorizeURL`), parameters in upstream order. `login_hint` preselects the account being
/// reconnected.
#[allow(clippy::too_many_arguments)]
pub fn authorize_url(
    issuer: &str,
    redirect: &str,
    pkce: &Pkce,
    state: &str,
    nonce: &str,
    saved_id: Option<&str>,
    host_id: &str,
    login_hint: Option<&str>,
) -> String {
    let scope = format!("openid profile email offline_access resource.invoke {TOKEN_SHARING_SCOPE}");
    let mut pairs: Vec<(&str, &str)> = vec![("client_id", saved_id.unwrap_or(REGISTRATION_CLIENT_ID))];
    if saved_id.is_none() {
        pairs.push(("agent_name_hint", AGENT_NAME));
    }
    pairs.push(("ext_agent_host_id", host_id));
    if let Some(email) = login_hint {
        pairs.push(("login_hint", email));
    }
    pairs.extend([
        ("response_type", "code"),
        ("redirect_uri", redirect),
        ("scope", scope.as_str()),
        ("resource", RESOURCE),
        ("state", state),
        ("nonce", nonce),
        ("code_challenge_method", "S256"),
        ("code_challenge", pkce.challenge.as_str()),
    ]);
    format!("{issuer}/api/accounts/authorize?{}", pkce::form_encode(&pairs))
}

struct Callback {
    code: String,
    client_id: Option<String>,
}

fn options() -> CallbackPageOptions<'static> {
    CallbackPageOptions::provider("ChatGPT")
}

#[async_trait]
impl OAuthMethod for ChatGptTokenSharing {
    fn integration_id(&self) -> String {
        INTEGRATION_ID.into()
    }

    fn info(&self) -> OAuthMethodInfo {
        OAuthMethodInfo::new(METHOD_ID, LABEL)
    }

    async fn authorize(&self, _answer: FormAnswer, scope: CancellationToken) -> FlowResult<AuthorizeResult> {
        let host_id = self.host_id().await?;
        let pkce = pkce::base64_pkce(32);
        let state = pkce::random_state();
        let nonce = pkce::random_state();
        // Each issued client only accepts its own ChatGPT account. Signing in while connected adds another account,
        // which needs a new client, unless the active connection has expired and this reconnects it.
        let active = (self.saved_client_id)().await;
        let expired = expired_clients(self.storage.as_ref()).await;
        let reconnect = active.filter(|metadata| expired.contains(&metadata.client_id));
        let saved_id = reconnect.as_ref().map(|metadata| metadata.client_id.clone());
        let (once, rx) = Once::<FlowResult<Received<Callback>>>::new();
        let submit = redirect::submit(state.clone(), once.clone(), |code, params| {
            Received::pasted(Callback { code, client_id: params.param("client_id") })
        });
        let expected_state = state.clone();
        let handler: Handler = Arc::new(move |request: Request| {
            let once = once.clone();
            let state = expected_state.clone();
            Box::pin(async move {
                if request.path != "/auth/callback" {
                    return Some(Response::not_found("Not found"));
                }
                let error = request.param("error_description").or_else(|| request.param("error"));
                let code = request.param("code");
                if let Some(error) = error {
                    once.complete(Err(FlowError::new(error.clone())));
                    return Some(Response::html(400, super::refused_page(super::declined(&request, &state), &error, &options())));
                }
                let code = match code {
                    Some(code) if !code.is_empty() && request.param("state").as_deref() == Some(state.as_str()) => code,
                    code => {
                        let message = if code.is_some_and(|c| !c.is_empty()) {
                            "Invalid OAuth state"
                        } else {
                            "Missing authorization code"
                        };
                        once.complete(Err(FlowError::new(message)));
                        return Some(Response::html(400, page::error(message, &options())));
                    }
                };
                let (responder, response) = tokio::sync::oneshot::channel();
                let callback = Callback { code, client_id: request.param("client_id") };
                if !once.complete(Ok(Received { value: callback, responder: Some(responder) })) {
                    return Some(Response::new(409, "OAuth callback already received"));
                }
                response.await.ok()
            })
        });
        let bound = bind("127.0.0.1", 0, None).await?;
        let port = bound.port;
        bound.serve(handler, scope);
        let redirect = format!("http://127.0.0.1:{port}/auth/callback");
        let login_hint = reconnect.as_ref().and_then(|metadata| metadata.email.as_deref());
        let url = authorize_url(&self.issuer, &redirect, &pkce, &state, &nonce, saved_id.as_deref(), &host_id, login_hint);

        let ctx = self.ctx.clone();
        let token_url = self.token_url();
        let issuer = self.issuer.clone();
        let jwks_url = self.jwks_url.clone();
        let storage = self.storage.clone();
        let callback = async move {
            let received = await_deferred(rx).await?;
            let Received { value, responder } = received;
            let result = async {
                // Reauthorization callbacks may omit the client ID; reuse the one this attempt started with.
                if let (Some(saved), Some(returned)) = (&saved_id, &value.client_id)
                    && saved != returned
                {
                    return Err(FlowError::new("ChatGPT returned a different client than this connection. Connect again."));
                }
                let Some(client_id) = saved_id.clone().or(value.client_id.clone()) else {
                    return Err(FlowError::new("ChatGPT sign-in did not return a client ID. Connect again."));
                };
                let tokens = exchange(&ctx, &token_url, &value.code, &client_id, &redirect, &pkce).await?;
                let scopes = str_field(&tokens, "scope");
                if !scopes.as_deref().unwrap_or("").split(' ').any(|s| s == TOKEN_SHARING_SCOPE) {
                    return Err(FlowError::new(
                        "ChatGPT sign-in finished without token sharing. Sign in again and allow token sharing, or connect OpenAI with an API key.",
                    ));
                }
                let Some(id_token) = str_field(&tokens, "id_token").filter(|t| !t.is_empty()) else {
                    return Err(FlowError::new("ChatGPT sign-in did not return an ID token."));
                };
                let email = verify_id_token(&ctx, &id_token, &client_id, &nonce, &issuer, &jwks_url).await?;
                let stale = expired_clients(storage.as_ref()).await;
                if stale.contains(&client_id) {
                    let left: Vec<&String> = stale.iter().filter(|id| **id != client_id).collect();
                    storage.set(EXPIRED_KEY, json!(left)).await.map_err(|e| FlowError::new(e.to_string()))?;
                }
                credential(&tokens, &SignInMetadata { client_id, scopes: None, email })
            }
            .await;
            let page = match &result {
                Ok(_) => Response::html(200, page::success(&options())),
                Err(error) => Response::html(400, page::error(&error.message, &options())),
            };
            Received::<()>::respond(responder, page);
            result
        };
        Ok(AuthorizeResult::auto(url, INSTRUCTIONS, callback).with_submit(submit))
    }

    fn can_refresh(&self) -> bool {
        true
    }

    async fn refresh(&self, value: OAuthValue) -> FlowResult<OAuthValue> {
        let result = refresh(&self.ctx, &self.token_url(), &value).await;
        // A rejected refresh token marks the client expired, so the next sign-in reconnects it.
        if let Err(error) = &result
            && error.message == REFRESH_REJECTED
            && let Some(metadata) = decode_metadata(value.metadata.as_ref())
        {
            let mut expired = expired_clients(self.storage.as_ref()).await;
            if !expired.contains(&metadata.client_id) {
                expired.push(metadata.client_id);
                // The refresh still fails with its own error when the list can't be saved.
                let _ = self.storage.set(EXPIRED_KEY, json!(expired)).await;
            }
        }
        result
    }

    fn can_revoke(&self) -> bool {
        true
    }

    async fn revoke(&self, value: OAuthValue) -> FlowResult<()> {
        revoke(&self.ctx, &format!("{}/api/accounts/oauth/revoke", self.issuer), &value).await
    }
}

/// `revoke(value)`: revokes the refresh token so OpenAI ends the session; already-invalid tokens also answer 200.
/// Logout waits on this, so it gives up after 5 seconds; an unrevoked token just expires unused.
pub async fn revoke(ctx: &FlowContext, revoke_url: &str, value: &OAuthValue) -> FlowResult<()> {
    let Some(metadata) = decode_metadata(value.metadata.as_ref()) else {
        return Err(FlowError::new("This ChatGPT connection has no registered client ID."));
    };
    let body = pkce::form_encode(&[
        ("token", value.refresh.as_str()),
        ("token_type_hint", "refresh_token"),
        ("client_id", metadata.client_id.as_str()),
    ]);
    let send = async {
        let response = form_headers(ctx, ctx.http.post(revoke_url)).body(body).send().await.map_err(crate::credentials::http::transport)?;
        if !response.status().is_success() {
            return Err(FlowError::new(format!("Revocation failed: {}", response.status().as_u16())));
        }
        Ok(())
    };
    match tokio::time::timeout(std::time::Duration::from_secs(5), send).await {
        Ok(result) => result,
        Err(_) => Err(FlowError::new("Revocation timed out")),
    }
}

fn form_headers(ctx: &FlowContext, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("User-Agent", ctx.user_agent.as_str())
}

async fn post_form(ctx: &FlowContext, url: &str, pairs: &[(&str, &str)]) -> FlowResult<Value> {
    let body = pkce::form_encode(pairs);
    crate::credentials::http::request_json(form_headers(ctx, ctx.http.post(url)).body(body)).await
}

async fn exchange(
    ctx: &FlowContext,
    token_url: &str,
    code: &str,
    client_id: &str,
    redirect: &str,
    pkce: &Pkce,
) -> FlowResult<Value> {
    post_form(
        ctx,
        token_url,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("code_verifier", &pkce.verifier),
            ("redirect_uri", redirect),
            ("resource", RESOURCE),
        ],
    )
    .await
}

/// What a refresh fails with when OpenAI rejects the refresh token (`invalid_grant`).
pub const REFRESH_REJECTED: &str = "This ChatGPT sign-in has expired or was revoked. Connect again.";

/// `refresh(value)`: requires the credential's metadata (`decodeMetadata`), which the new one keeps.
pub async fn refresh(ctx: &FlowContext, token_url: &str, value: &OAuthValue) -> FlowResult<OAuthValue> {
    let Some(metadata) = decode_metadata(value.metadata.as_ref()) else {
        return Err(FlowError::new("This ChatGPT connection has no registered client ID. Connect again."));
    };
    let body = pkce::form_encode(&[
        ("grant_type", "refresh_token"),
        ("client_id", metadata.client_id.as_str()),
        ("refresh_token", &value.refresh),
        ("resource", RESOURCE),
    ]);
    // OpenAI answers invalid_grant when the refresh token expired or was revoked (`request(..., rejected)`).
    let response = form_headers(ctx, ctx.http.post(token_url)).body(body).send().await.map_err(crate::credentials::http::transport)?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        let invalid_grant = serde_json::from_str::<Value>(&text)
            .ok()
            .is_some_and(|v| v.as_object().and_then(|o| o.get("error")).and_then(Value::as_str) == Some("invalid_grant"));
        if invalid_grant {
            return Err(FlowError::new(REFRESH_REJECTED));
        }
        return Err(FlowError::new(format!("Request failed: {}", status.as_u16())));
    }
    let tokens: Value = response.json().await.map_err(crate::credentials::http::transport)?;
    credential(&tokens, &metadata)
}

/// Builds the stored credential: `{access, refresh, expires: now + (expires_in ?? 3600) s, metadata: {clientID,
/// scopes, email?}}`.
pub fn credential(tokens: &Value, metadata: &SignInMetadata) -> FlowResult<OAuthValue> {
    let access = str_field(tokens, "access_token").ok_or_else(|| FlowError::new("Invalid token response"))?;
    let refresh = str_field(tokens, "refresh_token").ok_or_else(|| FlowError::new("Invalid token response"))?;
    let expires_in = tokens.get("expires_in").and_then(Value::as_f64).unwrap_or(3600.0);
    let scopes: Vec<String> = match str_field(tokens, "scope") {
        Some(scope) => scope.split(' ').filter(|s| !s.is_empty()).map(String::from).collect(),
        None => metadata.scopes.clone().unwrap_or_default(),
    };
    let email = metadata.email.clone().filter(|email| !email.is_empty());
    let client_id = metadata.client_id.clone();
    let mut metadata = Metadata::new();
    metadata.insert("clientID".into(), json!(client_id));
    metadata.insert("scopes".into(), json!(scopes));
    if let Some(email) = email {
        metadata.insert("email".into(), json!(email));
    }
    Ok(OAuthValue {
        method_id: METHOD_ID.into(),
        refresh,
        access,
        expires: (now_ms() as f64 + expires_in * 1000.0).max(0.0) as u64,
        metadata: Some(metadata),
    })
}

/// Verifies the ID token against the issuer JWKS (RS256, `iss`, `aud`, required `exp`/`nonce`/`sub`, nonce
/// match) and returns its `email` claim, when it is a string. Any failure → `"ChatGPT sign-in returned an invalid ID
/// token."`.
pub async fn verify_id_token(
    ctx: &FlowContext,
    token: &str,
    client_id: &str,
    nonce: &str,
    issuer: &str,
    jwks_url: &str,
) -> FlowResult<Option<String>> {
    let invalid = || FlowError::new("ChatGPT sign-in returned an invalid ID token.");
    let response = ctx.http.get(jwks_url).send().await.map_err(|_| invalid())?;
    if !response.status().is_success() {
        return Err(invalid());
    }
    let jwks: Value = response.json().await.map_err(|_| invalid())?;
    verify_id_token_with_jwks(token, &jwks, client_id, nonce, issuer, now_ms() / 1000)
        .map(|claims| claims.get("email").and_then(Value::as_str).map(String::from))
        .map_err(|_| invalid())
}

/// Offline part of [`verify_id_token`]; `now` in epoch seconds. Returns the failure reason.
pub fn verify_id_token_with_jwks(
    token: &str,
    jwks: &Value,
    client_id: &str,
    nonce: &str,
    issuer: &str,
    now: u64,
) -> Result<Value, String> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err("malformed token".into());
    }
    let header: Value = pkce::base64url_decode(parts[0])
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("invalid header")?;
    if header.get("alg").and_then(Value::as_str) != Some("RS256") {
        return Err("unexpected alg".into());
    }
    let kid = header.get("kid").and_then(Value::as_str);
    let signature = pkce::base64url_decode(parts[2]).ok_or("invalid signature encoding")?;
    let message = format!("{}.{}", parts[0], parts[1]);
    let keys = jwks.get("keys").and_then(Value::as_array).ok_or("invalid JWKS")?;
    let candidates: Vec<&Value> = keys
        .iter()
        .filter(|k| k.get("kty").and_then(Value::as_str) == Some("RSA"))
        .filter(|k| k.get("alg").and_then(Value::as_str).is_none_or(|a| a == "RS256"))
        .filter(|k| k.get("use").and_then(Value::as_str).is_none_or(|u| u == "sig"))
        .filter(|k| kid.is_none_or(|kid| k.get("kid").and_then(Value::as_str) == Some(kid)))
        .collect();
    if candidates.is_empty() {
        return Err("no matching key".into());
    }
    let verified = candidates.iter().any(|key| {
        let (Some(n), Some(e)) = (
            key.get("n").and_then(Value::as_str).and_then(pkce::base64url_decode),
            key.get("e").and_then(Value::as_str).and_then(pkce::base64url_decode),
        ) else {
            return false;
        };
        ring::signature::RsaPublicKeyComponents { n: &n, e: &e }
            .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, message.as_bytes(), &signature)
            .is_ok()
    });
    if !verified {
        return Err("signature verification failed".into());
    }
    let claims = pkce::jwt_claims(token).ok_or("invalid claims")?;
    if claims.get("iss").and_then(Value::as_str) != Some(issuer) {
        return Err("unexpected iss".into());
    }
    let audience_ok = match claims.get("aud") {
        Some(Value::String(aud)) => aud == client_id,
        Some(Value::Array(items)) => items.iter().any(|a| a.as_str() == Some(client_id)),
        _ => false,
    };
    if !audience_ok {
        return Err("unexpected aud".into());
    }
    let exp = claims.get("exp").and_then(Value::as_f64).ok_or("missing exp")?;
    if exp <= now as f64 {
        return Err("expired".into());
    }
    if let Some(nbf) = claims.get("nbf") {
        if nbf.as_f64().is_none_or(|nbf| nbf > now as f64) {
            return Err("not yet valid".into());
        }
    }
    let sub = claims.get("sub").and_then(Value::as_str).ok_or("missing sub")?;
    if sub.trim().is_empty() {
        return Err("ID token subject is missing".into());
    }
    if claims.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return Err("ID token nonce does not match this sign-in attempt".into());
    }
    Ok(claims)
}

/// Whether a session retry must be forbidden for a ChatGPT token-sharing failure body.
pub fn forbids_retry(body: Option<&str>) -> bool {
    body.is_some_and(|body| NON_RETRYABLE_SHARING_CODES.iter().any(|code| body.contains(code)))
}
