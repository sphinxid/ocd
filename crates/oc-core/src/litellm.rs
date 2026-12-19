//! The runtime half of the LiteLLM provider plugin (`opencode.provider.litellm`, 2.5.1 #68347), on only with the
//! `litellm` flag: its integration in `/connect` and the discovery of the models a proxy allows. The provider transform
//! is `oc_ai::catalog::litellm`, the browser sign-in `oc_ai::credentials::flows::litellm`.
//!
//! `/connect` offers "Sign in with LiteLLM" (the proxy's browser sign-in), a LiteLLM API key, and LiteLLM's own env
//! variables (`LITELLM_API_KEY`, `LITELLM_PROXY_API_KEY`). Both forms ask for the proxy URL unless the provider's
//! configured `baseURL` or `LITELLM_BASE_URL`/`LITELLM_PROXY_URL` names it.
//!
//! Discovery (`ProviderRefresh.start`) loads in the background when the location's catalog is first built, every 10
//! minutes measured from when the previous load finished, on every `credential.switched` of the integration (the
//! cached list at once, then a forced load), and when what it authenticates with changes. It authenticates as chat
//! requests do: a provider that names an identity sends that identity's token (and `{identity:<id>}` header values
//! filled in); otherwise the integration's active connection, which renews a sign-in about to expire, else a
//! configured env variable or `apiKey`; with the provider's headers under the key's `Authorization`. The proxy is the
//! configured `baseURL`, else the connection's, else the env variable's. A renewal LiteLLM refused marks the
//! connection `needs_auth`; a failed load keeps the models it had. Lists are shared across locations through the
//! process-wide [`SharedCache`].

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use oc_ai::catalog::litellm::{self as catalog, Deployment, Discovered, Discovery, BASE_URL_ENV, KEY_ENV};
use oc_ai::catalog::types::{headers_from_value, merge_headers, merge_overlay, HeaderMap, ProviderInfo};
use oc_ai::credentials::flows::litellm::{renewal_refused, LiteLlmBrowser, KEY_LABEL, METHOD_ID};
use oc_ai::credentials::http::FlowContext;
use oc_ai::credentials::integration::{ConnectionInfo, ConnectionStatus};
use oc_ai::credentials::{CredentialValue, EnvSource, Integrations, Method};
use oc_config::schema::Entry;
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Map, Value};

use crate::bus::Bus;
use crate::identity::Identities;
use crate::shared_cache::{fingerprint, LoadError, SharedCache, FOREVER, INTERVAL};

pub use oc_ai::catalog::litellm::{INTEGRATION_ID, PLUGIN_ID, PROVIDER_ID};

/// What the plugin reads from config (`readConfigured`) and the catalog's provider (`requestAuth`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inputs {
    /// The configured provider's `settings.baseURL`, whatever it is (only an http(s) URL counts).
    pub configured_base_url: Option<Value>,
    /// The identity whose token discovery sends instead of a key.
    pub identity: Option<String>,
    /// The provider's headers, under the key's `Authorization`.
    pub headers: HeaderMap,
    /// A configured env variable's value, else the provider's or the configured `settings.apiKey`.
    pub api_key: Option<String>,
}

fn configured_api_key(settings: Option<&Map<String, Value>>) -> Option<String> {
    settings?.get("apiKey")?.as_str().filter(|k| !k.is_empty()).map(String::from)
}

impl Inputs {
    /// Chat requests send the catalog provider's headers and fall back to its `settings.apiKey` without a connection;
    /// until the catalog has the provider they come from config directly. A provider names an identity through
    /// `experimental.identity`, or, with the `identities` flag on, its configured `identity`.
    pub fn read(entries: &[Entry], provider: Option<&ProviderInfo>, identities_on: bool, env: &dyn Fn(&str) -> Option<String>) -> Inputs {
        let mut settings: Option<Map<String, Value>> = None;
        let mut headers: Option<HeaderMap> = None;
        let mut names: Vec<String> = vec![];
        let mut identity: Option<String> = None;
        for entry in entries {
            let Entry::Document { info, .. } = entry else { continue };
            let Some(item) = info.providers.as_ref().and_then(|p| serde_json::to_value(p).ok()).and_then(|p| p.get(PROVIDER_ID).cloned()) else {
                continue;
            };
            settings = merge_overlay(settings.as_ref(), item.get("settings").and_then(Value::as_object));
            headers = merge_headers(headers.as_ref(), item.get("headers").and_then(headers_from_value).as_ref());
            names.extend(item.get("env").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from));
            if let Some(named) = item.get("identity").and_then(Value::as_str).filter(|i| !i.is_empty()) {
                identity = Some(named.to_string());
            }
        }
        Inputs {
            configured_base_url: settings.as_ref().and_then(|s| s.get("baseURL")).cloned(),
            identity: provider
                .and_then(|p| p.experimental.as_ref())
                .and_then(|e| e.identity.clone())
                .or_else(|| identity.filter(|_| identities_on)),
            headers: provider.and_then(|p| p.headers.clone()).or(headers).unwrap_or_default(),
            api_key: names
                .iter()
                .find_map(|name| env(name).filter(|v| !v.is_empty()))
                .or_else(|| configured_api_key(provider.and_then(|p| p.settings.as_ref())))
                .or_else(|| configured_api_key(settings.as_ref())),
        }
    }

    fn headers_key(&self) -> String {
        fingerprint(&serde_json::to_string(&self.headers).unwrap_or_default())
    }
}

fn secret(value: Option<&str>) -> String {
    value.filter(|v| !v.is_empty()).map(fingerprint).unwrap_or_default()
}

// ------------------------------------------------------------------------------------------------ integration

/// The integration's methods: the browser sign-in, the key method and LiteLLM's env variables. Registered on every
/// catalog build while the plugin runs, with what config and the environment say then; `registered` records it, so
/// turning the flag off takes them away again and config's own key method comes back.
pub fn register(integrations: &Integrations, ctx: FlowContext, env: EnvSource, configured: Option<Value>, registered: &std::sync::atomic::AtomicBool, enabled: bool) {
    use std::sync::atomic::Ordering;
    let key = |form: Option<Vec<Value>>| Method::Key { label: Some(KEY_LABEL.into()), form };
    if !enabled {
        if registered.swap(false, Ordering::SeqCst) {
            integrations.remove_method(INTEGRATION_ID, &Method::Oauth { id: METHOD_ID.into(), label: String::new(), form: None });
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
    let browser = LiteLlmBrowser::new(ctx, env, configured);
    let form = browser.form();
    integrations.update(INTEGRATION_ID, |r| r.name = catalog::NAME.into());
    integrations.register_oauth(Arc::new(browser));
    // A URL from config or the environment is used instead, so the form would only collect an ignored value.
    integrations.register_method(INTEGRATION_ID, key(form));
    integrations.register_method(INTEGRATION_ID, Method::Env { names: KEY_ENV.iter().map(|n| n.to_string()).collect() });
}

// ------------------------------------------------------------------------------------------------ discovery

/// What one load found: the connection it was made for, the discovery, and whether to keep polling.
struct Loaded {
    connection: Option<String>,
    value: Option<Arc<Discovery>>,
    poll: bool,
}

struct Location {
    key: String,
    integrations: Arc<Integrations>,
    identities: Arc<Identities>,
    inputs: RwLock<Inputs>,
    /// `inputs()`: what discovery authenticates with, to refresh when it changes.
    watched: Mutex<String>,
    current: RwLock<Option<Arc<Discovery>>>,
    applying: tokio::sync::Mutex<()>,
    loading: Mutex<Option<tokio::task::JoinHandle<()>>>,
    polling: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for Location {
    fn drop(&mut self) {
        for task in [self.loading.get_mut().take(), self.polling.get_mut().take()].into_iter().flatten() {
            task.abort();
        }
    }
}

/// The plugin across locations.
pub struct LiteLlm {
    locations: Mutex<HashMap<String, Arc<Location>>>,
    http: reqwest::Client,
    user_agent: String,
    bus: Bus,
    cache: Arc<SharedCache>,
    interval: RwLock<Duration>,
    env: RwLock<EnvSource>,
    subscribed: std::sync::Once,
    me: Weak<LiteLlm>,
}

impl LiteLlm {
    pub fn new(bus: Bus, version: &str) -> Arc<LiteLlm> {
        Arc::new_cyclic(|me| LiteLlm {
            locations: Mutex::new(HashMap::new()),
            http: oc_util::http::client(),
            user_agent: crate::copilot::user_agent(version),
            bus,
            cache: crate::shared_cache::GLOBAL.clone(),
            interval: RwLock::new(INTERVAL),
            env: RwLock::new(oc_ai::credentials::process_env()),
            subscribed: std::sync::Once::new(),
            me: me.clone(),
        })
    }

    /// Test-only: the refresh interval (10 minutes).
    pub fn set_interval(&self, interval: Duration) {
        *self.interval.write() = interval;
    }

    /// The location's discovery, starting it the first time (`None` until a load found models). `inputs` are read on
    /// every catalog build; a change of them, or of the integration's active connection, loads again.
    pub async fn discovery(&self, key: &str, integrations: &Arc<Integrations>, identities: &Arc<Identities>, inputs: Inputs) -> Option<Arc<Discovery>> {
        let connection = integrations.active(INTEGRATION_ID).await.ok().flatten();
        let watched = [
            catalog::resolve_root(inputs.configured_base_url.as_ref()).unwrap_or_default(),
            inputs.identity.clone().unwrap_or_default(),
            connection.as_ref().map(|c| c.key()).unwrap_or_default(),
            secret(inputs.api_key.as_deref()),
            inputs.headers_key(),
        ]
        .join(":");
        let (location, created) = {
            let mut locations = self.locations.lock();
            match locations.get(key) {
                Some(location) => (location.clone(), false),
                None => {
                    let location = Arc::new(Location {
                        key: key.to_string(),
                        integrations: integrations.clone(),
                        identities: identities.clone(),
                        inputs: RwLock::new(inputs.clone()),
                        watched: Mutex::new(watched.clone()),
                        current: RwLock::new(None),
                        applying: tokio::sync::Mutex::new(()),
                        loading: Mutex::new(None),
                        polling: Mutex::new(None),
                    });
                    locations.insert(key.to_string(), location.clone());
                    (location, true)
                }
            }
        };
        let Some(me) = self.me.upgrade() else { return None };
        if created {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                me.subscribe(&runtime);
            }
            me.run(&location, true);
        } else {
            *location.inputs.write() = inputs;
            let changed = {
                let mut current = location.watched.lock();
                let changed = *current != watched;
                *current = watched;
                changed
            };
            if changed {
                me.run(&location, false);
            }
        }
        location.current.read().clone()
    }

    /// The plugin stops at a location: it closed, or its flag went off.
    pub fn close(&self, key: &str) {
        self.locations.lock().remove(key);
    }

    /// `FiberHandle.run(loading, refresh)`: a refresh, replacing a waiting one unless `only_if_missing`.
    fn run(self: &Arc<Self>, location: &Arc<Location>, only_if_missing: bool) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let mut loading = location.loading.lock();
        if only_if_missing && loading.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let (me, target) = (self.clone(), location.clone());
        let interval = *self.interval.read();
        if let Some(previous) = loading.replace(runtime.spawn(async move { me.refresh(&target, interval, false).await })) {
            previous.abort();
        }
    }

    async fn refresh(self: &Arc<Self>, location: &Arc<Location>, interval: Duration, force: bool) {
        let loaded = self.load(location, interval, force).await;
        self.apply(location, loaded).await;
    }

    /// `ProviderRefresh.switched`: the cached list at once, however old, while a forced load runs alongside.
    fn switched(self: &Arc<Self>, location: &Arc<Location>) {
        let (me, target) = (self.clone(), location.clone());
        let interval = *self.interval.read();
        let task = tokio::spawn(async move {
            let forced = {
                let (me, target) = (me.clone(), target.clone());
                tokio::spawn(async move { me.load(&target, interval, true).await })
            };
            me.refresh(&target, FOREVER, false).await;
            if let Ok(fresh) = forced.await {
                me.apply(&target, fresh).await;
            }
        });
        if let Some(previous) = location.loading.lock().replace(task) {
            previous.abort();
        }
    }

    /// Takes a load unless its connection is no longer the active one; keeps polling while the load asks to, and
    /// reloads the providers when the discovery changed.
    async fn apply(self: &Arc<Self>, location: &Arc<Location>, loaded: Loaded) {
        let _permit = location.applying.lock().await;
        let active = location.integrations.active(INTEGRATION_ID).await.ok().flatten().map(|c| c.key());
        if loaded.connection != active {
            return;
        }
        if loaded.poll {
            self.start_polling(location);
        } else if let Some(polling) = location.polling.lock().take() {
            polling.abort();
        }
        if *location.current.read() == loaded.value {
            return;
        }
        *location.current.write() = loaded.value;
        if !self.locations.lock().get(&location.key).is_some_and(|l| Arc::ptr_eq(l, location)) {
            return;
        }
        let at = Some(oc_schema::types::LocationRef { directory: location.key.clone(), workspace_id: None });
        self.bus.publish("provider.updated", json!({}), at.clone());
        self.bus.publish("model.updated", json!({}), at);
    }

    /// Every interval, a refresh unless one already runs, then waits for it.
    fn start_polling(&self, location: &Arc<Location>) {
        let mut polling = location.polling.lock();
        if polling.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let me = self.me.clone();
        let weak = Arc::downgrade(location);
        let interval = *self.interval.read();
        *polling = Some(runtime.spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let (Some(this), Some(location)) = (me.upgrade(), weak.upgrade()) else { return };
                this.run(&location, true);
                crate::account_models::settle(&location.loading).await;
            }
        }));
    }

    fn subscribe(&self, runtime: &tokio::runtime::Handle) {
        let me = self.me.clone();
        let bus = self.bus.clone();
        self.subscribed.call_once(|| {
            let mut events = bus.subscribe();
            runtime.spawn(async move {
                loop {
                    let event = match events.recv().await {
                        Ok(event) => event,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => return,
                    };
                    if event.kind != "credential.switched" || event.data.get("integrationID").and_then(Value::as_str) != Some(INTEGRATION_ID) {
                        continue;
                    }
                    let Some(this) = me.upgrade() else { return };
                    let targets: Vec<Arc<Location>> = this.locations.lock().values().cloned().collect();
                    for location in targets {
                        this.switched(&location);
                    }
                }
            });
        });
    }

    /// `LiteLLMPlugin.load`.
    async fn load(&self, location: &Location, interval: Duration, force: bool) -> Loaded {
        let integrations = &location.integrations;
        // The connection is the one requests use: a saved key or sign-in first, then the integration's env variables.
        // Resolving it renews a sign-in that is about to expire.
        let connection = integrations.active(INTEGRATION_ID).await.ok().flatten();
        let connection_key = connection.as_ref().map(ConnectionInfo::key);
        let request = location.inputs.read().clone();
        let current = location.current.read().clone();
        // A provider that names an identity sends that identity's token instead, as chat does.
        let named = request.identity.clone();
        let resolved: Result<Option<CredentialValue>, String> = match (&named, &connection) {
            (Some(named), _) => location.identities.token(named).await.map(|token| Some(CredentialValue::key(token))).map_err(|e| e.to_string()),
            (None, Some(connection)) => integrations.resolve(connection).await.map_err(|e| e.to_string()),
            (None, None) => Ok(None),
        };
        if let (Some(connection), None) = (&connection, &named) {
            let refused = match &resolved {
                Err(message) if renewal_refused(message) => Some(ConnectionStatus::needs_auth(message.clone(), None)),
                _ => None,
            };
            integrations.set_status(INTEGRATION_ID, connection, refused);
        }
        // Its requests will fail too, so the list stays as it was rather than showing an empty provider. Chat also
        // fills `{identity:<id>}` in header values with that identity's token.
        let headers = location.identities.headers(Some(&request.headers)).await;
        let (credential, headers) = match (resolved, headers) {
            (Ok(credential), Ok(headers)) => (credential, headers.unwrap_or_default()),
            _ => return Loaded { connection: connection_key, value: current, poll: true },
        };
        // Config overlays the provider's settings after this plugin, so it also wins for discovery.
        let env = self.env.read().clone();
        let from_env = BASE_URL_ENV.iter().find_map(|name| env(name).filter(|v| !v.is_empty())).map(Value::String);
        let metadata = credential.as_ref().and_then(CredentialValue::metadata).and_then(|m| m.get("baseURL")).cloned();
        let Some(root) = catalog::resolve_root(request.configured_base_url.clone().or(metadata).or(from_env).as_ref()) else {
            return Loaded { connection: connection_key, value: None, poll: false };
        };
        let (api_key, signed_in) = match &credential {
            Some(CredentialValue::Key { key, .. }) => (Some(key.clone()), false),
            Some(CredentialValue::Oauth { access, .. }) => (Some(access.clone()), true),
            _ => (request.api_key.clone(), false),
        };
        // A sign-in's or identity's token changes on every renewal, but the user it names stays the same.
        let secret = match &named {
            Some(named) => format!("identity:{named}"),
            None if signed_in => "sign-in".into(),
            None => secret(api_key.as_deref()),
        };
        let key = format!("litellm:{}:{secret}:{}:{root}", connection_key.as_deref().unwrap_or("settings"), request.headers_key());
        let previous = current.filter(|c| c.key == key);
        let (http, user_agent, base) = (self.http.clone(), self.user_agent.clone(), root.clone());
        let models = self
            .cache
            .get(&key, interval, force, move || fetch_models(http.clone(), base.clone(), api_key.clone(), headers.clone(), user_agent.clone()))
            .await
            .ok()
            .or_else(|| previous.as_ref().map(|p| p.models.clone()));
        let Some(models) = models else { return Loaded { connection: connection_key, value: previous, poll: true } };
        Loaded { connection: connection_key, value: Some(Arc::new(Discovery { key, base_url: format!("{root}/v1"), models })), poll: true }
    }
}

/// `GET <root><path>` (15 s), like a chat request: the provider's headers, then the key's `Authorization` over them.
async fn get(http: &reqwest::Client, url: String, api_key: Option<&str>, headers: &HeaderMap, user_agent: &str) -> Result<Vec<Value>, LoadError> {
    use reqwest::header::{HeaderName, HeaderValue};
    let mut map = reqwest::header::HeaderMap::new();
    map.insert(reqwest::header::ACCEPT, HeaderValue::from_static("application/json"));
    if let Ok(value) = HeaderValue::from_str(user_agent) {
        map.insert(reqwest::header::USER_AGENT, value);
    }
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
            map.insert(name, value);
        }
    }
    if let Some(key) = api_key.filter(|k| !k.is_empty())
        && let Ok(value) = HeaderValue::from_str(&format!("Bearer {key}"))
    {
        map.insert(reqwest::header::AUTHORIZATION, value);
    }
    let exchange = async {
        let response = http.get(url).headers(map).send().await.map_err(|e| LoadError::request(&e))?;
        if !response.status().is_success() {
            return Err(LoadError::status(response.status().as_u16()));
        }
        let body: Value = response.json().await.map_err(|e| LoadError::new(e.to_string(), false))?;
        catalog::list_data(&body).cloned().ok_or_else(|| LoadError::new("Expected a LiteLLM model list", false))
    };
    tokio::time::timeout(Duration::from_secs(15), exchange).await.map_err(|_| LoadError::new("TimeoutError", true))?
}

/// `fetchModels`: the deployments `/v1/model/info` lists, else the models `/v1/models` names, grouped.
async fn fetch_models(http: reqwest::Client, root: String, api_key: Option<String>, headers: HeaderMap, user_agent: String) -> Result<Vec<Discovered>, LoadError> {
    let listed = || async {
        let data = get(&http, format!("{root}/v1/models"), api_key.as_deref(), &headers, &user_agent).await?;
        Ok::<Vec<Deployment>, LoadError>(data.iter().filter_map(catalog::decode_listed).collect())
    };
    let deployments = match get(&http, format!("{root}/v1/model/info"), api_key.as_deref(), &headers, &user_agent).await {
        Ok(data) => {
            let deployments: Vec<Deployment> = data.iter().filter_map(catalog::decode_deployment).collect();
            // A gateway in front of the proxy may answer every path with a plain model list.
            if deployments.is_empty() && !data.is_empty() { listed().await? } else { deployments }
        }
        // A key limited to inference routes can't read model info, but its model list still names what it can call.
        // An unreachable proxy fails both, so it is left to the shared cache's retries.
        Err(error) if !error.transient => listed().await?,
        Err(error) => return Err(error),
    };
    Ok(catalog::group(&deployments))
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
        let config = entries(json!({"providers": {"litellm": {
            "settings": {"baseURL": "http://127.0.0.1:9", "apiKey": "sk-config"},
            "headers": {"X-Tenant": "engineering"},
            "env": ["MY_LITELLM_KEY"],
            "identity": "corp",
        }}}));
        let none = |_: &str| None::<String>;
        let inputs = Inputs::read(&config, None, false, &none);
        assert_eq!(inputs.configured_base_url, Some(json!("http://127.0.0.1:9")));
        assert_eq!(inputs.identity, None);
        assert_eq!(inputs.headers.get("X-Tenant").map(String::as_str), Some("engineering"));
        assert_eq!(inputs.api_key.as_deref(), Some("sk-config"));
        assert_eq!(Inputs::read(&config, None, true, &none).identity.as_deref(), Some("corp"));
        let env = |name: &str| (name == "MY_LITELLM_KEY").then(|| "sk-env".to_string());
        assert_eq!(Inputs::read(&config, None, false, &env).api_key.as_deref(), Some("sk-env"));
        // The catalog's provider wins for headers, key and identity.
        let mut provider = ProviderInfo::empty(PROVIDER_ID);
        provider.headers = Some([("X-Other".to_string(), "1".to_string())].into_iter().collect());
        provider.settings = Some(json!({"apiKey": "sk-provider"}).as_object().cloned().unwrap());
        provider.experimental = Some(oc_ai::catalog::ProviderExperimental { identity: Some("other".into()) });
        let inputs = Inputs::read(&config, Some(&provider), false, &none);
        assert_eq!(inputs.headers.keys().collect::<Vec<_>>(), ["X-Other"]);
        assert_eq!(inputs.api_key.as_deref(), Some("sk-provider"));
        assert_eq!(inputs.identity.as_deref(), Some("other"));
    }
}
