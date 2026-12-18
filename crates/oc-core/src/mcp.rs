//! MCP integration (`core/src/mcp/index.ts`, `config/plugin/mcp.ts`): one manager per location,
//! credentials in the `credential` table, tools exposed through the tool registry.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use oc_mcp::manager::{ManagerOptions, McpManager};
use oc_mcp::oauth::{McpCredentialStore, StoredCredential};
use oc_mcp::types::ClientInfo;
use parking_lot::Mutex;
use std::collections::HashMap;
use tokio_util::sync::CancellationToken;

use crate::form::{Forms, State};

use crate::location::Location;

/// MCP OAuth credentials over core's credential store (`Credential.Service`), so a login an MCP connection drops
/// publishes `credential.updated`/`credential.switched` like any other removal, plus the `<state>/locks` directory
/// its `credential-refresh:<id>` locks live in.
pub struct McpCreds(pub Arc<dyn oc_ai::credentials::store::CredentialStore>, pub Option<std::path::PathBuf>);

fn stored(credential: oc_ai::credentials::Credential) -> StoredCredential {
    StoredCredential {
        id: credential.id,
        integration_id: credential.integration_id,
        label: credential.label,
        value: serde_json::to_value(&credential.value).unwrap_or(Value::Null),
    }
}

#[async_trait]
impl McpCredentialStore for McpCreds {
    async fn list(&self, integration_id: &str) -> anyhow::Result<Vec<StoredCredential>> {
        Ok(self.0.list(integration_id).await?.into_iter().map(stored).collect())
    }
    async fn get(&self, id: &str) -> anyhow::Result<Option<StoredCredential>> {
        Ok(self.0.get(id).await?.map(stored))
    }
    async fn create(&self, integration_id: &str, label: &str, value: Value) -> anyhow::Result<String> {
        let mut input = oc_ai::credentials::store::CreateCredential::new(integration_id, serde_json::from_value(value)?);
        input.label = Some(label.to_string());
        Ok(self.0.create(input).await?.id)
    }
    async fn update(&self, id: &str, value: Value) -> anyhow::Result<()> {
        let update = oc_ai::credentials::store::CredentialUpdate { label: None, value: Some(serde_json::from_value(value)?) };
        self.0.update(id, update).await
    }
    async fn remove(&self, id: &str) -> anyhow::Result<()> {
        self.0.remove(id).await
    }
    fn lock_root(&self) -> Option<std::path::PathBuf> {
        self.1.clone()
    }
}

/// Config `mcp` sections from every document, in order.
pub fn sections(location: &Location) -> Vec<oc_mcp::config::McpSection> {
    location
        .entries
        .iter()
        .filter_map(|e| match e {
            oc_config::schema::Entry::Document { info, .. } => info.mcp.as_ref(),
            _ => None,
        })
        .filter_map(|m| serde_json::to_value(m).ok().and_then(|v| serde_json::from_value(v).ok()))
        .collect()
}

/// The location's MCP servers: configuration (`opencode.config.mcp`, a `pre` plugin), then plugin
/// transforms. A remote server signs in with the identity it names only while the `identities` flag is on
/// (`identityOf`), so with the flag off the name is left out, and turning the flag on or off replaces the server.
pub async fn servers(plugins: &crate::plugins::Plugins, location: &Location) -> indexmap::IndexMap<String, oc_mcp::config::ServerConfig> {
    let s = sections(location);
    let mut servers = plugins.mcp_servers(location, oc_mcp::config::merge_documents(s.iter())).await;
    without_identities_unless_enabled(&location.entries, &mut servers);
    servers
}

/// Leaves out the identity each remote server names unless the `identities` flag is on in `entries`.
pub fn without_identities_unless_enabled(
    entries: &[oc_config::schema::Entry],
    servers: &mut indexmap::IndexMap<String, oc_mcp::config::ServerConfig>,
) {
    if oc_config::flag::enabled(entries, "identities") {
        return;
    }
    for config in servers.values_mut() {
        if let oc_mcp::config::ServerConfig::Remote(remote) = config {
            remote.identity = None;
        }
    }
}

/// The Location's identities as MCP servers use them (`McpOAuth.identityProvider`): a token the identity can't give
/// for want of a sign-in leaves the server needing one; any other failure fails its start.
#[async_trait]
impl oc_mcp::oauth::McpIdentities for crate::identity::Identities {
    fn oidc(&self, id: &str) -> bool {
        matches!(self.get(id), Some(oc_config::schema::Identity::Oidc(_)))
    }

    fn name(&self, id: &str) -> Option<String> {
        self.get(id).map(|identity| identity.name().to_string())
    }

    async fn token(&self, id: &str) -> Result<String, oc_mcp::oauth::IdentityFailure> {
        crate::identity::Identities::token(self, id).await.map_err(|error| match error {
            crate::identity::IdentityError::SignInRequired { .. } => oc_mcp::oauth::IdentityFailure::SignIn(error.to_string()),
            _ => oc_mcp::oauth::IdentityFailure::Other(error.to_string()),
        })
    }
}

/// Saved MCP listings in the database's `kv` table (`McpResilience` over `KV.Service`). A failed read or write only
/// loses the saved listing, so it is logged and ignored.
pub struct McpSaved(pub oc_storage::db::Database);

impl oc_mcp::resilience::SavedStore for McpSaved {
    fn get(&self, key: &str) -> Option<Value> {
        self.0.kv_get(key).inspect_err(|error| tracing::warn!(%error, "mcp saved tools read failed")).ok().flatten()
    }

    fn set(&self, key: &str, value: &Value) {
        if let Err(error) = self.0.kv_set(key, value) {
            tracing::warn!(%error, "mcp saved tools write failed");
        }
    }

    fn remove(&self, key: &str) {
        if let Err(error) = self.0.kv_remove(key) {
            tracing::warn!(%error, "mcp saved tools removal failed");
        }
    }

    fn prune(&self, scanned_at_ms: i64, before_ms: i64) {
        if let Err(error) = self.0.kv_prune(oc_mcp::resilience::SAVED_PREFIX, scanned_at_ms, before_ms) {
            tracing::warn!(%error, "mcp saved tools prune failed");
        }
    }
}

/// The location's MCP manager. `sink` receives its events from the first one on (the startup statuses
/// included), before the servers are set.
#[allow(clippy::too_many_arguments)]
pub async fn manager(
    credentials: Arc<dyn oc_ai::credentials::store::CredentialStore>,
    locks: std::path::PathBuf,
    forms: &Forms,
    location: &Location,
    version: &str,
    plugins: &crate::plugins::Plugins,
    pool: &oc_mcp::McpPool,
    saved: Option<Arc<dyn oc_mcp::resilience::SavedStore>>,
    skills: bool,
    sink: oc_mcp::manager::EventSink,
    identities: Arc<crate::identity::Identities>,
) -> Arc<McpManager> {
    identities.configure(&location.entries);
    let manager = Arc::new(McpManager::new(ManagerOptions {
        identities: Some(identities),
        skills,
        // `mcp_apps` is read once, when the Location's MCP service starts, as upstream's layers do.
        apps: oc_config::flag::enabled(&location.entries, "mcp_apps"),
        pool: Some(pool.clone()),
        saved,
        workspace_id: None,
        directory: location.directory.clone(),
        client_info: ClientInfo { name: "opencode".into(), version: version.into() },
        credentials: Some(Arc::new(McpCreds(credentials, Some(locks)))),
        elicitation: Some(Arc::new(Elicitation::new(
            forms.clone(),
            Some(oc_schema::types::LocationRef { directory: location.key.clone(), workspace_id: None }),
        ))),
    }));
    manager.on_event(sink);
    manager.set_servers(servers(plugins, location).await).await;
    manager
}

/// The OAuth login method of a remote MCP server (`register` in `core/src/mcp/index.ts`): the
/// integration's `oauth` method runs the server's MCP OAuth flow.
struct McpOAuthMethod {
    integration_id: String,
    name: String,
    manager: Arc<McpManager>,
}

#[async_trait]
impl oc_ai::credentials::integration::OAuthMethod for McpOAuthMethod {
    fn integration_id(&self) -> String {
        self.integration_id.clone()
    }

    fn info(&self) -> oc_ai::credentials::integration::OAuthMethodInfo {
        oc_ai::credentials::integration::OAuthMethodInfo::new(&self.integration_id, &self.name)
    }

    async fn authorize(
        &self,
        _answer: oc_ai::credentials::form::FormAnswer,
        scope: CancellationToken,
    ) -> oc_ai::credentials::integration::FlowResult<oc_ai::credentials::integration::AuthorizeResult> {
        use oc_ai::credentials::integration::{AuthorizeResult, FlowError};
        let handle = self.manager.auth_start(&self.name).await.map_err(|e| FlowError::new(e.to_string()))?;
        // The callback server stops with the attempt's scope.
        let cancel = handle.canceller();
        tokio::spawn(async move {
            tokio::select! {
                _ = scope.cancelled() => cancel.cancel(),
                _ = cancel.cancelled() => {}
            }
        });
        let (url, instructions) = (handle.url.clone(), handle.instructions.clone());
        let submitter = handle.submitter();
        let submit: oc_ai::credentials::integration::SubmitFn = Arc::new(move |pasted: String| {
            let result = submitter.submit(&pasted);
            Box::pin(async move { result })
        });
        Ok(AuthorizeResult::auto(url, instructions, async move {
            let value = handle.wait().await.map_err(FlowError::new)?;
            let text = |k: &str| value.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            Ok(oc_ai::credentials::OAuthValue {
                method_id: text("methodID"),
                refresh: text("refresh"),
                access: text("access"),
                expires: value.get("expires").and_then(Value::as_u64).unwrap_or(0),
                metadata: value.get("metadata").and_then(Value::as_object).cloned(),
            })
        })
        .with_submit(submit))
    }
}

/// Registers every remote OAuth-capable server of `manager` as an integration (`mcp_<hash>`, named
/// after the server, `metadata.source: "mcp"`, one `oauth` method labelled with the server name),
/// and drops MCP integrations whose server is gone. Unchanged registrations are left alone.
///
/// A server that uses an OpenID Connect identity (2.5.1) offers the identity's sign-in instead of its own OAuth: one
/// sign-in for every provider and server that uses it.
pub fn register_integrations(
    integrations: &oc_ai::credentials::integration::Integrations,
    manager: &Arc<McpManager>,
    identities: &crate::identity::Identities,
) {
    use oc_ai::credentials::integration::OAuthMethod;
    let is_mcp = |metadata: &Option<oc_ai::credentials::Metadata>| metadata.as_ref().and_then(|m| m.get("source")).and_then(Value::as_str) == Some("mcp");
    let servers: Vec<(String, String)> = manager.servers().into_iter().filter_map(|s| s.integration_id.map(|id| (id, s.name))).collect();
    let refs = integrations.refs();
    for r in refs.iter().filter(|r| is_mcp(&r.metadata)) {
        if !servers.iter().any(|(id, _)| *id == r.id) {
            integrations.remove(&r.id);
        }
    }
    for (id, name) in servers {
        let identity = manager.identity(&name).and_then(|identity| match identities.get(&identity) {
            Some(oc_config::schema::Identity::Oidc(oidc)) => Some((identity, oidc)),
            _ => None,
        });
        // An identity's sign-in is registered again each time: its definition may have changed under the same name.
        let shared = identity.is_some();
        let implementation: Arc<dyn OAuthMethod> = match identity {
            Some((identity, oidc)) => Arc::new(crate::identity::SignIn::new(id.clone(), identity, oidc)),
            None => Arc::new(McpOAuthMethod { integration_id: id.clone(), name: name.clone(), manager: manager.clone() }),
        };
        let method = implementation.info().method();
        let methods = integrations.methods(&id);
        let registered = refs.iter().any(|r| r.id == id && r.name == name && is_mcp(&r.metadata))
            && methods.len() == 1
            && methods[0] == method
            && !shared;
        if registered {
            continue;
        }
        integrations.update(&id, |r| {
            r.name = name.clone();
            r.metadata = Some(serde_json::Map::from_iter([("source".to_string(), Value::String("mcp".into()))]));
        });
        // Turning the identities flag on or off switches the server between its own OAuth and the identity's sign-in.
        for stale in methods.iter().filter(|m| !m.same_slot(&method)) {
            integrations.remove_method(&id, stale);
        }
        integrations.register_oauth(implementation);
    }
}

/// Sentinel owner session of MCP elicitation forms.
pub const GLOBAL_ELICITATION_SESSION_ID: &str = "global";
pub const URL_ELICITATION_FIELD_KEY: &str = "elicitation";

/// `elicitation/create` → Forms (`core/src/mcp/index.ts` `elicitation`).
pub struct Elicitation {
    forms: Forms,
    /// The server's Location: elicitation forms are published in it. Clients drop unlocated
    /// `form.created` events, and the elicitation then hangs (889abb465).
    location: Option<oc_schema::types::LocationRef>,
    /// `server\0elicitationId` → form id (legacy URL-mode completion).
    urls: Arc<Mutex<HashMap<String, String>>>,
}

impl Elicitation {
    pub fn new(forms: Forms, location: Option<oc_schema::types::LocationRef>) -> Self {
        Elicitation { forms, location, urls: Arc::default() }
    }

    async fn ask(&self, input: Value, cancel: CancellationToken) -> Result<State, String> {
        tokio::select! {
            state = self.forms.ask_at(&input, self.location.clone()) => state.map_err(|e| e.to_string()),
            _ = cancel.cancelled() => Ok(State::Cancelled(None)),
        }
    }
}

#[async_trait]
impl oc_mcp::ElicitationHandler for Elicitation {
    async fn create(&self, server: &str, params: Value, cancel: CancellationToken) -> Result<Value, String> {
        let title = format!("{server} is requesting input");
        let message = params.get("message").cloned().unwrap_or(Value::Null);
        if params.get("mode").and_then(Value::as_str) == Some("url") {
            let id = oc_schema::id::form();
            // Legacy only: newer protocol versions have no elicitationId and no completion notification.
            let elicitation_id = params.get("elicitationId").and_then(Value::as_str).map(str::to_string);
            let key = elicitation_id.as_ref().map(|e| format!("{server}\u{0}{e}"));
            if let Some(key) = &key {
                self.urls.lock().insert(key.clone(), id.clone());
            }
            let mut metadata = serde_json::json!({"kind": "mcp-elicitation", "server": server});
            if let Some(e) = &elicitation_id {
                metadata["elicitationID"] = serde_json::json!(e);
            }
            metadata["message"] = message;
            let input = serde_json::json!({
                "id": id,
                "sessionID": GLOBAL_ELICITATION_SESSION_ID,
                "title": title,
                "metadata": metadata,
                "fields": [{"key": URL_ELICITATION_FIELD_KEY, "type": "external", "url": params.get("url").cloned().unwrap_or(Value::Null)}],
            });
            let state = self.ask(input, cancel).await;
            if let Some(key) = &key {
                self.urls.lock().remove(key);
            }
            let action = if matches!(state?, State::Answered(_)) { "accept" } else { "cancel" };
            return Ok(serde_json::json!({"action": action}));
        }
        let schema = params.get("requestedSchema").cloned().unwrap_or(Value::Null);
        let required: Vec<&str> =
            schema.get("required").and_then(Value::as_array).map(|r| r.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let fields: Vec<Value> = schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|p| p.iter().map(|(k, v)| elicitation_field(k, v, required.contains(&k.as_str()))).collect())
            .unwrap_or_default();
        if fields.is_empty() {
            return Ok(serde_json::json!({"action": "accept", "content": {}}));
        }
        let input = serde_json::json!({
            "sessionID": GLOBAL_ELICITATION_SESSION_ID,
            "title": title,
            "metadata": {"kind": "mcp-elicitation", "server": server, "message": message},
            "fields": fields,
        });
        match self.ask(input, cancel).await? {
            State::Answered(answer) => Ok(serde_json::json!({"action": "accept", "content": answer})),
            _ => Ok(serde_json::json!({"action": "cancel"})),
        }
    }

    async fn complete(&self, server: &str, elicitation_id: &str) {
        let id = self.urls.lock().get(&format!("{server}\u{0}{elicitation_id}")).cloned();
        if let Some(id) = id {
            let mut answer = serde_json::Map::new();
            answer.insert(URL_ELICITATION_FIELD_KEY.into(), Value::Bool(true));
            let _ = self.forms.reply(&id, answer);
        }
    }
}

/// `toElicitationField`: one requested-schema property → Form field. `None`-valued keys are omitted.
pub fn elicitation_field(key: &str, property: &Value, required: bool) -> Value {
    static MACHINE_TITLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(boolean|string|number|integer|array|object)(\s+with\b.*|\s+in\b.*)?$").unwrap()
    });
    let description = property.get("description").and_then(Value::as_str);
    let title = match property.get("title").and_then(Value::as_str) {
        Some(t) if !t.is_empty() && !MACHINE_TITLE.is_match(t.trim()) => t.to_string(),
        _ => description.unwrap_or(key).to_string(),
    };
    let mut field = serde_json::Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v.filter(|v| !v.is_null()) {
            field.insert(k.into(), v);
        }
    };
    let get = |k: &str| property.get(k).cloned();
    put("key", Some(Value::from(key)));
    put("title", Some(Value::from(title.clone())));
    put("description", description.filter(|d| *d != title).map(Value::from));
    put("required", required.then_some(Value::Bool(true)));
    match property.get("type").and_then(Value::as_str).unwrap_or_default() {
        "boolean" => {
            put("type", Some("boolean".into()));
            put("default", get("default"));
        }
        t @ ("number" | "integer") => {
            put("type", Some(t.into()));
            put("minimum", get("minimum"));
            put("maximum", get("maximum"));
            put("default", get("default"));
        }
        "array" => {
            let items = property.get("items").cloned().unwrap_or(Value::Null);
            let options: Vec<Value> = if let Some(any) = items.get("anyOf").and_then(Value::as_array) {
                any.iter().map(|o| option(o.get("const"), o.get("title"))).collect()
            } else {
                items.get("enum").and_then(Value::as_array).map(|e| e.iter().map(|v| option(Some(v), Some(v))).collect()).unwrap_or_default()
            };
            put("type", Some("multiselect".into()));
            put("options", Some(Value::Array(options)));
            put("custom", Some(Value::Bool(false)));
            put("minItems", get("minItems"));
            put("maxItems", get("maxItems"));
            put("default", get("default"));
        }
        _ => {
            let options: Option<Vec<Value>> = if let Some(one) = property.get("oneOf").and_then(Value::as_array) {
                Some(one.iter().map(|o| option(o.get("const"), o.get("title"))).collect())
            } else {
                property.get("enum").and_then(Value::as_array).map(|e| {
                    let names = property.get("enumNames").and_then(Value::as_array);
                    e.iter()
                        .enumerate()
                        .map(|(i, v)| option(Some(v), names.and_then(|n| n.get(i)).filter(|n| !n.is_null()).or(Some(v))))
                        .collect()
                })
            };
            let custom = options.as_ref().map(|_| Value::Bool(false));
            put("type", Some("string".into()));
            put("format", get("format"));
            put("minLength", get("minLength"));
            put("maxLength", get("maxLength"));
            put("default", get("default"));
            put("options", options.map(Value::Array));
            put("custom", custom);
        }
    }
    Value::Object(field)
}

fn option(value: Option<&Value>, label: Option<&Value>) -> Value {
    let mut o = serde_json::Map::new();
    o.insert("value".into(), value.cloned().unwrap_or(Value::Null));
    if let Some(l) = label.filter(|l| !l.is_null()) {
        o.insert("label".into(), l.clone());
    }
    Value::Object(o)
}

#[cfg(test)]
mod elicitation_tests {
    use super::*;
    use serde_json::json;

    /// Saved MCP listings live in the `kv` table: read back, removed, and pruned after 30 days (`McpResilience`).
    #[test]
    fn saved_listings_round_trip_through_the_kv_table() {
        use oc_mcp::resilience::{self, SavedStore};
        let db = oc_storage::db::Database::memory().unwrap();
        let saved = McpSaved(db.clone());
        let value = resilience::encode_saved(resilience::now_ms(), &[], Some("Use it."), &[]);
        saved.set("mcp/tools/a", &value);
        assert_eq!(saved.get("mcp/tools/a"), Some(value.clone()));
        saved.set("mcp/tools/b", &value);
        saved.remove("mcp/tools/b");
        assert_eq!(saved.get("mcp/tools/b"), None);
        db.kv_set("mcp/tools/old", &value).unwrap();
        db.with(|c| c.execute("UPDATE kv SET time_updated = 1 WHERE key = 'mcp/tools/old'", [])).unwrap();
        resilience::prune(&saved);
        assert_eq!(saved.get("mcp/tools/old"), None);
        assert_eq!(saved.get("mcp/tools/a"), Some(value));
    }

    /// `register` in `mcp/index.ts`: remote servers become `mcp_<hash>` OAuth integrations (recorded
    /// from upstream 2.1.4's `integration.list`), `oauth: false` and local servers don't, and
    /// removed servers drop out.
    #[tokio::test]
    async fn remote_servers_register_oauth_integrations() {
        let integrations = oc_ai::credentials::integration::Integrations::new(oc_ai::credentials::store::MemoryCredentialStore::shared());
        let manager = Arc::new(McpManager::new(ManagerOptions {
            directory: std::env::temp_dir(),
            client_info: ClientInfo { name: "opencode".into(), version: "test".into() },
            credentials: None,
            elicitation: None,
            pool: None,
            ..Default::default()
        }));
        let servers = |v: serde_json::Value| serde_json::from_value::<indexmap::IndexMap<String, oc_mcp::config::ServerConfig>>(v).unwrap();
        let identities = crate::identity::Identities::new(integrations.clone());
        manager
            .set_servers(servers(json!({
                "alpha": {"type": "remote", "url": "http://127.0.0.1:9/alpha", "disabled": true},
                "plain": {"type": "remote", "url": "http://127.0.0.1:9/plain", "oauth": false, "disabled": true},
                "local": {"type": "local", "command": ["true"], "disabled": true},
            })))
            .await;
        register_integrations(&integrations, &manager, &identities);
        let list = integrations.list().await.unwrap();
        let mcp: Vec<serde_json::Value> = list.iter().filter(|i| i.id.starts_with("mcp_")).map(|i| serde_json::to_value(i).unwrap()).collect();
        assert_eq!(
            mcp,
            vec![json!({"id": "mcp_ad7fcff5e94db8a6", "name": "alpha", "metadata": {"source": "mcp"}, "methods": [{"id": "mcp_ad7fcff5e94db8a6", "type": "oauth", "label": "alpha"}], "connections": []})]
        );
        let revision = integrations.revision();
        register_integrations(&integrations, &manager, &identities);
        assert_eq!(integrations.revision(), revision, "unchanged registrations are not re-published");
        manager.set_servers(servers(json!({}))).await;
        register_integrations(&integrations, &manager, &identities);
        assert!(!integrations.list().await.unwrap().iter().any(|i| i.id.starts_with("mcp_")));
    }

    #[test]
    fn machine_titles_fall_back() {
        let f = elicitation_field("email", &json!({"type": "string", "title": "string with format email", "format": "email"}), true);
        assert_eq!(f, json!({"key": "email", "title": "email", "required": true, "type": "string", "format": "email"}));
        let f = elicitation_field("n", &json!({"type": "integer", "title": "Count", "description": "How many", "minimum": 1}), false);
        assert_eq!(f, json!({"key": "n", "title": "Count", "description": "How many", "type": "integer", "minimum": 1}));
    }

    // mcp.test.ts: clients drop `form.created` events without a Location, so the form must be
    // published inside the server's Location (889abb465).
    #[tokio::test]
    async fn elicitation_forms_are_published_in_the_server_location() {
        use oc_mcp::ElicitationHandler;
        let bus = crate::bus::Bus::new(oc_storage::Database::memory().unwrap());
        let forms = Forms::new(bus.clone());
        let mut events = bus.subscribe();
        let location = oc_schema::types::LocationRef { directory: "/project".into(), workspace_id: None };
        let elicitation = Arc::new(Elicitation::new(forms.clone(), Some(location.clone())));
        let params = json!({"mode": "form", "message": "Name?", "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}}});
        let pending = tokio::spawn({
            let elicitation = elicitation.clone();
            async move { elicitation.create("srv", params, CancellationToken::new()).await }
        });
        let created = loop {
            let event = events.recv().await.unwrap();
            if event.kind == "form.created" {
                break event;
            }
        };
        assert_eq!(created.location.as_ref(), Some(&location));
        let id = created.data["form"]["id"].as_str().unwrap().to_string();
        let mut answer = serde_json::Map::new();
        answer.insert("name".into(), json!("Ada"));
        forms.reply(&id, answer).unwrap();
        let replied = loop {
            let event = events.recv().await.unwrap();
            if event.kind == "form.replied" {
                break event;
            }
        };
        assert_eq!(replied.location.as_ref(), Some(&location));
        assert_eq!(pending.await.unwrap().unwrap(), json!({"action": "accept", "content": {"name": "Ada"}}));
    }

    #[test]
    fn enums_become_options() {
        let f = elicitation_field("c", &json!({"type": "string", "enum": ["a", "b"], "enumNames": ["A"]}), false);
        assert_eq!(f["options"], json!([{"value": "a", "label": "A"}, {"value": "b", "label": "b"}]));
        assert_eq!(f["custom"], json!(false));
        let f = elicitation_field("m", &json!({"type": "array", "items": {"anyOf": [{"const": "x", "title": "X"}]}}), false);
        assert_eq!(f["type"], "multiselect");
        assert_eq!(f["options"], json!([{"value": "x", "label": "X"}]));
    }
}
