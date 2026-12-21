//! Gateway discovery (2.6.4, `opencode.provider.discovery`, `packages/core/src/plugin/provider/discovery.ts` and
//! `gateway.ts`; #70197 #71244 #71750 #71752 #71756 #71757 #71758): a provider config gives `discovery: {format,
//! path?}` lists the models its gateway serves. The list is read as chat requests authenticate (the identity the
//! provider names, else the integration's active key or sign-in, else `settings.apiKey`; `{identity:<id>}` header
//! values filled in), with the provider's client certificate, on the base URL's host only. It is cached per
//! endpoint, account, headers and certificate across locations, loads at startup, ten minutes after each response,
//! on every credential switch (a new SSO sign-in) and whenever what it depends on changes, and each gateway's models
//! are published as its own load finishes. A refused key asks for a new one and drops the list; an identity nobody
//! signed in to drops it until someone does; any other failure keeps the last list. The bifrost, kong, litellm and
//! portkey providers discover in their own plugins. The catalog half is `oc_ai::catalog::gateway`.

use std::sync::{Arc, Weak};
use std::time::Duration;

use indexmap::IndexMap;
use oc_ai::catalog::gateway::{self as catalog, Format, Listed, Source, State};
use oc_ai::catalog::types::{headers_from_value, merge_headers, merge_overlay, HeaderMap, ProviderInfo};
use oc_ai::credentials::integration::{ConnectionInfo, ConnectionStatus};
use oc_ai::credentials::{CredentialValue, Integrations};
use oc_config::schema::Entry;
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Map, Value};

use crate::bus::Bus;
use crate::identity::{Identities, IdentityError};
use crate::shared_cache::{fingerprint as hash, LoadError, SharedCache, INTERVAL};

/// The plugin's ID.
pub const PLUGIN_ID: &str = "opencode.provider.discovery";

/// `fingerprint`: a secret's fingerprint for a cache or change key, or an empty string without one.
pub fn fingerprint(secret: Option<&str>) -> String {
    secret.filter(|s| !s.is_empty()).map(hash).unwrap_or_default()
}

/// `foldProvider`: a provider's config across every document, as chat sees it once config's plugin applies it:
/// settings and headers merged, `env` lists joined, and the identity, package and discovery the last document names.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Folded {
    pub settings: Option<Map<String, Value>>,
    pub headers: Option<HeaderMap>,
    pub env: Vec<String>,
    pub identity: Option<String>,
    pub package: Option<String>,
    pub discovery: Option<Source>,
    /// The models config writes, with the model each one names (`modelID`, else its own ID).
    pub models: IndexMap<String, String>,
}

/// See [`Folded`].
pub fn fold_provider(entries: &[Entry], id: &str) -> Folded {
    let mut out = Folded::default();
    for entry in entries {
        let Entry::Document { info, .. } = entry else { continue };
        let Some(item) = info.providers.as_ref().and_then(|p| p.get(id)) else { continue };
        let Ok(value) = serde_json::to_value(item) else { continue };
        out.settings = merge_overlay(out.settings.as_ref(), value.get("settings").and_then(Value::as_object));
        out.headers = merge_headers(out.headers.as_ref(), value.get("headers").and_then(headers_from_value).as_ref());
        out.env.extend(item.env.iter().flatten().cloned());
        if let Some(identity) = item.identity.as_ref().filter(|i| !i.is_empty()) {
            out.identity = Some(identity.clone());
        }
        if let Some(package) = &item.package {
            out.package = Some(package.clone());
        }
        if let Some(discovery) = &item.discovery {
            out.discovery = Format::parse(discovery.format.as_str()).map(|format| Source { format, path: discovery.path.clone() });
        }
        for (model, config) in item.models.iter().flatten() {
            out.models.insert(model.clone(), config.model_id.clone().unwrap_or_else(|| model.clone()));
        }
    }
    out
}

/// `configuredAPIKey`: the provider's `settings.apiKey`, when it is a non-empty string.
pub fn configured_api_key(settings: Option<&Map<String, Value>>) -> Option<String> {
    settings?.get("apiKey")?.as_str().filter(|k| !k.is_empty()).map(String::from)
}

/// A gateway plugin's integration (Kong's, Portkey's, Bifrost's): its name, the key method (with `form` when the key method
/// asks for the gateway's URL), then its env variables, registered on every catalog build while the plugin runs, and
/// removed when it stops. `registered` remembers whether the last build registered them.
#[allow(clippy::too_many_arguments)]
pub fn register_integration(
    integrations: &Integrations,
    id: &str,
    name: &str,
    label: &str,
    env: &[&str],
    form: Option<Vec<Value>>,
    registered: &std::sync::atomic::AtomicBool,
    enabled: bool,
) {
    use oc_ai::credentials::Method;
    use std::sync::atomic::Ordering;
    let key = |form: Option<Vec<Value>>| Method::Key { label: Some(label.into()), form };
    if !enabled {
        if registered.swap(false, Ordering::SeqCst) {
            integrations.remove_method(id, &key(None));
            integrations.remove_method(id, &Method::Env { names: vec![] });
            if integrations.methods(id).is_empty() {
                integrations.remove(id);
            }
        }
        return;
    }
    // The plugin's methods come first, as when it starts before config's own plugin.
    if !registered.swap(true, Ordering::SeqCst) {
        integrations.remove_method(id, &key(None));
        integrations.remove_method(id, &Method::Env { names: vec![] });
    }
    integrations.update(id, |r| r.name = name.into());
    integrations.register_method(id, key(form));
    integrations.register_method(id, Method::Env { names: env.iter().map(|n| n.to_string()).collect() });
}

/// What a chat request to a provider authenticates with (`chatAuth`), for the gateway's other requests.
#[derive(Debug, Clone)]
pub struct ChatAuth {
    /// The integration's active connection, without an identity.
    pub connection: Option<ConnectionInfo>,
    pub headers: HeaderMap,
    /// Stands for the credential in cache keys: an identity's or sign-in's token changes on every renewal, but the
    /// person it names stays the same.
    pub secret: String,
}

/// `chatAuth`: a provider that names an identity sends what `Identity.requestHeaders` gives chat, and never a key.
/// Otherwise the active connection's key or sign-in, else `api_key`, goes in `Authorization: Bearer`. `{identity:<id>}`
/// in header values is filled in either way.
pub async fn chat_auth(
    integrations: &Integrations,
    identities: &Identities,
    integration_id: &str,
    identity: Option<&str>,
    headers: &HeaderMap,
    api_key: Option<&str>,
) -> Result<ChatAuth, IdentityError> {
    if let Some(named) = identity {
        let token = identities.token(named).await?;
        let filled = identities.headers(Some(headers)).await?;
        return Ok(ChatAuth {
            connection: None,
            headers: crate::identity::request_headers(named, &token, Some(headers), filled.as_ref()).unwrap_or_default(),
            secret: format!("identity:{named}"),
        });
    }
    let connection = integrations.active(integration_id).await.ok().flatten();
    let credential = match &connection {
        Some(connection) => integrations.resolve(connection).await.ok().flatten(),
        None => None,
    };
    let (key, signed_in) = match &credential {
        Some(CredentialValue::Key { key, .. }) => (Some(key.clone()), false),
        Some(CredentialValue::Oauth { access, .. }) => (Some(access.clone()), true),
        _ => (api_key.map(String::from), false),
    };
    let filled = identities.headers(Some(headers)).await?.unwrap_or_default();
    Ok(ChatAuth {
        connection,
        headers: match key.as_deref().filter(|k| !k.is_empty()) {
            Some(key) => crate::identity::bearer(Some(&filled), key),
            None => filled,
        },
        // A sign-in's token changes on every renewal too.
        secret: if signed_in { "sign-in".into() } else { fingerprint(key.as_deref()) },
    })
}

/// Whether an identity error means nobody is signed in to it (or it isn't defined): chat asks for a sign-in, so the
/// discovered models go until one.
pub fn signed_out(error: &IdentityError) -> bool {
    matches!(error, IdentityError::SignInRequired { .. } | IdentityError::NotFound { .. })
}

/// `GatewayDiscovery.Rejected`'s message.
pub fn rejected_message(status: u16) -> String {
    format!("The gateway refused to list models (HTTP {status})")
}

/// The `{error: {message}}` a refusal's body carries.
fn refusal_reason(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    value.get("error")?.as_object()?.get("message")?.as_str().map(String::from)
}

/// `GET url` as `fetchModels` sends it (JSON, the app's User-Agent, `headers`, `params`), within 15 seconds. A 401 or
/// 403 is a refusal of the credential.
pub async fn get_json(http: &reqwest::Client, url: &str, headers: &HeaderMap, user_agent: &str, params: &[(&str, &str)]) -> Result<Value, LoadError> {
    get_json_with(http, url, headers, user_agent, params, refusal_reason).await
}

/// [`get_json`], with what a refusal's body gives as its reason.
pub async fn get_json_with(
    http: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    user_agent: &str,
    params: &[(&str, &str)],
    reason: fn(&str) -> Option<String>,
) -> Result<Value, LoadError> {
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
    let mut target = url::Url::parse(url).map_err(|e| LoadError::new(e.to_string(), false))?;
    if !params.is_empty() {
        let mut query = target.query_pairs_mut();
        for (key, value) in params {
            query.append_pair(key, value);
        }
    }
    let exchange = async {
        let response = http.get(target).headers(map).send().await.map_err(|e| LoadError::request(&e))?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            let text = response.text().await.unwrap_or_default();
            return Err(LoadError::rejected(rejected_message(status), status, reason(&text)));
        }
        if !response.status().is_success() {
            return Err(LoadError::status(status));
        }
        response.json::<Value>().await.map_err(|e| LoadError::new(e.to_string(), false))
    };
    tokio::time::timeout(Duration::from_secs(15), exchange).await.map_err(|_| LoadError::new("TimeoutError", true))?
}

/// `pages`: follows a list's pages until one names no next page, adds nothing new, or there have been
/// [`catalog::MAX_PAGES`].
async fn pages<F, Fut>(page: F) -> Result<Vec<Listed>, LoadError>
where
    F: Fn(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<catalog::Page, LoadError>>,
{
    let mut found: IndexMap<String, Listed> = IndexMap::new();
    let mut cursor: Option<String> = None;
    for _ in 0..catalog::MAX_PAGES {
        let response = page(cursor.clone()).await?;
        let before = found.len();
        for item in response.items {
            found.entry(item.id.clone()).or_insert(item);
        }
        cursor = response.next;
        if cursor.is_none() || found.len() == before {
            break;
        }
    }
    Ok(found.into_values().collect())
}

fn schema_error(what: &str) -> LoadError {
    LoadError::new(format!("Expected {what}"), false)
}

/// `fetchModels`: the gateway's models in the source's format. `url` is the list's URL, `base_url` the provider's.
pub async fn fetch_models(http: &reqwest::Client, format: Format, url: &str, base_url: &url::Url, headers: &HeaderMap, user_agent: &str) -> Result<Vec<Listed>, LoadError> {
    match format {
        Format::Openai => {
            pages(|cursor| async move {
                let params: Vec<(&str, &str)> = cursor.as_deref().map(|c| vec![("after", c)]).unwrap_or_default();
                let body = get_json(http, url, headers, user_agent, &params).await?;
                catalog::openai_page(&body).ok_or_else(|| schema_error("an OpenAI model list"))
            })
            .await
        }
        Format::Openrouter => {
            pages(|cursor| async move {
                let params: Vec<(&str, &str)> = cursor.as_deref().map(|c| vec![("page_token", c)]).unwrap_or_default();
                let body = get_json(http, url, headers, user_agent, &params).await?;
                catalog::openrouter_page(&body).ok_or_else(|| schema_error("an OpenRouter model list"))
            })
            .await
        }
        Format::Litellm => {
            // A key limited to inference routes can't read model info, but its plain list still names what it can
            // call.
            let listed = || async {
                let body = get_json(http, &catalog::plain_list_url(base_url), headers, user_agent, &[]).await?;
                let data = catalog::litellm_list(&body).ok_or_else(|| schema_error("a LiteLLM model list"))?;
                Ok::<Vec<Listed>, LoadError>(data.iter().filter_map(catalog::litellm_listed).collect())
            };
            let info = async {
                let body = get_json(http, url, headers, user_agent, &[]).await?;
                catalog::litellm_list(&body).cloned().ok_or_else(|| schema_error("a LiteLLM model list"))
            };
            match info.await {
                Ok(data) => {
                    let deployments: Vec<_> = data.iter().filter_map(oc_ai::catalog::litellm::decode_deployment).collect();
                    // A gateway in front of the proxy may answer every path with a plain list.
                    if deployments.is_empty() && !data.is_empty() { listed().await } else { Ok(catalog::litellm_group(&deployments)) }
                }
                Err(error) if !error.transient => listed().await,
                Err(error) => Err(error),
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------ the plugin

/// One provider whose models discovery lists.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub provider_id: String,
    pub integration_id: String,
    pub source: Source,
    pub base_url: url::Url,
    /// Where the list is, always on the base URL's host.
    pub url: String,
    pub identity: Option<String>,
    pub headers: HeaderMap,
    pub api_key: Option<String>,
    pub tls: Option<oc_util::http::ClientTls>,
}

impl Target {
    fn tls_json(&self) -> String {
        match &self.tls {
            None => String::new(),
            Some(tls) => json!({"cert": tls.cert, "key": tls.key, "passphrase": tls.passphrase}).to_string(),
        }
    }
}

/// `targets()`: every provider config gives `discovery` (a later document's replacing an earlier one's), but those
/// that discover in their own plugins, with an http(s) `settings.baseURL` and a list on its host. `previous` is the
/// catalog's provider, once there is one.
pub fn targets(entries: &[Entry], previous: &dyn Fn(&str) -> Option<ProviderInfo>, env: &dyn Fn(&str) -> Option<String>) -> Vec<Target> {
    let mut ids: Vec<String> = vec![];
    for entry in entries {
        let Entry::Document { info, .. } = entry else { continue };
        for (id, item) in info.providers.iter().flatten() {
            if item.discovery.is_some() && !ids.contains(id) {
                ids.push(id.clone());
            }
        }
    }
    ids.into_iter()
        .filter(|id| !catalog::OWNED.contains(&id.as_str()))
        .filter_map(|id| {
            let folded = fold_provider(entries, &id);
            let source = folded.discovery.clone()?;
            let provider = previous(&id);
            let configured = folded
                .settings
                .as_ref()
                .and_then(|s| s.get("baseURL"))
                .or_else(|| provider.as_ref().and_then(|p| p.settings.as_ref()).and_then(|s| s.get("baseURL")))
                .and_then(Value::as_str)?
                .to_string();
            let base_url = url::Url::parse(configured.trim()).ok().filter(|u| u.scheme() == "http" || u.scheme() == "https")?;
            let url = catalog::list_url(&source, &base_url)?;
            let tls_settings = folded.settings.clone().or_else(|| provider.as_ref().and_then(|p| p.settings.clone())).unwrap_or_default();
            Some(Target {
                integration_id: provider.as_ref().and_then(|p| p.integration_id.clone()).unwrap_or_else(|| id.clone()),
                identity: provider.as_ref().and_then(|p| p.experimental.as_ref()).and_then(|e| e.identity.clone()).or(folded.identity.clone()),
                headers: provider.as_ref().and_then(|p| p.headers.clone()).or(folded.headers.clone()).unwrap_or_default(),
                tls: oc_util::http::ClientTls::from_settings(tls_settings.get("tls")),
                api_key: folded
                    .env
                    .iter()
                    .find_map(|name| env(name).filter(|v| !v.is_empty()))
                    .or_else(|| configured_api_key(provider.as_ref().and_then(|p| p.settings.as_ref())))
                    .or_else(|| configured_api_key(folded.settings.as_ref())),
                provider_id: id,
                source,
                base_url,
                url,
            })
        })
        .collect()
}

/// What decides each provider's list, without secrets, to tell a change that needs a new load from any other
/// rebuild (`inputs`).
pub async fn watched(targets: &[Target], integrations: &Integrations) -> String {
    let mut out = vec![];
    for target in targets {
        let connection = integrations.active(&target.integration_id).await.ok().flatten();
        out.push(json!([
            target.provider_id,
            target.integration_id,
            target.source.to_json(),
            target.base_url.as_str(),
            target.identity,
            fingerprint(target.api_key.as_deref()),
            fingerprint(Some(&serde_json::to_string(&target.headers).unwrap_or_default())),
            fingerprint(Some(target.tls_json().as_str())),
            connection.map(|c| c.key()),
        ]));
    }
    Value::Array(out).to_string()
}

struct Location {
    key: String,
    integrations: Arc<Integrations>,
    identities: Arc<Identities>,
    targets: RwLock<Vec<Target>>,
    watched: Mutex<String>,
    /// The published lists and the refresh that may still publish into them.
    states: Mutex<(u64, IndexMap<String, Arc<State>>)>,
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
pub struct GatewayDiscovery {
    locations: Mutex<std::collections::HashMap<String, Arc<Location>>>,
    http: reqwest::Client,
    user_agent: String,
    bus: Bus,
    cache: Arc<SharedCache>,
    interval: RwLock<Duration>,
    subscribed: std::sync::Once,
    me: Weak<GatewayDiscovery>,
}

impl GatewayDiscovery {
    pub fn new(bus: Bus, version: &str) -> Arc<GatewayDiscovery> {
        Arc::new_cyclic(|me| GatewayDiscovery {
            locations: Mutex::new(std::collections::HashMap::new()),
            http: oc_util::http::client(),
            user_agent: crate::copilot::user_agent(version),
            bus,
            cache: crate::shared_cache::GLOBAL.clone(),
            interval: RwLock::new(INTERVAL),
            subscribed: std::sync::Once::new(),
            me: me.clone(),
        })
    }

    /// Test-only: the refresh interval (10 minutes).
    pub fn set_interval(&self, interval: Duration) {
        *self.interval.write() = interval;
    }

    /// The location's lists, starting the plugin there the first time. `targets` are read on every catalog build; a
    /// change of what they depend on loads again.
    pub async fn discovery(&self, key: &str, integrations: &Arc<Integrations>, identities: &Arc<Identities>, targets: Vec<Target>) -> Vec<(String, Arc<State>)> {
        let next = watched(&targets, integrations).await;
        let (location, created) = {
            let mut locations = self.locations.lock();
            match locations.get(key) {
                Some(location) => (location.clone(), false),
                None => {
                    let location = Arc::new(Location {
                        key: key.to_string(),
                        integrations: integrations.clone(),
                        identities: identities.clone(),
                        targets: RwLock::new(targets.clone()),
                        watched: Mutex::new(next.clone()),
                        states: Mutex::new((0, IndexMap::new())),
                        loading: Mutex::new(None),
                        polling: Mutex::new(None),
                    });
                    locations.insert(key.to_string(), location.clone());
                    (location, true)
                }
            }
        };
        let Some(me) = self.me.upgrade() else { return vec![] };
        if created {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                me.subscribe(&runtime);
                me.run(&location, true);
                me.poll(&location, &runtime);
            }
        } else {
            *location.targets.write() = targets;
            let changed = {
                let mut current = location.watched.lock();
                let changed = *current != next;
                *current = next;
                changed
            };
            if changed {
                me.run(&location, false);
            }
        }
        let states = location.states.lock();
        states.1.iter().map(|(id, state)| (id.clone(), state.clone())).collect()
    }

    /// The plugin stops at a location.
    pub fn close(&self, key: &str) {
        self.locations.lock().remove(key);
    }

    fn reload(&self, key: &str) {
        let at = Some(oc_schema::types::LocationRef { directory: key.to_string(), workspace_id: None });
        self.bus.publish("provider.updated", json!({}), at.clone());
        self.bus.publish("model.updated", json!({}), at);
    }

    fn live(&self, location: &Arc<Location>) -> bool {
        self.locations.lock().get(&location.key).is_some_and(|l| Arc::ptr_eq(l, location))
    }

    /// `FiberHandle.run(loading, refresh())`, replacing a running refresh unless `only_if_missing`.
    fn run(self: &Arc<Self>, location: &Arc<Location>, only_if_missing: bool) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let mut loading = location.loading.lock();
        if only_if_missing && loading.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let (me, target) = (self.clone(), location.clone());
        if let Some(previous) = loading.replace(runtime.spawn(async move { me.refresh(&target).await })) {
            previous.abort();
        }
    }

    /// SharedCache measures freshness from when the load finishes: ten minutes after each refresh ends, another.
    fn poll(&self, location: &Arc<Location>, runtime: &tokio::runtime::Handle) {
        let me = self.me.clone();
        let weak = Arc::downgrade(location);
        let task = runtime.spawn(async move {
            loop {
                {
                    let Some(location) = weak.upgrade() else { return };
                    crate::account_models::settle(&location.loading).await;
                }
                let interval = match me.upgrade() {
                    Some(this) => *this.interval.read(),
                    None => return,
                };
                tokio::time::sleep(interval).await;
                let (Some(this), Some(location)) = (me.upgrade(), weak.upgrade()) else { return };
                this.run(&location, true);
            }
        });
        if let Some(previous) = location.polling.lock().replace(task) {
            previous.abort();
        }
    }

    /// A sign-in or sign-out of an identity, or a switch to another saved key, refreshes every location.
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
                    if event.kind != "credential.switched" {
                        continue;
                    }
                    let Some(this) = me.upgrade() else { return };
                    let targets: Vec<Arc<Location>> = this.locations.lock().values().cloned().collect();
                    for location in targets {
                        this.run(&location, false);
                    }
                }
            });
        });
    }

    /// `GatewayDiscovery.refresh`.
    async fn refresh(self: &Arc<Self>, location: &Arc<Location>) {
        struct Prepared {
            target: Target,
            keep: bool,
            key: Option<String>,
            auth: Option<ChatAuth>,
        }
        let targets = location.targets.read().clone();
        let mut prepared: Vec<Prepared> = vec![];
        for target in targets {
            // An identity's connection changes on sign-in, but stays the same across token renewals.
            let sign_in = match &target.identity {
                Some(named) => location.integrations.active(&crate::identity::integration_id(named)).await.ok().flatten(),
                None => None,
            };
            let auth = chat_auth(
                &location.integrations,
                &location.identities,
                &target.integration_id,
                target.identity.as_deref(),
                &target.headers,
                target.api_key.as_deref(),
            )
            .await;
            match auth {
                // Without a sign-in for the identity, chat asks for one, so the discovered models go until it signs
                // in again. Any other failure fails chat too, so the list stays as it was.
                Err(error) => prepared.push(Prepared { keep: !signed_out(&error), key: None, auth: None, target }),
                Ok(auth) => {
                    let connection = sign_in.as_ref().or(auth.connection.as_ref()).map(|c| c.key()).unwrap_or_else(|| "settings".into());
                    let key = [
                        "gateway-discovery".to_string(),
                        target.provider_id.clone(),
                        connection,
                        auth.secret.clone(),
                        fingerprint(Some(&serde_json::to_string(&target.headers).unwrap_or_default())),
                        fingerprint(Some(target.tls_json().as_str())),
                        target.source.format.as_str().to_string(),
                        target.url.clone(),
                    ]
                    .join(":");
                    prepared.push(Prepared { target, keep: false, key: Some(key), auth: Some(auth) });
                }
            }
        }
        // A different endpoint or account never shows the previous one's models, even while its own list loads.
        let generation = {
            let mut states = location.states.lock();
            let current: IndexMap<String, Arc<State>> = prepared
                .iter()
                .filter_map(|item| {
                    let state = states.1.get(&item.target.provider_id)?;
                    (item.keep || Some(&state.key) == item.key.as_ref()).then(|| (item.target.provider_id.clone(), state.clone()))
                })
                .collect();
            let removed = current.len() != states.1.len();
            states.0 += 1;
            states.1 = current;
            if removed && self.live(location) {
                self.reload(&location.key);
            }
            states.0
        };
        let loads = prepared.into_iter().filter_map(|item| Some((item.key?, item.auth?, item.target))).map(|(key, auth, target)| {
            let this = self.clone();
            let location = location.clone();
            async move {
                // A refused key isn't hidden behind its last list. An identity's token can't be renewed on demand
                // yet, so its refusal keeps the list, as any other failure does.
                let named = target.identity.is_some();
                let http = match &target.tls {
                    Some(tls) => match oc_util::http::certified_client(tls) {
                        Ok(client) => client,
                        Err(error) => {
                            tracing::warn!(provider = %target.provider_id, %error, "gateway client certificate");
                            return;
                        }
                    },
                    None => this.http.clone(),
                };
                let (format, url, base, headers, user_agent) =
                    (target.source.format, target.url.clone(), target.base_url.clone(), auth.headers.clone(), this.user_agent.clone());
                let interval = *this.interval.read();
                let result = this
                    .cache
                    .get_keeping(
                        &key,
                        interval,
                        false,
                        move || {
                            let (http, url, base, headers, user_agent) = (http.clone(), url.clone(), base.clone(), headers.clone(), user_agent.clone());
                            async move { fetch_models(&http, format, &url, &base, &headers, &user_agent).await }
                        },
                        move |error: &LoadError| named || error.rejected.is_none(),
                    )
                    .await;
                let refused = result.as_ref().err().and_then(|e| e.rejected.clone());
                // A refused key asks for a new one in /connect; an unreachable gateway leaves the connection as it was.
                if let Some(connection) = &auth.connection
                    && (result.is_ok() || refused.is_some())
                {
                    let status = refused.as_ref().map(|r| ConnectionStatus::needs_auth(rejected_message(r.status), None));
                    location.integrations.set_status(&target.integration_id, connection, status);
                }
                let changed = {
                    let mut states = location.states.lock();
                    // Publish into this refresh's lists only. Shared loads can outlive a change of endpoint or account.
                    if states.0 != generation {
                        return;
                    }
                    match &result {
                        Ok(models) => {
                            let next = State { key: key.clone(), models: models.clone() };
                            if states.1.get(&target.provider_id).is_some_and(|s| **s == next) {
                                false
                            } else {
                                states.1.insert(target.provider_id.clone(), Arc::new(next));
                                true
                            }
                        }
                        // A refused key's models go until a new one works.
                        Err(_) if refused.is_some() && !named => states.1.shift_remove(&target.provider_id).is_some(),
                        Err(_) => false,
                    }
                };
                if changed && this.live(&location) {
                    this.reload(&location.key);
                }
            }
        });
        futures::future::join_all(loads).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oc_config::schema::Info;

    fn entries(config: Value) -> Vec<Entry> {
        vec![Entry::document(None, Info::from_value(&config).unwrap())]
    }

    #[test]
    fn reads_targets_from_config() {
        let config = entries(json!({"providers": {
            "acme-ai": {
                "settings": {"baseURL": "http://127.0.0.1:9/v1", "apiKey": "sk-config"},
                "headers": {"x-team": "a"},
                "identity": "acme",
                "discovery": {"format": "openai"},
            },
            "litellm": {"settings": {"baseURL": "http://127.0.0.1:9"}, "discovery": {"format": "litellm"}},
            "nobase": {"discovery": {"format": "openai"}},
            "plain": {"settings": {"baseURL": "http://127.0.0.1:9"}},
        }}));
        let none = |_: &str| None;
        let found = targets(&config, &|_| None, &none);
        assert_eq!(found.len(), 1);
        let target = &found[0];
        assert_eq!((target.provider_id.as_str(), target.integration_id.as_str(), target.url.as_str()), ("acme-ai", "acme-ai", "http://127.0.0.1:9/v1/models"));
        assert_eq!(target.identity.as_deref(), Some("acme"));
        assert_eq!(target.api_key.as_deref(), Some("sk-config"));
        assert_eq!(target.headers.get("x-team").map(String::as_str), Some("a"));
    }
}
