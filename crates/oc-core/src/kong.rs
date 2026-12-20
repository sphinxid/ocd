//! The Kong AI Gateway provider plugin (`opencode.provider.kong`, `packages/core/src/plugin/provider/kong.ts`, 2.6.4
//! #69097 #70099): its integration (a key method that asks for the route's URL unless config or `KONG_BASE_URL`
//! names it, and `KONG_API_KEY`), discovery of the models a route lists at `<route>/models`, and the
//! `session.http.request` and `session.http.response` hooks for its provider. The catalog half is
//! `oc_ai::catalog::kong`.
//!
//! Discovery ([`crate::provider_refresh`]) authenticates as chat does: a provider that names an identity sends what
//! `Identity.requestHeaders` gives chat; otherwise the active saved or environment key, else the configured one, in
//! the `apikey` header Kong's key-auth reads, or as a bearer token when the provider sets its own package. Most routes
//! list nothing, so their models come from config; a refused key's discovered models go (configured ones stay), an
//! identity nobody signed in to drops them until someone does, and any other failure keeps the last list.

use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use oc_ai::catalog::kong::{self as catalog, Discovery, BASE_URL_ENV, KEY_ENV, KEY_HEADER, KEY_LABEL};
use oc_ai::catalog::types::{HeaderMap, ProviderInfo};
use oc_ai::credentials::integration::{ConnectionInfo, ConnectionStatus};
use oc_ai::credentials::{CredentialValue, Integrations, Method};
use oc_ai::route::transport::{WireRequest, WireResponse};
use oc_config::schema::Entry;
use serde_json::{json, Value};

use crate::bus::Bus;
use crate::gateway::{configured_api_key, fingerprint, fold_provider, get_json_with, signed_out};
use crate::provider_refresh::{Load, Loaded, Location, Refresher};
use crate::shared_cache::{LoadError, SharedCache};

pub use oc_ai::catalog::kong::{INTEGRATION_ID, PLUGIN_ID, PROVIDER_ID};

/// What the plugin reads from config and the catalog's provider on every catalog build.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inputs {
    /// `settings.baseURL` across config documents.
    pub configured_base_url: Option<Value>,
    pub identity: Option<String>,
    pub headers: HeaderMap,
    /// A configured env variable's value, else the provider's or the configured `settings.apiKey`.
    pub api_key: Option<String>,
    /// The package config sets: a route written by hand for a bearer token.
    pub package: Option<String>,
    /// Config's models, with the model each one names.
    pub models: IndexMap<String, String>,
}

impl Inputs {
    /// Chat requests send the catalog provider's headers and fall back to its `settings.apiKey` without a connection.
    /// Config's own plugin puts them there only after this one starts, so until then they come from config directly.
    pub fn read(entries: &[Entry], provider: Option<&ProviderInfo>, env: &dyn Fn(&str) -> Option<String>) -> Inputs {
        let folded = fold_provider(entries, PROVIDER_ID);
        Inputs {
            configured_base_url: folded.settings.as_ref().and_then(|s| s.get("baseURL")).cloned(),
            identity: provider.and_then(|p| p.experimental.as_ref()).and_then(|e| e.identity.clone()).or(folded.identity.clone()),
            headers: provider.and_then(|p| p.headers.clone()).or(folded.headers.clone()).unwrap_or_default(),
            api_key: folded
                .env
                .iter()
                .find_map(|name| env(name).filter(|v| !v.is_empty()))
                .or_else(|| configured_api_key(provider.and_then(|p| p.settings.as_ref())))
                .or_else(|| configured_api_key(folded.settings.as_ref())),
            package: folded.package.clone(),
            models: folded.models,
        }
    }

    /// The route's URL from config or `KONG_BASE_URL`.
    pub fn preset(&self, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        catalog::route_url(self.configured_base_url.clone().or_else(|| env(BASE_URL_ENV).map(Value::String)).as_ref())
    }

    /// What discovery authenticates with (`inputs`), to refresh when it changes.
    pub fn watched(&self, connection: Option<&ConnectionInfo>) -> String {
        [
            catalog::route_url(self.configured_base_url.as_ref()).unwrap_or_default(),
            self.identity.clone().unwrap_or_default(),
            connection.map(|c| c.key()).unwrap_or_default(),
            fingerprint(self.api_key.as_deref()),
            fingerprint(Some(&serde_json::to_string(&self.headers).unwrap_or_default())),
        ]
        .join(":")
    }
}

/// The integration's methods: the key method, with the route's URL field unless config or the environment names it,
/// then `KONG_API_KEY`. Registered on every catalog build while the plugin runs.
pub fn register(integrations: &Integrations, preset: bool, registered: &std::sync::atomic::AtomicBool, enabled: bool) {
    use std::sync::atomic::Ordering;
    let key = |form: Option<Vec<Value>>| Method::Key { label: Some(KEY_LABEL.into()), form };
    if !enabled {
        if registered.swap(false, Ordering::SeqCst) {
            integrations.remove_method(INTEGRATION_ID, &key(None));
            integrations.remove_method(INTEGRATION_ID, &Method::Env { names: vec![] });
            if integrations.methods(INTEGRATION_ID).is_empty() {
                integrations.remove(INTEGRATION_ID);
            }
        }
        return;
    }
    // The plugin's methods come first, as when it starts before config's own plugin.
    if !registered.swap(true, Ordering::SeqCst) {
        integrations.remove_method(INTEGRATION_ID, &key(None));
        integrations.remove_method(INTEGRATION_ID, &Method::Env { names: vec![] });
    }
    integrations.update(INTEGRATION_ID, |r| r.name = catalog::NAME.into());
    // A URL from config or the environment is used instead, so the field would only collect an ignored value.
    integrations.register_method(INTEGRATION_ID, key((!preset).then(|| vec![catalog::base_url_field()])));
    integrations.register_method(INTEGRATION_ID, Method::Env { names: KEY_ENV.iter().map(|n| n.to_string()).collect() });
}

// ------------------------------------------------------------------------------------------------ discovery

/// `KongPlugin.load`.
pub struct KongLoad {
    http: reqwest::Client,
    user_agent: String,
    cache: Arc<SharedCache>,
}

/// The plugin across locations.
pub type Kong = Refresher<KongLoad>;

/// The plugin, with its refresher.
pub fn new(bus: Bus, version: &str) -> Arc<Kong> {
    Refresher::new(
        KongLoad { http: oc_util::http::client(), user_agent: crate::copilot::user_agent(version), cache: crate::shared_cache::GLOBAL.clone() },
        bus,
    )
}

/// The location's discovery, starting it the first time (`None` until a load found a route).
pub async fn discovery(plugin: &Kong, key: &str, integrations: &Arc<Integrations>, identities: &Arc<crate::identity::Identities>, inputs: Inputs) -> Option<Arc<Discovery>> {
    let connection = integrations.active(INTEGRATION_ID).await.ok().flatten();
    let watched = inputs.watched(connection.as_ref());
    plugin.discovery(key, integrations, identities, inputs, watched).await
}

/// `fetchModels`: `GET <route>/models` within 15 seconds; a 401 or 403 is Kong refusing the key.
async fn fetch_models(http: &reqwest::Client, base_url: &str, headers: &HeaderMap, user_agent: &str) -> Result<Vec<String>, LoadError> {
    // Kong's own refusals carry a top-level message, AI Proxy's and upstreams' OpenAI's.
    let reason = |text: &str| catalog::refusal(text).and_then(|(message, error)| message.or(error));
    let body = get_json_with(http, &format!("{base_url}/models"), headers, user_agent, &[], reason).await.map_err(|error| match error.rejected.clone() {
        Some(rejected) => {
            let reason = rejected.reason.clone();
            LoadError::rejected(catalog::rejected_message(rejected.status, reason.as_deref()), rejected.status, reason)
        }
        None => error,
    })?;
    catalog::listed(&body).ok_or_else(|| LoadError::new("Expected a model list", false))
}

#[async_trait::async_trait]
impl Load for KongLoad {
    type Inputs = Inputs;
    type Value = Discovery;

    fn integration_id(&self) -> &'static str {
        INTEGRATION_ID
    }

    fn identity(inputs: &Inputs) -> Option<String> {
        inputs.identity.clone()
    }

    async fn load(&self, location: &Location<Self>, current: Option<Arc<Discovery>>, interval: Duration, force: bool) -> Loaded<Discovery> {
        let integrations = &location.integrations;
        let connection = integrations.active(INTEGRATION_ID).await.ok().flatten();
        let connection_key = connection.as_ref().map(ConnectionInfo::key);
        let request = location.inputs.read().clone();
        // A provider that names an identity sends that identity's token instead of a saved key, as chat does.
        let named = request.identity.clone();
        let resolved: Result<Option<CredentialValue>, Option<crate::identity::IdentityError>> = match (&named, &connection) {
            (Some(named), _) => location.identities.token(named).await.map(|token| Some(CredentialValue::key(token))).map_err(Some),
            (None, Some(connection)) => integrations.resolve(connection).await.map_err(|_| None),
            (None, None) => Ok(None),
        };
        let stored = if named.is_none() { resolved.as_ref().ok().cloned().flatten() } else { None };
        // Config overlays the provider's settings after this plugin, so it also wins for discovery.
        let metadata = stored.as_ref().and_then(CredentialValue::metadata).and_then(|m| m.get("baseURL")).filter(|v| v.is_string()).cloned();
        let from_env = std::env::var(BASE_URL_ENV).ok().map(Value::String);
        let Some(base_url) = catalog::route_url(request.configured_base_url.clone().or(metadata).or(from_env).as_ref()) else {
            return Loaded { connection: connection_key, value: None, poll: false };
        };
        // Without a sign-in for the identity, chat asks for one, so the discovered models go until it signs in again.
        // Configured models stay.
        if let Err(Some(error)) = &resolved
            && signed_out(error)
        {
            return Loaded { connection: connection_key, value: Some(Arc::new(Discovery { key: String::new(), base_url, discovered: vec![] })), poll: true };
        }
        // Chat also fills `{identity:<id>}` in header values with that identity's token.
        let filled = location.identities.headers(Some(&request.headers)).await;
        // Its requests will fail too, so the list stays as it was rather than showing an empty provider.
        let (credential, filled) = match (resolved, filled) {
            (Ok(credential), Ok(filled)) => (credential, filled.unwrap_or_default()),
            _ => return Loaded { connection: connection_key, value: current, poll: true },
        };
        let token = match &credential {
            Some(CredentialValue::Key { key, .. }) => Some(key.clone()),
            _ => None,
        };
        let api_key = token.clone().or(request.api_key.clone()).filter(|k| !k.is_empty());
        let headers: HeaderMap = match (&named, &api_key) {
            (Some(named), _) => {
                crate::identity::request_headers(named, token.as_deref().unwrap_or(""), Some(&request.headers), Some(&filled)).unwrap_or_default()
            }
            (None, Some(api_key)) if request.package.is_some() => crate::identity::bearer(Some(&filled), api_key),
            (None, Some(api_key)) => {
                let mut headers = filled.clone();
                headers.insert(KEY_HEADER.into(), api_key.clone());
                headers
            }
            (None, None) => filled.clone(),
        };
        // An identity's token changes on every renewal, but the user it names stays the same.
        let secret = match &named {
            Some(named) => format!("identity:{named}"),
            None => fingerprint(Some(&serde_json::to_string(&headers).unwrap_or_default())),
        };
        let key = format!(
            "kong:{}:{secret}:{}:{base_url}",
            connection_key.as_deref().unwrap_or("settings"),
            fingerprint(Some(&serde_json::to_string(&request.headers).unwrap_or_default()))
        );
        let previous = current.filter(|c| c.key == key);
        let (http, user_agent, route, sent) = (self.http.clone(), self.user_agent.clone(), base_url.clone(), headers.clone());
        let models = self
            .cache
            .get_keeping(
                &key,
                interval,
                force,
                move || {
                    let (http, user_agent, route, sent) = (http.clone(), user_agent.clone(), route.clone(), sent.clone());
                    async move { fetch_models(&http, &route, &sent, &user_agent).await }
                },
                |error: &LoadError| error.rejected.is_none(),
            )
            .await;
        // A rejected key asks for a new one in /connect; an unreachable gateway leaves the connection as it was.
        let refused = models.as_ref().err().and_then(|e| e.rejected.clone().map(|_| e.message.clone()));
        if let Some(connection) = &connection
            && named.is_none()
            && (models.is_ok() || refused.is_some())
        {
            integrations.set_status(INTEGRATION_ID, connection, refused.clone().map(|message| ConnectionStatus::needs_auth(message, None)));
        }
        // Most routes answer 400 or 404 here because nothing serves the list; their models come from config. A
        // refused key's discovered models go, but configured ones stay so their requests show why.
        let discovered = match &models {
            Ok(list) => list.clone(),
            Err(_) if refused.is_some() => vec![],
            Err(_) => previous.map(|p| p.discovered.clone()).unwrap_or_default(),
        };
        Loaded { connection: connection_key, value: Some(Arc::new(Discovery { key, base_url, discovered })), poll: true }
    }
}

// ------------------------------------------------------------------------------------------------ hooks

/// The `http.request` hook: the OpenAI-compatible package sends the key as `Authorization: Bearer`; key-auth reads it
/// from `apikey`. Only a key OpenCode knows is moved, so an identity's token or one set in the provider's headers is
/// left as it is. Saved keys other than the active one count too: a session resolved before a switch still sends the
/// key it resolved. A provider that sets its own package was written by hand for a route that takes a bearer token,
/// as every `providers.kong` was before Kong was built in, so its key stays a bearer token, in discovery too.
pub async fn http_request(plugin: &Kong, key: &str, request: &mut WireRequest) {
    let Some(location) = plugin.location(key) else { return };
    let inputs = location.inputs.read().clone();
    let Some(authorization) = request.headers.get("authorization").cloned() else { return };
    if inputs.package.is_some() || !authorization.starts_with("Bearer ") {
        return;
    }
    let integrations = &location.integrations;
    // The key chat sends without an identity: the active saved or environment key, else the configured one.
    let active = match integrations.active(INTEGRATION_ID).await.ok().flatten() {
        Some(connection) => match integrations.resolve(&connection).await.ok().flatten() {
            Some(CredentialValue::Key { key, .. }) => Some(key),
            _ => inputs.api_key.clone(),
        },
        None => inputs.api_key.clone(),
    };
    let saved: Vec<String> = integrations
        .store()
        .list(INTEGRATION_ID)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| match c.value {
            CredentialValue::Key { key, .. } => Some(key),
            _ => None,
        })
        .collect();
    let Some(found) = active.into_iter().chain(saved).find(|k| authorization == format!("Bearer {k}")) else { return };
    request.headers.shift_remove("authorization");
    request.headers.insert(KEY_HEADER.into(), found);
}

/// The `http.response` hook: Kong's refusals say what to do about them. A new body, so the original's length and
/// encoding no longer apply.
pub fn http_response(response: &WireResponse) -> Option<WireResponse> {
    let message = catalog::response_message(response.status, response.body.as_deref().unwrap_or(""))?;
    let mut headers = response.headers.clone();
    headers.shift_remove("content-length");
    headers.shift_remove("content-encoding");
    headers.insert("content-type".into(), "application/json".into());
    Some(WireResponse {
        status: response.status,
        status_text: response.status_text.clone(),
        headers,
        body: Some(json!({"error": {"message": message}}).to_string()),
    })
}

/// Whether the response hook rewrites a status.
pub fn rewrites(status: u16) -> bool {
    matches!(status, 400 | 401 | 403)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oc_config::schema::Info;

    fn entries(config: Value) -> Vec<Entry> {
        vec![Entry::document(None, Info::from_value(&config).unwrap())]
    }

    #[test]
    fn reads_what_discovery_authenticates_with() {
        let config = entries(json!({"providers": {"kong": {
            "settings": {"baseURL": "http://127.0.0.1:9/openai/chat/completions", "apiKey": "sk-config"},
            "headers": {"X-Tenant": "platform"},
            "package": "@ai-sdk/openai-compatible",
            "models": {"team": {"modelID": "openai/gpt-5"}, "plain": {}},
        }}}));
        let none = |_: &str| None::<String>;
        let inputs = Inputs::read(&config, None, &none);
        assert_eq!(inputs.preset(&none).as_deref(), Some("http://127.0.0.1:9/openai"));
        assert_eq!(inputs.api_key.as_deref(), Some("sk-config"));
        assert_eq!(inputs.package.as_deref(), Some("@ai-sdk/openai-compatible"));
        assert_eq!(inputs.models.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect::<Vec<_>>(), [("team", "openai/gpt-5"), ("plain", "plain")]);
        let env = |name: &str| (name == BASE_URL_ENV).then(|| "https://kong.test/r/".to_string());
        assert_eq!(Inputs::default().preset(&env).as_deref(), Some("https://kong.test/r"));
    }

    #[test]
    fn rewrites_kong_refusals() {
        let response = WireResponse {
            status: 401,
            status_text: "Unauthorized".into(),
            headers: [("content-length".to_string(), "40".to_string())].into_iter().collect(),
            body: Some(json!({"message": "No API key found in request"}).to_string()),
        };
        let rewritten = http_response(&response).unwrap();
        assert!(!rewritten.headers.contains_key("content-length"));
        assert!(rewritten.body.unwrap().contains("Kong AI Gateway refused the request: No API key found in request."));
        assert!(http_response(&WireResponse { status: 500, ..response }).is_none());
    }
}
