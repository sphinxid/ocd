//! `Identity` (2.5.1; on in every build since 2.6.4 dropped the `identities` flag): tokens from an identity the config
//! defines in `identities`, which providers and remote MCP servers name in `identity`, and which header values
//! reference as `{identity:<id>}`.
//!
//! An `oidc` identity signs in once through OpenID Connect ([`oidc`]); its credential is stored under its own
//! integration (`identity:<id>`), so every provider and MCP server that uses it connects, renews and signs out
//! together. A `command` identity runs a program that prints a token, kept until it is about to expire.

pub mod oidc;

use std::collections::HashMap;
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use oc_ai::catalog::HeaderMap;
use oc_ai::credentials::integration::{
    ConnectionStatus, FlowError, FlowResult, OAuthMethodInfo, SharedSignIn, Stale,
};
use oc_ai::credentials::{AuthorizeResult, CredentialValue, Integrations, OAuthMethod, OAuthValue};
use oc_config::schema::{Entry, Identity, IdentityCommand, IdentityOidc, IdentityToken};
use once_cell::sync::Lazy;
use parking_lot::{Mutex, RwLock};
use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// The method ID an `oidc` identity's credentials carry; see [`owns`].
pub const METHOD: &str = "oidc";

/// The ID of the built-in config plugin that offers an identity's sign-in under each provider that uses it.
pub const PLUGIN_ID: &str = "opencode.config.identity";

/// The integration that holds an identity's credentials. It has a namespace of its own, so an identity named like a
/// provider or MCP integration (`openai`, `litellm`) never reads or replaces that integration's credentials.
pub fn integration_id(id: &str) -> String {
    format!("identity:{id}")
}

/// Renew this close to expiry, like MCP OAuth, so short-lived tokens (Keycloak's default is 5 minutes) are not
/// renewed on every request.
const REFRESH_AHEAD_MS: f64 = 30_000.0;
/// How long a command's token without `expires_at` is used before the command runs again.
const COMMAND_TTL_MS: f64 = 5.0 * 60_000.0;
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const COMMAND_MAX_OUTPUT: usize = 1024 * 1024;
static PLACEHOLDER: Lazy<Regex> = Lazy::new(|| Regex::new(r"\{identity:([^}]+)\}").unwrap());

/// `Identity.Error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    /// `Identity.NotFound`.
    NotFound { identity: String },
    /// `Identity.SignInRequired`: only signing in to the identity helps.
    SignInRequired { identity: String, name: String, reason: Option<String> },
    /// `Identity.Token`.
    Token { identity: String, name: String, detail: String },
}

impl std::fmt::Display for IdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound { identity } => {
                write!(f, "Identity \"{identity}\" isn't defined. Add it to \"identities\" in your config.")
            }
            Self::SignInRequired { name, reason, .. } => match reason {
                Some(reason) if !reason.is_empty() => write!(f, "{reason}. Sign in to {name} in /connect."),
                _ => write!(f, "Sign in to {name} in /connect."),
            },
            Self::Token { name, detail, .. } => write!(f, "Could not get a token for {name}: {detail}"),
        }
    }
}

impl std::error::Error for IdentityError {}

impl IdentityError {
    /// The error's tag (`Identity.NotFound`, `Identity.SignInRequired`, `Identity.Token`).
    pub fn tag(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "Identity.NotFound",
            Self::SignInRequired { .. } => "Identity.SignInRequired",
            Self::Token { .. } => "Identity.Token",
        }
    }
}

/// Identities from every config document, a later document replacing an earlier one's identity of the same ID.
pub fn configured(entries: &[Entry]) -> IndexMap<String, Identity> {
    let mut out = IndexMap::new();
    for entry in entries {
        if let Entry::Document { info, .. } = entry {
            for (id, identity) in info.identities.iter().flatten() {
                out.insert(id.clone(), identity.clone());
            }
        }
    }
    out
}

/// The providers config names an identity for, with the name config gives each; later documents win. Documents an
/// integration contributes are left out.
pub fn providers(entries: &[Entry]) -> IndexMap<String, (String, Option<String>)> {
    let mut out = IndexMap::new();
    for entry in entries {
        if let Entry::Document { info, integration: None, .. } = entry {
            for (id, provider) in info.providers.iter().flatten() {
                if let Some(identity) = provider.identity.as_ref().filter(|i| !i.is_empty()) {
                    out.insert(id.clone(), (identity.clone(), provider.name.clone()));
                }
            }
        }
    }
    out
}

/// The identities header values reference as `{identity:<id>}`.
pub fn referenced(headers: Option<&HeaderMap>) -> IndexSet<String> {
    headers
        .into_iter()
        .flat_map(|h| h.values())
        .flat_map(|value| PLACEHOLDER.captures_iter(value).map(|c| c[1].to_string()).collect::<Vec<_>>())
        .collect()
}

/// Sends `token` as the bearer token, replacing any `Authorization` header in `headers`.
pub fn bearer(headers: Option<&HeaderMap>, token: &str) -> HeaderMap {
    let mut out: HeaderMap = headers
        .into_iter()
        .flat_map(|h| h.iter())
        .filter(|(key, _)| !key.eq_ignore_ascii_case("authorization"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.insert("Authorization".into(), format!("Bearer {token}"));
    out
}

/// `Identity.requestHeaders` (2.6.4 #71244): what a request to a provider that names `identity` sends: `filled`, its
/// `headers` with each `{identity:<id>}` filled in, and the identity's `token` as the bearer token unless one of those
/// headers already carries it. Chat and gateway discovery both send these, so a gateway lists models with the same
/// credentials chat uses.
pub fn request_headers(identity: &str, token: &str, headers: Option<&HeaderMap>, filled: Option<&HeaderMap>) -> Option<HeaderMap> {
    if referenced(headers).contains(identity) { filled.cloned() } else { Some(bearer(filled, token)) }
}

fn trim_slashes(value: &str) -> &str {
    value.trim_end_matches('/')
}

/// Whether a credential is a sign-in for this identity: made by its OAuth method for the same issuer and client. A
/// credential another definition of the same ID left behind is never sent, nor its refresh token used.
pub fn owns(identity: &IdentityOidc, credential: &OAuthValue) -> bool {
    let metadata = credential.metadata.as_ref();
    credential.method_id == METHOD
        && metadata
            .and_then(|m| m.get("issuer"))
            .and_then(Value::as_str)
            .is_some_and(|issuer| trim_slashes(issuer) == trim_slashes(&identity.issuer))
        && metadata.and_then(|m| m.get("client_id")) == Some(&Value::String(identity.client_id.clone()))
}

fn rejected(credential: &OAuthValue) -> bool {
    credential.metadata.as_ref().and_then(|m| m.get("rejected")) == Some(&Value::Bool(true))
}

/// The credential a refused refresh leaves: still selected, so no other account takes over, but unusable.
pub fn invalidated(credential: &OAuthValue) -> OAuthValue {
    let mut metadata = credential.metadata.clone().unwrap_or_default();
    metadata.insert("rejected".into(), Value::Bool(true));
    OAuthValue {
        method_id: credential.method_id.clone(),
        access: String::new(),
        refresh: String::new(),
        expires: 0,
        metadata: Some(metadata),
    }
}

/// The claims an identity reads from a JWT (not verified).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Claims {
    pub exp: Option<f64>,
    pub email: Option<String>,
    pub preferred_username: Option<String>,
    pub name: Option<String>,
}

/// Decodes a JWT's claims; `None` for a token that isn't a JWT, or whose claims have the wrong types.
pub fn claims(jwt: &str) -> Option<Claims> {
    let part = jwt.split('.').nth(1).unwrap_or("");
    let bytes = oc_ai::credentials::pkce::base64url_decode(part)?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let object = value.as_object()?;
    let text = |key: &str| -> Result<Option<String>, ()> {
        match object.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(()),
        }
    };
    let exp = match object.get("exp") {
        None => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(_) => return None,
    };
    Some(Claims {
        exp,
        email: text("email").ok()?,
        preferred_username: text("preferred_username").ok()?,
        name: text("name").ok()?,
    })
}

/// The `exp` claim of a JWT in milliseconds, or `None` for a token that isn't a JWT or has none. Not verified.
pub fn expiry(jwt: &str) -> Option<f64> {
    claims(jwt)?.exp.map(|exp| exp * 1000.0)
}

fn now_ms() -> f64 {
    oc_ai::credentials::now_ms() as f64
}

fn due(credential: &OAuthValue, now: f64) -> bool {
    credential.expires != 0 && (credential.expires as f64) <= now + REFRESH_AHEAD_MS
}

/// Whether an identity's sign-in needs renewing: the credential is about to expire, or (2.6.4) the identity sends the
/// ID token and it is: an ID token can expire before the credential does, as one saved while the identity sent the
/// access token does.
fn identity_due(identity: &IdentityOidc, credential: &OAuthValue, now: f64) -> bool {
    due(credential, now)
        || (identity.token == Some(IdentityToken::Id)
            && credential.meta_str("idToken").is_some_and(|token| expiry(token).unwrap_or(0.0) <= now + REFRESH_AHEAD_MS))
}

/// The status a provider shows for an identity's saved sign-in: one that can't be used needs a new one, which
/// replaces it.
pub fn sign_in_status(identity: &IdentityOidc, credential: &CredentialValue) -> Option<ConnectionStatus> {
    let Some(value) = credential.as_oauth().filter(|value| owns(identity, value)) else {
        return Some(ConnectionStatus::needs_auth("The saved sign-in is for a different identity provider", None));
    };
    if rejected(&value) {
        return Some(ConnectionStatus::needs_auth("The sign-in expired", None));
    }
    (identity.token == Some(IdentityToken::Id) && value.meta_str("idToken").is_none())
        .then(|| ConnectionStatus::needs_auth("The identity provider returned no ID token", None))
}

/// `Identity.signIn`: the sign-in a provider or MCP server that uses an `oidc` identity offers, as
/// "Sign in with <name>". However many integrations offer it, the credential is stored once for the identity, so they
/// connect and sign out together.
pub struct SignIn {
    pub integration_id: String,
    pub id: String,
    pub identity: IdentityOidc,
    /// Whether the integration reports that it needs a sign-in while nobody is signed in to the identity (2.6.4,
    /// `identity_status`, #71027; always, from 2.6.7).
    pub required: bool,
}

impl SignIn {
    pub fn new(integration_id: impl Into<String>, id: impl Into<String>, identity: IdentityOidc) -> Self {
        Self { integration_id: integration_id.into(), id: id.into(), identity, required: false }
    }

    /// [`SignIn::new`] whose integration reports "Sign in with <name>" while nobody is signed in.
    pub fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    /// The method ID it registers: `identity:<id>`.
    pub fn method_id(id: &str) -> String {
        format!("identity:{id}")
    }
}

#[async_trait::async_trait]
impl OAuthMethod for SignIn {
    fn integration_id(&self) -> String {
        self.integration_id.clone()
    }

    fn info(&self) -> OAuthMethodInfo {
        OAuthMethodInfo::new(Self::method_id(&self.id), format!("Sign in with {}", self.identity.name))
    }

    fn shared(&self) -> Option<SharedSignIn> {
        let identity = self.identity.clone();
        Some(SharedSignIn {
            integration_id: integration_id(&self.id),
            name: self.identity.name.clone(),
            status: Some(Arc::new(move |credential: &CredentialValue| sign_in_status(&identity, credential))),
            required: self.required.then(|| ConnectionStatus::needs_auth(format!("Sign in with {}", self.identity.name), None)),
        })
    }

    async fn authorize(&self, _answer: oc_ai::credentials::form::FormAnswer, scope: CancellationToken) -> FlowResult<AuthorizeResult> {
        oidc::authorize(&self.id, &self.identity, scope).await
    }

    fn can_refresh(&self) -> bool {
        true
    }

    /// Refuses a credential issued for another issuer or client under this ID.
    async fn refresh(&self, value: OAuthValue) -> FlowResult<OAuthValue> {
        oidc::refresh(&self.identity, &value).await.map_err(|error| FlowError::new(error.message()))
    }

    fn label(&self, value: &OAuthValue) -> Option<String> {
        let person = value.meta_str("idToken").and_then(claims);
        let who = person.and_then(|p| p.email.or(p.preferred_username).or(p.name)).filter(|who| !who.is_empty());
        Some(match who {
            Some(who) => format!("{who} · {}", self.identity.name),
            None => self.identity.name.clone(),
        })
    }
}

/// The refresh an identity runs under the credential's refresh lock: only the version the identity provider refused
/// is invalidated, never one another process renewed meanwhile.
struct Renewal {
    id: String,
    identity: IdentityOidc,
}

#[async_trait::async_trait]
impl OAuthMethod for Renewal {
    fn integration_id(&self) -> String {
        integration_id(&self.id)
    }
    fn info(&self) -> OAuthMethodInfo {
        OAuthMethodInfo::new(METHOD, &self.identity.name)
    }
    async fn authorize(&self, _answer: oc_ai::credentials::form::FormAnswer, _scope: CancellationToken) -> FlowResult<AuthorizeResult> {
        Err(FlowError::new("not a sign-in"))
    }
    fn can_refresh(&self) -> bool {
        true
    }
    async fn refresh(&self, value: OAuthValue) -> FlowResult<OAuthValue> {
        match oidc::refresh(&self.identity, &value).await {
            Ok(value) => Ok(value),
            Err(oidc::RefreshError::Rejected(_)) => {
                tracing::warn!(identity = %self.id, "identity sign-in expired");
                Ok(invalidated(&value))
            }
            Err(error) => Err(FlowError::new(error.message())),
        }
    }
}

#[derive(Debug, Clone)]
struct Cached {
    command: String,
    token: String,
    expires: f64,
}

/// The identities the Location's config defines (2.6.4: on in every build; 2.5.1 had the `identities` flag).
#[derive(Debug, Clone, Default)]
struct Snapshot {
    identities: IndexMap<String, Identity>,
}

/// `Identity.Service` of one Location.
pub struct Identities {
    integrations: Arc<Integrations>,
    state: RwLock<Snapshot>,
    /// A command's last token, kept while its command is unchanged and the token has not expired.
    cache: Mutex<HashMap<String, Cached>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Identities {
    pub fn new(integrations: Arc<Integrations>) -> Arc<Self> {
        Arc::new(Self {
            integrations,
            state: RwLock::new(Snapshot::default()),
            cache: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
        })
    }

    /// Reads the Location's config: the identities its documents define.
    pub fn configure(&self, entries: &[Entry]) {
        *self.state.write() = Snapshot { identities: configured(entries) };
    }

    /// The identity configured under `id`, or `None` when there is none.
    pub fn get(&self, id: &str) -> Option<Identity> {
        self.state.read().identities.get(id).cloned()
    }

    /// A current token for one identity, renewed when it is about to expire.
    pub async fn token(&self, id: &str) -> Result<String, IdentityError> {
        let Some(identity) = self.get(id) else { return Err(IdentityError::NotFound { identity: id.to_string() }) };
        match identity {
            Identity::Command(command) => {
                let lock = self.locks.lock().entry(id.to_string()).or_default().clone();
                let _guard = lock.lock().await;
                self.command(id, &command).await
            }
            Identity::Oidc(oidc) => self.oidc(id, &oidc).await,
        }
    }

    /// Replaces each `{identity:<id>}` in header values with that identity's current token.
    pub async fn headers(&self, headers: Option<&HeaderMap>) -> Result<Option<HeaderMap>, IdentityError> {
        let Some(headers) = headers else { return Ok(None) };
        let ids = referenced(Some(headers));
        if ids.is_empty() {
            return Ok(Some(headers.clone()));
        }
        let mut tokens: HashMap<String, String> = HashMap::new();
        for id in ids {
            let token = self.token(&id).await?;
            tokens.insert(id, token);
        }
        Ok(Some(
            headers
                .iter()
                .map(|(key, value)| {
                    let replaced = PLACEHOLDER.replace_all(value, |c: &regex::Captures<'_>| tokens.get(&c[1]).cloned().unwrap_or_default());
                    (key.clone(), replaced.into_owned())
                })
                .collect(),
        ))
    }

    async fn oidc(&self, id: &str, identity: &IdentityOidc) -> Result<String, IdentityError> {
        let sign_in = |reason: Option<&str>| IdentityError::SignInRequired {
            identity: id.to_string(),
            name: identity.name.clone(),
            reason: reason.map(String::from),
        };
        let token_error = |detail: String| IdentityError::Token { identity: id.to_string(), name: identity.name.clone(), detail };
        let saved = self.integrations.store().list(&integration_id(id)).await.map_err(|e| token_error(e.to_string()))?.pop();
        let Some(saved) = saved else { return Err(sign_in(None)) };
        let Some(current) = saved.value.as_oauth() else { return Err(sign_in(None)) };
        if !owns(identity, &current) {
            return Err(sign_in(Some("The saved sign-in is for a different identity provider")));
        }
        let value = if identity_due(identity, &current, now_ms()) {
            let owner = identity.clone();
            let stale: Stale = Arc::new(move |current: &OAuthValue, now: u64| {
                owns(&owner, current) && !rejected(current) && identity_due(&owner, current, now as f64)
            });
            let renewal: Arc<dyn OAuthMethod> = Arc::new(Renewal { id: id.to_string(), identity: identity.clone() });
            self.integrations
                .refresh_with(&saved.id, renewal, stale)
                .await
                .map_err(|message| token_error(format!("renewing the token failed: {message}")))?
                .and_then(|value| value.as_oauth())
        } else {
            Some(current)
        };
        let Some(value) = value.filter(|value| owns(identity, value)) else { return Err(sign_in(None)) };
        if rejected(&value) {
            return Err(sign_in(Some("The sign-in expired")));
        }
        if identity.token != Some(IdentityToken::Id) {
            return Ok(value.access);
        }
        let Some(id_token) = value.meta_str("idToken").filter(|t| !t.is_empty()).map(String::from) else {
            return Err(sign_in(Some("The identity provider returned no ID token")));
        };
        if expiry(&id_token).unwrap_or(0.0) <= now_ms() {
            return Err(sign_in(Some("The ID token expired")));
        }
        Ok(id_token)
    }

    async fn command(&self, id: &str, identity: &IdentityCommand) -> Result<String, IdentityError> {
        let key = serde_json::to_string(&identity.command).unwrap_or_default();
        let now = now_ms();
        if let Some(cached) = self.cache.lock().get(id)
            && cached.command == key
            && cached.expires > now + REFRESH_AHEAD_MS
        {
            return Ok(cached.token.clone());
        }
        let fail = |detail: &str| IdentityError::Token { identity: id.to_string(), name: identity.name.clone(), detail: detail.to_string() };
        let Some((program, args)) = identity.command.split_first().filter(|(program, _)| !program.is_empty()) else {
            return Err(fail("the command is empty"));
        };
        let unfinished = || fail("the command failed to start or did not finish within 60 seconds");
        let output = run(program, args).await.map_err(|_| unfinished())?;
        // Its output can hold secrets, so only the status is reported.
        let Some(code) = output.0 else { return Err(unfinished()) };
        if code != 0 {
            return Err(fail(&format!("the command exited with status {code}")));
        }
        if output.2 {
            return Err(fail("the command printed more than 1 MiB"));
        }
        let Some((token, expires)) = parse_output(&String::from_utf8_lossy(&output.1)) else {
            return Err(fail("the command printed no token"));
        };
        if expires.is_some_and(f64::is_nan) {
            return Err(fail("the command printed an expires_at that is neither ISO 8601 nor Unix seconds"));
        }
        let ran = now_ms();
        if expires.is_some_and(|expires| expires <= ran) {
            return Err(fail("the command printed a token that has already expired"));
        }
        let expires = expires.unwrap_or(ran + COMMAND_TTL_MS);
        self.cache.lock().insert(id.to_string(), Cached { command: key, token: token.clone(), expires });
        Ok(token)
    }
}

/// Runs a command identity's program with this process's environment and no input, for at most 60 seconds: its exit
/// code (`None` when a signal ended it), the first 1 MiB it printed, and whether it printed more.
async fn run(program: &str, args: &[String]) -> std::io::Result<(Option<i32>, Vec<u8>, bool)> {
    use tokio::io::AsyncReadExt;
    let mut command = oc_util::command::command(program, args, None, std::iter::empty::<(String, String)>())?;
    command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout"))?;
    let work = async {
        let mut buffer = Vec::new();
        let mut truncated = false;
        let mut chunk = [0u8; 8192];
        loop {
            let read = stdout.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            let room = COMMAND_MAX_OUTPUT.saturating_sub(buffer.len());
            buffer.extend_from_slice(&chunk[..read.min(room)]);
            truncated |= read > room;
        }
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status.code(), buffer, truncated))
    };
    match tokio::time::timeout(COMMAND_TIMEOUT, work).await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out")),
    }
}

/// A command prints a bare token, or JSON with `token` and an optional `expires_at` in ISO 8601 or Unix seconds. An
/// `expires_at` that is neither comes back as NaN (2.6.4 #71252).
fn parse_output(stdout: &str) -> Option<(String, Option<f64>)> {
    let text = stdout.trim();
    if !text.starts_with('{') {
        return (!text.is_empty()).then(|| (text.to_string(), None));
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let token = match object.get("token") {
        Some(Value::String(token)) => token.clone(),
        _ => return None,
    };
    let expires = match object.get("expires_at") {
        None => None,
        Some(Value::Number(at)) => Some(at.as_f64().map(|at| at * 1000.0).unwrap_or(f64::NAN)),
        Some(Value::String(at)) => Some(parse_date(at).unwrap_or(f64::NAN)),
        Some(_) => Some(f64::NAN),
    };
    if token.is_empty() {
        return None;
    }
    Some((token, expires))
}

/// `Date.parse` for the forms a token's expiry takes: an ISO 8601 date-time (UTC unless it names an offset; a
/// date-time without one is local time, as in JavaScript) or a date (UTC midnight).
fn parse_date(text: &str) -> Option<f64> {
    use chrono::TimeZone;
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(parsed.timestamp_millis() as f64);
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis() as f64);
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(text, format) {
            return chrono::Local.from_local_datetime(&naive).earliest().map(|t| t.timestamp_millis() as f64);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(claims: Value) -> String {
        let encode = |text: &str| oc_ai::credentials::pkce::base64url(text.as_bytes());
        format!("{}.{}.{}", encode("{}"), encode(&claims.to_string()), encode("sig"))
    }

    #[test]
    fn reads_jwt_claims_and_expiry() {
        assert_eq!(expiry(&jwt(serde_json::json!({"exp": 1000}))), Some(1_000_000.0));
        assert_eq!(expiry(&jwt(serde_json::json!({"sub": "x"}))), None);
        assert_eq!(expiry("opaque"), None);
        // A claim of the wrong type fails the whole decode, as the schema does.
        assert_eq!(claims(&jwt(serde_json::json!({"exp": 1, "email": 3}))), None);
        assert_eq!(claims(&jwt(serde_json::json!({"email": "a@b"}))).unwrap().email.as_deref(), Some("a@b"));
    }

    #[test]
    fn parses_command_output() {
        assert_eq!(parse_output("  tok\n"), Some(("tok".into(), None)));
        assert_eq!(parse_output("\n"), None);
        assert_eq!(parse_output(r#"{"token":"t","expires_at":10}"#), Some(("t".into(), Some(10_000.0))));
        assert_eq!(
            parse_output(r#"{"token":"t","expires_at":"2030-01-01T00:00:00.000Z"}"#),
            Some(("t".into(), Some(1_893_456_000_000.0)))
        );
        assert!(parse_output(r#"{"token":"t","expires_at":"soon"}"#).unwrap().1.unwrap().is_nan());
        assert!(parse_output(r#"{"token":"t","expires_at":true}"#).unwrap().1.unwrap().is_nan());
        assert!(parse_output(r#"{"token":"t","expires_at":null}"#).unwrap().1.unwrap().is_nan());
        assert_eq!(parse_output(r#"{"token":""}"#), None);
        assert_eq!(parse_output(r#"{"access":"x"}"#), None);
        assert_eq!(parse_output(r#"{"token":5}"#), None);
        assert_eq!(parse_output("{broken"), None);
    }

    #[test]
    fn replaces_bearer_and_finds_references() {
        let headers: HeaderMap = [("authorization".to_string(), "Bearer old".to_string()), ("accept".into(), "json".into())]
            .into_iter()
            .collect();
        let out = bearer(Some(&headers), "t1");
        assert_eq!(out.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect::<Vec<_>>(), vec![("accept", "json"), ("Authorization", "Bearer t1")]);
        let headers: HeaderMap = [("a".to_string(), "{identity:x} and {identity:y}".to_string()), ("b".into(), "{identity:x}".into())]
            .into_iter()
            .collect();
        assert_eq!(referenced(Some(&headers)).into_iter().collect::<Vec<_>>(), vec!["x".to_string(), "y".to_string()]);
    }

    #[test]
    fn messages() {
        let sign_in = |reason: Option<&str>| IdentityError::SignInRequired {
            identity: "acme".into(),
            name: "Acme SSO".into(),
            reason: reason.map(String::from),
        };
        assert_eq!(sign_in(None).to_string(), "Sign in to Acme SSO in /connect.");
        assert_eq!(sign_in(Some("The sign-in expired")).to_string(), "The sign-in expired. Sign in to Acme SSO in /connect.");
        assert_eq!(
            IdentityError::NotFound { identity: "missing".into() }.to_string(),
            "Identity \"missing\" isn't defined. Add it to \"identities\" in your config."
        );
    }
}
