//! `IdentityOidc`: OpenID Connect sign-in for an identity: discovery from the issuer, authorization code with PKCE,
//! the loopback callback or a pasted redirect, and refresh. It shares the OAuth pieces MCP sign-in uses.

use std::sync::Arc;

use oc_ai::credentials::callback::{Handler, Once, Request, Response};
use oc_ai::credentials::integration::{FlowError, FlowResult};
use oc_ai::credentials::page::{self, CallbackPageOptions};
use oc_ai::credentials::{AuthorizeResult, OAuthValue};
use oc_config::schema::{IdentityOidc, IdentityToken};
use oc_mcp::oauth::discovery::AuthServerMetadata;
use oc_mcp::oauth::fetch::Fetcher;
use oc_mcp::oauth::Tokens;
use oc_mcp::McpError;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

const DEFAULT_SCOPE: &str = "openid";
const UNKNOWN_LIFETIME_MS: f64 = 60.0 * 60.0 * 1000.0;

/// Why a refresh failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshError {
    /// `IdentityOidc.RefreshRejected`: the identity provider refused the refresh token or the client: only a new
    /// sign-in helps.
    Rejected(String),
    Other(String),
}

impl RefreshError {
    pub fn message(&self) -> String {
        match self {
            Self::Rejected(message) | Self::Other(message) => message.clone(),
        }
    }
}

/// What the browser's redirect (or a pasted one) brought: the code, the issuer it names, and the browser's pending
/// request, answered once the exchange is done.
struct Received {
    code: String,
    iss: Option<String>,
    responder: Option<tokio::sync::oneshot::Sender<Response>>,
}

fn fetcher(identity: &IdentityOidc) -> Fetcher {
    Fetcher::new(identity.name.clone())
}

fn client(identity: &IdentityOidc) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("client_id".into(), Value::String(identity.client_id.clone()));
    if let Some(secret) = identity.client_secret.as_ref().filter(|s| !s.is_empty()) {
        out.insert("client_secret".into(), Value::String(secret.clone()));
    }
    out
}

fn scope(identity: &IdentityOidc) -> &str {
    identity.scope.as_deref().unwrap_or(DEFAULT_SCOPE)
}

async fn discover(identity: &IdentityOidc, fetch: &Fetcher) -> Result<AuthServerMetadata, String> {
    match oc_mcp::oauth::discovery::discover_metadata(fetch, &identity.issuer).await {
        Ok(Some(metadata)) => Ok(metadata),
        Ok(None) => Err(format!("No OpenID configuration found for {} at {}", identity.name, identity.issuer)),
        Err(error) => Err(error.to_string()),
    }
}

/// The identity provider sends the browser, and the code, to the redirect URI: it must reach this sign-in's listener.
fn loopback_redirect(identity: &IdentityOidc) -> FlowResult<Option<url::Url>> {
    let Some(redirect_uri) = &identity.redirect_uri else { return Ok(None) };
    let invalid = |reason: String| FlowError::new(format!("Invalid redirect_uri for {}: {redirect_uri} {reason}", identity.name));
    let Some(url) = url::Url::parse(redirect_uri).ok().filter(|u| u.scheme() == "http") else {
        return Err(invalid("isn't an http:// URL".into()));
    };
    let host = url.host_str().unwrap_or("");
    if host != "127.0.0.1" && host != "localhost" {
        return Err(invalid("isn't on 127.0.0.1 or localhost".into()));
    }
    // `URL.port` is empty for a scheme's default port too.
    let Some(port) = url.port() else { return Err(invalid("names no port".into())) };
    if let Some(callback) = identity.callback_port
        && port != callback
    {
        return Err(invalid(format!("doesn't use callback_port {callback}")));
    }
    Ok(Some(url))
}

/// `IdentityOidc.authorize`: discovers the issuer's endpoints, listens for the browser's redirect on 127.0.0.1, and
/// trades the code for tokens. The browser's page waits for the exchange, so it never reports success for a rejected
/// code.
pub async fn authorize(id: &str, identity: &IdentityOidc, scope_token: CancellationToken) -> FlowResult<AuthorizeResult> {
    let name = identity.name.clone();
    let fetch = fetcher(identity);
    let metadata = discover(identity, &fetch).await.map_err(FlowError::new)?;
    let redirect = loopback_redirect(identity)?;
    let path = redirect.as_ref().map(|u| u.path().to_string()).unwrap_or_else(|| "/callback".into());
    let state = oc_ai::credentials::pkce::base64url(&oc_ai::credentials::pkce::random_bytes(32));
    let (once, rx) = Once::<FlowResult<Received>>::new();

    let handler: Handler = {
        let (once, state, path, name) = (once.clone(), state.clone(), path.clone(), name.clone());
        Arc::new(move |request: Request| {
            let (once, state, path, name) = (once.clone(), state.clone(), path.clone(), name.clone());
            Box::pin(async move {
                let options = CallbackPageOptions::provider(&name);
                if request.path != path {
                    return Some(Response::new(404, "Not found"));
                }
                let present = |key: &str| request.param(key).is_some_and(|v| !v.is_empty());
                // Browsers can reach the callback without OAuth parameters (prefetches, reloads); keep waiting for
                // the redirect.
                if request.param("state").is_none() && !present("code") && !present("error") {
                    return Some(Response::html(400, page::error("Missing authorization code", &options)));
                }
                // A request without this sign-in's state didn't come from its redirect, so it can't end the sign-in
                // either.
                if request.param("state").as_deref() != Some(state.as_str()) {
                    return Some(Response::html(400, page::error("This link belongs to a different sign-in", &options)));
                }
                let fail = |reason: String, cancelled: bool| {
                    once.complete(Err(FlowError::new(reason.clone())));
                    Some(Response::html(400, if cancelled { page::cancelled(&options) } else { page::error(&reason, &options) }))
                };
                let error = request.param("error_description").or_else(|| request.param("error"));
                if let Some(error) = error.filter(|e| !e.is_empty()) {
                    return fail(error, request.param("error").as_deref() == Some("access_denied"));
                }
                let Some(code) = request.param("code").filter(|c| !c.is_empty()) else {
                    return fail("Missing authorization code".into(), false);
                };
                let (responder, response) = tokio::sync::oneshot::channel();
                let received = Received { code, iss: request.param("iss"), responder: Some(responder) };
                if !once.complete(Ok(received)) {
                    return Some(Response::new(409, "OAuth callback already received"));
                }
                response.await.ok()
            })
        })
    };

    let wanted = identity.callback_port.or_else(|| redirect.as_ref().and_then(|u| u.port())).unwrap_or(0);
    let bound = oc_ai::credentials::callback::bind("127.0.0.1", wanted).await.map_err(|error| match error.kind() {
        std::io::ErrorKind::AddrInUse => FlowError::new(format!("Port {wanted} for the {name} sign-in callback is in use")),
        _ => FlowError::new(error.to_string()),
    })?;
    let port = bound.port;
    // The listener closes with the sign-in, or here when it can't start.
    let listening = scope_token.child_token();
    bound.serve(handler, listening.clone());
    let started = (|| {
        if let Some(redirect) = &redirect
            && redirect.port() != Some(port)
        {
            return Err(FlowError::new(format!(
                "The {name} sign-in callback listens on {port}, not {}",
                redirect.port().map(|p| p.to_string()).unwrap_or_default()
            )));
        }
        let redirect_uri = identity.redirect_uri.clone().unwrap_or_else(|| format!("http://127.0.0.1:{port}{path}"));
        let (mut url, verifier) = oc_mcp::oauth::start_authorization(
            &identity.issuer,
            Some(&metadata),
            &client(identity),
            &redirect_uri,
            Some(scope(identity)),
            Some(&state),
            None,
        )
        .map_err(|e| FlowError::new(e.to_string()))?;
        // Google issues a refresh token only when asked with its own access_type, not the offline_access scope.
        if url.host_str() == Some("accounts.google.com") && !url.query_pairs().any(|(k, _)| k == "access_type") {
            url.query_pairs_mut().append_pair("access_type", "offline");
        }
        Ok((url, verifier, redirect_uri))
    })();
    let (url, verifier, redirect_uri) = match started {
        Ok(started) => started,
        Err(error) => {
            listening.cancel();
            return Err(error);
        }
    };

    let callback = {
        let (identity, id, name) = (identity.clone(), id.to_string(), name.clone());
        async move {
            let received = rx.await.unwrap_or_else(|_| Err(FlowError::new("OAuth callback server closed")));
            let result = match received {
                Ok(Received { code, iss, responder }) => {
                    let exchanged = oc_mcp::oauth::exchange_authorization(
                        &fetch,
                        &identity.issuer,
                        Some(&metadata),
                        &client(&identity),
                        &code,
                        iss.as_deref(),
                        &verifier,
                        &redirect_uri,
                    )
                    .await
                    .map_err(|e| FlowError::new(e.to_string()))
                    .map(|tokens| to_credential(crate::identity::METHOD, &identity, &tokens, None));
                    let options = CallbackPageOptions::provider(&name);
                    let page = match &exchanged {
                        Ok(_) => Response::html(200, page::success(&options)),
                        Err(error) => Response::html(400, page::error(&error.message, &options)),
                    };
                    if let Some(responder) = responder {
                        let _ = responder.send(page);
                    }
                    exchanged
                }
                Err(error) => Err(error),
            };
            match &result {
                Ok(_) => tracing::info!(identity = %id, "identity sign-in completed"),
                Err(error) => tracing::warn!(identity = %id, message = %error.message, "identity sign-in failed"),
            }
            result
        }
    };
    let submit = oc_ai::credentials::redirect::submit(state, once, |code, params| {
        use oc_ai::credentials::redirect::Params;
        Received { code, iss: params.param("iss"), responder: None }
    });
    Ok(AuthorizeResult::auto(url.to_string(), // Some identity providers (Okta) show their own error page for a refused user and never redirect back.
        format!("Sign in to {name} in your browser. This window will close automatically. If the browser shows an error instead, cancel here and contact your administrator."), callback)
        .with_submit(submit))
}

/// `IdentityOidc.refresh`: renews a credential with its refresh token. Fails with [`RefreshError::Rejected`] when
/// only a new sign-in helps, which includes a refresh that leaves an identity that sends the ID token without a valid
/// one (2.6.4).
pub async fn refresh(identity: &IdentityOidc, current: &OAuthValue) -> Result<OAuthValue, RefreshError> {
    // Never sends a refresh token to an issuer or client other than the one that issued it.
    if !crate::identity::owns(identity, current) {
        return Err(RefreshError::Other(format!("The credential wasn't issued by {} for this client", identity.issuer)));
    }
    if current.refresh.is_empty() {
        return Err(RefreshError::Rejected("no refresh token".into()));
    }
    let fetch = fetcher(identity);
    let metadata = discover(identity, &fetch).await.map_err(RefreshError::Other)?;
    // Some identity providers (Microsoft Entra ID) refuse a refresh that names no scope.
    let tokens = oc_mcp::oauth::refresh_authorization(&fetch, &identity.issuer, Some(&metadata), &client(identity), &current.refresh, Some(scope(identity)))
        .await
        .map_err(|error| match &error {
            McpError::OAuth { code, message } if matches!(code.as_str(), "invalid_grant" | "invalid_client" | "unauthorized_client") => {
                RefreshError::Rejected(message.clone())
            }
            _ => RefreshError::Other(error.to_string()),
        })?;
    let renewed = to_credential(&current.method_id, identity, &tokens, Some(current));
    if identity.token == Some(IdentityToken::Id) && renewed.meta_str("idToken").is_none_or(str::is_empty) {
        return Err(RefreshError::Rejected("the refresh returned no ID token and the previous one expired".into()));
    }
    Ok(renewed)
}

/// The credential an exchange or a refresh leaves.
pub fn to_credential(method_id: &str, identity: &IdentityOidc, tokens: &Tokens, previous: Option<&OAuthValue>) -> OAuthValue {
    let now = oc_ai::credentials::now_ms() as f64;
    let expiry = crate::identity::expiry;
    // A refresh may leave the ID token out; the previous one is kept only while it is still valid.
    let reusable = previous
        .and_then(|p| p.meta_str("idToken"))
        .filter(|previous| expiry(previous).unwrap_or(0.0) > now)
        .map(String::from);
    let id_token = tokens.id_token.clone().or(reusable);
    let refresh = tokens.refresh_token.clone().or_else(|| previous.map(|p| p.refresh.clone())).unwrap_or_default();
    // Without a lifetime, a JWT access token's own expiry applies. An opaque token is renewed hourly while there is a
    // refresh token to renew it with, and otherwise sent until the gateway refuses it.
    let access = match tokens.expires_in.filter(|e| *e != 0.0 && !e.is_nan()) {
        Some(expires_in) => now + expires_in * 1000.0,
        None => expiry(&tokens.access_token).unwrap_or(if refresh.is_empty() { 0.0 } else { now + UNKNOWN_LIFETIME_MS }),
    };
    let id = match (&identity.token, &id_token) {
        (Some(IdentityToken::Id), Some(id_token)) if !id_token.is_empty() => expiry(id_token).unwrap_or(0.0),
        _ => 0.0,
    };
    let expires = if access != 0.0 && id != 0.0 { access.min(id) } else if access != 0.0 { access } else { id };
    let mut metadata = Map::new();
    // Binds the credential to this identity provider and client; see `owns`.
    metadata.insert("issuer".into(), Value::String(identity.issuer.clone()));
    metadata.insert("client_id".into(), Value::String(identity.client_id.clone()));
    if let Some(scope) = tokens.scope.as_ref().filter(|s| !s.is_empty()) {
        metadata.insert("scope".into(), Value::String(scope.clone()));
    }
    if let Some(id_token) = id_token.filter(|t| !t.is_empty()) {
        metadata.insert("idToken".into(), Value::String(id_token));
    }
    OAuthValue {
        method_id: method_id.to_string(),
        access: tokens.access_token.clone(),
        refresh,
        expires: if expires > 0.0 { expires as u64 } else { 0 },
        metadata: Some(metadata),
    }
}
