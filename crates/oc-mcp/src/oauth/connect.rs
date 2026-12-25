//! The bearer tokens a connection sends (`connectProvider`, `core/src/mcp/oauth.ts`): the SDK's `AuthProvider`
//! with `token()` and `onUnauthorized`.
//!
//! It reads and refreshes only the credential row the caller selected, and one made without a credential stays
//! anonymous. A connection never starts a login, so a token the server refuses and that cannot be refreshed ends in
//! needs_auth.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::FutureExt;
use parking_lot::Mutex;
use reqwest::header::HeaderMap;
use serde_json::Value;
use url::Url;

use super::discovery::parse_www_authenticate;
use super::fetch::Fetcher;
use super::refresh::{self, REFRESH_AHEAD_MS, RefreshError};
use super::{McpCredentialStore, StoredCredential, discovery_from_credential, now_ms};
use crate::config::RemoteConfig;
use crate::error::McpError;

/// A connection's `AuthProvider`.
pub struct ConnectAuth {
    credential: Option<Credentialed>,
    identity: Option<IdentityAuth>,
}

/// Why an identity has no token for a server (`Identity.Error`, 2.5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityFailure {
    /// `Identity.SignInRequired`: only signing in to the identity helps, so the server waits in needs_auth.
    SignIn(String),
    /// `Identity.NotFound` or `Identity.Token`: the start fails.
    Other(String),
}

/// The Location's identities (`Identity.Service`), for servers that name one in `identity` instead of signing in
/// themselves (2.5.1; no flag since 2.6.4).
#[async_trait::async_trait]
pub trait McpIdentities: Send + Sync {
    /// Whether `id` is an OpenID Connect identity, the kind with a sign-in a server offers. A command identity needs
    /// none, and an identity no config defines offers none.
    fn oidc(&self, id: &str) -> bool;
    /// The identity's name, as messages show it.
    fn name(&self, id: &str) -> Option<String>;
    /// A current token, renewed when it is about to expire. Asked again for every request.
    async fn token(&self, id: &str) -> Result<String, IdentityFailure>;
    /// The identity's definition, to tell when it changes under the same ID (2.6.4 #71235); `None` when none is
    /// defined.
    fn definition(&self, _id: &str) -> Option<String> {
        None
    }
}

/// `identityProvider`: bearer tokens from an identity, read per request.
struct IdentityAuth {
    server: String,
    id: String,
    identities: Arc<dyn McpIdentities>,
}

struct Credentialed {
    config: RemoteConfig,
    credentials: Arc<dyn McpCredentialStore>,
    id: String,
    fetch: Fetcher,
    // The token last sent. A 401 refreshes only while the row still holds it: another connection or process may
    // have refreshed it already.
    presented: Mutex<Option<String>>,
    // A refresh token rejected ahead of expiry is not sent again until a 401 decides.
    spent: Mutex<Option<String>>,
}

fn is_oauth(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("oauth")
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `Credential.invalidated` (2.6.7): the credential a refused refresh leaves. It stays selected, so no other account
/// takes over, but holds no tokens until a new sign-in replaces it.
pub fn invalidated(credential: &Value) -> Value {
    let mut value = credential.clone();
    if let Some(object) = value.as_object_mut() {
        object.insert("access".into(), Value::String(String::new()));
        object.insert("refresh".into(), Value::String(String::new()));
        object.insert("expires".into(), Value::from(0));
        let metadata = object.entry("metadata").or_insert_with(|| Value::Object(Default::default()));
        if !metadata.is_object() {
            *metadata = Value::Object(Default::default());
        }
        metadata.as_object_mut().unwrap().insert("rejected".into(), Value::Bool(true));
    }
    value
}

/// Whether a refused refresh left this credential unusable; see [`invalidated`].
pub fn is_invalidated(credential: &Value) -> bool {
    is_oauth(credential) && credential.pointer("/metadata/rejected") == Some(&Value::Bool(true))
}

/// `connectProvider`: the provider for the credential the caller selected, or an anonymous one. `fetch` is the
/// server's logged fetch for the OAuth requests a refresh makes; the server's configured headers go only with the
/// ones to its own origin.
pub fn connect_provider(
    config: &RemoteConfig,
    credential: Option<StoredCredential>,
    credentials: Option<&Arc<dyn McpCredentialStore>>,
    fetch: Fetcher,
) -> ConnectAuth {
    let selected = credential.filter(|c| is_oauth(&c.value)).zip(credentials.cloned());
    ConnectAuth {
        identity: None,
        credential: selected.map(|(found, credentials)| Credentialed {
            config: config.clone(),
            credentials,
            id: found.id,
            fetch: fetch.for_server(config).failing_server_errors().reading_code_errors(),
            presented: Mutex::new(None),
            spent: Mutex::new(None),
        }),
    }
}

impl ConnectAuth {
    /// A provider without a credential: no token, and a 401 ends in `UnauthorizedError`.
    pub fn anonymous() -> Self {
        Self { credential: None, identity: None }
    }

    /// `identityProvider` (2.5.1): bearer tokens from identity `id` for a server that names it instead of its own
    /// OAuth. Every request asks the identity for its current token; without one the server ends in needs_auth with
    /// the identity's sign-in message.
    pub fn identity(server: &str, id: &str, identities: Arc<dyn McpIdentities>) -> Self {
        Self { credential: None, identity: Some(IdentityAuth { server: server.to_string(), id: id.to_string(), identities }) }
    }

    /// Whether the provider has `onUnauthorized` (one made with an OAuth credential or an identity does).
    pub fn handles_unauthorized(&self) -> bool {
        self.credential.is_some() || self.identity.is_some()
    }

    /// `token()`: the stored access token. Refreshing ahead needs the discovery the login saved: a token that expires
    /// within 30 seconds is refreshed first, and if that fails the current token goes out and a 401 decides. Only a
    /// refresh after a 401 signs out: one ahead of expiry that is rejected keeps the credential, and its refresh
    /// token is not tried ahead again.
    pub async fn token(&self) -> Result<Option<String>, McpError> {
        if let Some(identity) = &self.identity {
            return match identity.identities.token(&identity.id).await {
                Ok(token) => Ok(Some(token)),
                Err(IdentityFailure::SignIn(message)) => Err(McpError::Unauthorized(message)),
                Err(IdentityFailure::Other(message)) => Err(McpError::other(message)),
            };
        }
        let Some(credential) = &self.credential else { return Ok(None) };
        let current = credential.read().await?;
        let spent = credential.spent.lock().clone();
        let ahead = current.as_ref().is_some_and(|current| {
            let token = text(current, "refresh");
            !token.is_empty()
                && spent.as_deref() != Some(token)
                && discovery_from_credential(current).is_some()
                && refresh::expiring(current, now_ms(), REFRESH_AHEAD_MS)
        });
        let value = if ahead {
            let stale = |current: &Value| refresh::expiring(current, now_ms(), REFRESH_AHEAD_MS);
            match credential.refresh(stale, None, false).await {
                Ok(value) => value,
                Err(error) => {
                    if matches!(error, RefreshError::Rejected(_)) {
                        *credential.spent.lock() = current.as_ref().map(|c| text(c, "refresh").to_string());
                    }
                    current
                }
            }
        } else {
            current
        };
        let token = value.map(|v| text(&v, "access").to_string());
        *credential.presented.lock() = token.clone();
        Ok(token.filter(|t| !t.is_empty()))
    }

    /// `onUnauthorized`: refreshes while the row still holds the rejected token. A rejected refresh (the credential is
    /// invalidated in place then), an issuer mismatch, a missing refresh token or a signed-out credential refuse with
    /// `UnauthorizedError` (needs_auth); anything else fails this attempt with `temporarily_unavailable` and keeps the
    /// credential for the next one.
    pub async fn on_unauthorized(&self, headers: &HeaderMap) -> Result<(), McpError> {
        if let Some(identity) = &self.identity {
            let name = identity.identities.name(&identity.id).unwrap_or_else(|| identity.id.clone());
            return Err(McpError::Unauthorized(format!(
                "MCP server \"{}\" refused the {name} token. Sign in to {name} again in /connect.",
                identity.server
            )));
        }
        let Some(credential) = &self.credential else { return Err(McpError::Unauthorized("Unauthorized".into())) };
        let refused =
            || McpError::Unauthorized(format!("MCP server \"{}\" requires user authorization", credential.config.url));
        let rejected = credential.presented.lock().clone();
        let current = credential.read().await?;
        if current.as_ref().is_none_or(|c| text(c, "refresh").is_empty()) {
            return Err(refused());
        }
        let resource_metadata_url = parse_www_authenticate(headers).resource_metadata_url;
        let stale = move |current: &Value| Some(text(current, "access")) == rejected.as_deref();
        match credential.refresh(stale, resource_metadata_url, true).await {
            // A refused refresh leaves the credential invalidated, without tokens.
            Ok(Some(value)) if !text(&value, "access").is_empty() => Ok(()),
            Ok(_) | Err(RefreshError::Rejected(_)) | Err(RefreshError::IssuerChanged(_)) => Err(refused()),
            Err(RefreshError::Defect(message)) => Err(McpError::other(message)),
            // Not a lost login: keep the credential and fail this attempt so the next one tries again.
            Err(error) => Err(McpError::OAuth {
                code: "temporarily_unavailable".into(),
                message: format!("Could not refresh the OAuth token: {}", error.reason()),
            }),
        }
    }
}

/// The provider one connection's requests use (`authProvider` in `McpClient.connect`, 2.6.7 #71902). Closing a
/// connection can still send requests, such as the legacy session's DELETE. Once it closes they reuse the token last
/// sent instead of asking for one, which could start a refresh: a refresh that shutdown cuts off loses a rotated
/// refresh token the server has already committed. A 401 while closing refuses without a refresh.
pub struct ConnectionAuth {
    provider: Arc<ConnectAuth>,
    closing: AtomicBool,
    token: Mutex<Option<String>>,
}

impl ConnectionAuth {
    pub fn new(provider: Arc<ConnectAuth>) -> Arc<Self> {
        Arc::new(Self { provider, closing: AtomicBool::new(false), token: Mutex::new(None) })
    }

    /// Marks the connection closing: from now on no request asks the provider for a token.
    pub fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    pub fn handles_unauthorized(&self) -> bool {
        self.provider.handles_unauthorized()
    }

    pub async fn token(&self) -> Result<Option<String>, McpError> {
        if self.closing.load(Ordering::SeqCst) {
            return Ok(self.token.lock().clone());
        }
        let token = self.provider.token().await?;
        *self.token.lock() = token.clone();
        Ok(token)
    }

    pub async fn on_unauthorized(&self, headers: &HeaderMap) -> Result<(), McpError> {
        if self.closing.load(Ordering::SeqCst) {
            return Err(McpError::Unauthorized("the connection is closing".into()));
        }
        self.provider.on_unauthorized(headers).await
    }
}

impl Credentialed {
    async fn read(&self) -> Result<Option<Value>, McpError> {
        let row = self.credentials.get(&self.id).await.map_err(|e| McpError::other(e.to_string()))?;
        Ok(row.map(|r| r.value).filter(is_oauth))
    }

    /// `credentials.refresh(id, {stale, refresh: exchange})`; with `sign_out`, a rejected refresh saves the credential
    /// invalidated (`Credential.invalidated`) under the lock. It is not removed: that would select another saved
    /// account (2.6.7 #73776).
    async fn refresh<S>(&self, stale: S, resource_metadata_url: Option<Url>, sign_out: bool) -> Result<Option<Value>, RefreshError>
    where
        S: FnOnce(&Value) -> bool + Send + 'static,
    {
        let (config, fetch, id) = (self.config.clone(), self.fetch.clone(), self.id.clone());
        refresh::refresh_credential(self.credentials.clone(), &self.id, stale, move |current| {
            async move {
                match refresh::exchange(&config, &fetch, &current, resource_metadata_url.as_ref()).await {
                    Err(RefreshError::Rejected(reason)) if sign_out => {
                        tracing::warn!(credentialID = %id, reason = %reason, "mcp oauth credential invalidated");
                        Ok(invalidated(&current))
                    }
                    result => result,
                }
            }
            .boxed()
        })
        .await
    }
}
