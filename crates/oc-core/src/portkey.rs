//! The Portkey provider plugin (`opencode.provider.portkey`, `packages/core/src/plugin/provider/portkey.ts`, 2.6.4
//! #69096 #70161 #71237), behind the `portkey` flag (off in a release): its integration (a key method that asks for a
//! self-hosted gateway's URL unless config or `PORTKEY_BASE_URL` names one, and `PORTKEY_API_KEY`), discovery of the
//! models a key's Model Catalog lists at `<gateway>/v1/models` (Portkey Cloud without a gateway of its own), and the
//! `session.http.request` hook for its provider. The catalog half is `oc_ai::catalog::portkey`.
//!
//! Discovery ([`crate::provider_refresh`]) authenticates as chat does: a provider that names an identity sends what
//! `Identity.requestHeaders` gives chat; otherwise the active saved or environment key, else the configured one, as a
//! bearer token, which Portkey reads from its own `x-portkey-api-key` header too. Without a key, a gateway or an
//! authorization header of its own the provider isn't in use. A refused key's models go until a new key works, an
//! identity nobody signed in to drops them until someone does, and any other failure keeps the last list.

use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use oc_ai::catalog::portkey::{self as catalog, Discovery, Listed, BASE_URL_ENV, CLOUD, KEY_ENV, KEY_HEADER, KEY_LABEL, MAX_PAGES};
use oc_ai::catalog::types::{HeaderMap, ProviderInfo};
use oc_ai::credentials::integration::{ConnectionInfo, ConnectionStatus};
use oc_ai::credentials::{CredentialValue, Integrations};
use oc_ai::route::transport::WireRequest;
use oc_config::schema::Entry;
use serde_json::Value;

use crate::bus::Bus;
use crate::gateway::{configured_api_key, fingerprint, fold_provider, get_json_with, signed_out};
use crate::provider_refresh::{Load, Loaded, Location, Refresher};
use crate::shared_cache::{LoadError, SharedCache};

pub use oc_ai::catalog::portkey::{FLAG, INTEGRATION_ID, PLUGIN_ID, PROVIDER_ID};

/// What the plugin reads from config and the catalog's provider on every catalog build.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inputs {
    /// `settings.baseURL` across config documents.
    pub configured_base_url: Option<Value>,
    pub identity: Option<String>,
    pub headers: HeaderMap,
    /// A configured env variable's value, else the provider's or the configured `settings.apiKey`.
    pub api_key: Option<String>,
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
        }
    }

    /// The gateway's URL from config or `PORTKEY_BASE_URL`.
    pub fn preset(&self, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        catalog::gateway_root(self.configured_base_url.clone().or_else(|| env(BASE_URL_ENV).map(Value::String)).as_ref())
    }

    /// What discovery authenticates with (`inputs`), to refresh when it changes.
    pub fn watched(&self, connection: Option<&ConnectionInfo>) -> String {
        [
            catalog::gateway_root(self.configured_base_url.as_ref()).unwrap_or_default(),
            self.identity.clone().unwrap_or_default(),
            connection.map(|c| c.key()).unwrap_or_default(),
            fingerprint(self.api_key.as_deref()),
            fingerprint(Some(&serde_json::to_string(&self.headers).unwrap_or_default())),
        ]
        .join(":")
    }
}

/// The integration's methods: the key method, with the gateway URL field unless config or the environment names one,
/// then `PORTKEY_API_KEY`. Registered on every catalog build while the plugin runs; removed when it stops.
pub fn register(integrations: &Integrations, preset: bool, registered: &std::sync::atomic::AtomicBool, enabled: bool) {
    let form = (!preset).then(|| vec![catalog::base_url_field()]);
    crate::gateway::register_integration(integrations, INTEGRATION_ID, catalog::NAME, KEY_LABEL, &KEY_ENV, form, registered, enabled);
}

// ------------------------------------------------------------------------------------------------ discovery

/// `PortkeyPlugin.load`.
pub struct PortkeyLoad {
    http: reqwest::Client,
    user_agent: String,
    cache: Arc<SharedCache>,
}

/// The plugin across locations.
pub type Portkey = Refresher<PortkeyLoad>;

/// The plugin, with its refresher.
pub fn new(bus: Bus, version: &str) -> Arc<Portkey> {
    Refresher::new(
        PortkeyLoad { http: oc_util::http::client(), user_agent: crate::copilot::user_agent(version), cache: crate::shared_cache::GLOBAL.clone() },
        bus,
    )
}

/// The location's discovery, starting it the first time (`None` until a load found a gateway).
pub async fn discovery(plugin: &Portkey, key: &str, integrations: &Arc<Integrations>, identities: &Arc<crate::identity::Identities>, inputs: Inputs) -> Option<Arc<Discovery>> {
    let connection = integrations.active(INTEGRATION_ID).await.ok().flatten();
    let watched = inputs.watched(connection.as_ref());
    plugin.discovery(key, integrations, identities, inputs, watched).await
}

/// `hasAuthHeader`.
fn has_auth_header(headers: &HeaderMap) -> bool {
    headers.keys().any(|key| key.eq_ignore_ascii_case(KEY_HEADER) || key.eq_ignore_ascii_case("authorization"))
}

/// `withPortkeyKey`: Portkey reads its own header first, so a key or JWT already there, such as one an identity filled
/// in, stays; otherwise a bearer token goes there too.
pub fn with_portkey_key(headers: &mut IndexMap<String, String>) {
    let token = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("authorization")).and_then(|(_, value)| bearer_token(value));
    if let Some(token) = token
        && !headers.keys().any(|name| name.eq_ignore_ascii_case(KEY_HEADER))
    {
        headers.insert(KEY_HEADER.into(), token);
    }
}

/// `/^Bearer\s+(\S+)$/i`.
fn bearer_token(value: &str) -> Option<String> {
    let scheme = value.get(..6)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let rest = &value[6..];
    let token = rest.trim_start();
    (token.len() < rest.len() && !token.is_empty() && !token.chars().any(char::is_whitespace)).then(|| token.to_string())
}

/// `fetchModels`: `GET <root>/v1/models` with what a chat request sends, within 15 seconds a page. The catalog pages
/// its list and reports a `total`; a provider's own list, which Portkey proxies when the headers name one, comes in one
/// piece. A 401 or 403 is Portkey refusing the key.
async fn fetch_models(http: &reqwest::Client, root: &str, headers: &HeaderMap, user_agent: &str) -> Result<Vec<Listed>, LoadError> {
    let url = format!("{root}/v1/models");
    let mut found: IndexMap<String, Listed> = IndexMap::new();
    let mut offset = 0usize;
    for _ in 0..MAX_PAGES {
        let text = offset.to_string();
        let params: Vec<(&str, &str)> = if offset > 0 { vec![("offset", text.as_str())] } else { vec![] };
        let body = get_json_with(http, &url, headers, user_agent, &params, catalog::reason).await.map_err(|error| match error.rejected.clone() {
            Some(rejected) => LoadError::rejected(catalog::rejected_message(rejected.status, rejected.reason.as_deref()), rejected.status, rejected.reason),
            None => error,
        })?;
        let page = catalog::page(&body).ok_or_else(|| LoadError::new("Expected a Portkey model list", false))?;
        let before = found.len();
        for item in page.items {
            found.insert(item.id.clone(), item);
        }
        offset += page.count;
        match page.total {
            Some(total) if (found.len() as f64) < total && found.len() != before => {}
            _ => break,
        }
    }
    Ok(found.into_values().collect())
}

/// Lowercased header names, as `new Headers(...)` keeps them.
fn lowercase(headers: HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        out.insert(name.to_ascii_lowercase(), value);
    }
    out
}

#[async_trait::async_trait]
impl Load for PortkeyLoad {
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
        // Config overlays the provider's settings after this plugin, so it also wins for discovery.
        let metadata = credential.as_ref().and_then(CredentialValue::metadata).and_then(|m| m.get("baseURL")).filter(|v| !v.is_null()).cloned();
        let from_env = std::env::var(BASE_URL_ENV).ok().map(Value::String);
        let explicit = catalog::gateway_root(request.configured_base_url.clone().filter(|v| !v.is_null()).or(metadata).or(from_env).as_ref());
        let api_key = match (&named, &credential) {
            (Some(_), _) => None,
            (None, Some(CredentialValue::Key { key, .. })) => Some(key.clone()),
            (None, _) => request.api_key.clone(),
        }
        .filter(|k| !k.is_empty());
        // Portkey Cloud always needs a key, so without one or a gateway of its own this provider isn't in use.
        if named.is_none() && api_key.is_none() && explicit.is_none() && !has_auth_header(&request.headers) {
            return Loaded { connection: connection_key, value: None, poll: false };
        }
        let root = explicit.unwrap_or_else(|| CLOUD.to_string());
        let mut headers = lowercase(match (&named, &token, &api_key) {
            (Some(named), Some(token), _) => crate::identity::request_headers(named, token, Some(&request.headers), Some(&filled)).unwrap_or_default(),
            (None, _, Some(api_key)) => crate::identity::bearer(Some(&filled), api_key),
            _ => filled.clone(),
        });
        with_portkey_key(&mut headers);
        // An identity's token changes on every renewal, but the user it names stays the same.
        let secret = match &named {
            Some(named) => format!("identity:{named}"),
            None => fingerprint(api_key.as_deref()),
        };
        let key = format!(
            "portkey:{}:{secret}:{}:{root}",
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
        let value = match loaded {
            Ok(models) => Some(Arc::new(Discovery { key, base_url: format!("{root}/v1"), models })),
            // A refused key's models go until a new key works.
            Err(_) if refused.is_some() => None,
            Err(_) => previous,
        };
        Loaded { connection: connection_key, value, poll: true }
    }
}

// ------------------------------------------------------------------------------------------------ hooks

/// The `http.request` hook: the package sends the key as a bearer token, which Portkey reads only without
/// `x-portkey-api-key`, so the key goes in both. `Authorization` stays for an open-source gateway, which forwards it to
/// the model's provider.
pub fn http_request(request: &mut WireRequest) {
    with_portkey_key(&mut request.headers);
}

/// Whether the plugin runs at the location (its flag is on), so its hook applies.
pub fn running(plugin: &Portkey, key: &str) -> bool {
    plugin.location(key).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use oc_config::schema::Info;
    use serde_json::json;

    #[test]
    fn copies_a_bearer_token_into_portkeys_header_unless_one_is_there() {
        let headers = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<IndexMap<String, String>>();
        let mut sent = headers(&[("authorization", "Bearer pk-stored")]);
        with_portkey_key(&mut sent);
        assert_eq!(sent, headers(&[("authorization", "Bearer pk-stored"), (KEY_HEADER, "pk-stored")]));
        let mut kept = headers(&[("Authorization", "bearer  pk-stored"), ("X-Portkey-Api-Key", "corp-jwt")]);
        with_portkey_key(&mut kept);
        assert_eq!(kept.len(), 2);
        for value in ["Basic abc", "Bearer a b", "Bearer", "Bearerx"] {
            let mut other = headers(&[("authorization", value)]);
            with_portkey_key(&mut other);
            assert!(!other.contains_key(KEY_HEADER), "{value}");
        }
    }

    #[test]
    fn reads_what_discovery_authenticates_with() {
        let config = vec![Entry::document(
            None,
            Info::from_value(&json!({"providers": {"portkey": {
                "env": ["CORP_PORTKEY_KEY"],
                "settings": {"baseURL": "http://127.0.0.1:9/v1/", "apiKey": "pk-config"},
                "headers": {"x-portkey-config": "pc-routing"},
            }}}))
            .unwrap(),
        )];
        let env = |name: &str| (name == "CORP_PORTKEY_KEY").then(|| "pk-env".to_string());
        let inputs = Inputs::read(&config, None, &env);
        assert_eq!(inputs.api_key.as_deref(), Some("pk-env"));
        assert_eq!(inputs.preset(&env).as_deref(), Some("http://127.0.0.1:9"));
        assert!(!has_auth_header(&inputs.headers));
        let none = |_: &str| None::<String>;
        let base = |name: &str| (name == BASE_URL_ENV).then(|| "https://portkey.corp.test/v1".to_string());
        assert_eq!(Inputs::default().preset(&none), None);
        assert_eq!(Inputs::default().preset(&base).as_deref(), Some("https://portkey.corp.test"));
    }
}
