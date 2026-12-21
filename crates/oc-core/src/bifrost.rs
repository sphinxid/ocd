//! The Bifrost provider plugin (`opencode.provider.bifrost`, `packages/core/src/plugin/provider/bifrost.ts`, 2.6.4
//! #70178 #71229), behind the `bifrost` flag (off in a release): its integration (a virtual key method that asks for
//! the self-hosted gateway's URL unless config or `BIFROST_BASE_URL` names it, and `BIFROST_API_KEY`), discovery of
//! the models a virtual key may use at `<gateway>/v1/models`, and the `session.http.request` and
//! `session.http.response` hooks for its provider. The catalog half is `oc_ai::catalog::bifrost`.
//!
//! Discovery ([`crate::provider_refresh`]) authenticates as chat does once the request hook has moved the key: a
//! provider that names an identity sends what `Identity.requestHeaders` gives chat; otherwise the active saved or
//! environment key, else the configured one, goes in `x-bf-vk`. Bifrost is self-hosted, so without a URL the provider
//! isn't in use. A refused key's discovered models go (configured ones stay), an identity nobody signed in to drops
//! them until someone does, and any other failure keeps the last list.

use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use oc_ai::catalog::bifrost::{self as catalog, Discovery, Listed, BASE_URL_ENV, KEY_ENV, KEY_HEADER, KEY_LABEL, MAX_PAGES};
use oc_ai::catalog::types::{HeaderMap, ProviderInfo};
use oc_ai::credentials::integration::{ConnectionInfo, ConnectionStatus};
use oc_ai::credentials::{CredentialValue, Integrations};
use oc_ai::route::transport::{WireRequest, WireResponse};
use oc_config::schema::Entry;
use serde_json::Value;

use crate::bus::Bus;
use crate::gateway::{configured_api_key, fingerprint, fold_provider, get_json_with, signed_out};
use crate::provider_refresh::{Load, Loaded, Location, Refresher};
use crate::shared_cache::{LoadError, SharedCache};

pub use oc_ai::catalog::bifrost::{FLAG, INTEGRATION_ID, PLUGIN_ID, PROVIDER_ID};

/// What the plugin reads from config and the catalog's provider on every catalog build.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inputs {
    /// `settings.baseURL` across config documents.
    pub configured_base_url: Option<Value>,
    pub identity: Option<String>,
    pub headers: HeaderMap,
    /// A configured env variable's value, else the provider's or the configured `settings.apiKey`.
    pub api_key: Option<String>,
    /// Models listed by hand, which need Bifrost's package even when discovery fails.
    pub models: Vec<String>,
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
            models: folded.models.keys().cloned().collect(),
        }
    }

    /// The gateway's root from config or `BIFROST_BASE_URL`.
    pub fn preset(&self, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        catalog::resolve_root(self.configured_base_url.clone().or_else(|| env(BASE_URL_ENV).map(Value::String)).as_ref())
    }

    /// What discovery authenticates with (`inputs`), to refresh when it changes.
    pub fn watched(&self, connection: Option<&ConnectionInfo>) -> String {
        [
            catalog::resolve_root(self.configured_base_url.as_ref()).unwrap_or_default(),
            self.identity.clone().unwrap_or_default(),
            connection.map(|c| c.key()).unwrap_or_default(),
            fingerprint(self.api_key.as_deref()),
            fingerprint(Some(&serde_json::to_string(&self.headers).unwrap_or_default())),
        ]
        .join(":")
    }
}

/// The integration's methods: the virtual key method, with the gateway URL field unless config or the environment
/// names one, then `BIFROST_API_KEY`. Registered on every catalog build while the plugin runs; removed when it stops.
pub fn register(integrations: &Integrations, preset: bool, registered: &std::sync::atomic::AtomicBool, enabled: bool) {
    let form = (!preset).then(|| vec![catalog::base_url_field()]);
    crate::gateway::register_integration(integrations, INTEGRATION_ID, catalog::NAME, KEY_LABEL, &KEY_ENV, form, registered, enabled);
}

// ------------------------------------------------------------------------------------------------ discovery

/// `BifrostPlugin.load`.
pub struct BifrostLoad {
    http: reqwest::Client,
    user_agent: String,
    cache: Arc<SharedCache>,
}

/// The plugin across locations.
pub type Bifrost = Refresher<BifrostLoad>;

/// The plugin, with its refresher.
pub fn new(bus: Bus, version: &str) -> Arc<Bifrost> {
    Refresher::new(
        BifrostLoad { http: oc_util::http::client(), user_agent: crate::copilot::user_agent(version), cache: crate::shared_cache::GLOBAL.clone() },
        bus,
    )
}

/// The location's discovery, starting it the first time (`None` until a load found a gateway).
pub async fn discovery(plugin: &Bifrost, key: &str, integrations: &Arc<Integrations>, identities: &Arc<crate::identity::Identities>, inputs: Inputs) -> Option<Arc<Discovery>> {
    let connection = integrations.active(INTEGRATION_ID).await.ok().flatten();
    let watched = inputs.watched(connection.as_ref());
    plugin.discovery(key, integrations, identities, inputs, watched).await
}

/// The reason a refusal's body gives.
fn reason(text: &str) -> Option<String> {
    catalog::refusal(text).and_then(|(_, message)| message)
}

/// `fetchModels`: `GET <root>/v1/models` with what a chat request sends once the hook has moved the key, within 15
/// seconds a page, following `next_page_token`. A virtual key lists only the providers and models it may use; a 401
/// or 403 is Bifrost refusing it.
async fn fetch_models(http: &reqwest::Client, root: &str, headers: &HeaderMap, user_agent: &str) -> Result<Vec<Listed>, LoadError> {
    let url = format!("{root}/v1/models");
    let mut found: IndexMap<String, Listed> = IndexMap::new();
    let mut token: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let params: Vec<(&str, &str)> = token.as_deref().map(|t| vec![("page_token", t)]).unwrap_or_default();
        let body = get_json_with(http, &url, headers, user_agent, &params, reason).await.map_err(|error| match error.rejected.clone() {
            Some(rejected) => LoadError::rejected(catalog::rejected_message(rejected.status, rejected.reason.as_deref()), rejected.status, rejected.reason),
            None => error,
        })?;
        let page = catalog::page(&body).ok_or_else(|| LoadError::new("Expected a Bifrost model list", false))?;
        for item in page.items {
            found.insert(item.id.clone(), item);
        }
        token = page.next;
        if token.is_none() {
            break;
        }
    }
    Ok(found.into_values().collect())
}

#[async_trait::async_trait]
impl Load for BifrostLoad {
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
        // As in chat: a provider that names an identity sends its token and never a saved key, and `{identity:<id>}`
        // in a header value is filled with that identity's token.
        let named = request.identity.clone();
        let auth = async {
            let token = match &named {
                Some(named) => Some(location.identities.token(named).await?),
                None => None,
            };
            let filled = location.identities.headers(Some(&request.headers)).await?;
            Ok::<_, crate::identity::IdentityError>((token, filled.unwrap_or_default()))
        }
        .await;
        // Without a sign-in for the identity, chat asks for one, so the discovered models go until it signs in again.
        // Any other failure fails chat too, so the list stays as it was.
        let (token, filled) = match auth {
            Ok(auth) => auth,
            Err(error) => return Loaded { connection: connection_key, value: if signed_out(&error) { None } else { current }, poll: true },
        };
        // The connection is the one requests use: a saved key first, then the integration's env variables, which
        // include a configured provider's `env` list.
        let credential = match (&named, &connection) {
            (None, Some(connection)) => integrations.resolve(connection).await.ok().flatten(),
            _ => None,
        };
        // Config overlays the provider's settings after this plugin, so it also wins for discovery. Bifrost is
        // self-hosted, so without a URL this provider isn't in use.
        let metadata = credential.as_ref().and_then(CredentialValue::metadata).and_then(|m| m.get("baseURL")).filter(|v| !v.is_null()).cloned();
        let from_env = std::env::var(BASE_URL_ENV).ok().map(Value::String);
        let Some(root) = catalog::resolve_root(request.configured_base_url.clone().filter(|v| !v.is_null()).or(metadata).or(from_env).as_ref()) else {
            return Loaded { connection: connection_key, value: None, poll: false };
        };
        let api_key = match (&named, &credential) {
            (Some(_), _) => None,
            (None, Some(CredentialValue::Key { key, .. })) => Some(key.clone()),
            (None, _) => request.api_key.clone(),
        }
        .filter(|k| !k.is_empty());
        // What a chat request sends once the hook below has moved the key.
        let mut headers = match (&named, &token) {
            (Some(named), Some(token)) => crate::identity::request_headers(named, token, Some(&request.headers), Some(&filled)).unwrap_or_default(),
            _ => filled.clone(),
        };
        if let Some(api_key) = &api_key {
            headers.insert(KEY_HEADER.into(), api_key.clone());
        }
        // An identity's token changes on every renewal, but the user it names stays the same.
        let secret = match &named {
            Some(named) => format!("identity:{named}"),
            None => fingerprint(api_key.as_deref()),
        };
        let key = format!(
            "bifrost:{}:{secret}:{}:{root}",
            connection_key.as_deref().unwrap_or("settings"),
            fingerprint(Some(&serde_json::to_string(&request.headers).unwrap_or_default()))
        );
        let previous = current.filter(|c| c.key == key);
        let (http, user_agent, gateway, sent) = (self.http.clone(), self.user_agent.clone(), root.clone(), headers.clone());
        let loaded = self
            .cache
            .get_keeping(
                &key,
                interval,
                force,
                move || {
                    let (http, user_agent, gateway, sent) = (http.clone(), user_agent.clone(), gateway.clone(), sent.clone());
                    async move { fetch_models(&http, &gateway, &sent, &user_agent).await }
                },
                |error: &LoadError| error.rejected.is_none(),
            )
            .await;
        // A rejected key asks for a new one in /connect; an unreachable gateway leaves the connection as it was.
        let refused = loaded.as_ref().err().and_then(|e| e.rejected.clone().map(|_| e.message.clone()));
        if let Some(connection) = &connection
            && named.is_none()
            && (loaded.is_ok() || refused.is_some())
        {
            integrations.set_status(INTEGRATION_ID, connection, refused.clone().map(|message| ConnectionStatus::needs_auth(message, None)));
        }
        let base_url = format!("{root}/v1");
        let value = match loaded {
            Ok(models) => Some(Arc::new(Discovery { key, base_url, models })),
            // A refused key's models go, but the URL stays for the models config lists, so their requests show why.
            Err(_) if refused.is_some() => Some(Arc::new(Discovery { key, base_url, models: vec![] })),
            Err(_) => previous,
        };
        Loaded { connection: connection_key, value, poll: true }
    }
}

// ------------------------------------------------------------------------------------------------ hooks

/// Whether the plugin runs at the location (its flag is on), so its hooks apply.
pub fn running(plugin: &Bifrost, key: &str) -> bool {
    plugin.location(key).is_some()
}

/// The `http.request` hook: the package sends the key as a bearer token, which Bifrost reads only with the `sk-bf-`
/// prefix. Only a key OpenCode knows is moved to `x-bf-vk`, so an identity's token or one set in the provider's headers
/// is left as it is. Saved keys other than the active one count too: a session resolved before a switch still sends
/// the key it resolved.
pub async fn http_request(plugin: &Bifrost, key: &str, request: &mut WireRequest) {
    let Some(location) = plugin.location(key) else { return };
    let Some((name, authorization)) =
        request.headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("authorization")).map(|(n, v)| (n.clone(), v.clone()))
    else {
        return;
    };
    if !authorization.starts_with("Bearer ") {
        return;
    }
    let inputs = location.inputs.read().clone();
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
    request.headers.shift_remove(&name);
    request.headers.insert(KEY_HEADER.into(), found);
}

/// The `http.response` hook: Bifrost's refusals say what to change in OpenCode. A new body, so the original's length
/// and encoding no longer apply.
pub fn http_response(response: &WireResponse) -> Option<WireResponse> {
    let body = catalog::response_body(response.status, response.body.as_deref().unwrap_or(""))?;
    let mut headers = response.headers.clone();
    headers.shift_remove("content-length");
    headers.shift_remove("content-encoding");
    headers.insert("content-type".into(), "application/json".into());
    Some(WireResponse { status: response.status, status_text: response.status_text.clone(), headers, body: Some(body.to_string()) })
}

/// Whether the response hook rewrites a status.
pub fn rewrites(status: u16) -> bool {
    matches!(status, 401 | 403)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oc_config::schema::Info;
    use serde_json::json;

    #[test]
    fn reads_what_discovery_authenticates_with() {
        let config = vec![Entry::document(
            None,
            Info::from_value(&json!({"providers": {"bifrost": {
                "settings": {"baseURL": "http://127.0.0.1:9/v1/", "apiKey": "sk-bf-config"},
                "models": {"openai/o3": {}, "hand-listed": {}},
            }}}))
            .unwrap(),
        )];
        let none = |_: &str| None::<String>;
        let inputs = Inputs::read(&config, None, &none);
        assert_eq!(inputs.api_key.as_deref(), Some("sk-bf-config"));
        assert_eq!(inputs.preset(&none).as_deref(), Some("http://127.0.0.1:9"));
        assert_eq!(inputs.models, ["openai/o3", "hand-listed"]);
        let env = |name: &str| (name == BASE_URL_ENV).then(|| "http://bifrost.corp.test:8080".to_string());
        assert_eq!(Inputs::default().preset(&env).as_deref(), Some("http://bifrost.corp.test:8080"));
    }

    #[test]
    fn rewrites_bifrosts_refusals() {
        let response = WireResponse {
            status: 403,
            status_text: "Forbidden".into(),
            headers: [("content-length".to_string(), "40".to_string())].into_iter().collect(),
            body: Some(json!({"type": "model_blocked", "error": {"message": "Model 'o3' is not allowed."}}).to_string()),
        };
        let rewritten = http_response(&response).unwrap();
        assert!(!rewritten.headers.contains_key("content-length"));
        let body: Value = serde_json::from_str(&rewritten.body.unwrap()).unwrap();
        assert_eq!(body, json!({"type": "model_blocked", "error": {"message": "Bifrost denied the request: Model 'o3' is not allowed."}}));
        assert!(http_response(&WireResponse { status: 500, ..response }).is_none());
    }
}
