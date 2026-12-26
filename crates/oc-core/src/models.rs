//! Providers, credentials and model resolution (`core/provider.ts`, `credential.ts`,
//! `model-resolver.ts`, `session/runner/model.ts`) on top of oc-ai's catalog.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use rusqlite::params;
use serde_json::Value;

use oc_ai::catalog::{self, Access, Catalog, CatalogCache, ConfigProviders, IntegrationMethod, ModelsDev, ModelsDevOptions, ResolvedModel};
use oc_ai::credentials::store::{plan_create, replacement, selected, CreateCredential, CredentialEvent, CredentialUpdate, Row};
use oc_ai::credentials::{Credential, CredentialStore, CredentialValue, Integrations, Method};
use oc_config::schema::Entry;
use oc_schema::types::ModelRef;
use oc_storage::Database;

use crate::bus::Bus;

/// The OpenRouter provider plugin, whose model transform narrows `openrouter` to the account's models (2.4.5).
const OPENROUTER_PLUGIN_ID: &str = "opencode.provider.openrouter";

// ---------- credential table ----------

/// A credential event observer that runs before the store's operation continues (see [`DbCredentials::observe`]).
pub type CredentialObserver = Arc<dyn Fn(CredentialEvent) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// Runs before a credential operation that publishes changes its rows (see [`DbCredentials::prepare`]).
pub type CredentialPreparer = Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

pub struct DbCredentials {
    db: Database,
    bus: Bus,
    observers: parking_lot::RwLock<Vec<CredentialObserver>>,
    preparers: parking_lot::RwLock<Vec<CredentialPreparer>>,
}

impl DbCredentials {
    pub fn new(db: Database, bus: Bus) -> Arc<Self> {
        Arc::new(DbCredentials {
            db,
            bus,
            observers: parking_lot::RwLock::new(Vec::new()),
            preparers: parking_lot::RwLock::new(Vec::new()),
        })
    }

    /// Runs `preparer` before every credential operation that will publish an event changes the stored rows, so
    /// observers can record what the state was (upstream's States hold the value they last announced).
    pub fn prepare(&self, preparer: CredentialPreparer) {
        self.preparers.write().push(preparer);
    }

    async fn before_change(&self) {
        let preparers = self.preparers.read().clone();
        for preparer in preparers {
            preparer().await;
        }
    }

    /// Runs `observer` for every credential event once it is published, before the operation publishes its next
    /// event or returns. Upstream's bus resumes type subscribers inline, so what the Provider State and the policy
    /// plugin publish for `credential.updated` comes before `credential.switched` (`bus.ts` `notify`).
    pub fn observe(&self, observer: CredentialObserver) {
        self.observers.write().push(observer);
    }

    fn rows(&self) -> anyhow::Result<Vec<Row>> {
        Self::rows_of(&self.db)
    }

    fn rows_of(db: &Database) -> anyhow::Result<Vec<Row>> {
        db.with(|c| {
            let mut s = c.prepare("SELECT id, integration_id, label, value, active, time_created, time_updated FROM credential")?;
            let r = s
                .query_map([], |r| {
                    let value: String = r.get(3)?;
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?, value, r.get::<_, Option<bool>>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(r.into_iter()
                .filter_map(|(id, integration_id, label, value, active, time_created, time_updated)| {
                    Some(Row { id, integration_id, label, value: serde_json::from_str(&value).ok()?, active, time_created, time_updated })
                })
                .collect())
        })
    }

    /// Every stored credential in list order (`Credential.all`), read synchronously.
    pub fn all_of(db: &Database) -> anyhow::Result<Vec<Credential>> {
        Ok(Self::sorted(Self::rows_of(db)?))
    }

    fn sorted(mut rows: Vec<Row>) -> Vec<Credential> {
        rows.sort_by(oc_ai::credentials::store::list_order);
        rows.iter().filter_map(Row::credential).collect()
    }

    fn publish(&self, e: CredentialEvent) {
        let data = match &e {
            CredentialEvent::Updated { integration_id, credential_id } => {
                serde_json::json!({"integrationID": integration_id, "credentialID": credential_id})
            }
            CredentialEvent::Switched { integration_id, credential_id } => {
                serde_json::json!({"integrationID": integration_id, "credentialID": credential_id})
            }
        };
        self.bus.publish(e.event_type(), data, None);
    }

    /// Publishes `e`, then runs the observers in registration order.
    async fn emit(&self, e: CredentialEvent) {
        self.publish(e.clone());
        let observers = self.observers.read().clone();
        for observer in observers {
            observer(e.clone()).await;
        }
    }
}

#[async_trait]
impl CredentialStore for DbCredentials {
    async fn announce(&self, event: CredentialEvent) {
        self.emit(event).await;
    }

    async fn all(&self) -> anyhow::Result<Vec<Credential>> {
        Ok(Self::sorted(self.rows()?))
    }

    async fn list(&self, integration_id: &str) -> anyhow::Result<Vec<Credential>> {
        Ok(Self::sorted(self.rows()?.into_iter().filter(|r| r.integration_id.as_deref() == Some(integration_id)).collect()))
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<Credential>> {
        Ok(self.rows()?.iter().find(|r| r.id == id).and_then(Row::credential))
    }

    async fn create(&self, input: CreateCredential) -> anyhow::Result<Credential> {
        let now = oc_schema::id::now_ms() as i64;
        let id = input.id.unwrap_or_else(oc_schema::id::credential);
        let label = input.label.unwrap_or_else(|| "default".into());
        let existing: Vec<Row> =
            self.rows()?.into_iter().filter(|r| r.integration_id.as_deref() == Some(input.integration_id.as_str())).collect();
        let plan = plan_create(&existing, input.activate);
        let value = serde_json::to_string(&input.value)?;
        self.before_change().await;
        self.db.transaction(|c| {
            if plan.activate {
                c.execute("UPDATE credential SET active = 0 WHERE integration_id = ?", [&input.integration_id])?;
            } else if let Some(pin) = &plan.pin {
                c.execute("UPDATE credential SET active = 1 WHERE id = ?", [pin])?;
            }
            c.execute(
                "INSERT INTO credential (id, integration_id, label, value, active, time_created, time_updated) VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![id, input.integration_id, label, value, plan.activate, now, now],
            )?;
            Ok(())
        })?;
        self.emit(CredentialEvent::Updated { integration_id: input.integration_id.clone(), credential_id: id.clone() }).await;
        if plan.activate {
            self.emit(CredentialEvent::Switched { integration_id: input.integration_id.clone(), credential_id: Some(id.clone()) }).await;
        }
        Ok(Credential { id, integration_id: input.integration_id, label, value: input.value, active: Some(plan.activate) })
    }

    async fn activate(&self, id: &str) -> anyhow::Result<()> {
        let rows = self.rows()?;
        let Some(integration) = rows.iter().find(|r| r.id == id).and_then(|r| r.integration_id.clone()) else { return Ok(()) };
        let current = selected(rows.iter().filter(|r| r.integration_id.as_deref() == Some(&integration))).map(|r| r.id.clone());
        if current.as_deref() == Some(id) {
            return Ok(());
        }
        self.before_change().await;
        self.db.with(|c| c.execute("UPDATE credential SET active = (id = ?) WHERE integration_id = ?", params![id, integration]))?;
        self.emit(CredentialEvent::Switched { integration_id: integration, credential_id: Some(id.into()) }).await;
        Ok(())
    }

    async fn update(&self, id: &str, update: CredentialUpdate) -> anyhow::Result<()> {
        if update.label.is_none() && update.value.is_none() {
            return Ok(());
        }
        let rows = self.rows()?;
        let Some(row) = rows.iter().find(|r| r.id == id) else { return Ok(()) };
        if row.integration_id.is_none() || (update.label.as_deref() == Some(row.label.as_str()) && update.value.is_none()) {
            return Ok(());
        }
        let changed = update.label.as_ref().is_some_and(|l| *l != row.label);
        if changed {
            self.before_change().await;
        }
        let label = update.label.clone().unwrap_or_else(|| row.label.clone());
        let value = match &update.value {
            Some(v) => serde_json::to_string(v)?,
            None => serde_json::to_string(&row.value)?,
        };
        self.db.with(|c| {
            c.execute(
                "UPDATE credential SET label = ?, value = ?, time_updated = ? WHERE id = ?",
                params![label, value, oc_schema::id::now_ms() as i64, id],
            )
        })?;
        if changed && let Some(integration_id) = row.integration_id.clone() {
            self.emit(CredentialEvent::Updated { integration_id, credential_id: id.to_string() }).await;
        }
        Ok(())
    }

    async fn remove(&self, id: &str) -> anyhow::Result<()> {
        let rows = self.rows()?;
        let Some(row) = rows.iter().find(|r| r.id == id) else { return Ok(()) };
        let integration = row.integration_id.clone();
        let was_selected = integration.as_ref().is_some_and(|i| {
            selected(rows.iter().filter(|r| r.integration_id.as_ref() == Some(i))).is_some_and(|r| r.id == id)
        });
        self.before_change().await;
        // One transaction: the replacement is active before anything observes `credential.updated`.
        let removed_from = integration.clone();
        let switched = self.db.transaction(|c| {
            c.execute("DELETE FROM credential WHERE id = ?", [id])?;
            let (true, Some(integration)) = (was_selected, integration) else { return Ok(None) };
            let remaining: Vec<Row> = rows.into_iter().filter(|r| r.id != id && r.integration_id.as_deref() == Some(&integration)).collect();
            let next = replacement(remaining.iter()).map(|r| r.id.clone());
            if let Some(n) = &next {
                c.execute("UPDATE credential SET active = (id = ?) WHERE integration_id = ?", params![n, integration])?;
            }
            Ok(Some((integration, next)))
        })?;
        // 2.2.7: a removed row without an integration publishes no `credential.updated`.
        if let Some(integration_id) = removed_from {
            self.emit(CredentialEvent::Updated { integration_id, credential_id: id.to_string() }).await;
        }
        if let Some((integration_id, credential_id)) = switched {
            self.emit(CredentialEvent::Switched { integration_id, credential_id }).await;
        }
        Ok(())
    }
}

// ---------- models.dev cache in kv ----------

pub struct KvCatalogCache(pub Database);

#[async_trait]
impl CatalogCache for KvCatalogCache {
    async fn get(&self, key: &str) -> Option<Value> {
        // `kv.get(key, {onInvalid: null})` (2.6.4, #70271): a row that isn't JSON reads as `null`, not as missing, so
        // the catalog service evicts and repairs it.
        let raw: Option<String> = self
            .0
            .with(|c| {
                use rusqlite::OptionalExtension;
                c.query_row("SELECT value FROM kv WHERE key = ?", [key], |r| r.get(0)).optional()
            })
            .ok()
            .flatten();
        raw.map(|text| serde_json::from_str(&text).unwrap_or(Value::Null))
    }
    async fn set(&self, key: &str, value: Value) -> Result<(), String> {
        self.0.kv_set(key, &value).map_err(|e| e.to_string())
    }
    async fn remove(&self, key: &str) {
        let _ = self.0.kv_remove(key);
    }
}

// ---------- model service ----------

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("No model is available for session {0}")]
    NotSelected(String),
    #[error("Model unavailable: {0}/{1}")]
    Unavailable(String, String),
    #[error("{0}")]
    Resolve(String),
    /// An `experimental.model.resolve` hook failed (upstream: a defect, so the session error is `unknown`), such as
    /// Copilot Auto with a tier the account lacks (2.5.1).
    #[error("{0}")]
    Hook(String),
    /// `Integration.AuthorizationError`: the identity a provider uses has no token (2.5.1), so the session error is
    /// `provider.auth` with the identity's message.
    #[error("{0}")]
    Authorization(String),
}

impl ModelError {
    /// The session error type of a failed model resolution: `unknown` for a failed hook, else `provider.no-route`.
    pub fn session_error_type(error: &anyhow::Error) -> &'static str {
        match error.downcast_ref::<ModelError>() {
            Some(ModelError::Hook(_)) => "unknown",
            Some(ModelError::Authorization(_)) => "provider.auth",
            _ => "provider.no-route",
        }
    }
}

/// One location's integration registry (upstream `Integration` is a location node): methods and
/// OAuth implementations, including plugin-registered ones, attempts and statuses. Credentials are
/// global (one store shared by every instance).
struct LocationIntegrations {
    integrations: Arc<Integrations>,
    /// The provider plugins' OAuth implementations are registered once per instance.
    oauth: std::sync::Once,
    /// The last built catalog and the fingerprint of its inputs (upstream keeps the `Provider` and
    /// `Model` states and rebuilds them only when they are invalidated).
    /// The models.dev data it was built from is held so its identity cannot be reused.
    catalog: parking_lot::Mutex<Option<(u64, Arc<Vec<catalog::models_dev::Snapshot>>, Catalog)>>,
    /// Serializes catalog builds of the location: concurrent requests wait for the build in flight
    /// and reuse its result instead of building their own copy.
    building: tokio::sync::Mutex<()>,
    /// Catalog builds of the location (for tests: a cached catalog is not rebuilt).
    builds: std::sync::atomic::AtomicU64,
    /// The OpenAI provider plugins' loaded state: the `openai` active connection's key and how it
    /// signs in. Reloaded when the active connection changes (upstream: on `credential.switched`).
    openai: parking_lot::Mutex<Option<(Option<String>, catalog::openai::SignIn)>>,
    /// The available providers the location's Provider State last announced, with the catalog build they were
    /// computed from (`provider.ts` `published`).
    announced: parking_lot::Mutex<Option<(usize, Vec<String>)>>,
    /// The location's identities (2.5.1), read from the config each catalog build.
    identities: Arc<crate::identity::Identities>,
    /// What `opencode.config.identity` and the configured-provider plugin registered last build, so a sign-in or a
    /// key method config no longer asks for goes away (upstream rebuilds the registry on every reload).
    identity_registrations: parking_lot::Mutex<IdentityRegistrations>,
    /// `opencode.provider.litellm` registered its integration's methods last build (2.5.1; no flag since 2.6.4).
    litellm: std::sync::atomic::AtomicBool,
    /// `opencode.provider.kong` registered its integration's methods last build (2.6.4).
    kong: std::sync::atomic::AtomicBool,
    /// `opencode.provider.portkey` and `opencode.provider.bifrost` registered theirs (2.6.4, behind their flags).
    portkey: std::sync::atomic::AtomicBool,
    bifrost: std::sync::atomic::AtomicBool,
}

/// See [`LocationIntegrations::identity_registrations`].
#[derive(Default)]
struct IdentityRegistrations {
    /// Each identity sign-in registered: its integration, method, and whether the sign-in created the integration.
    sign_ins: Vec<(String, Method, bool)>,
    /// Integrations the configured-provider plugin gave a "Manually enter API Key" method.
    config_keys: HashSet<String>,
}

impl LocationIntegrations {
    fn new(integrations: Arc<Integrations>) -> Arc<Self> {
        Arc::new(LocationIntegrations {
            identities: crate::identity::Identities::new(integrations.clone()),
            identity_registrations: parking_lot::Mutex::new(IdentityRegistrations::default()),
            litellm: std::sync::atomic::AtomicBool::new(false),
            kong: std::sync::atomic::AtomicBool::new(false),
            portkey: std::sync::atomic::AtomicBool::new(false),
            bifrost: std::sync::atomic::AtomicBool::new(false),
            integrations,
            oauth: std::sync::Once::new(),
            catalog: parking_lot::Mutex::new(None),
            building: tokio::sync::Mutex::new(()),
            builds: std::sync::atomic::AtomicU64::new(0),
            openai: parking_lot::Mutex::new(None),
            announced: parking_lot::Mutex::new(None),
        })
    }
}

/// Hands the pages freed by a catalog build back to the OS. A build allocates several copies of
/// the models.dev catalog (plugin transforms cross the sidecar as JSON) and glibc keeps freed
/// pages of its arenas, so without this a long-lived server keeps the peak of its builds resident.
fn release_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let trim = || {
            // SAFETY: `malloc_trim` only releases free memory of the allocator's own arenas.
            unsafe { libc::malloc_trim(0) };
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn_blocking(trim)),
            Err(_) => trim(),
        }
    }
}

/// A `Hasher` fed through `io::Write` (fingerprints JSON without building the text).
struct HashWriter<'a>(&'a mut std::collections::hash_map::DefaultHasher);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::hash::Hasher::write(self.0, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub struct Models {
    /// The registry of catalogs built without a location (CLI listings, tests).
    pub integrations: Arc<Integrations>,
    default_location: Arc<LocationIntegrations>,
    by_location: parking_lot::Mutex<HashMap<String, Arc<LocationIntegrations>>>,
    store: Arc<dyn CredentialStore>,
    /// The same store, for its observers.
    credentials: Arc<DbCredentials>,
    pub models_dev: Arc<ModelsDev>,
    db: Database,
    user_agent: String,
    /// `App.useragent(ctx.app)`: the server's own user agent (the Copilot plugin's image model headers).
    app_user_agent: String,
    /// Server plugins (`provider`/`model` transforms between the internal provider plugins and the
    /// configured-provider plugin).
    plugins: parking_lot::RwLock<Option<Arc<crate::plugins::Plugins>>>,
    /// The ChatGPT plugin moved token-sharing credentials saved under `chatgpt-browser`.
    chatgpt_migrated: tokio::sync::OnceCell<()>,
    /// Root of the cross-process OAuth refresh locks (`<state>/locks`), given to every integration registry.
    lock_root: parking_lot::Mutex<Option<std::path::PathBuf>>,
}

/// Plugin storage of `opencode.provider.chatgpt` (`PluginHost.storage`: `plugin:<utf-16 hex id>:<key>` in kv).
struct PluginKv {
    db: Database,
    namespace: String,
}

impl PluginKv {
    fn new(db: Database, plugin: &str) -> Self {
        let hex: String = plugin.encode_utf16().map(|u| format!("{u:04x}")).collect();
        PluginKv { db, namespace: format!("plugin:{hex}:") }
    }
}

#[async_trait]
impl oc_ai::credentials::KvStore for PluginKv {
    async fn get(&self, key: &str) -> anyhow::Result<Option<Value>> {
        self.db.kv_get(&format!("{}{key}", self.namespace))
    }
    async fn set(&self, key: &str, value: Value) -> anyhow::Result<()> {
        self.db.kv_set(&format!("{}{key}", self.namespace), &value)
    }
    async fn remove(&self, key: &str) -> anyhow::Result<()> {
        self.db.kv_remove(&format!("{}{key}", self.namespace))
    }
}

fn method(m: &IntegrationMethod) -> Method {
    match m {
        IntegrationMethod::Key { label } => Method::Key { label: label.clone(), form: None },
        IntegrationMethod::Env { names } => Method::Env { names: names.clone() },
    }
}

/// `opencode.config.identity`: a provider that uses an OpenID Connect identity offers only "Sign in with <identity>",
/// under its own name (see `Integrations::offered`, 2.6.4 #71246). The credential is the identity's, so one sign-in
/// connects every provider and MCP server that uses it. Command identities need no sign-in, so their providers offer
/// no methods. The identity has no entry of its own.
///
/// Also undoes what config no longer asks for: a sign-in from the last build, and, for a provider that now names an
/// identity, the key method the configured-provider plugin gave it before (upstream rebuilds the registry instead).
///
/// A provider that signs in through an OpenID Connect identity reports that it needs a sign-in while nobody is signed
/// in to it (2.6.4's `identity_status`, #71027, which 2.6.7 graduates, #74415).
fn register_identity_sign_ins(state: &LocationIntegrations, entries: &[Entry], enabled: bool) {
    use oc_ai::credentials::OAuthMethod;
    let integrations = &state.integrations;
    let configured = crate::identity::configured(entries);
    let providers = crate::identity::providers(entries);
    let mut wanted: Vec<(String, Option<String>, String, oc_config::schema::IdentityOidc)> = vec![];
    // 2.6.4 (#71246): every provider whose identity is defined offers only that identity's sign-in, or nothing for a
    // command identity.
    let mut marked: HashSet<String> = HashSet::new();
    if enabled {
        for (provider_id, (identity, name)) in &providers {
            let Some(definition) = configured.get(identity) else { continue };
            marked.insert(provider_id.clone());
            if let oc_config::schema::Identity::Oidc(oidc) = definition {
                wanted.push((provider_id.clone(), name.clone(), identity.clone(), oidc.clone()));
            }
        }
    }
    integrations.set_identities(marked);
    let mut registrations = state.identity_registrations.lock();
    let previous = std::mem::take(&mut registrations.sign_ins);
    let method_id = |id: &str| crate::identity::SignIn::method_id(id);
    for (integration_id, method, created) in &previous {
        let still = wanted.iter().any(|(p, _, id, _)| p == integration_id && Some(method_id(id).as_str()) == method.id());
        if still {
            continue;
        }
        integrations.remove_method(integration_id, method);
        if *created && integrations.methods(integration_id).is_empty() {
            integrations.remove(integration_id);
        }
    }
    // A provider that names an identity gets no key method from config: the sign-in is the identity's.
    for provider_id in providers.keys() {
        if registrations.config_keys.remove(provider_id) {
            integrations.remove_method(provider_id, &Method::Key { label: Some("Manually enter API Key".into()), form: None });
            if integrations.methods(provider_id).is_empty() {
                integrations.remove(provider_id);
            }
        }
    }
    for (provider_id, name, id, identity) in wanted {
        let existed = integrations.refs().iter().any(|r| r.id == provider_id);
        let created = previous
            .iter()
            .find(|(p, m, _)| *p == provider_id && m.id() == Some(method_id(&id).as_str()))
            .map(|(_, _, created)| *created)
            .unwrap_or(!existed);
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            integrations.update(&provider_id, |r| r.name = name);
        }
        let sign_in = crate::identity::SignIn::new(provider_id.clone(), id, identity).required(true);
        let method = sign_in.info().method();
        integrations.register_oauth_with(Arc::new(sign_in), true);
        registrations.sign_ins.push((provider_id, method, created));
    }
}

/// The version ocd writes with its models.dev cache (upstream writes `App.version`, which fences the cached rows since
/// 2.4.6; `models-dev:v7` since 2.5.1, `v9` since 2.6.4): `ocd-<version>`. The rows hold ocd's own normalization, so they are marked as
/// another version's: opencode and ocd sharing a database each evict the other's row and refetch, as two versions of
/// opencode do.
pub fn cache_version(version: &str) -> String {
    format!("ocd-{version}")
}

impl Models {
    pub fn new(db: Database, bus: Bus, channel: &str, version: &str) -> Models {
        let credentials = DbCredentials::new(db.clone(), bus);
        let store: Arc<dyn CredentialStore> = credentials.clone();
        let ua = oc_ai::credentials::user_agent(channel, version, "opencode");
        let integrations = Integrations::new(store.clone());
        Models {
            integrations: integrations.clone(),
            default_location: LocationIntegrations::new(integrations),
            by_location: parking_lot::Mutex::new(HashMap::new()),
            store,
            credentials,
            models_dev: Arc::new(ModelsDev::with_reqwest(
                ModelsDevOptions::from_env(ua.clone()).with_version(cache_version(version)),
                Arc::new(KvCatalogCache(db.clone())),
            )),
            db,
            user_agent: ua,
            app_user_agent: oc_ai::credentials::user_agent(channel, version, oc_util::version::ARTIFACT),
            plugins: parking_lot::RwLock::new(None),
            chatgpt_migrated: tokio::sync::OnceCell::new(),
            lock_root: parking_lot::Mutex::new(None),
        }
    }

    /// `App.useragent(app)`: what ocd's own requests (speech, Copilot) identify as.
    pub fn app_user_agent(&self) -> &str {
        &self.app_user_agent
    }

    /// Runs `observer` after every credential event, before the credential operation continues
    /// ([`DbCredentials::observe`]).
    pub fn observe_credentials(&self, observer: CredentialObserver) {
        self.credentials.observe(observer);
    }

    /// The credential store (`Credential.Service`): writes through it publish the credential events.
    pub fn credential_store(&self) -> Arc<dyn CredentialStore> {
        self.credentials.clone()
    }

    /// Runs `preparer` before a credential operation changes the stored rows ([`DbCredentials::prepare`]).
    pub fn prepare_credentials(&self, preparer: CredentialPreparer) {
        self.credentials.prepare(preparer);
    }

    /// The Provider State's first notify at location `key` (it always announces): whether this is it.
    pub fn first_notify(&self, key: &str) -> bool {
        let state = self.location_integrations(key);
        let mut announced = state.announced.lock();
        if announced.is_some() {
            return false;
        }
        // No catalog build has id 0: the next comparison uses what the location's catalog was built with.
        *announced = Some((0, Vec::new()));
        true
    }

    /// Records the providers location `key` announces with `catalog` (built with the current connections), unless
    /// it already recorded what this build announces.
    pub fn note_availability(&self, key: &str, catalog: &Catalog) {
        let state = self.location_integrations(key);
        let mut announced = state.announced.lock();
        if announced.as_ref().is_none_or(|(build, _)| *build != catalog.build_id()) {
            *announced = Some((catalog.build_id(), catalog.available_ids().to_vec()));
        }
    }

    /// The Provider State's notify after a credential or integration change (`provider.ts`): whether the providers
    /// available at location `key` differ from the ones it last announced. The location's provider records (its
    /// latest catalog) are filtered again by the integrations' current connections; a change that leaves the same
    /// providers available is not a catalog change. A location whose catalog was never built has announced
    /// nothing to compare with (a credential change first builds every loaded location's catalog, see
    /// [`Models::note_availability`]).
    pub async fn availability_changed(&self, key: &str) -> bool {
        let Some(catalog) = self.plugins.read().as_ref().and_then(|p| p.catalog(key)) else { return false };
        let Some(state) = self.by_location.lock().get(key).cloned() else { return false };
        let Ok(list) = state.integrations.list().await else { return false };
        let mut access = Access::new();
        for info in list {
            access.set(info.id.clone(), info.connections.iter().map(|c| c.key()).collect());
        }
        let now = catalog.available_with(&access);
        let mut announced = state.announced.lock();
        let changed = match &*announced {
            Some((build, before)) if *build == catalog.build_id() => *before != now,
            // A rebuilt catalog announced what it was built with.
            _ => catalog.available_ids() != now.as_slice(),
        };
        *announced = Some((catalog.build_id(), now));
        changed
    }

    /// Coordinate OAuth refreshes with other processes through file locks under `root` (`Credential.lock`).
    pub fn set_lock_root(&self, root: std::path::PathBuf) {
        self.integrations.set_lock_root(Some(root.clone()));
        for state in self.by_location.lock().values() {
            state.integrations.set_lock_root(Some(root.clone()));
        }
        *self.lock_root.lock() = Some(root);
    }

    fn location_integrations(&self, key: &str) -> Arc<LocationIntegrations> {
        let mut created = false;
        let state = self
            .by_location
            .lock()
            .entry(key.to_string())
            .or_insert_with(|| {
                created = true;
                let integrations = Integrations::new(self.store.clone());
                integrations.set_lock_root(self.lock_root.lock().clone());
                LocationIntegrations::new(integrations)
            })
            .clone();
        if created && let Some(plugins) = self.plugins.read().as_ref() {
            plugins.azure.register(key, state.integrations.clone());
            plugins.google_ai_plan.register(key, state.integrations.clone());
            plugins.local.register(key, state.integrations.clone());
        }
        state
    }

    /// The integration registry of location `key` (`None`: the location-less one).
    pub fn integrations_for(&self, key: Option<&str>) -> Arc<Integrations> {
        match key {
            Some(key) => self.location_integrations(key).integrations.clone(),
            None => self.integrations.clone(),
        }
    }

    /// Drops the registry of a closed location (its attempts end with it, like upstream's scope).
    pub fn close_location(&self, key: &str) {
        self.by_location.lock().remove(key);
        if let Some(plugins) = self.plugins.read().as_ref() {
            plugins.openai.remove(key);
            plugins.azure.remove(key);
            plugins.google_ai_plan.remove(key);
            plugins.local.unregister(key);
            plugins.warming.close(key);
            plugins.set_catalog(key, None);
        }
    }

    /// How many times the catalog of location `key` (`None`: the default location) was built (a
    /// cached catalog is reused until one of its inputs changes).
    pub fn catalog_builds(&self, key: Option<&str>) -> u64 {
        let state = match key {
            Some(k) => self.by_location.lock().get(k).cloned(),
            None => Some(self.default_location.clone()),
        };
        state.map_or(0, |s| s.builds.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Runs plugin `provider`/`model` transforms in catalog builds of plugin locations.
    pub fn set_plugins(&self, plugins: Arc<crate::plugins::Plugins>) {
        *self.plugins.write() = Some(plugins.clone());
        plugins.local.set_models_dev(self.models_dev.clone());
        for (key, state) in self.by_location.lock().iter() {
            plugins.azure.register(key, state.integrations.clone());
            plugins.google_ai_plan.register(key, state.integrations.clone());
            plugins.local.register(key, state.integrations.clone());
        }
    }

    /// Location `key`'s integration registry with the models.dev and built-in plugin registrations (methods and
    /// OAuth implementations) applied, so its connections resolve before the location's catalog is built.
    pub async fn prepared_integrations(&self, key: &str) -> Arc<Integrations> {
        let state = self.location_integrations(key);
        if let Ok(snapshots) = self.models_dev.get().await {
            for spec in catalog::models_dev::integrations(&snapshots) {
                if let Some(name) = &spec.name {
                    state.integrations.update(&spec.id, |r| r.name = name.clone());
                }
                for m in &spec.methods {
                    state.integrations.register_method(&spec.id, method(m));
                }
            }
            self.register_builtin_integrations(&state, &snapshots, &[]);
        }
        state.integrations.clone()
    }

    /// The provider and web-search plugins' integration registrations (crate::integrations), replayed after the
    /// models.dev ones on every catalog build, like upstream's integration State rebuild.
    fn register_builtin_integrations(&self, state: &Arc<LocationIntegrations>, snapshots: &[catalog::models_dev::Snapshot], sections: &[Value]) {
        let integrations = &state.integrations;
        let initial = snapshots.iter().filter_map(|s| s.info.settings.clone().map(|settings| (s.info.id.clone(), settings)));
        let environment = crate::integrations::Environment {
            env: oc_ai::credentials::process_env(),
            home: crate::integrations::global_home(),
            settings: crate::integrations::settings(initial, sections),
            azure_cli: which::which("az").is_ok(),
        };
        crate::integrations::register(integrations, &environment);
        state.oauth.call_once(|| {
            // chatgpt.ts:218-237: the saved client of the `openai` integration's active connection.
            let chatgpt_client_id = oc_ai::credentials::flows::chatgpt::active_connection_client_id(Arc::downgrade(integrations));
            crate::integrations::register_oauth(
                integrations,
                crate::integrations::OAuthDeps {
                    ctx: oc_ai::credentials::http::FlowContext::new(self.user_agent.clone()),
                    env: oc_ai::credentials::process_env(),
                    chatgpt_storage: Arc::new(PluginKv::new(self.db.clone(), "opencode.provider.chatgpt")),
                    chatgpt_client_id,
                    google_ai_plan_storage: Arc::new(PluginKv::new(
                        self.db.clone(),
                        oc_ai::credentials::flows::google_ai_plan::PLUGIN_ID,
                    )),
                },
            );
        });
    }

    /// The ChatGPT plugin's startup migration (chatgpt.ts): token-sharing credentials saved under
    /// the `chatgpt-browser` method move to `chatgpt-token-sharing`, and the models they carried move
    /// to the plugin's storage unless it already has a valid copy. Runs once.
    async fn migrate_chatgpt_credentials(&self) {
        use catalog::openai::{legacy_token_sharing, model_cache_key, remote_models, INTEGRATION_ID};
        self.chatgpt_migrated
            .get_or_init(|| async {
                let storage = PluginKv::new(self.db.clone(), catalog::openai::CHATGPT_PLUGIN_ID);
                let Ok(saved) = self.store.list(INTEGRATION_ID).await else { return };
                for credential in saved {
                    let CredentialValue::Oauth { method_id, refresh, access, expires, metadata } = &credential.value else { continue };
                    let Some((client_id, models, rest)) = legacy_token_sharing(method_id, metadata.as_ref()) else { continue };
                    let key = model_cache_key(&client_id);
                    let cached = oc_ai::credentials::KvStore::get(&storage, &key).await.ok().flatten();
                    if let Some(models) = models
                        && !remote_models(cached.as_ref())
                    {
                        let _ = oc_ai::credentials::KvStore::set(&storage, &key, models).await;
                    }
                    let value = CredentialValue::Oauth {
                        method_id: oc_ai::credentials::flows::chatgpt::METHOD_ID.into(),
                        refresh: refresh.clone(),
                        access: access.clone(),
                        expires: *expires,
                        metadata: Some(rest),
                    };
                    let update = oc_ai::credentials::store::CredentialUpdate { label: None, value: Some(value) };
                    if let Err(error) = self.store.update(&credential.id, update).await {
                        tracing::warn!(%error, "failed to migrate a ChatGPT credential");
                    }
                }
            })
            .await;
    }

    /// The OpenAI provider plugins' loaded state for a location: how the `openai` integration's
    /// active connection signs in, read from its stored credential without resolving it (`storedCredential`),
    /// so loading never refreshes a token and a token that cannot be refreshed still signs in as its method
    /// (keeping the token-sharing safeguards). Loaded again only when the active connection changes.
    async fn openai_sign_in(&self, state: &LocationIntegrations) -> catalog::openai::SignIn {
        let integrations = &state.integrations;
        let connection = integrations.active(catalog::openai::INTEGRATION_ID).await.ok().flatten();
        let key = connection.as_ref().map(|c| c.key());
        if let Some((loaded, sign_in)) = &*state.openai.lock()
            && *loaded == key
        {
            return sign_in.clone();
        }
        let credential = match &connection {
            Some(oc_ai::credentials::ConnectionInfo::Credential { id, .. }) => {
                integrations.store().get(id).await.ok().flatten().map(|stored| stored.value)
            }
            _ => None,
        };
        let sign_in = catalog::openai::SignIn::from_connection(key.as_deref(), credential.as_ref());
        *state.openai.lock() = Some((key, sign_in.clone()));
        sign_in
    }

    /// Build the location catalog (models.dev → data plugins → configured providers).
    pub async fn catalog(&self, entries: &[Entry]) -> anyhow::Result<Catalog> {
        self.catalog_at(entries, None).await
    }

    /// [`Models::catalog`] of the plugin location `key`: plugin `provider` and `model` transforms
    /// run after the internal provider plugins, before the configured-provider plugin.
    pub async fn catalog_at(&self, entries: &[Entry], key: Option<&str>) -> anyhow::Result<Catalog> {
        let catalog = self.build_catalog_at(entries, key).await?;
        // Built-in session hooks look up the request's model in the location's catalog.
        if let (Some(plugins), Some(key)) = (self.plugins.read().clone(), key) {
            plugins.set_catalog(key, Some(catalog.clone()));
        }
        Ok(catalog)
    }

    async fn build_catalog_at(&self, entries: &[Entry], key: Option<&str>) -> anyhow::Result<Catalog> {
        // The models.dev plugin reads the catalog view the location's flags pick (plugin/models-dev.ts): `model_speeds`
        // lists each service tier as a speed of its model, `model_promotions` keeps the promotions. Each view is its own
        // memoized copy, so a flag change rebuilds the catalog from the other one (`flags.changes()`).
        let speeds = oc_config::flag::enabled(entries, "model_speeds");
        let promotions = oc_config::flag::enabled(entries, "model_promotions");
        let snapshots = self.models_dev.get_view(speeds, promotions).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        // Integration documents are left out: their providers authenticate with the integration's connection, so they
        // add no integration or method, and the integration's own plugin applies them earlier in the provider chain.
        let sections: Vec<Value> = entries
            .iter()
            .filter_map(|e| match e {
                Entry::Document { info, integration: None, .. } => {
                    info.providers.as_ref().map(|p| serde_json::to_value(p).unwrap_or(Value::Null))
                }
                _ => None,
            })
            .collect();
        let integration_documents: Vec<catalog::config::IntegrationDocument> = entries
            .iter()
            .filter_map(|e| match e {
                Entry::Document { info, integration: Some(source), .. } => Some(catalog::config::IntegrationDocument {
                    integration_id: source.integration_id.clone(),
                    connection: source.connection_key()?,
                    providers: info
                        .providers
                        .as_ref()
                        .map(|p| catalog::config::parse_providers(&serde_json::to_value(p).unwrap_or(Value::Null)))
                        .unwrap_or_default(),
                }),
                _ => None,
            })
            .collect();
        // The configured top-level `model` is the catalog default (core/src/config/plugin/provider.ts).
        let default_model = oc_config::fold::model(entries).map(|m| catalog::config::ModelSelection {
            provider_id: m.provider_id.clone(),
            model: m.model.clone(),
            variant: m.variant.clone(),
        });
        let mut fingerprint = std::collections::hash_map::DefaultHasher::new();
        {
            use std::hash::Hash;
            for section in &sections {
                let _ = serde_json::to_writer(HashWriter(&mut fingerprint), section);
                0u8.hash(&mut fingerprint);
            }
            format!("{integration_documents:?}").hash(&mut fingerprint);
            format!("{default_model:?}").hash(&mut fingerprint);
        }
        let config = ConfigProviders::from_documents(&sections).with_default_model(default_model);
        // Plugin order (core/src/plugin/internal.ts): models.dev, then the provider and web-search plugins, then
        // the configured-provider plugin.
        let dev_specs = catalog::models_dev::integrations(&snapshots);
        let state = match key {
            Some(k) => self.location_integrations(k),
            None => self.default_location.clone(),
        };
        // One build at a time per location; requests that waited find the result below.
        let _building = state.building.lock().await;
        state.identities.configure(entries);
        // Taken before any plugin transform runs: a change during the build makes the next request
        // rebuild.
        let host = self.plugins.read().clone();
        let plugin_state = match (&host, key) {
            (Some(plugins), Some(key)) => Some(plugins.catalog_state(key)),
            _ => None,
        };
        let integrations = &state.integrations;
        let register_specs = |specs: &[catalog::IntegrationSpec]| {
            for spec in specs {
                if let Some(name) = &spec.name {
                    integrations.update(&spec.id, |r| r.name = name.clone());
                }
                for m in &spec.methods {
                    integrations.register_method(&spec.id, method(m));
                }
            }
        };
        register_specs(&dev_specs);
        self.register_builtin_integrations(&state, &snapshots, &sections);
        // opencode.provider.litellm (2.5.1; 2.6.4 drops the `litellm` flag): its integration while the plugin is on.
        let litellm_on = match (&host, key) {
            (Some(plugins), Some(key)) => plugins.builtin_enabled(key, crate::litellm::PLUGIN_ID),
            _ => true,
        };
        crate::litellm::register(
            integrations,
            oc_ai::credentials::http::FlowContext::new(self.user_agent.clone()),
            oc_ai::credentials::process_env(),
            catalog::config::fold_settings(&sections, crate::litellm::PROVIDER_ID, None).and_then(|s| s.get("baseURL").cloned()),
            &state.litellm,
            litellm_on,
        );
        if litellm_on {
            state.identity_registrations.lock().config_keys.remove(crate::litellm::INTEGRATION_ID);
        }
        // opencode.provider.kong (2.6.4): its integration while the plugin is on.
        let kong_on = match (&host, key) {
            (Some(plugins), Some(key)) => plugins.builtin_enabled(key, crate::kong::PLUGIN_ID),
            _ => true,
        };
        let kong_inputs = {
            let previous = host.as_ref().zip(key).and_then(|(plugins, key)| plugins.catalog(key));
            let provider = previous.as_ref().and_then(|c| c.provider(crate::kong::PROVIDER_ID));
            crate::kong::Inputs::read(entries, provider, &|name: &str| std::env::var(name).ok())
        };
        let kong_preset = kong_inputs.preset(&|name: &str| std::env::var(name).ok());
        crate::kong::register(integrations, kong_preset.is_some(), &state.kong, kong_on);
        if kong_on {
            state.identity_registrations.lock().config_keys.remove(crate::kong::INTEGRATION_ID);
        }
        // opencode.provider.bifrost and opencode.provider.portkey (2.6.4): their integrations while each plugin runs
        // with its flag on (off in a release; read on every build, as config can turn it on or off).
        let gateway_on = |id: &str, flag: &str| {
            oc_config::flag::enabled(entries, flag)
                && match (&host, key) {
                    (Some(plugins), Some(key)) => plugins.builtin_enabled(key, id),
                    _ => true,
                }
        };
        let previous_provider = |id: &str| host.as_ref().zip(key).and_then(|(plugins, key)| plugins.catalog(key)).and_then(|c| c.provider(id).cloned());
        let env = |name: &str| std::env::var(name).ok();
        let bifrost_on = gateway_on(crate::bifrost::PLUGIN_ID, crate::bifrost::FLAG);
        let bifrost_inputs = crate::bifrost::Inputs::read(entries, previous_provider(crate::bifrost::PROVIDER_ID).as_ref(), &env);
        let bifrost_preset = bifrost_inputs.preset(&env);
        crate::bifrost::register(integrations, bifrost_preset.is_some(), &state.bifrost, bifrost_on);
        let portkey_on = gateway_on(crate::portkey::PLUGIN_ID, crate::portkey::FLAG);
        let portkey_inputs = crate::portkey::Inputs::read(entries, previous_provider(crate::portkey::PROVIDER_ID).as_ref(), &env);
        crate::portkey::register(integrations, portkey_inputs.preset(&env).is_some(), &state.portkey, portkey_on);
        for (on, id) in [(bifrost_on, crate::bifrost::INTEGRATION_ID), (portkey_on, crate::portkey::INTEGRATION_ID)] {
            if on {
                state.identity_registrations.lock().config_keys.remove(id);
            }
        }
        // opencode.provider.claude-agent: its integration, saved catalog and login check start with the location.
        let claude = match (&host, key) {
            (Some(plugins), Some(key)) if plugins.builtin_enabled(key, crate::claude_agent::PLUGIN_ID) => {
                plugins.claude.activate(key, &state.integrations).await;
                plugins.claude.provider_plugin(key)
            }
            _ => None,
        };
        // opencode.provider.{lmstudio,ollama,vllm}: a provider discovered on a local server needs no integration
        // (each plugin's integration transform removes it while its inventory is not empty), unless the discovery
        // used the integration's connection: a key connection lives on the integration.
        let local: Vec<catalog::local::Discovered> = match (&host, key) {
            (Some(plugins), Some(key)) => {
                plugins.local.discovered(key).into_iter().filter(|d| plugins.builtin_enabled(key, d.kind.plugin_id())).collect()
            }
            _ => vec![],
        };
        for discovered in local.iter().filter(|d| !d.connected) {
            integrations.remove(discovered.kind.provider_id());
        }
        // Plugin `integration` transforms run between the internal plugins and the configured ones.
        if let (Some(host), Some(key)) = (&host, key) {
            host.integrations(key, integrations).await;
        }
        // opencode.config.identity (a `post` plugin, before the configured-provider one).
        let identity_plugin = match (&host, key) {
            (Some(plugins), Some(key)) => plugins.builtin_enabled(key, crate::identity::PLUGIN_ID),
            _ => true,
        };
        register_identity_sign_ins(&state, entries, identity_plugin);
        let known: HashSet<String> = integrations.refs().into_iter().map(|r| r.id).collect();
        let config_specs = config.integrations(|id| known.contains(id));
        {
            let mut registrations = state.identity_registrations.lock();
            for spec in &config_specs {
                if spec.methods.iter().any(|m| matches!(m, IntegrationMethod::Key { .. })) {
                    registrations.config_keys.insert(spec.id.clone());
                }
            }
        }
        register_specs(&config_specs);
        let mut access = Access::new();
        for info in integrations.list().await.map_err(|e| anyhow::anyhow!("{e}"))? {
            let keys: Vec<String> = info.connections.iter().map(|c| c.key()).collect();
            {
                use std::hash::Hash;
                info.id.hash(&mut fingerprint);
                keys.hash(&mut fingerprint);
                info.name.hash(&mut fingerprint);
            }
            access.set_name(info.id.clone(), info.name.clone());
            access.set(info.id.clone(), keys);
        }
        let configured: HashSet<String> = integrations.refs().into_iter().map(|r| r.id).collect();
        // The OpenAI provider plugins (openai.ts, chatgpt.ts, openai-context-caps.ts) and their loaded
        // sign-in state.
        let builtin = |id: &str| match (&host, key) {
            (Some(plugins), Some(key)) => plugins.builtin_enabled(key, id),
            _ => true,
        };
        // opencode.config.policy (a `post` plugin): denied providers are removed after every other transform.
        let policies = if builtin(crate::policy::PLUGIN_ID) { crate::policy::statements(entries) } else { vec![] };
        // `integration.use` names the account behind each integration's active stored credential; a change of
        // account rebuilds the catalog. Reading stored metadata never refreshes a credential.
        let accounts = if policies.is_empty() {
            crate::policy::Accounts::new()
        } else {
            crate::policy::accounts(&integrations.store().all().await.unwrap_or_default())
        };
        let suppliers = oc_config::integration::suppliers(entries);
        let (chatgpt_on, openai_on, caps_on) = (
            builtin(catalog::openai::CHATGPT_PLUGIN_ID),
            builtin(catalog::openai::OPENAI_PLUGIN_ID),
            builtin(catalog::openai::CONTEXT_CAPS_PLUGIN_ID),
        );
        let persistent_on = builtin(catalog::persistent::PLUGIN_ID);
        if chatgpt_on {
            self.migrate_chatgpt_credentials().await;
        }
        let sign_in = self.openai_sign_in(state.as_ref()).await;
        if let (Some(plugins), Some(key)) = (&host, key) {
            plugins.openai.set(key, sign_in.clone());
        }
        let connected = std::env::var("OPENCODE_API_KEY").is_ok_and(|v| !v.is_empty())
            || access.connections("opencode").is_some_and(|c| !c.is_empty());
        // The provider plugins' login settings, from each integration's stored credential (a credential update
        // or switch that changes them rebuilds the catalog).
        let mut logins = catalog::transforms::CredentialLogins::default();
        for id in catalog::transforms::LOGIN_INTEGRATIONS {
            logins.set(id, integrations.stored(id).await.as_ref());
        }
        // opencode.provider.chatgpt's account list and opencode.provider.openrouter's user models (2.4.5): each
        // starts loading with the location's first build; a changed list reloads the catalog.
        let openrouter_on = builtin(OPENROUTER_PLUGIN_ID);
        let claude_caps_on = builtin(catalog::openai::CLAUDE_CONTEXT_CAPS_PLUGIN_ID);
        let google_ai_plan_on = builtin(oc_ai::credentials::flows::google_ai_plan::PLUGIN_ID);
        let (account, openrouter_models) = match (&host, key) {
            (Some(plugins), Some(key)) => (
                chatgpt_on.then(|| plugins.account_models.chatgpt(key, integrations)).flatten(),
                openrouter_on
                    .then(|| {
                        let settings = catalog::config::fold_settings(&sections, "openrouter", None).unwrap_or_default();
                        plugins.account_models.openrouter(key, integrations, settings)
                    })
                    .flatten(),
            ),
            _ => (None, None),
        };
        // opencode.provider.litellm: the models the proxy allows, loading in the background from the first build.
        let litellm = match (&host, key) {
            (Some(plugins), Some(key)) if litellm_on => {
                let previous = plugins.catalog(key);
                let provider = previous.as_ref().and_then(|c| c.provider(crate::litellm::PROVIDER_ID));
                let env = |name: &str| std::env::var(name).ok();
                let inputs = crate::litellm::Inputs::read(entries, provider, &env);
                crate::litellm::discovery(&plugins.litellm, key, integrations, &state.identities, inputs).await
            }
            (Some(plugins), Some(key)) => {
                plugins.litellm.close(key);
                None
            }
            _ => None,
        };
        let litellm_configured: HashSet<String> = if litellm_on {
            crate::gateway::fold_provider(entries, crate::litellm::PROVIDER_ID).models.into_iter().flat_map(|(id, target)| [id, target]).collect()
        } else {
            HashSet::new()
        };
        // opencode.provider.kong: the models the route lists, loading in the background from the first build.
        let kong = match (&host, key) {
            (Some(plugins), Some(key)) if kong_on => crate::kong::discovery(&plugins.kong, key, integrations, &state.identities, kong_inputs.clone()).await,
            (Some(plugins), Some(key)) => {
                plugins.kong.close(key);
                None
            }
            _ => None,
        };
        // opencode.provider.bifrost and opencode.provider.portkey: the models their gateways list, loading in the
        // background from the first build while their flags are on.
        let bifrost = match (&host, key) {
            (Some(plugins), Some(key)) if bifrost_on => {
                crate::bifrost::discovery(&plugins.bifrost, key, integrations, &state.identities, bifrost_inputs.clone()).await
            }
            (Some(plugins), Some(key)) => {
                plugins.bifrost.close(key);
                None
            }
            _ => None,
        };
        let portkey = match (&host, key) {
            (Some(plugins), Some(key)) if portkey_on => {
                crate::portkey::discovery(&plugins.portkey, key, integrations, &state.identities, portkey_inputs.clone()).await
            }
            (Some(plugins), Some(key)) => {
                plugins.portkey.close(key);
                None
            }
            _ => None,
        };
        // opencode.provider.discovery (2.6.4): the models each provider config gives `discovery` lists.
        let gateways = match (&host, key) {
            (Some(plugins), Some(key)) if builtin(crate::gateway::PLUGIN_ID) => {
                let previous = plugins.catalog(key);
                let targets = crate::gateway::targets(entries, &|id| previous.as_ref().and_then(|c| c.provider(id)).cloned(), &|name| std::env::var(name).ok());
                plugins.gateway.discovery(key, integrations, &state.identities, targets).await
            }
            (Some(plugins), Some(key)) => {
                plugins.gateway.close(key);
                vec![]
            }
            _ => vec![],
        };
        let copilot_login = catalog::copilot::GithubCopilot::login_base_url(integrations.stored(catalog::copilot::PROVIDER_ID).await.as_ref());
        {
            use std::hash::Hash;
            let mut ids: Vec<&String> = configured.iter().collect();
            ids.sort();
            ids.hash(&mut fingerprint);
            connected.hash(&mut fingerprint);
            logins.hash(&mut fingerprint);
            copilot_login.hash(&mut fingerprint);
            account.as_deref().hash(&mut fingerprint);
            openrouter_models.as_deref().hash(&mut fingerprint);
            (litellm_on, format!("{litellm:?}")).hash(&mut fingerprint);
            let mut configured_litellm: Vec<&String> = litellm_configured.iter().collect();
            configured_litellm.sort();
            configured_litellm.hash(&mut fingerprint);
            (kong_on, format!("{kong:?}"), format!("{:?}", kong_inputs.models), &kong_preset).hash(&mut fingerprint);
            (bifrost_on, format!("{bifrost:?}"), &bifrost_inputs.models, &bifrost_preset).hash(&mut fingerprint);
            (portkey_on, format!("{portkey:?}")).hash(&mut fingerprint);
            format!("{gateways:?}").hash(&mut fingerprint);
            plugin_state.hash(&mut fingerprint);
            serde_json::to_string(&claude.as_ref().map(|c| &c.catalog)).unwrap_or_default().hash(&mut fingerprint);
            (&sign_in, chatgpt_on, openai_on, caps_on, google_ai_plan_on, claude_caps_on, persistent_on).hash(&mut fingerprint);
            serde_json::to_string(&policies).unwrap_or_default().hash(&mut fingerprint);
            accounts.hash(&mut fingerprint);
            format!("{local:?}").hash(&mut fingerprint);
            let mut supplied: Vec<(&String, &String)> = suppliers.iter().collect();
            supplied.sort();
            supplied.hash(&mut fingerprint);
        }
        // The Copilot plugin's loaded state is an input too: its revision when the cached catalog
        // was built (the initial `/models` load and every reload after a credential switch change it).
        let copilot = match (&host, key) {
            (Some(plugins), Some(key)) => plugins.copilot_enabled(key),
            _ => false,
        };
        let finish = |copilot_revision: u64| {
            use std::hash::{Hash, Hasher};
            let mut fingerprint = fingerprint.clone();
            copilot.hash(&mut fingerprint);
            copilot_revision.hash(&mut fingerprint);
            fingerprint.finish()
        };
        let copilot_revision = |host: &Arc<crate::plugins::Plugins>| if copilot { host.copilot.revision() } else { 0 };
        let current = finish(host.as_ref().map(copilot_revision).unwrap_or(0));
        if let Some((built, data, catalog)) = &*state.catalog.lock()
            && *built == current
            && Arc::ptr_eq(data, &snapshots)
        {
            return Ok(catalog.clone());
        }
        let store = |revision: u64, catalog: Catalog| {
            *state.catalog.lock() = Some((finish(revision), snapshots.clone(), catalog.clone()));
            state.builds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            release_freed_memory();
            Ok(catalog)
        };
        // Upstream registers the OpenCode Zen provider plugin among the provider plugins, before the
        // configured-provider plugin (core/src/plugin/internal.ts `pre`/`post`).
        let build = |copilot: Option<catalog::copilot::State>| {
            let mut plugins: Vec<Box<dyn catalog::CatalogPlugin + Send>> = vec![
                Box::new(catalog::ModelsDevPlugin::new(&snapshots)),
                Box::new(catalog::DataPlugins::new(configured.clone())),
                Box::new(catalog::transforms::ProviderTransforms {
                    env: catalog::transforms::process_env(),
                    logins: logins.clone(),
                }),
            ];
            // opencode.provider.bifrost (2.6.4, after Azure, before Cerebras and ChatGPT).
            if bifrost_on {
                plugins.push(Box::new(catalog::bifrost::BifrostProviders {
                    discovery: bifrost.clone(),
                    configured: !bifrost_inputs.models.is_empty(),
                    preset: bifrost_preset.clone(),
                }));
            }
            // opencode.provider.chatgpt (token sharing), ahead of the other provider plugins.
            if chatgpt_on {
                plugins.push(Box::new(catalog::openai::ChatGpt {
                    sign_in: sign_in.clone(),
                    sections: sections.clone(),
                    plan: catalog::models_dev::Snapshot::subscription(&snapshots, catalog::openai::CHATGPT_LIST),
                    account: account.clone(),
                }));
            }
            // opencode.provider.github.copilot (github-copilot.ts:216-244) with the location's loaded state.
            if let Some(state) = copilot {
                plugins.push(Box::new(catalog::copilot::GithubCopilot {
                    state,
                    login: copilot_login.clone(),
                    user_agent: self.app_user_agent.clone(),
                }));
            }
            // opencode.provider.google-ai-plan: the plan's provider over Google's models.
            if google_ai_plan_on {
                plugins.push(Box::new(catalog::google_ai_plan::GoogleAiPlan));
            }
            // opencode.provider.kong (2.6.4, after Kilo, before LiteLLM).
            if kong_on {
                plugins.push(Box::new(catalog::kong::KongProviders {
                    discovery: kong.clone(),
                    configured: kong_inputs.models.clone(),
                    preset: kong_preset.clone(),
                }));
            }
            // opencode.provider.litellm (after Kong, before LLM Gateway and LM Studio).
            if litellm_on {
                plugins.push(Box::new(catalog::litellm::LiteLlmProviders { discovery: litellm.clone(), configured: litellm_configured.clone() }));
            }
            // opencode.provider.lmstudio and opencode.provider.ollama (before the OpenCode plugin).
            let (early, late): (Vec<_>, Vec<_>) = local.iter().cloned().partition(|d| d.kind != catalog::local::Kind::Vllm);
            plugins.push(Box::new(catalog::local::LocalProviders { providers: early }));
            // opencode.provider.opencode: the Console document's providers (`integrate`), then the keyless provider.
            plugins.push(Box::new(catalog::config::IntegrationProviders { documents: integration_documents.clone() }));
            plugins.push(Box::new(catalog::plugins::OpencodeZen { connected }));
            // Responses WebSocket transport defaults of the openai/azure/xai provider plugins.
            plugins.push(Box::new(catalog::plugins::ResponsesWebSockets));
            // opencode.provider.openai (Codex) and opencode.provider.openai-context-caps.
            if openai_on {
                plugins.push(Box::new(catalog::openai::OpenAi {
                    sign_in: sign_in.clone(),
                    sections: sections.clone(),
                    plan: catalog::models_dev::Snapshot::subscription(&snapshots, catalog::openai::CODEX_LIST),
                }));
            }
            // opencode.provider.openai.persistent-reminders (2.6.7): the original Persistent picker for older catalogs.
            if persistent_on {
                plugins.push(Box::new(catalog::persistent::LegacyPicker));
            }
            if caps_on {
                plugins.push(Box::new(catalog::openai::OpenAiContextCaps { sign_in: sign_in.clone() }));
            }
            // opencode.provider.openrouter's model transform.
            if openrouter_on {
                plugins.push(Box::new(catalog::plugins::OpenRouterUserModels { allowed: openrouter_models.clone() }));
            }
            // opencode.provider.portkey (2.6.4, after Poe, before vLLM).
            if portkey_on {
                plugins.push(Box::new(catalog::portkey::PortkeyProviders { discovery: portkey.clone() }));
            }
            // opencode.provider.vllm.
            plugins.push(Box::new(catalog::local::LocalProviders { providers: late }));
            // opencode.provider.claude-context-caps (2.6.4), just before the local agent CLI's plugin.
            if claude_caps_on {
                plugins.push(Box::new(catalog::openai::ClaudeContextCaps));
            }
            // opencode.provider.claude-agent, the last provider plugin.
            if let Some(claude) = &claude {
                plugins.push(Box::new(crate::claude_agent::ProviderPlugin { catalog: claude.catalog.clone() }));
            }
            plugins.push(Box::new(config.clone()));
            // opencode.provider.discovery (2.6.4), after config's plugin, so the providers it discovers for already
            // carry their configured settings and headers.
            plugins.push(Box::new(catalog::gateway::GatewayModels { states: gateways.clone() }));
            plugins.push(Box::new(crate::policy::Providers {
                statements: policies.clone(),
                accounts: accounts.clone(),
                suppliers: suppliers.clone(),
            }));
            plugins
        };
        let (Some(plugins_host), Some(key)) = (host, key) else {
            let mut plugins = build(Some(catalog::copilot::State::default()));
            let post = plugins.len() - 3;
            return store(0, Catalog::build_staged(&mut plugins, post, &access, async |r| r, async |m, d, _| (m, d)).await);
        };
        let key = key.to_string();
        let mut first = true;
        loop {
            let revision = copilot_revision(&plugins_host);
            let mut plugins = build(copilot.then(|| plugins_host.copilot.state(&key)));
            let post = plugins.len() - 3;
            let (p1, k1, p2, k2) = (plugins_host.clone(), key.clone(), plugins_host.clone(), key.clone());
            let catalog = Catalog::build_staged(
                &mut plugins,
                post,
                &access,
                async move |records| p1.provider_records(&k1, records).await,
                async move |models, default, records| p2.model_records(&k2, models, default, records).await,
            )
            .await;
            if !copilot || !first {
                return store(revision, catalog);
            }
            first = false;
            // The plugin loads when the location first needs it (upstream: on activation); the first
            // build waits for that load and is redone when it changed the state.
            let headers = catalog.provider(catalog::copilot::PROVIDER_ID).and_then(|p| p.headers.clone());
            if !plugins_host.copilot.register(&key, integrations, headers).await {
                return store(revision, catalog);
            }
        }
    }

    /// The active connection's credential for `provider_id`, resolved through location `key`'s
    /// integration registry (its env methods and OAuth refresh implementations).
    pub async fn credential(&self, key: Option<&str>, catalog: &Catalog, provider_id: &str) -> Option<CredentialValue> {
        self.connection_credential(key, catalog, provider_id).await.0
    }

    /// [`Models::credential`] and, for a stored credential connection, its ID (`connection.type === "credential"`).
    async fn connection_credential(&self, key: Option<&str>, catalog: &Catalog, provider_id: &str) -> (Option<CredentialValue>, Option<String>) {
        let integration = catalog
            .provider(provider_id)
            .and_then(|p| p.integration_id.clone())
            .unwrap_or_else(|| provider_id.to_string());
        let integrations = self.integrations_for(key);
        let Some(connection) = integrations.active(&integration).await.ok().flatten() else { return (None, None) };
        let id = match &connection {
            oc_ai::credentials::ConnectionInfo::Credential { id, .. } => Some(id.clone()),
            _ => None,
        };
        (integrations.resolve(&connection).await.ok().flatten(), id)
    }

    /// The identities of location `key` (`None`: the location-less one).
    pub fn identities(&self, key: Option<&str>) -> Arc<crate::identity::Identities> {
        match key {
            Some(key) => self.location_integrations(key).identities.clone(),
            None => self.default_location.identities.clone(),
        }
    }

    /// `ModelResolver.prepare`: what a resolve of `provider_id/model_id` sends. A provider that names an identity
    /// sends its token (read on every resolve, so each request carries the current one) instead of its connection's
    /// credential; every `{identity:<id>}` in the model's headers is replaced. Only an
    /// identity the provider names explicitly is used; one it doesn't define fails rather than falling back.
    pub async fn prepare(
        &self,
        key: Option<&str>,
        catalog: &Catalog,
        provider_id: &str,
        model_id: &str,
        variant: Option<&str>,
    ) -> Result<Prepared, ModelError> {
        let identities = self.identities(key);
        let authorized = |error: crate::identity::IdentityError| ModelError::Authorization(error.to_string());
        let named = catalog.provider(provider_id).and_then(|p| p.experimental.as_ref()).and_then(|e| e.identity.clone());
        let token = match &named {
            Some(named) => Some(identities.token(named).await.map_err(authorized)?),
            None => None,
        };
        let (credential, credential_id) = match token {
            Some(_) => (None, None),
            None => self.connection_credential(key, catalog, provider_id).await,
        };
        let mut options = self.resolve_options(key);
        // 2.6.4: identities are on in every build, so the selected headers always go through them (2.5.1: only with the
        // `identities` flag or a provider naming one).
        let selected = catalog.model(provider_id, model_id).and_then(|m| catalog::resolve::with_variant(m, variant).ok());
        let configured = selected.and_then(|m| m.headers);
        let headers = identities.headers(configured.as_ref()).await.map_err(authorized)?;
        // `Identity.requestHeaders` (2.6.4 #71244): what gateway discovery sends too. A header that already carries the
        // identity's token replaces the bearer header.
        let headers = match (&token, &named) {
            (Some(token), Some(named)) => crate::identity::request_headers(named, token, configured.as_ref(), headers.as_ref()),
            _ => headers,
        };
        options.identity = Some(catalog::resolve::IdentityAuth { headers, replaces_key: token.is_some() });
        Ok(Prepared { credential, credential_id, options })
    }

    /// [`Models::resolve_model`] with what [`Models::prepare`] gave.
    pub async fn resolve_prepared(
        &self,
        catalog: &Catalog,
        provider_id: &str,
        model_id: &str,
        variant: Option<&str>,
        prepared: &Prepared,
    ) -> Result<ResolvedModel, catalog::resolve::ResolveError> {
        let mut resolved = catalog.resolve_with(provider_id, model_id, variant, prepared.credential.as_ref(), &prepared.options)?;
        resolved.initialize().await?;
        resolved.credential_id = prepared.credential_id.clone();
        Ok(resolved)
    }

    /// Resolution dependencies for location `key` (upstream `ModelResolver` is a location node):
    /// `aisdk:` packages run through the AI SDK bridge in the plugin sidecar.
    pub fn resolve_options(&self, key: Option<&str>) -> catalog::resolve::ResolveOptions {
        let mut options = catalog::resolve::ResolveOptions::default();
        if let (Some(plugins), Some(key)) = (self.plugins.read().clone(), key) {
            let claude = plugins.claude.clone();
            let inner: Arc<dyn oc_ai::aisdk::AiSdkBridge> = Arc::new(crate::aisdk::LocationBridge::new(plugins, key));
            // The Claude Agent provider's language model is served natively in front of the sidecar.
            options.aisdk = Some(Arc::new(crate::claude_agent::bridge::ClaudeBridge { inner, claude, key: key.to_string() }));
        }
        options
    }

    /// `ModelResolver.resolveModel`: [`Catalog::resolve_with`] plus the AI SDK package load.
    pub async fn resolve_model(
        &self,
        key: Option<&str>,
        catalog: &Catalog,
        provider_id: &str,
        model_id: &str,
        variant: Option<&str>,
        credential: Option<&CredentialValue>,
    ) -> Result<ResolvedModel, catalog::resolve::ResolveError> {
        let resolved = catalog.resolve_with(provider_id, model_id, variant, credential, &self.resolve_options(key))?;
        resolved.initialize().await?;
        Ok(resolved)
    }

    /// `SessionRunnerModel.resolve`: session model → config model → first available text model, then the
    /// `experimental.model.resolve` hook for the request (`kind`, `agent`).
    #[allow(clippy::too_many_arguments)]
    pub async fn resolve_for_session(
        &self,
        key: Option<&str>,
        catalog: &Catalog,
        session_id: &str,
        session_model: Option<&ModelRef>,
        config_model: Option<&ModelRef>,
        kind: crate::plugin_request::Kind,
        agent: &str,
    ) -> anyhow::Result<ResolvedModel> {
        let fallbacks = Fallbacks::of(&self.db, session_id);
        let Some(r) = selected_model(catalog, session_model, config_model, &fallbacks) else {
            return Err(ModelError::NotSelected(session_id.into()).into());
        };
        if catalog.model(&r.provider_id, &r.id).is_none() {
            // 2.6.4 (#69657): a provider that uses an identity has no models while it is signed out, so the session's
            // own model asks for the sign-in, as chat does.
            if session_model.is_some_and(|m| m.provider_id == r.provider_id && m.id == r.id)
                && let Some(named) = catalog.provider(&r.provider_id).and_then(|p| p.experimental.as_ref()).and_then(|e| e.identity.clone())
                && let Err(error) = self.identities(key).token(&named).await
            {
                return Err(ModelError::Authorization(error.to_string()).into());
            }
            return Err(ModelError::Unavailable(r.provider_id.clone(), r.id.clone()).into());
        }
        self.resolve_selected(key, catalog, session_id, &r, kind, agent).await
    }

    /// The selected model `r` through the `experimental.model.resolve` hook. A hook may switch to another model of
    /// the same provider, including models hidden from the picker; the credentials stay the selection's. Another
    /// provider's model is unavailable.
    pub async fn resolve_selected(
        &self,
        key: Option<&str>,
        catalog: &Catalog,
        session_id: &str,
        selected: &ModelRef,
        kind: crate::plugin_request::Kind,
        agent: &str,
    ) -> anyhow::Result<ResolvedModel> {
        let plugins = self.plugins.read().clone();
        let r = match (plugins, key) {
            (Some(plugins), Some(key)) => crate::plugin_request::resolve_model(&plugins, key, session_id, agent, kind, selected)
                .await
                .map_err(|e| ModelError::Hook(e.to_string()))?,
            _ => selected.clone(),
        };
        let r = &r;
        if r != selected && (r.provider_id != selected.provider_id || catalog.model(&r.provider_id, &r.id).is_none()) {
            return Err(ModelError::Unavailable(r.provider_id.clone(), r.id.clone()).into());
        }
        let prepared = self.prepare(key, catalog, &r.provider_id, &r.id, r.variant.as_deref()).await?;
        // The requested variant stays in the resolved ref (`"default"` included, as a switched session
        // model carries it); `withVariant` treats `"default"` as no overlay.
        self.resolve_prepared(catalog, &r.provider_id, &r.id, r.variant.as_deref(), &prepared)
            .await
            .map_err(|e| ModelError::Resolve(e.to_string()).into())
    }
}

/// The model a session selects before any `experimental.model.resolve` hook routes it (`SessionRunnerModel.select`):
/// its own model (or its agent's), else the model its latest step ran on while the catalog still offers it (2.4.5,
/// #68099: a session without a model stays on it rather than moving to a newer default mid-conversation), else
/// `ModelResolver.fallback`: [`default_model`] when it has a package, else the first available text model with one. A
/// configured model that is missing (a stale config, a provider's model that went away) falls back instead of failing
/// the step.
pub fn selected_model(catalog: &Catalog, session_model: Option<&ModelRef>, config_model: Option<&ModelRef>, fallbacks: &Fallbacks) -> Option<ModelRef> {
    if let Some(model) = session_model {
        return Some(model.clone());
    }
    let available = catalog.available_models();
    if let Some(last) = fallbacks.last.as_ref().filter(|l| available.iter().any(|m| m.provider_id == l.provider_id && m.id == l.id)) {
        return Some(last.clone());
    }
    let reference = |m: &catalog::types::ModelInfo| ModelRef { id: m.id.clone(), provider_id: m.provider_id.clone(), variant: None };
    match default_model(catalog, config_model, fallbacks.recent.as_ref()) {
        // The configured model keeps the variant it was configured with.
        Some(model) if model.has_package() => Some(
            config_model
                .filter(|c| c.provider_id == model.provider_id && c.id == model.id)
                .cloned()
                .unwrap_or_else(|| reference(model)),
        ),
        _ => available.into_iter().find(|m| m.has_package() && m.supports_text()).map(reference),
    }
}

/// What [`Models::prepare`] gives a resolve: the connection's credential, and the resolution dependencies with the
/// identity's part.
#[derive(Clone, Default)]
pub struct Prepared {
    pub credential: Option<CredentialValue>,
    /// The stored credential's ID when the connection is one (2.6.4); unset for an environment key or an identity.
    pub credential_id: Option<String>,
    pub options: catalog::resolve::ResolveOptions,
}

/// What [`selected_model`] falls back on for a session without a model of its own.
#[derive(Debug, Clone, Default)]
pub struct Fallbacks {
    /// `SessionStore.lastModel`: the model the session's latest assistant message ran on.
    pub last: Option<ModelRef>,
    /// The model of the newest unarchived top-level session that has one, across projects ([`recent_model`]).
    pub recent: Option<ModelRef>,
}

impl Fallbacks {
    pub fn of(db: &Database, session_id: &str) -> Self {
        Fallbacks { last: last_model(db, session_id), recent: recent_model(db) }
    }
}

/// `Model.default` (2.4.5, #68099): the configured model when enabled; without one, the model of the newest
/// unarchived top-level session across all projects when enabled; else the newest available text model.
pub fn default_model<'a>(catalog: &'a Catalog, config_model: Option<&ModelRef>, recent: Option<&ModelRef>) -> Option<&'a catalog::types::ModelInfo> {
    let enabled = |r: Option<&ModelRef>| r.and_then(|r| catalog.model(&r.provider_id, &r.id)).filter(|m| m.enabled);
    let configured = match config_model {
        Some(c) => enabled(Some(c)),
        None => catalog.configured_default().and_then(|(provider, id)| catalog.model(provider, id)).filter(|m| m.enabled),
    };
    configured.or_else(|| enabled(recent)).or_else(|| catalog.available_models().into_iter().find(|m| m.supports_text()))
}

/// The model of the newest unarchived top-level session that has one (`Model.default`'s query).
pub fn recent_model(db: &Database) -> Option<ModelRef> {
    use rusqlite::OptionalExtension;
    let model: Option<String> = db
        .with(|c| {
            c.query_row(
                "SELECT model FROM session_v2 WHERE parent_id IS NULL AND time_archived IS NULL AND model IS NOT NULL \
                 ORDER BY time_updated DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
        })
        .ok()
        .flatten();
    model.and_then(|m| serde_json::from_str(&m).ok())
}

/// `SessionStore.lastModel`: the model the session's latest assistant message ran on, read without loading it.
pub fn last_model(db: &Database, session_id: &str) -> Option<ModelRef> {
    use rusqlite::OptionalExtension;
    let model: Option<Option<String>> = db
        .with(|c| {
            c.query_row(
                "SELECT json_extract(data, '$.model') FROM session_message WHERE session_id = ? AND type = 'assistant' ORDER BY seq DESC LIMIT 1",
                [session_id],
                |r| r.get(0),
            )
            .optional()
        })
        .ok()
        .flatten();
    model.flatten().and_then(|m| serde_json::from_str(&m).ok())
}
