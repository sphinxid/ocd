//! Opt-in artifacts (`core/src/artifact.ts`, `experimental.artifacts`, #60351; providers as 2.4.6 has them, #66227).
//!
//! An artifact is a set of files published through a provider. Records live in the `artifact` table (2.4.6,
//! `oc_storage::artifact`; 2.4.6's migration moved the old KV `artifact:item:<id>` records there), scoped to the
//! project of the location that created them. Whatever its provider, the files last published are saved under
//! `<data>/artifacts/<id>/` (the snapshot): the built-in `local` provider serves them from
//! `/api/experimental/artifacts/<id>/view/`, and a read of a provider without a live copy reads them.
//!
//! A provider says who can open what it publishes (`audiences`, `defaultAudience`) and where publishing goes right
//! now (`destination`): an artifact is pinned there when created, and updates and deletes refuse while it differs.
//! What a provider's create or update returns as `receipt` is saved and passed back to every later call. An
//! `artifact.json` splits the files into public assets, a server bundle and migration folders, and names the
//! bindings and crons a provider must support (`readBundle`).
//!
//! Plugins add providers through `ctx.experimental.artifact.transform` (the sidecar's `artifact` transform domain);
//! the local provider can't be replaced.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::app::App;
use crate::location::Location;

pub mod tools;

/// `Artifact.LocalProviderID`.
pub const LOCAL: &str = "local";
const LOCAL_NAME: &str = "Local";
const LOCAL_PROMPT: &str = "Artifacts are served as HTML by this OpenCode server under a path of its own, so link assets relatively (./app.js, Vite's base: './'). Only people who can reach this server can open them.";

/// The transform domain plugin providers register in.
pub const DOMAIN: &str = "artifact";

/// `Artifact.manifestFile`.
pub const MANIFEST_FILE: &str = "artifact.json";

/// Files by relative path, in the order a JS object enumerates them.
pub type Files = Vec<(String, Vec<u8>)>;

/// `/api/experimental/artifacts/<id>/view/`: where the local provider serves an artifact.
pub fn view_url(id: &str) -> String {
    format!("/api/experimental/artifacts/{}/view/", encode_uri_component(id))
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---- errors ---------------------------------------------------------------------------------

/// The service's failures (`Artifact.*Error`, plus `Session.NotFoundError`).
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Disabled,
    NotFound(String),
    FileMissing { artifact_id: String, path: String },
    ProviderNotFound(String),
    Invalid { reason: String, field: Option<&'static str> },
    /// A provider failed; `message` is the cause's message when it was an Error with one.
    Provider { provider_id: String, message: Option<String> },
    SessionNotFound(String),
    /// The caller's approval of a publish failed (`PublishOptions.authorize`): a permission refused.
    Permission(oc_tools::host::PermissionError),
    /// Not a typed failure (a provider that died, the database).
    Defect(String),
}

impl Error {
    pub fn message(&self) -> String {
        match self {
            Error::Disabled => "Artifacts are disabled; set experimental.artifacts in config".into(),
            Error::NotFound(id) => format!("Artifact not found: {id}"),
            Error::FileMissing { path, .. } => format!("Artifact file not found: {path}"),
            Error::ProviderNotFound(id) => format!("Artifact provider not found: {id}"),
            Error::Invalid { reason, .. } => reason.clone(),
            Error::Provider { provider_id, message: Some(m) } => format!("Artifact provider {provider_id} failed: {m}"),
            Error::Provider { provider_id, message: None } => format!("Artifact provider {provider_id} failed"),
            Error::SessionNotFound(id) => format!("Session not found: {id}"),
            Error::Permission(error) => match error {
                oc_tools::host::PermissionError::Blocked { message }
                | oc_tools::host::PermissionError::Other { message }
                | oc_tools::host::PermissionError::Corrected { feedback: message } => message.clone(),
                oc_tools::host::PermissionError::Declined => "The user declined this tool call".into(),
                oc_tools::host::PermissionError::LocationClosed => "Permission request cancelled because the location shut down.".into(),
            },
            Error::Defect(m) => m.clone(),
        }
    }

    fn invalid(reason: impl Into<String>, field: &'static str) -> Self {
        Error::Invalid { reason: reason.into(), field: Some(field) }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Error::Defect(format!("{e:#}"))
    }
}

/// Why a provider's call failed: an error with its message (`None` when it had none, or wasn't an Error), or a
/// defect (a plugin that died).
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderFailure {
    Failed(Option<String>),
    Defect(String),
}

impl ProviderFailure {
    /// An Error with `message` (an empty one counts as none).
    pub fn message(message: impl Into<String>) -> Self {
        let message = message.into();
        ProviderFailure::Failed((!message.is_empty()).then_some(message))
    }

    fn into_error(self, provider_id: &str) -> Error {
        match self {
            ProviderFailure::Failed(message) => Error::Provider { provider_id: provider_id.to_string(), message },
            ProviderFailure::Defect(message) => Error::Defect(message),
        }
    }
}

// ---- schema ---------------------------------------------------------------------------------

/// `Artifact.Time`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Time {
    pub created: f64,
    pub updated: f64,
}

/// `Artifact.Info` (field order as upstream encodes it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Info {
    pub id: String,
    pub provider: String,
    #[serde(rename = "sessionID", default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub title: String,
    pub entry: String,
    pub url: String,
    /// `Artifact.Visibility`: unknown for an artifact published before providers declared their audiences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    pub time: Time,
}

/// `Artifact.Binding`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migrations: Option<Vec<String>>,
}

/// `Artifact.Cron`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cron {
    pub schedule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// `Artifact.Manifest`: what an artifact deploys, from its `artifact.json`. Without one, every file is a public
/// static asset.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets: Option<String>,
    #[serde(default)]
    pub spa: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default)]
    pub bindings: Vec<Binding>,
    #[serde(default)]
    pub crons: Vec<Cron>,
}

/// A row of the `artifact` table as the service uses it.
#[derive(Debug, Clone)]
struct Stored {
    info: Info,
    directory: String,
    project_id: String,
    destination: Option<String>,
    manifest: Manifest,
    receipt: Option<Value>,
}

impl Stored {
    fn of(row: oc_storage::artifact::ArtifactRow) -> Stored {
        Stored {
            info: Info {
                id: row.id,
                provider: row.provider,
                session_id: row.session_id,
                title: row.title,
                entry: row.entry,
                url: row.url,
                visibility: row.visibility,
                time: Time { created: row.time_created, updated: row.time_updated },
            },
            directory: row.directory,
            project_id: row.project_id,
            destination: row.destination,
            manifest: serde_json::from_str(&row.manifest).unwrap_or_default(),
            receipt: row.receipt.and_then(|r| serde_json::from_str(&r).ok()),
        }
    }

    fn row(&self) -> oc_storage::artifact::ArtifactRow {
        oc_storage::artifact::ArtifactRow {
            id: self.info.id.clone(),
            project_id: self.project_id.clone(),
            session_id: self.info.session_id.clone(),
            directory: self.directory.clone(),
            provider: self.info.provider.clone(),
            title: self.info.title.clone(),
            entry: self.info.entry.clone(),
            url: self.info.url.clone(),
            visibility: self.info.visibility.clone(),
            destination: self.destination.clone(),
            manifest: serde_json::to_string(&self.manifest).unwrap_or_else(|_| oc_storage::artifact::DEFAULT_MANIFEST.into()),
            receipt: self.receipt.as_ref().filter(|r| !r.is_null()).map(Value::to_string),
            time_created: self.info.time.created,
            time_updated: self.info.time.updated,
        }
    }

    /// `rowTarget`.
    fn target(&self) -> ArtifactTarget {
        ArtifactTarget { id: self.info.id.clone(), title: self.info.title.clone(), receipt: self.receipt.clone() }
    }

    /// `snapshotEntry`: the entry's path in the snapshot, which keeps the files' published layout.
    fn snapshot_entry(&self) -> String {
        match &self.manifest.assets {
            Some(assets) => format!("{assets}/{}", self.info.entry),
            None => self.info.entry.clone(),
        }
    }
}

/// `Artifact.CreateInput` with the files as bytes (`Artifact.Files`).
#[derive(Debug, Clone, Default)]
pub struct CreateInput {
    pub title: String,
    /// The file map in the order a JS object enumerates it.
    pub files: Files,
    pub entry: Option<String>,
    pub provider: Option<String>,
    pub visibility: Option<String>,
    pub session_id: Option<String>,
}

/// `Artifact.UpdateInput` with the files as bytes.
#[derive(Debug, Clone, Default)]
pub struct UpdateInput {
    pub title: Option<String>,
    pub files: Files,
    pub entry: Option<String>,
    pub session_id: Option<String>,
}

/// Text files as bytes (UTF-8).
pub fn text_files(files: Vec<(String, String)>) -> Files {
    files.into_iter().map(|(k, v)| (k, v.into_bytes())).collect()
}

/// A JSON object's entries in the order a JS object enumerates them: integer-like keys first,
/// ascending, then the others in insertion order (a repeated key keeps its first position).
pub fn js_entries<T>(entries: impl IntoIterator<Item = (String, T)>) -> Vec<(String, T)> {
    let mut ordered: indexmap::IndexMap<String, T> = indexmap::IndexMap::new();
    for (key, value) in entries {
        ordered.insert(key, value);
    }
    let index = |k: &str| -> Option<u64> {
        let n: u64 = k.parse().ok()?;
        (n.to_string() == k && n < u32::MAX as u64).then_some(n)
    };
    let mut integers: Vec<(u64, String, T)> = Vec::new();
    let mut others: Vec<(String, T)> = Vec::new();
    for (k, v) in ordered {
        match index(&k) {
            Some(n) => integers.push((n, k, v)),
            None => others.push((k, v)),
        }
    }
    integers.sort_by_key(|(n, _, _)| *n);
    integers.into_iter().map(|(_, k, v)| (k, v)).chain(others).collect()
}

/// A JSON object's string entries (`Schema.Record(String, String)` input).
pub fn string_entries(value: &Value) -> Vec<(String, String)> {
    js_entries(
        value
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())),
    )
}

// ---- providers ------------------------------------------------------------------------------

/// `ArtifactTarget`: what a provider's destination and confirmation reads get.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactTarget {
    pub id: String,
    pub title: String,
    pub receipt: Option<Value>,
}

/// `ArtifactPublishInput`: what a provider's create and update get.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishInput {
    pub id: String,
    pub title: String,
    /// The entry file, relative to `assets`.
    pub entry: String,
    pub visibility: String,
    pub destination: String,
    pub manifest: Manifest,
    /// The public files with their content type, relative to the folder they're served from.
    pub assets: Vec<(String, Vec<u8>, String)>,
    /// The server bundle and migration files, by their path in the artifact. Never served.
    pub server_files: Files,
    /// What the last create or update returned.
    pub receipt: Option<Value>,
    pub session_id: Option<String>,
}

impl PublishInput {
    /// The asset files without their content types.
    pub fn asset_files(&self) -> Files {
        self.assets.iter().map(|(path, bytes, _)| (path.clone(), bytes.clone())).collect()
    }

    /// The input on the plugin wire (`{ ...bundle.input, id, title, visibility, destination, receipt?, sessionID }`),
    /// bytes as base64.
    fn to_wire(&self, update: bool) -> Value {
        let mut out = Map::new();
        out.insert("entry".into(), json!(self.entry));
        out.insert("manifest".into(), serde_json::to_value(&self.manifest).unwrap_or(Value::Null));
        let assets: Map<String, Value> = self
            .assets
            .iter()
            .map(|(path, bytes, content_type)| (path.clone(), json!({ "bytes": STANDARD.encode(bytes), "contentType": content_type })))
            .collect();
        out.insert("assets".into(), Value::Object(assets));
        let server: Map<String, Value> = self.server_files.iter().map(|(path, bytes)| (path.clone(), json!(STANDARD.encode(bytes)))).collect();
        out.insert("serverFiles".into(), Value::Object(server));
        out.insert("id".into(), json!(self.id));
        out.insert("title".into(), json!(self.title));
        out.insert("visibility".into(), json!(self.visibility));
        out.insert("destination".into(), json!(self.destination));
        if update && let Some(receipt) = &self.receipt {
            out.insert("receipt".into(), receipt.clone());
        }
        if let Some(session) = &self.session_id {
            out.insert("sessionID".into(), json!(session));
        }
        Value::Object(out)
    }
}

/// `ArtifactPublished`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Published {
    pub url: Option<String>,
    /// Saved with the artifact and passed back to every later call.
    pub receipt: Option<Value>,
}

/// Where a publish goes, for the caller to approve before the provider uploads anything (`Artifact.Target`).
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub provider: String,
    pub destination: String,
    pub visibility: String,
}

/// `PublishOptions.authorize`: runs before every publish that isn't local, once the provider has accepted what it
/// publishes.
pub type Authorize = Arc<dyn Fn(Target) -> BoxFuture<'static, Result<(), oc_tools::host::PermissionError>> + Send + Sync>;

/// `PublishOptions` / `UpdateOptions`.
#[derive(Clone, Default)]
pub struct PublishOptions {
    pub authorize: Option<Authorize>,
    /// The files are the whole artifact, so the ones a read leaves out aren't kept (updates only).
    pub complete: bool,
}

/// Where a provider runs its calls: the app and the location key.
pub struct Cx<'a> {
    pub app: &'a App,
    pub key: &'a str,
}

/// A provider's functions (`ArtifactProviderDefinition`'s `destination`, `create`, `update`, `read?`, `delete`).
#[async_trait]
pub trait Host: Send + Sync {
    /// Where publishing would go right now, with no side effects and no secrets.
    async fn destination(&self, cx: &Cx<'_>, target: &ArtifactTarget) -> Result<String, ProviderFailure>;
    async fn create(&self, cx: &Cx<'_>, input: &PublishInput) -> Result<Published, ProviderFailure>;
    async fn update(&self, cx: &Cx<'_>, id: &str, input: &PublishInput) -> Result<Published, ProviderFailure>;
    /// Whether it reads live files (a host others edit too); without, reads use the snapshot.
    fn reads(&self) -> bool {
        false
    }
    async fn read(&self, _cx: &Cx<'_>, _id: &str, _receipt: Option<&Value>) -> Result<Files, ProviderFailure> {
        Err(ProviderFailure::Defect("read is not a function".into()))
    }
    async fn delete(&self, cx: &Cx<'_>, id: &str, receipt: Option<&Value>) -> Result<(), ProviderFailure>;
}

/// A registered provider: its description and functions.
#[derive(Clone)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub capabilities: Vec<String>,
    /// `audiences` and `defaultAudience`: who can open what it publishes. A plugin provider that declares none is
    /// taken as publishing publicly.
    pub audiences: Vec<String>,
    pub default_audience: String,
    pub prompt: String,
    pub host: Arc<dyn Host>,
    /// A plugin's provider (its functions are handles in the sidecar), not one of this server's.
    plugin: bool,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("capabilities", &self.capabilities)
            .field("audiences", &self.audiences)
            .field("default_audience", &self.default_audience)
            .finish()
    }
}

/// The local provider: this server serves the snapshot, so publishing locally has nothing more to do.
struct LocalHost;

#[async_trait]
impl Host for LocalHost {
    async fn destination(&self, _cx: &Cx<'_>, _target: &ArtifactTarget) -> Result<String, ProviderFailure> {
        Ok(LOCAL.into())
    }
    async fn create(&self, _cx: &Cx<'_>, input: &PublishInput) -> Result<Published, ProviderFailure> {
        Ok(Published { url: Some(view_url(&input.id)), receipt: None })
    }
    async fn update(&self, _cx: &Cx<'_>, id: &str, _input: &PublishInput) -> Result<Published, ProviderFailure> {
        Ok(Published { url: Some(view_url(id)), receipt: None })
    }
    async fn delete(&self, _cx: &Cx<'_>, _id: &str, _receipt: Option<&Value>) -> Result<(), ProviderFailure> {
        Ok(())
    }
}

/// A plugin's provider: its functions are handles the sidecar wraps (`domains.ts`), answering `{ ok }` or
/// `{ error: message | null }`.
struct PluginHost {
    destination: String,
    create: String,
    update: String,
    read: Option<String>,
    delete: String,
}

impl PluginHost {
    async fn call(&self, cx: &Cx<'_>, handle: &str, args: Vec<Value>) -> Result<Value, ProviderFailure> {
        let out = cx.app.plugins.call_handle(cx.key, handle, args).await.map_err(|e| ProviderFailure::Defect(e.message))?;
        if let Some(ok) = out.get("ok") {
            return Ok(ok.clone());
        }
        if let Some(error) = out.get("error") {
            return Err(ProviderFailure::Failed(error.as_str().map(str::to_string)));
        }
        Err(ProviderFailure::Defect("artifact provider returned no result".into()))
    }

    fn published(value: Value) -> Published {
        Published {
            url: value.get("url").and_then(Value::as_str).map(str::to_string),
            receipt: value.get("receipt").filter(|r| !r.is_null()).cloned(),
        }
    }
}

#[async_trait]
impl Host for PluginHost {
    async fn destination(&self, cx: &Cx<'_>, target: &ArtifactTarget) -> Result<String, ProviderFailure> {
        let mut wire = Map::new();
        wire.insert("id".into(), json!(target.id));
        wire.insert("title".into(), json!(target.title));
        if let Some(receipt) = &target.receipt {
            wire.insert("receipt".into(), receipt.clone());
        }
        let out = self.call(cx, &self.destination, vec![Value::Object(wire)]).await?;
        match out {
            Value::String(s) => Ok(s),
            other => Ok(js_string(&other)),
        }
    }
    async fn create(&self, cx: &Cx<'_>, input: &PublishInput) -> Result<Published, ProviderFailure> {
        self.call(cx, &self.create, vec![input.to_wire(false)]).await.map(Self::published)
    }
    async fn update(&self, cx: &Cx<'_>, id: &str, input: &PublishInput) -> Result<Published, ProviderFailure> {
        self.call(cx, &self.update, vec![json!(id), input.to_wire(true)]).await.map(Self::published)
    }
    fn reads(&self) -> bool {
        self.read.is_some()
    }
    async fn read(&self, cx: &Cx<'_>, id: &str, receipt: Option<&Value>) -> Result<Files, ProviderFailure> {
        let Some(handle) = &self.read else { return Err(ProviderFailure::Defect("read is not a function".into())) };
        let out = self.call(cx, handle, vec![json!(id), receipt.cloned().unwrap_or(Value::Null)]).await?;
        Ok(js_entries(out.as_object().into_iter().flatten().map(|(k, v)| {
            let bytes = v.as_str().and_then(|s| STANDARD.decode(s).ok()).unwrap_or_default();
            (k.clone(), bytes)
        })))
    }
    async fn delete(&self, cx: &Cx<'_>, id: &str, receipt: Option<&Value>) -> Result<(), ProviderFailure> {
        self.call(cx, &self.delete, vec![json!(id), receipt.cloned().unwrap_or(Value::Null)]).await.map(|_| ())
    }
}

/// `String(value)` for a non-string destination.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn is_visibility(s: &str) -> bool {
    matches!(s, "local" | "private" | "public")
}

impl Provider {
    fn local() -> Self {
        Provider {
            id: LOCAL.into(),
            name: LOCAL_NAME.into(),
            capabilities: vec!["static".into()],
            audiences: vec!["local".into()],
            default_audience: "local".into(),
            prompt: LOCAL_PROMPT.into(),
            host: Arc::new(LocalHost),
            plugin: false,
        }
    }

    /// The OpenCode Console plugin's provider (`opencode-artifacts.ts`), offered with `prompt`.
    fn console(prompt: String) -> Self {
        Provider {
            id: crate::console_artifacts::PROVIDER_ID.into(),
            name: crate::console_artifacts::NAME.into(),
            capabilities: vec!["static".into()],
            audiences: vec!["private".into()],
            default_audience: "private".into(),
            prompt,
            host: Arc::new(crate::console_artifacts::ConsoleHost),
            plugin: false,
        }
    }

    /// A provider of this server's (no plugin), for [`transform`].
    pub fn native(
        id: impl Into<String>,
        name: impl Into<String>,
        capabilities: &[&str],
        audiences: &[&str],
        default_audience: &str,
        prompt: impl Into<String>,
        host: Arc<dyn Host>,
    ) -> Self {
        Provider {
            id: id.into(),
            name: name.into(),
            capabilities: capabilities.iter().map(|s| s.to_string()).collect(),
            audiences: audiences.iter().map(|s| s.to_string()).collect(),
            default_audience: default_audience.into(),
            prompt: prompt.into(),
            host,
            plugin: false,
        }
    }

    fn reads(&self) -> bool {
        self.host.reads()
    }

    /// How a provider of this server's crosses to the plugins: its description, `native: true`, no functions.
    fn native_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "capabilities": self.capabilities,
            "audiences": self.audiences,
            "defaultAudience": self.default_audience,
            "prompt": self.prompt,
            "native": true,
        })
    }

    /// A plugin's provider from the transform's answer, or `None` when a function it needs is missing.
    fn from_json(value: &Value) -> Option<Self> {
        let id = value.get("id")?.as_str()?.to_string();
        let name = value.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
        let capabilities = value
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|c| c.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let visibility = |v: &Value| v.as_str().filter(|s| is_visibility(s)).map(String::from);
        let audiences: Vec<String> =
            value.get("audiences").and_then(Value::as_array).map(|a| a.iter().filter_map(visibility).collect()).unwrap_or_default();
        let (audiences, default_audience) = match value.get("defaultAudience").and_then(visibility) {
            Some(d) if !audiences.is_empty() => (audiences, d),
            _ => (vec!["public".to_string()], "public".to_string()),
        };
        let prompt = value.get("prompt").and_then(Value::as_str).unwrap_or_default().to_string();
        let handle = |k: &str| value.get(k).and_then(oc_plugin::protocol::function_handle).map(str::to_string);
        let host = PluginHost {
            // A provider through 2.4.5's Promise adapter has none; calling it fails as upstream's would.
            destination: handle("destination").unwrap_or_default(),
            create: handle("create")?,
            update: handle("update")?,
            read: handle("read"),
            delete: handle("delete")?,
        };
        Some(Provider { id, name, capabilities, audiences, default_audience, prompt, host: Arc::new(host), plugin: true })
    }

    /// Whether this is one of this server's own providers rather than a plugin's.
    pub fn is_native(&self) -> bool {
        !self.plugin
    }
}

/// `Artifact.Editor`: what a transform may change.
pub struct Editor<'a> {
    providers: &'a mut Providers,
}

impl Editor<'_> {
    /// This server's own provider is never replaced, so a plugin can't publish past it without asking. Another with
    /// the same ID takes its place.
    pub fn add(&mut self, provider: Provider) {
        if provider.id == LOCAL {
            return;
        }
        match self.providers.list.iter_mut().find(|p| p.id == provider.id) {
            Some(slot) => *slot = provider,
            None => self.providers.list.push(provider),
        }
    }

    pub fn remove(&mut self, id: &str) {
        if id == LOCAL {
            return;
        }
        self.providers.list.retain(|p| p.id != id);
        if self.providers.selection.as_deref() == Some(id) {
            self.providers.selection = None;
        }
    }

    pub fn default_get(&self) -> Option<&str> {
        self.providers.selection.as_deref()
    }

    pub fn default_set(&mut self, id: Option<&str>) {
        self.providers.selection = id.map(str::to_string);
    }
}

type Transform = Arc<dyn Fn(&mut Editor<'_>) + Send + Sync>;

static TRANSFORMS: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<String, Vec<Transform>>>> =
    std::sync::LazyLock::new(Default::default);

/// `Artifact.transform` for this server's own code: changes location `key`'s providers after the built-in ones and
/// before the plugins' transforms, until [`clear_transforms`]. Embedders and tests register providers this way.
pub fn transform(key: &str, edit: impl Fn(&mut Editor<'_>) + Send + Sync + 'static) {
    TRANSFORMS.lock().entry(key.to_string()).or_default().push(Arc::new(edit));
}

/// Drops the transforms [`transform`] registered at location `key`.
pub fn clear_transforms(key: &str) {
    TRANSFORMS.lock().remove(key);
}

/// The provider registry of a location (`State<Data>`): providers in registration order, `local` first.
#[derive(Debug, Clone)]
pub struct Providers {
    pub list: Vec<Provider>,
    pub selection: Option<String>,
}

impl Default for Providers {
    fn default() -> Self {
        Providers { list: vec![Provider::local()], selection: None }
    }
}

impl Providers {
    pub fn get(&self, id: &str) -> Option<&Provider> {
        self.list.iter().find(|p| p.id == id)
    }

    /// `activeDefaultID`: the selection while it names a provider, else `local`.
    pub fn default_id(&self) -> &str {
        match &self.selection {
            Some(s) if self.get(s).is_some() => s,
            _ => LOCAL,
        }
    }

    /// `snapshotProviders`: what `artifact.updated` compares, sorted by id.
    pub fn snapshot(&self) -> Value {
        let mut list: Vec<&Provider> = self.list.iter().collect();
        list.sort_by(|a, b| locale_compare(&a.id, &b.id));
        Value::Array(
            list.into_iter()
                .map(|p| {
                    let mut m = Map::new();
                    m.insert("id".into(), json!(p.id));
                    m.insert("name".into(), json!(p.name));
                    m.insert("capabilities".into(), json!(p.capabilities));
                    m.insert("audiences".into(), json!(p.audiences));
                    if let Some(s) = &self.selection {
                        m.insert("selection".into(), json!(s));
                    }
                    Value::Object(m)
                })
                .collect(),
        )
    }

    /// `prompts()`: the default provider and the others sorted by name.
    pub fn prompts(&self) -> (Provider, Vec<Provider>) {
        let default = self.get(self.default_id()).cloned().unwrap_or_else(Provider::local);
        let mut others: Vec<Provider> = self.list.iter().filter(|p| p.id != default.id).cloned().collect();
        others.sort_by(|a, b| locale_compare(&a.name, &b.name));
        (default, others)
    }
}

fn locale_compare(a: &str, b: &str) -> Ordering {
    oc_schema::collate::locale_compare(a, b)
}

/// The providers of location `key`: the local one, the OpenCode Console plugin's `console` provider (the default)
/// while the Console offers it, what [`transform`] made of them, then what plugin `artifact` transforms make of
/// them.
pub async fn providers(plugins: &crate::plugins::Plugins, key: &str) -> Providers {
    let mut native = Providers::default();
    if plugins.builtin_enabled(key, crate::console_config::PLUGIN_ID)
        && let Some(prompt) = crate::console_artifacts::offered(key)
    {
        native.list.push(Provider::console(prompt));
        native.selection = Some(crate::console_artifacts::PROVIDER_ID.into());
    }
    let edits: Vec<Transform> = TRANSFORMS.lock().get(key).cloned().unwrap_or_default();
    for edit in edits {
        edit(&mut Editor { providers: &mut native });
    }
    if !plugins.transforms(key, DOMAIN) {
        return native;
    }
    let mut input = json!({ "providers": native.list.iter().map(Provider::native_json).collect::<Vec<_>>() });
    if let Some(selection) = &native.selection {
        input["selection"] = json!(selection);
    }
    let out = plugins.transform(key, DOMAIN, input).await;
    let mut list: Vec<Provider> = Vec::new();
    for item in out.get("providers").and_then(Value::as_array).into_iter().flatten() {
        let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let provider = if item.get("native").and_then(Value::as_bool) == Some(true) {
            native.get(id).cloned()
        } else if id == LOCAL {
            // This server's own provider is never replaced.
            native.get(LOCAL).cloned()
        } else {
            Provider::from_json(item)
        };
        if let Some(provider) = provider
            && !list.iter().any(|p| p.id == provider.id)
        {
            list.push(provider);
        }
    }
    let selection = out.get("selection").and_then(Value::as_str).map(str::to_string);
    if !list.iter().any(|p| p.id == LOCAL) {
        list.insert(0, Provider::local());
    }
    Providers { list, selection }
}

/// The `create_description` of `artifact_create` (`renderCreateDescription`).
pub fn create_description(providers: &Providers) -> String {
    let (default, others) = providers.prompts();
    let describe = |p: &Provider| format!("{} [{}; {}]", p.id, p.capabilities.join(", "), p.audiences.join(", "));
    let mut lines = vec![
        "Publish a new artifact to the default artifact provider or a named override.".to_string(),
        format!("Default provider ({}): {}", describe(&default), default.prompt),
    ];
    if !others.is_empty() {
        let list: Vec<String> = others.iter().map(describe).collect();
        lines.push(format!("Other active providers (pass provider to override): {}.", list.join(", ")));
    }
    lines.push(
        "Without artifact.json, every file is served as is. With it, only the assets folder is public: {\"assets\": \"dist\", \"spa\": true, \"server\": \"server.js\", \"bindings\": [{\"name\": \"DB\", \"kind\": \"sqlite\" | \"kv\" | \"blob\", \"migrations\": [\"migrations\"]}], \"crons\": [{\"schedule\": \"0 * * * *\", \"path\": \"/tasks/hourly\"}]}. Every key is optional, but name assets, server, or both, and keep them, migrations and artifact.json apart. A provider refuses what its capabilities lack."
            .into(),
    );
    lines.join("\n")
}

// ---- service --------------------------------------------------------------------------------

/// A local file the view route serves.
#[derive(Debug, Clone)]
pub struct LocalFile {
    pub bytes: Vec<u8>,
    pub mime: String,
}

/// The artifact service of one location (`Artifact.Service` in its `Location` layer).
pub struct Service<'a> {
    pub app: &'a App,
    pub location: &'a Location,
}

/// `<data>/artifacts`.
pub fn root(app: &App) -> PathBuf {
    app.global.data.join("artifacts")
}

/// `Flag.enabled("artifacts")` for the location's config (2.2.7 flag registry).
pub fn enabled(location: &Location) -> bool {
    oc_config::flag::enabled(&location.entries, "artifacts")
}

/// `Artifact.locate`: the directory an artifact was created in, for routes without an explicit location.
pub fn locate(db: &oc_storage::Database, id: &str) -> Option<String> {
    db.artifact_locate(id).ok().flatten()
}

/// `Artifact.Content` as JSON: the info, the inlined files, the sizes of the rest, and where they came from.
fn content(info: &Info, files: &Files, entry: &str, live: bool) -> Value {
    let (inlined, omitted) = inline_files(files, entry);
    json!({
        "info": info,
        "files": Value::Object(js_entries(inlined.into_iter().map(|(k, v)| (k, Value::String(v)))).into_iter().collect()),
        "omitted": Value::Object(js_entries(omitted.into_iter().map(|(k, v)| (k, json!(v)))).into_iter().collect()),
        "source": if live { "live" } else { "snapshot" },
    })
}

impl<'a> Service<'a> {
    pub fn new(app: &'a App, location: &'a Location) -> Self {
        Service { app, location }
    }

    fn key(&self) -> &str {
        &self.location.key
    }

    fn cx(&self) -> Cx<'_> {
        Cx { app: self.app, key: &self.location.key }
    }

    fn project_id(&self) -> &str {
        &self.location.project.id
    }

    fn item_dir(&self, id: &str) -> PathBuf {
        root(self.app).join(id)
    }

    pub fn enabled(&self) -> bool {
        enabled(self.location)
    }

    fn require_enabled(&self) -> Result<(), Error> {
        if self.enabled() { Ok(()) } else { Err(Error::Disabled) }
    }

    pub async fn registry(&self) -> Providers {
        providers(&self.app.plugins, self.key()).await
    }

    fn check_session(&self, session_id: Option<&str>) -> Result<(), Error> {
        let Some(id) = session_id else { return Ok(()) };
        match self.app.db.session_get(id)? {
            Some(_) => Ok(()),
            None => Err(Error::SessionNotFound(id.to_string())),
        }
    }

    /// `providers()`: `[{id, name, capabilities, audiences, defaultAudience, default}]`, the default first, then by
    /// name.
    pub async fn providers(&self) -> Result<Vec<Value>, Error> {
        self.require_enabled()?;
        let registry = self.registry().await;
        let default = registry.default_id().to_string();
        let mut list: Vec<(bool, &Provider)> = registry.list.iter().map(|p| (p.id == default, p)).collect();
        list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| locale_compare(&a.1.name, &b.1.name)));
        Ok(list
            .into_iter()
            .map(|(d, p)| {
                json!({
                    "id": p.id,
                    "name": p.name,
                    "capabilities": p.capabilities,
                    "audiences": p.audiences,
                    "defaultAudience": p.default_audience,
                    "default": d,
                })
            })
            .collect())
    }

    /// `list({sessionID?, provider?})`: newest update first.
    pub fn list(&self, session_id: Option<&str>, provider: Option<&str>) -> Result<Vec<Info>, Error> {
        self.require_enabled()?;
        self.check_session(session_id)?;
        let rows = self.app.db.artifact_list(self.project_id(), session_id, provider)?;
        Ok(rows.into_iter().map(|r| Stored::of(r).info).collect())
    }

    fn load(&self, id: &str) -> Result<Option<Stored>, Error> {
        Ok(self.app.db.artifact_get(id, self.project_id())?.map(Stored::of))
    }

    /// `requireRecord`.
    fn require(&self, id: &str) -> Result<Stored, Error> {
        self.load(id)?.ok_or_else(|| Error::NotFound(id.to_string()))
    }

    fn resolve_provider(&self, registry: &Providers, requested: Option<&str>) -> Result<Provider, Error> {
        let target = requested.unwrap_or(registry.default_id());
        registry.get(target).cloned().ok_or_else(|| Error::ProviderNotFound(target.to_string()))
    }

    /// `destinationOf`: saved approvals match destinations as rules, so one with a wildcard would approve more than
    /// itself.
    async fn destination_of(&self, provider: &Provider, target: &ArtifactTarget) -> Result<String, Error> {
        let destination = provider.host.destination(&self.cx(), target).await.map_err(|f| f.into_error(&provider.id))?;
        if destination.contains(['*', '?']) {
            return Err(Error::Provider {
                provider_id: provider.id.clone(),
                message: Some(format!("Destination {destination} must not contain * or ?")),
            });
        }
        Ok(destination)
    }

    /// `requireDestination`: an artifact pinned elsewhere, such as another Console workspace or cloud account, is
    /// never changed or forgotten from here. One published before destinations were pinned takes the current one only
    /// once the provider reads it there.
    async fn require_destination(&self, provider: &Provider, existing: &Stored) -> Result<String, Error> {
        let destination = self.destination_of(provider, &existing.target()).await?;
        if existing.destination.as_deref() == Some(destination.as_str()) {
            return Ok(destination);
        }
        let confirmed = existing.destination.is_none()
            && provider.reads()
            && provider.host.read(&self.cx(), &existing.info.id, existing.receipt.as_ref()).await.is_ok();
        if confirmed {
            return Ok(destination);
        }
        let id = &existing.info.id;
        Err(Error::invalid(
            match &existing.destination {
                None => format!("Provider {} couldn't confirm artifact {id} at {destination}, so it isn't changed or deleted there.", provider.id),
                Some(pinned) => format!(
                    "Artifact {id} was published to {pinned}, but provider {} now publishes to {destination}. Switch back to change or delete it.",
                    provider.id
                ),
            },
            "provider",
        ))
    }

    /// `requireSupport`: checked before any prompt or upload, so a provider never publishes what it can't serve to
    /// whom it can't. The providers it suggests need the same audience only when one was chosen.
    fn require_support(registry: &Providers, provider: &Provider, needs: &[String], visibility: &str, chosen: Option<&str>) -> Result<(), Error> {
        let fits = |item: &Provider, audience: Option<&str>| {
            audience.is_none_or(|a| item.audiences.iter().any(|x| x == a)) && needs.iter().all(|n| item.capabilities.contains(n))
        };
        if fits(provider, Some(visibility)) {
            return Ok(());
        }
        let mut lacks: Vec<String> = needs.iter().filter(|n| !provider.capabilities.contains(n)).cloned().collect();
        if !provider.audiences.iter().any(|a| a == visibility) {
            lacks.push(format!("{visibility} artifacts"));
        }
        let capable: Vec<&str> = registry.list.iter().filter(|item| fits(item, chosen)).map(|item| item.id.as_str()).collect();
        let suggestion = if capable.is_empty() {
            "No active provider can.".to_string()
        } else {
            format!("Active providers that can: {}.", capable.join(", "))
        };
        Err(Error::invalid(
            format!("Provider {} can't publish this artifact: it doesn't support {}. {suggestion}", provider.id, lacks.join(", ")),
            "provider",
        ))
    }

    /// The snapshot: the last published files of every artifact, whatever its provider.
    fn save_snapshot(&self, id: &str, files: &Files) -> Result<(), Error> {
        let lock = write_lock(id);
        let _held = lock.lock();
        replace_directory_files(&self.item_dir(id), files).map_err(|e| Error::Defect(e.to_string()))
    }

    fn read_snapshot(&self, id: &str) -> Files {
        let lock = write_lock(id);
        let _held = lock.lock();
        read_directory_files(&self.item_dir(id))
    }

    pub async fn create(&self, input: CreateInput) -> Result<Info, Error> {
        self.create_with(input, PublishOptions::default()).await
    }

    pub async fn create_with(&self, input: CreateInput, options: PublishOptions) -> Result<Info, Error> {
        self.require_enabled()?;
        self.check_session(input.session_id.as_deref())?;
        let title = js_trim(&input.title).to_string();
        if title.is_empty() {
            return Err(Error::invalid("Artifact title must not be empty", "title"));
        }
        let bundle = read_bundle(&normalize_files(input.files)?, input.entry.as_deref(), None)?;
        let registry = self.registry().await;
        let provider = self.resolve_provider(&registry, input.provider.as_deref())?;
        let visibility = input.visibility.clone().unwrap_or_else(|| provider.default_audience.clone());
        Self::require_support(&registry, &provider, &bundle.needs, &visibility, input.visibility.as_deref())?;
        let id = oc_schema::id::ascending("art");
        let destination = self.destination_of(&provider, &ArtifactTarget { id: id.clone(), title: title.clone(), receipt: None }).await?;
        if provider.id != LOCAL
            && let Some(authorize) = &options.authorize
        {
            authorize(Target { provider: provider.id.clone(), destination: destination.clone(), visibility: visibility.clone() })
                .await
                .map_err(Error::Permission)?;
        }
        let now = oc_schema::id::now_ms() as f64;
        let publish = bundle.input(&id, &title, &visibility, &destination, None, input.session_id.clone());
        let created = provider.host.create(&self.cx(), &publish).await.map_err(|f| f.into_error(&provider.id))?;
        self.save_snapshot(&id, &bundle.published)?;
        let stored = Stored {
            info: Info {
                id: id.clone(),
                provider: provider.id.clone(),
                session_id: input.session_id.clone(),
                title,
                entry: bundle.entry.clone(),
                url: created.url.unwrap_or_else(|| view_url(&id)),
                visibility: Some(visibility),
                time: Time { created: now, updated: now },
            },
            directory: self.key().to_string(),
            project_id: self.project_id().to_string(),
            destination: Some(destination),
            manifest: bundle.manifest.clone(),
            receipt: created.receipt,
        };
        self.app.db.artifact_insert(&stored.row())?;
        Ok(stored.info)
    }

    pub fn info(&self, id: &str) -> Result<Info, Error> {
        self.require_enabled()?;
        Ok(self.require(id)?.info)
    }

    /// `get(id)`: metadata and file contents (`Artifact.Content`), read live from a provider that reads while the
    /// artifact is still where it was pinned, else from the snapshot.
    pub async fn get(&self, id: &str) -> Result<Value, Error> {
        self.require_enabled()?;
        let existing = self.require(id)?;
        let registry = self.registry().await;
        let provider = registry.get(&existing.info.provider).cloned();
        // A live copy pinned elsewhere is another artifact, so read the snapshot instead.
        let mut live = None;
        if let Some(provider) = provider.filter(|p| p.reads()) {
            let here = match &existing.destination {
                None => true,
                Some(pinned) => *pinned == self.destination_of(&provider, &existing.target()).await?,
            };
            if here {
                live = Some(provider);
            }
        }
        // An artifact migrated from KV has no snapshot unless its provider was local.
        if live.is_none() && std::fs::metadata(self.item_dir(id)).is_err() {
            return Err(Error::ProviderNotFound(existing.info.provider.clone()));
        }
        let snapshot = self.read_snapshot(id);
        let files = match &live {
            Some(provider) => {
                let read = provider
                    .host
                    .read(&self.cx(), id, existing.receipt.as_ref())
                    .await
                    .map_err(|f| f.into_error(&existing.info.provider))?;
                // A host serves only public assets, so the live copy replaces those and keeps artifact.json and server
                // files.
                let assets = existing.manifest.assets.as_deref();
                let has_manifest = snapshot.iter().any(|(k, _)| k == MANIFEST_FILE);
                let kept = snapshot.into_iter().filter(|(path, _)| has_manifest && assets.is_none_or(|a| !within(a, path)));
                let fresh = read.into_iter().map(|(path, bytes)| (assets.map_or(path.clone(), |a| format!("{a}/{path}")), bytes));
                let refreshed = js_entries(kept.chain(fresh));
                self.save_snapshot(id, &refreshed)?;
                refreshed
            }
            None => snapshot,
        };
        Ok(content(&existing.info, &files, &existing.snapshot_entry(), live.is_some()))
    }

    pub async fn update(&self, id: &str, input: UpdateInput) -> Result<Info, Error> {
        self.update_with(id, input, PublishOptions::default()).await
    }

    pub async fn update_with(&self, id: &str, input: UpdateInput, options: PublishOptions) -> Result<Info, Error> {
        self.require_enabled()?;
        self.check_session(input.session_id.as_deref())?;
        let existing = self.require(id)?;
        let title = match &input.title {
            None => existing.info.title.clone(),
            Some(t) => js_trim(t).to_string(),
        };
        if title.is_empty() {
            return Err(Error::invalid("Artifact title must not be empty", "title"));
        }
        let supplied = normalize_files(input.files)?;
        // Files a read leaves out (binary, or past its limits) can't be sent back, so they stay unless replaced. Only
        // public assets carry over, and only into the same layout, so a private file never becomes public.
        let previous = if options.complete { Vec::new() } else { self.read_snapshot(id) };
        let (_, omitted) = inline_files(&previous, &existing.snapshot_entry());
        let assets = existing.manifest.assets.clone();
        let had_manifest = previous.iter().any(|(k, _)| k == MANIFEST_FILE);
        let same_layout = match supplied.iter().find(|(k, _)| k == MANIFEST_FILE) {
            None => !had_manifest,
            Some((_, raw)) => had_manifest && assets.is_some() && read_manifest(raw)?.assets == assets,
        };
        let carried = previous.into_iter().filter(|(path, _)| {
            same_layout
                && omitted.iter().any(|(k, _)| k == path)
                && assets.as_deref().is_none_or(|a| path.starts_with(&format!("{a}/")))
        });
        let files = js_entries(carried.chain(supplied));
        let bundle = read_bundle(&files, input.entry.as_deref(), Some(&existing.info.entry))?;
        let registry = self.registry().await;
        let provider = self.resolve_provider(&registry, Some(&existing.info.provider))?;
        // Only a create picks the audience, so an update never publishes wider than the artifact was.
        let visibility = existing.info.visibility.clone().unwrap_or_else(|| provider.default_audience.clone());
        Self::require_support(&registry, &provider, &bundle.needs, &visibility, Some(&visibility))?;
        let destination = self.require_destination(&provider, &existing).await?;
        if provider.id != LOCAL
            && let Some(authorize) = &options.authorize
        {
            authorize(Target { provider: provider.id.clone(), destination: destination.clone(), visibility: visibility.clone() })
                .await
                .map_err(Error::Permission)?;
        }
        let now = oc_schema::id::now_ms() as f64;
        let session_id = input.session_id.clone().or(existing.info.session_id.clone());
        let publish = bundle.input(id, &title, &visibility, &destination, existing.receipt.clone(), session_id.clone());
        let updated = provider.host.update(&self.cx(), id, &publish).await.map_err(|f| f.into_error(&provider.id))?;
        self.save_snapshot(id, &bundle.published)?;
        let stored = Stored {
            info: Info {
                id: id.to_string(),
                provider: existing.info.provider.clone(),
                session_id,
                title,
                entry: bundle.entry.clone(),
                url: updated.url.unwrap_or(existing.info.url.clone()),
                visibility: Some(visibility),
                time: Time { created: existing.info.time.created, updated: now },
            },
            directory: existing.directory,
            project_id: existing.project_id,
            destination: Some(destination),
            manifest: bundle.manifest.clone(),
            receipt: updated.receipt.or(existing.receipt),
        };
        self.app.db.artifact_update(&stored.row())?;
        Ok(stored.info)
    }

    /// `remove(id)`: keeps the record unless its host deleted the artifact, so it is never lost while the host still
    /// serves it.
    pub async fn remove(&self, id: &str) -> Result<(), Error> {
        self.require_enabled()?;
        let existing = self.require(id)?;
        let registry = self.registry().await;
        let provider = self.resolve_provider(&registry, Some(&existing.info.provider))?;
        self.require_destination(&provider, &existing).await?;
        provider.host.delete(&self.cx(), id, existing.receipt.as_ref()).await.map_err(|f| f.into_error(&provider.id))?;
        {
            let lock = write_lock(id);
            let _held = lock.lock();
            let _ = std::fs::remove_dir_all(self.item_dir(id));
        }
        self.app.db.artifact_delete(id)?;
        Ok(())
    }

    /// `readLocalFile(id, subpath?)`: a file of a local artifact (its entry without a subpath), from its assets folder.
    pub fn read_local_file(&self, id: &str, subpath: Option<&str>) -> Result<LocalFile, Error> {
        self.require_enabled()?;
        let existing = self.require(id)?;
        if existing.info.provider != LOCAL {
            return Err(Error::invalid(
                format!("Artifact {id} is hosted by provider \"{}\", not the local server", existing.info.provider),
                "artifactID",
            ));
        }
        let requested = match subpath {
            Some(s) if !js_trim(s).is_empty() => normalize_path(s)?,
            _ => existing.info.entry.clone(),
        };
        let mut target = self.item_dir(id);
        for part in existing.manifest.assets.iter().flat_map(|a| a.split('/')).chain(requested.split('/')) {
            target.push(part);
        }
        if !std::fs::metadata(&target).is_ok_and(|m| m.is_file()) {
            return Err(Error::FileMissing { artifact_id: id.to_string(), path: requested });
        }
        let bytes = std::fs::read(&target).map_err(|e| Error::Defect(e.to_string()))?;
        let mime = detect_file_mime(&requested, &bytes);
        Ok(LocalFile { bytes, mime })
    }
}

// ---- bundles --------------------------------------------------------------------------------

/// What a provider gets, the capabilities it needs, and the files saved as the snapshot (`bundle`).
#[derive(Debug, Clone)]
struct Bundle {
    entry: String,
    manifest: Manifest,
    assets: Files,
    server_files: Files,
    needs: Vec<String>,
    published: Files,
}

impl Bundle {
    fn new(assets: Files, entry: String, manifest: Manifest, server_files: Files, published: Files) -> Bundle {
        let mut needs: Vec<String> = Vec::new();
        let mut need = |n: &str| {
            if !needs.iter().any(|x| x == n) {
                needs.push(n.to_string());
            }
        };
        if !assets.is_empty() {
            need("static");
        }
        if manifest.spa {
            need("spa");
        }
        if manifest.server.is_some() {
            need("server-code");
        }
        for binding in &manifest.bindings {
            need(&binding.kind);
        }
        if !manifest.crons.is_empty() {
            need("cron");
        }
        Bundle { entry, manifest, assets, server_files, needs, published }
    }

    fn input(&self, id: &str, title: &str, visibility: &str, destination: &str, receipt: Option<Value>, session_id: Option<String>) -> PublishInput {
        PublishInput {
            id: id.to_string(),
            title: title.to_string(),
            entry: self.entry.clone(),
            visibility: visibility.to_string(),
            destination: destination.to_string(),
            manifest: self.manifest.clone(),
            assets: self.assets.iter().map(|(path, bytes)| (path.clone(), bytes.clone(), detect_file_mime(path, bytes))).collect(),
            server_files: self.server_files.clone(),
            receipt,
            session_id,
        }
    }
}

/// `within(root, path)`.
fn within(root: &str, path: &str) -> bool {
    path == root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'))
}

fn invalid_files(reason: impl Into<String>) -> Error {
    Error::invalid(reason, "files")
}

/// A read `artifact.json`: what it declares, and the paths it names, normalized.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadManifest {
    pub declared: Manifest,
    pub assets: Option<String>,
    pub server: Option<String>,
    pub migrations: Vec<String>,
}

/// `readManifest`: an artifact.json and the paths it declares: its assets folder, server bundle and migration folders.
pub fn read_manifest(raw: &[u8]) -> Result<ReadManifest, Error> {
    let declared = decode_manifest(&decode_text(raw)).map_err(|m| invalid_files(format!("Invalid artifact.json: {m}")))?;
    let assets = declared.assets.as_deref().map(normalize_path).transpose()?;
    let server = declared.server.as_deref().map(normalize_path).transpose()?;
    let mut migrations = Vec::new();
    for binding in &declared.bindings {
        for folder in binding.migrations.iter().flatten() {
            migrations.push(normalize_path(folder)?);
        }
    }
    Ok(ReadManifest { declared, assets, server, migrations })
}

/// `Schema.decodeUnknown(Schema.fromJsonString(ManifestFile))` with Effect's first issue as the message.
fn decode_manifest(text: &str) -> Result<Manifest, String> {
    let value: Value = serde_json::from_str(text).map_err(|_| "Expected a valid JSON string".to_string())?;
    let at = |message: &str, path: &[Value]| {
        let path: String = path
            .iter()
            .map(|p| match p {
                Value::String(s) => format!("[{}]", Value::String(s.clone())),
                other => format!("[{other}]"),
            })
            .collect();
        format!("{message}\n  at {path}")
    };
    let Value::Object(top) = &value else { return Err("Expected object".into()) };
    let optional_string = |key: &str| -> Result<Option<String>, String> {
        match top.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(at("Expected string | undefined", &[json!(key)])),
        }
    };
    let assets = optional_string("assets")?;
    let server = optional_string("server")?;
    let spa = match top.get("spa") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(at("Expected boolean | undefined", &[json!("spa")])),
    };
    let array = |key: &str| -> Result<Vec<Value>, String> {
        match top.get(key) {
            None => Ok(vec![]),
            Some(Value::Array(a)) => Ok(a.clone()),
            Some(_) => Err(at("Expected array | undefined", &[json!(key)])),
        }
    };
    let mut bindings = Vec::new();
    for (i, item) in array("bindings")?.iter().enumerate() {
        let Value::Object(o) = item else { return Err(at("Expected Artifact.Binding", &[json!("bindings"), json!(i)])) };
        let path = |key: &str| vec![json!("bindings"), json!(i), json!(key)];
        let name = match o.get("name") {
            None => return Err(at("Missing key", &path("name"))),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(at("Expected string", &path("name"))),
        };
        let kind = match o.get("kind") {
            None => return Err(at("Missing key", &path("kind"))),
            Some(Value::String(s)) if matches!(s.as_str(), "sqlite" | "kv" | "blob") => s.clone(),
            Some(_) => return Err(at("Expected \"sqlite\" | \"kv\" | \"blob\"", &path("kind"))),
        };
        let migrations = match o.get("migrations") {
            None => None,
            Some(Value::Array(list)) => {
                let mut out = Vec::new();
                for (j, folder) in list.iter().enumerate() {
                    match folder {
                        Value::String(s) => out.push(s.clone()),
                        _ => {
                            let mut p = path("migrations");
                            p.push(json!(j));
                            return Err(at("Expected string", &p));
                        }
                    }
                }
                Some(out)
            }
            Some(_) => return Err(at("Expected array", &path("migrations"))),
        };
        bindings.push(Binding { name, kind, migrations });
    }
    let mut crons = Vec::new();
    for (i, item) in array("crons")?.iter().enumerate() {
        let Value::Object(o) = item else { return Err(at("Expected Artifact.Cron", &[json!("crons"), json!(i)])) };
        let path = |key: &str| vec![json!("crons"), json!(i), json!(key)];
        let schedule = match o.get("schedule") {
            None => return Err(at("Missing key", &path("schedule"))),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(at("Expected string", &path("schedule"))),
        };
        let path_value = match o.get("path") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(at("Expected string", &path("path"))),
        };
        crons.push(Cron { schedule, path: path_value });
    }
    Ok(Manifest { assets, spa, server, bindings, crons })
}

/// `readBundle`: splits published files into what a provider serves and runs. Without `artifact.json` every file is
/// a public asset. With it, only the `assets` folder is public, the server bundle and migrations go to the provider
/// privately, and every other file stays here.
fn read_bundle(files: &Files, requested: Option<&str>, previous: Option<&str>) -> Result<Bundle, Error> {
    let has = |files: &Files, k: &str| files.iter().any(|(f, _)| f == k);
    let Some((_, raw)) = files.iter().find(|(k, _)| k == MANIFEST_FILE) else {
        let keep = previous.filter(|p| has(files, p));
        let entry = resolve_entry(files, requested.or(keep))?;
        return Ok(Bundle::new(files.clone(), entry, Manifest::default(), vec![], files.clone()));
    };
    let ReadManifest { declared, assets, server, migrations } = read_manifest(raw)?;
    if assets.is_none() && server.is_none() {
        return Err(invalid_files("artifact.json must name an assets folder, a server bundle, or both"));
    }
    if server.is_none() && (!declared.bindings.is_empty() || !declared.crons.is_empty()) {
        return Err(invalid_files("artifact.json's bindings and crons need a server bundle"));
    }
    let roots: Vec<String> =
        assets.iter().cloned().chain(server.iter().cloned()).chain(migrations.iter().cloned()).chain([MANIFEST_FILE.to_string()]).collect();
    for (index, a) in roots.iter().enumerate() {
        if let Some(b) = roots[index + 1..].iter().find(|b| within(a, b) || within(b, a)) {
            return Err(invalid_files(format!("artifact.json's {a} and {b} overlap; keep assets, server and migrations apart")));
        }
    }
    let asset_files: Files = match &assets {
        Some(folder) => {
            let prefix = format!("{folder}/");
            files.iter().filter_map(|(path, bytes)| path.strip_prefix(&prefix).map(|rest| (rest.to_string(), bytes.clone()))).collect()
        }
        None => vec![],
    };
    if let Some(folder) = &assets
        && asset_files.is_empty()
    {
        return Err(invalid_files(format!("artifact.json's assets folder {folder} has no files")));
    }
    if let Some(bundle) = &server
        && !has(files, bundle)
    {
        return Err(invalid_files(format!("artifact.json's server bundle {bundle} is missing")));
    }
    if let Some(empty) = migrations.iter().find(|root| !files.iter().any(|(path, _)| path.starts_with(&format!("{root}/")))) {
        return Err(invalid_files(format!("artifact.json's migrations folder {empty} has no files")));
    }
    let private_roots: Vec<&String> = server.iter().chain(migrations.iter()).collect();
    let server_files: Files = files.iter().filter(|(path, _)| private_roots.iter().any(|root| within(root, path))).cloned().collect();
    let spa = declared.spa;
    if spa && !has(&asset_files, "index.html") {
        return Err(invalid_files(format!("A single-page app needs {}/index.html", assets.as_deref().unwrap_or("its assets folder"))));
    }
    let entry = if spa {
        "index.html".to_string()
    } else if assets.is_none() {
        server.clone().unwrap_or_else(|| MANIFEST_FILE.to_string())
    } else {
        let keep = previous.filter(|p| has(&asset_files, p));
        resolve_entry(&asset_files, requested.or(keep))?
    };
    let manifest = Manifest { assets: assets.clone(), spa, server: server.clone(), bindings: declared.bindings, crons: declared.crons };
    let published: Files = files
        .iter()
        .filter(|(path, _)| {
            path == MANIFEST_FILE || assets.as_deref().is_some_and(|a| within(a, path)) || server_files.iter().any(|(k, _)| k == path)
        })
        .cloned()
        .collect();
    Ok(Bundle::new(asset_files, entry, manifest, server_files, published))
}

/// `inlineFiles`: inlines UTF-8 text up to 64 KiB a file and 256 KiB in all, entry first, and lists the size of the
/// rest.
fn inline_files(files: &Files, entry: &str) -> (Vec<(String, String)>, Vec<(String, usize)>) {
    let mut sorted: Vec<&(String, Vec<u8>)> = files.iter().collect();
    sorted.sort_by(|(a, _), (b, _)| (b == entry).cmp(&(a == entry)).then_with(|| locale_compare(a, b)));
    let mut inlined = Vec::new();
    let mut omitted = Vec::new();
    let mut total = 0usize;
    for (path, bytes) in sorted {
        if bytes.len() > 64 * 1024 || total + bytes.len() > 256 * 1024 || std::str::from_utf8(bytes).is_err() {
            omitted.push((path.clone(), bytes.len()));
            continue;
        }
        inlined.push((path.clone(), decode_text(bytes)));
        total += bytes.len();
    }
    (inlined, omitted)
}

// ---- helpers --------------------------------------------------------------------------------

fn js_trim(s: &str) -> &str {
    oc_tools::util::js::trim(s)
}

/// `normalizePath`: forward slashes, no leading `./` or `/`, no empty, `.` or `..` segment.
pub fn normalize_path(raw: &str) -> Result<String, Error> {
    let replaced = raw.replace('\\', "/");
    let mut rest = replaced.as_str();
    while let Some(r) = rest.strip_prefix("./") {
        rest = r;
    }
    let trimmed = rest.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(Error::invalid(format!("Invalid artifact file path: {}", oc_tools::util::js::quote(raw)), "files"));
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return Err(Error::invalid(format!("Artifact file path must stay relative: {}", oc_tools::util::js::quote(raw)), "files"));
    }
    Ok(segments.join("/"))
}

/// `normalizeFiles`.
fn normalize_files(files: Files) -> Result<Files, Error> {
    if files.is_empty() {
        return Err(Error::invalid("Artifact must include at least one file", "files"));
    }
    let mut out: Files = Vec::with_capacity(files.len());
    for (raw, content) in files {
        out.push((normalize_path(&raw)?, content));
    }
    Ok(js_entries(out))
}

/// `resolveEntry`: the requested entry when it is one of the files, else `index.html`, `index.md`
/// or the only file.
fn resolve_entry(files: &Files, requested: Option<&str>) -> Result<String, Error> {
    let has = |k: &str| files.iter().any(|(f, _)| f == k);
    if let Some(requested) = requested {
        let clean = normalize_path(requested)?;
        if has(&clean) {
            return Ok(clean);
        }
        return Err(Error::invalid(format!("Entry file not found in files: {clean}"), "entry"));
    }
    if has("index.html") {
        return Ok("index.html".into());
    }
    if has("index.md") {
        return Ok("index.md".into());
    }
    if files.len() == 1 {
        return Ok(files[0].0.clone());
    }
    Err(Error::invalid("Include \"index.html\" or \"index.md\", or specify \"entry\" when publishing multiple files", "entry"))
}

/// `TextDecoder().decode`: lossy UTF-8 without a leading BOM.
fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// `detectFileMime`: the extension's type (text, JavaScript and JSON with `; charset=utf-8`), else
/// the sniffed one.
pub fn detect_file_mime(path: &str, bytes: &[u8]) -> String {
    match oc_tools::mime::lookup_str(path) {
        Some(mime) if mime.starts_with("text/") || mime == "application/javascript" || mime == "application/json" => {
            format!("{mime}; charset=utf-8")
        }
        Some(mime) => mime.to_string(),
        None => oc_tools::mime::detect(bytes).to_string(),
    }
}

/// The service is location-scoped while artifact directories are global, so one lock per artifact is shared by every
/// location in this process (`lockFor`). It serializes directory swaps so two writes cannot move the same directory out
/// from under each other; the work under it is synchronous.
fn write_lock(id: &str) -> std::sync::Arc<parking_lot::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<String, std::sync::Arc<parking_lot::Mutex<()>>>>> =
        std::sync::LazyLock::new(Default::default);
    LOCKS.lock().entry(id.to_string()).or_default().clone()
}

/// `replaceDirectoryFiles`: writes the files into a staging directory, then swaps it in for `base`.
fn replace_directory_files(base: &Path, files: &[(String, Vec<u8>)]) -> std::io::Result<()> {
    let parent = base.parent().unwrap_or(base);
    std::fs::create_dir_all(parent)?;
    let nonce = uuid::Uuid::new_v4();
    let name = base.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let staging = parent.join(format!("{name}.staging-{nonce}"));
    let backup = parent.join(format!("{name}.backup-{nonce}"));
    let result = (|| {
        std::fs::create_dir_all(&staging)?;
        for (rel, bytes) in files {
            let mut dest = staging.clone();
            for part in rel.split('/') {
                dest.push(part);
            }
            if let Some(dir) = dest.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&dest, bytes)?;
        }
        let existed = std::fs::symlink_metadata(base).is_ok();
        if existed {
            std::fs::rename(base, &backup)?;
        }
        if let Err(e) = std::fs::rename(&staging, base) {
            if existed {
                let _ = std::fs::rename(&backup, base);
            }
            return Err(e);
        }
        if existed {
            let _ = std::fs::remove_dir_all(&backup);
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result
}

/// `readDirectoryFiles`: every file under `base` keyed by its relative path. Upstream reads them
/// concurrently, so a directory's files arrive before its subdirectories' (breadth first, each
/// directory in the order the file system lists it). A missing directory has none.
fn read_directory_files(base: &Path) -> Files {
    let mut out = Vec::new();
    let mut level: Vec<(PathBuf, String)> = vec![(base.to_path_buf(), String::new())];
    while !level.is_empty() {
        let mut next = Vec::new();
        for (dir, prefix) in level {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_dir() {
                    next.push((entry.path(), rel));
                } else if kind.is_file()
                    && let Ok(bytes) = std::fs::read(entry.path())
                {
                    out.push((rel, bytes));
                }
            }
        }
        level = next;
    }
    js_entries(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths_like_upstream() {
        assert_eq!(normalize_path("./a/b.html").unwrap(), "a/b.html");
        assert_eq!(normalize_path("/x\\y.js").unwrap(), "x/y.js");
        assert_eq!(normalize_path("././/a").unwrap(), "a");
        assert_eq!(
            normalize_path("a/../b").unwrap_err().message(),
            "Artifact file path must stay relative: \"a/../b\""
        );
        assert_eq!(normalize_path("").unwrap_err().message(), "Invalid artifact file path: \"\"");
        assert_eq!(normalize_path("a//b").unwrap_err().message(), "Artifact file path must stay relative: \"a//b\"");
    }

    #[test]
    fn resolves_entries() {
        let files = |names: &[&str]| names.iter().map(|n| (n.to_string(), vec![])).collect::<Vec<_>>();
        assert_eq!(resolve_entry(&files(&["a.css", "index.html"]), None).unwrap(), "index.html");
        assert_eq!(resolve_entry(&files(&["index.md", "x"]), None).unwrap(), "index.md");
        assert_eq!(resolve_entry(&files(&["only.txt"]), None).unwrap(), "only.txt");
        assert_eq!(
            resolve_entry(&files(&["a", "b"]), None).unwrap_err().message(),
            "Include \"index.html\" or \"index.md\", or specify \"entry\" when publishing multiple files"
        );
        assert_eq!(
            resolve_entry(&files(&["a"]), Some("./b")).unwrap_err().message(),
            "Entry file not found in files: b"
        );
    }

    #[test]
    fn orders_keys_like_js_objects() {
        let entries = js_entries(vec![("b".to_string(), 1), ("2".to_string(), 2), ("a".to_string(), 3), ("1".to_string(), 4), ("b".to_string(), 5)]);
        let keys: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["1", "2", "b", "a"]);
        assert_eq!(entries[2].1, 5);
    }

    #[test]
    fn describes_create_with_other_providers() {
        let mut providers = Providers::default();
        providers.list.push(Provider::native("pages", "Pages", &["static", "server-code"], &["public"], "public", "Pages prompt.", Arc::new(LocalHost)));
        let manifest = "\nWithout artifact.json, every file is served as is.";
        let description = create_description(&providers);
        assert!(
            description.starts_with("Publish a new artifact to the default artifact provider or a named override.\nDefault provider (local [static; local]): Artifacts are served as HTML by this OpenCode server under a path of its own, so link assets relatively (./app.js, Vite's base: './'). Only people who can reach this server can open them.\nOther active providers (pass provider to override): pages [static, server-code; public]."),
            "{description}"
        );
        assert!(description.contains(manifest), "{description}");
        providers.selection = Some("pages".into());
        let description = create_description(&providers);
        assert!(description.contains("Default provider (pages [static, server-code; public]): Pages prompt."));
        assert!(description.contains("Other active providers (pass provider to override): local [static; local].\nWithout artifact.json"));
    }

    #[test]
    fn mime_of_local_files() {
        assert_eq!(detect_file_mime("index.html", b"<p>"), "text/html; charset=utf-8");
        assert_eq!(detect_file_mime("app.js", b""), "text/javascript; charset=utf-8");
        assert_eq!(detect_file_mime("data.json", b"{}"), "application/json; charset=utf-8");
        assert_eq!(detect_file_mime("a.png", b""), "image/png");
        assert_eq!(detect_file_mime("noext", b"hello"), "text/plain");
    }

    /// Upstream's `readManifest` answers (2.4.6, recorded through its checkout).
    #[test]
    fn reads_manifests_with_upstreams_errors() {
        let error = |raw: &str| read_manifest(raw.as_bytes()).unwrap_err().message();
        assert_eq!(error("not json"), "Invalid artifact.json: Expected a valid JSON string");
        assert_eq!(error(""), "Invalid artifact.json: Expected a valid JSON string");
        assert_eq!(error("[]"), "Invalid artifact.json: Expected object");
        assert_eq!(error("null"), "Invalid artifact.json: Expected object");
        assert_eq!(error(r#"{"assets":1}"#), "Invalid artifact.json: Expected string | undefined\n  at [\"assets\"]");
        assert_eq!(error(r#"{"spa":"yes"}"#), "Invalid artifact.json: Expected boolean | undefined\n  at [\"spa\"]");
        assert_eq!(error(r#"{"bindings":{}}"#), "Invalid artifact.json: Expected array | undefined\n  at [\"bindings\"]");
        assert_eq!(
            error(r#"{"bindings":[{"name":"DB","kind":"pg"}]}"#),
            "Invalid artifact.json: Expected \"sqlite\" | \"kv\" | \"blob\"\n  at [\"bindings\"][0][\"kind\"]"
        );
        assert_eq!(error(r#"{"bindings":[{"kind":"kv"}]}"#), "Invalid artifact.json: Missing key\n  at [\"bindings\"][0][\"name\"]");
        assert_eq!(
            error(r#"{"bindings":[{"name":"DB","kind":"kv","migrations":"m"}]}"#),
            "Invalid artifact.json: Expected array\n  at [\"bindings\"][0][\"migrations\"]"
        );
        assert_eq!(
            error(r#"{"bindings":[{"name":"a","kind":"kv","migrations":[1]}]}"#),
            "Invalid artifact.json: Expected string\n  at [\"bindings\"][0][\"migrations\"][0]"
        );
        assert_eq!(error(r#"{"bindings":[1]}"#), "Invalid artifact.json: Expected Artifact.Binding\n  at [\"bindings\"][0]");
        assert_eq!(error(r#"{"crons":["x"]}"#), "Invalid artifact.json: Expected Artifact.Cron\n  at [\"crons\"][0]");
        assert_eq!(error(r#"{"crons":[{"path":"/x"}]}"#), "Invalid artifact.json: Missing key\n  at [\"crons\"][0][\"schedule\"]");
        assert_eq!(error(r#"{"crons":[{"schedule":"x","path":null}]}"#), "Invalid artifact.json: Expected string\n  at [\"crons\"][0][\"path\"]");
        assert_eq!(error(r#"{"spa":2,"server":1}"#), "Invalid artifact.json: Expected string | undefined\n  at [\"server\"]");
        assert_eq!(error(r#"{"server":"../x"}"#), "Artifact file path must stay relative: \"../x\"");
        assert_eq!(error(r#"{"server":""}"#), "Invalid artifact file path: \"\"");
        assert_eq!(error(r#"{"bindings":[{"name":"a","kind":"kv","migrations":["./m","m/"]}]}"#), "Artifact file path must stay relative: \"m/\"");
        let read = read_manifest("\u{feff}{\"assets\":\"/abs\",\"extra\":1}".as_bytes()).unwrap();
        assert_eq!((read.assets.as_deref(), read.declared.assets.as_deref()), (Some("abs"), Some("/abs")));
    }

    #[test]
    fn splits_a_bundle_by_its_manifest() {
        let files = |list: &[(&str, &str)]| -> Files { list.iter().map(|(k, v)| (k.to_string(), v.as_bytes().to_vec())).collect() };
        let manifest = r#"{"assets":"public","server":"server.js","bindings":[{"name":"DB","kind":"sqlite","migrations":["migrations"]}],"crons":[{"schedule":"0 * * * *"}]}"#;
        let bundle = read_bundle(
            &files(&[
                ("artifact.json", manifest),
                ("public/index.html", "<h1>"),
                ("server.js", "x"),
                ("migrations/1.sql", "y"),
                ("src/a.ts", "z"),
            ]),
            None,
            None,
        )
        .unwrap();
        assert_eq!(bundle.entry, "index.html");
        assert_eq!(bundle.needs, ["static", "server-code", "sqlite", "cron"]);
        assert_eq!(bundle.assets.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["index.html"]);
        assert_eq!(bundle.server_files.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["server.js", "migrations/1.sql"]);
        assert_eq!(
            bundle.published.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["artifact.json", "public/index.html", "server.js", "migrations/1.sql"]
        );
        assert_eq!(
            serde_json::to_string(&bundle.manifest).unwrap(),
            r#"{"assets":"public","spa":false,"server":"server.js","bindings":[{"name":"DB","kind":"sqlite","migrations":["migrations"]}],"crons":[{"schedule":"0 * * * *"}]}"#
        );
        let error = |list: &[(&str, &str)]| read_bundle(&files(list), None, None).unwrap_err().message();
        assert_eq!(error(&[("artifact.json", "{}"), ("a", "")]), "artifact.json must name an assets folder, a server bundle, or both");
        assert_eq!(
            error(&[("artifact.json", r#"{"assets":"dist","server":"dist/server.js"}"#), ("dist/server.js", "")]),
            "artifact.json's dist and dist/server.js overlap; keep assets, server and migrations apart"
        );
        assert_eq!(error(&[("artifact.json", r#"{"assets":"dist"}"#), ("a", "")]), "artifact.json's assets folder dist has no files");
        assert_eq!(error(&[("artifact.json", r#"{"server":"s.js"}"#)]), "artifact.json's server bundle s.js is missing");
        assert_eq!(error(&[("artifact.json", r#"{"spa":true,"assets":"d"}"#), ("d/a.html", "")]), "A single-page app needs d/index.html");
        assert_eq!(
            error(&[("artifact.json", r#"{"assets":"a","crons":[{"schedule":"x"}]}"#), ("a/i", "")]),
            "artifact.json's bindings and crons need a server bundle"
        );
        // Only the server: its bundle is the entry.
        let bundle = read_bundle(&files(&[("artifact.json", r#"{"server":"s.js"}"#), ("s.js", "")]), None, None).unwrap();
        assert_eq!((bundle.entry.as_str(), bundle.needs.as_slice()), ("s.js", ["server-code".to_string()].as_slice()));
    }

    #[test]
    fn inlines_text_up_to_its_limits_entry_first() {
        let files: Files = vec![
            ("b.txt".into(), vec![b'b'; 64 * 1024]),
            ("index.html".into(), b"<h1>".to_vec()),
            ("big.txt".into(), vec![b'x'; 65 * 1024]),
            ("a.txt".into(), vec![b'a'; 64 * 1024]),
            ("c.txt".into(), vec![b'c'; 64 * 1024]),
            ("d.txt".into(), vec![b'd'; 64 * 1024]),
            ("logo.png".into(), vec![0x89, 0x50, 0xff]),
        ];
        let (inlined, omitted) = inline_files(&files, "index.html");
        assert_eq!(inlined.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["index.html", "a.txt", "b.txt", "c.txt"]);
        assert_eq!(omitted, [("big.txt".to_string(), 65 * 1024), ("d.txt".to_string(), 64 * 1024), ("logo.png".to_string(), 3)]);
    }
}
