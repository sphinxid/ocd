//! Loading the ordered entry list (`core/src/config.ts` `load`, `parseInfo`, `loadFile`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use crate::decode::Decode;
use crate::discovery::{self, NAMES, Options, Sources};
use crate::normalize::{NormalizeResult, normalize};
use crate::schema::{Entry, Info};

/// Fatal location load errors (a defect upstream; the previous config stays active on reload).
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// Read error other than NotFound / PermissionDenied.
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl LoadError {
    /// The named error a failed location load reports.
    pub fn to_named_error(&self) -> Value {
        match self {
            LoadError::Io { path, source } => serde_json::json!({
                "name": "UnknownError",
                "data": { "message": format!("failed to read {}: {}", path.display(), source) },
            }),
        }
    }
}

/// TUI rendering of a `ConfigInvalidError`
/// (`Configuration is invalid at <path>: <message>` + `↳ <issue> <path>` lines).
pub fn format_invalid(path: &str, message: Option<&str>, issues: &[(String, Vec<String>)]) -> String {
    let mut out = String::from("Configuration is invalid");
    if !path.is_empty() && path != "config" {
        out.push_str(&format!(" at {path}"));
    }
    if let Some(m) = message {
        out.push_str(&format!(": {m}"));
    }
    for (message, path) in issues {
        out.push_str(&format!("\n↳ {} {}", message, path.join(".")));
    }
    out
}

/// A registered wellknown (remote organization) source, as provided by the core.
#[derive(Debug, Clone, PartialEq)]
pub struct WellKnownEntry {
    pub origin: String,
    pub integration_id: String,
}

/// Implemented by the core: wellknown manifest resolution, credentials and caching.
#[async_trait::async_trait]
pub trait WellKnown: Send + Sync {
    /// Registered sources (`wellknown.entries()`).
    async fn entries(&self) -> anyhow::Result<Vec<WellKnownEntry>>;
    /// `{ [manifest.auth.env]: key }` when the latest credential is a `key` credential.
    async fn variables(&self, entry: &WellKnownEntry) -> Option<HashMap<String, String>>;
    /// Resolve (and cache) the configs for a source.
    async fn resolve(&self, entry: &WellKnownEntry, variables: &HashMap<String, String>) -> anyhow::Result<Vec<Value>>;
    /// Last successfully resolved configs for an origin.
    async fn cached(&self, origin: &str) -> Vec<Value>;
    /// Drops the last resolved configs of an origin while keeping the source registered (`clearCached`).
    async fn clear_cached(&self, origin: &str);
}

fn warn(source: &str, path: &str, kind: &str, action: &str) {
    tracing::warn!(source = %source, path = %path, kind = %kind, action = %action, "configuration normalization diagnostic");
}

fn debug(source: &str, path: &str, kind: &str, action: &str) {
    tracing::debug!(source = %source, path = %path, kind = %kind, action = %action, "configuration normalization diagnostic");
}

/// `parseInfo(text, source)`: JSONC parse → normalize (logging diagnostics) → final decode.
pub fn parse_info(text: &str, source: &str) -> Option<Info> {
    let Ok(input) = oc_util::jsonc::parse(text) else {
        warn(source, "$", "invalid", "rejected malformed JSON or JSONC document");
        return None;
    };
    let result = normalize(&input);
    // Every reload repeats routine notes. Rejected configs and dropped malformed or removed settings need a warning
    // (2.4.1).
    let rejected = !matches!(result, NormalizeResult::Normalized { .. });
    for d in result.diagnostics() {
        let log = if rejected || matches!(d.kind.as_str(), "invalid" | "removed") { warn } else { debug };
        log(source, &d.log_path(), d.kind.as_str(), d.message);
    }
    let NormalizeResult::Normalized { encoded, .. } = result else { return None };
    let info = Info::decode(&encoded);
    if info.is_none() {
        warn(source, "$", "invalid", "rejected canonical configuration after final validation");
    }
    info
}

/// Read a file, treating NotFound / PermissionDenied as absent.
pub fn read_safe(path: &Path) -> Result<Option<String>, LoadError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => Ok(None),
        // A directory or other non-file at a candidate path behaves like an unreadable file.
        Err(e) if e.kind() == std::io::ErrorKind::IsADirectory => Ok(None),
        Err(e) => Err(LoadError::Io { path: path.to_path_buf(), source: e }),
    }
}

/// The config inputs a load read: every readable config file and every path a `{file:}` reference resolved to
/// (2.4.1, #62158).
pub use oc_util::variable::References;

/// `loadFile`: read → `{env:}`/`{file:}` substitution → parseInfo → Document.
pub fn load_file(path: &Path) -> Result<Option<Entry>, LoadError> {
    load_file_with(path, &References::default())
}

/// [`load_file`] recording what it read in `references`.
pub fn load_file_with(path: &Path, references: &References) -> Result<Option<Entry>, LoadError> {
    let Some(text) = read_safe(path)? else { return Ok(None) };
    references.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_path_buf());
    let source = path.to_string_lossy().to_string();
    let dir = path.parent().unwrap_or(Path::new("/"));
    let substituted = oc_util::variable::substitute(oc_util::variable::Input {
        text: &text,
        dir,
        source: &source,
        env: None,
        references: Some(references),
    });
    Ok(parse_info(&substituted, &source).map(|info| Entry::Document { path: Some(path.to_path_buf()), info, integration: None, wellknown: None }))
}

/// `loadDirectory`: `opencode.json`, `opencode.jsonc`, then `Directory`.
pub fn load_directory(directory: &Path) -> Result<Vec<Entry>, LoadError> {
    load_directory_with(directory, &References::default())
}

fn load_directory_with(directory: &Path, references: &References) -> Result<Vec<Entry>, LoadError> {
    let mut out = Vec::new();
    for name in NAMES {
        if let Some(entry) = load_file_with(&directory.join(name), references)? {
            out.push(entry);
        }
    }
    out.push(Entry::Directory { path: directory.to_path_buf() });
    Ok(out)
}

/// `Config.loadPreferences`: a macOS MDM managed preferences plist converted with
/// `/usr/bin/plutil -convert json -o - <plist>` (10 s, by absolute path: 2.5.1 #69132), MDM payload metadata stripped.
pub async fn load_preferences(plist: &Path) -> Vec<Entry> {
    load_preferences_with(plist, &References::default()).await
}

async fn load_preferences_with(plist: &Path, references: &References) -> Vec<Entry> {
    let source = plist.to_string_lossy().to_string();
    let run = tokio::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(plist)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(std::time::Duration::from_secs(10), run).await {
        Ok(Ok(output)) if output.status.success() => output.stdout,
        _ => {
            tracing::warn!(source = %source, "failed to convert managed preferences");
            return vec![];
        }
    };
    references.lock().unwrap_or_else(|e| e.into_inner()).insert(plist.to_path_buf());
    let text = crate::discovery::strip_preference_metadata(&String::from_utf8_lossy(&output));
    let dir = plist.parent().unwrap_or(Path::new("/"));
    let text = oc_util::variable::substitute(oc_util::variable::Input {
        text: &text,
        dir,
        source: &source,
        env: None,
        references: Some(references),
    });
    parse_info(&text, &source)
        .map(|info| Entry::Document { path: Some(plist.to_path_buf()), info, integration: None, wellknown: None })
        .into_iter()
        .collect()
}

/// `Config.loadRegistry` (2.6.4, #69529): the `Config` string of the Windows Group Policy key
/// (`HKLM\SOFTWARE\Policies\opencode`), substituted with `{file:}` paths relative to the system directory. A read
/// that fails is logged and skipped.
pub fn load_registry(value: Result<Option<String>, String>, references: &References) -> Vec<Entry> {
    let source = crate::host::REGISTRY_KEY;
    let value = match value {
        Ok(Some(value)) => value,
        Ok(None) => return vec![],
        Err(error) => {
            tracing::warn!(source = %source, error = %error, "failed to read managed registry config");
            return vec![];
        }
    };
    let dir = crate::discovery::system_directory(std::env::consts::OS, crate::host::windows_directory);
    let text = oc_util::variable::substitute(oc_util::variable::Input {
        text: &value,
        dir: &dir,
        source,
        env: None,
        references: Some(references),
    });
    parse_info(&text, source)
        .map(|info| Entry::Document { path: None, info, integration: None, wellknown: None })
        .into_iter()
        .collect()
}

/// Inline content (`OPENCODE_CONFIG_CONTENT`) document; `{file:}` base dir = location directory.
pub fn load_content(content: &str, directory: &Path) -> Result<Option<Entry>, LoadError> {
    load_content_with(content, directory, &References::default())
}

fn load_content_with(content: &str, directory: &Path, references: &References) -> Result<Option<Entry>, LoadError> {
    let source = "OPENCODE_CONFIG_CONTENT";
    let text = oc_util::variable::substitute(oc_util::variable::Input {
        text: content,
        dir: directory,
        source,
        env: None,
        references: Some(references),
    });
    Ok(parse_info(&text, source).map(|info| Entry::Document { path: None, info, integration: None, wellknown: None }))
}

/// Location config loader.
#[derive(Clone)]
pub struct Loader {
    /// Global config directory `G`.
    pub global_config: PathBuf,
    /// `Global.home`.
    pub home: PathBuf,
    /// Location working directory `D`.
    pub directory: PathBuf,
    pub options: Options,
    pub wellknown: Option<Arc<dyn WellKnown>>,
    /// Documents integration connections contribute (`Config.integration`), such as the OpenCode Console's.
    pub integrations: Vec<Entry>,
    /// The location's project, which names its personal overlay dir (`project_overlay`).
    pub project_id: Option<String>,
}

impl Loader {
    pub fn new(global: &oc_util::global::Global, directory: impl Into<PathBuf>, options: Options) -> Loader {
        Loader {
            global_config: global.config.clone(),
            home: global.home.clone(),
            directory: directory.into(),
            options,
            wellknown: None,
            integrations: Vec::new(),
            project_id: None,
        }
    }

    /// The location's project, for the `project_overlay` dir (`ConfigDiscovery.overlay`).
    pub fn with_project(mut self, project_id: impl Into<String>) -> Loader {
        self.project_id = Some(project_id.into());
        self
    }

    /// `ConfigDiscovery.overlay`: the project's personal config dir under the global config dir, layered above the
    /// repo's own `.opencode` dirs. None for the global project or when global or project config is off.
    pub fn overlay(&self) -> Option<discovery::ProjectRoot> {
        if self.options.global == Some(false) || self.options.project == Some(false) {
            return None;
        }
        let id = self.project_id.as_deref().filter(|id| *id != "global")?;
        let path = self.global_config.join("project").join(id);
        Some(discovery::ProjectRoot { present: path.is_dir(), path })
    }

    /// Load these integration documents right after managed policies (`Config.integration`).
    pub fn with_integrations(mut self, integrations: Vec<Entry>) -> Loader {
        self.integrations = integrations;
        self
    }

    pub fn with_wellknown(mut self, wellknown: Arc<dyn WellKnown>) -> Loader {
        self.wellknown = Some(wellknown);
        self
    }

    pub fn discover(&self) -> Sources {
        discovery::discover(&self.global_config, &self.home, &self.directory, &self.options)
    }

    /// Wellknown documents (lowest priority), each tagged with the origin that delivered it
    /// (`ConfigIntegration.WellKnownDocument`), grouped by origin.
    pub async fn load_wellknown(&self) -> Result<Vec<(String, Vec<Entry>)>, LoadError> {
        self.load_wellknown_with(&References::default()).await
    }

    async fn load_wellknown_with(&self, references: &References) -> Result<Vec<(String, Vec<Entry>)>, LoadError> {
        let Some(wellknown) = &self.wellknown else { return Ok(vec![]) };
        let entries = match wellknown.entries().await {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(error = %error, "failed to discover wellknown config");
                return Ok(vec![]);
            }
        };
        let mut out = Vec::new();
        for entry in entries {
            let mut documents = Vec::new();
            let variables = wellknown.variables(&entry).await;
            let configs = match &variables {
                Some(vars) => match wellknown.resolve(&entry, vars).await {
                    Ok(configs) => configs,
                    Err(error) => {
                        tracing::warn!(source = %entry.origin, error = %error, "failed to load wellknown config");
                        wellknown.cached(&entry.origin).await
                    }
                },
                // Logging out drops the saved remote config, so the source supplies nothing until a fresh fetch
                // succeeds (2.2.7).
                None => {
                    wellknown.clear_cached(&entry.origin).await;
                    Vec::new()
                }
            };
            for config in configs {
                let text = serde_json::to_string(&config).unwrap_or_default();
                let substituted = oc_util::variable::substitute(oc_util::variable::Input {
                    text: &text,
                    dir: Path::new(&entry.origin),
                    source: &entry.origin,
                    env: variables.as_ref(),
                    references: Some(references),
                });
                if let Some(info) = parse_info(&substituted, &entry.origin) {
                    documents.push(Entry::Document { path: None, info, integration: None, wellknown: Some(entry.origin.clone()) });
                }
            }
            out.push((entry.origin.clone(), documents));
        }
        Ok(out)
    }

    /// `Config.load(sources)`: managed policies, wellknown, global dir, explicit, direct, `.opencode`
    /// dirs, content, then managed settings.
    pub async fn load(&self, sources: &Sources) -> Result<Vec<Entry>, LoadError> {
        self.load_with(sources, &References::default()).await
    }

    /// [`Loader::load`] recording the config inputs it read in `references`.
    pub async fn load_with(&self, sources: &Sources, references: &References) -> Result<Vec<Entry>, LoadError> {
        Ok(self.load_effective(sources, references).await?.0)
    }

    /// [`Loader::load_with`] that also returns the sources it used: `sources` plus the project overlay dir, when
    /// `project_overlay` is on.
    pub async fn load_effective(&self, sources: &Sources, references: &References) -> Result<(Vec<Entry>, Sources), LoadError> {
        // Managed settings load last so they override everything, and MDM preferences and Group Policy outrank the
        // system directory as in V1. Policies evaluate in reverse load order, so managed policies split
        // off and load first to keep final file-based authority.
        let mut managed = match sources.system.as_ref().filter(|s| s.present) {
            Some(system) => load_directory_with(&system.path, references)?,
            None => vec![],
        };
        if let Some(plist) = &sources.preferences {
            managed.extend(load_preferences_with(plist, references).await);
        }
        // Group Policy outranks the system directory too (2.6.4).
        if sources.registry {
            let value = tokio::task::spawn_blocking(crate::host::registry_config).await.unwrap_or_else(|e| Err(e.to_string()));
            managed.extend(load_registry(value, references));
        }
        let mut managed_policies: Vec<Entry> = managed
            .iter()
            .filter_map(|entry| match entry {
                Entry::Document { path, info, .. } if info.policies.is_some() => Some(Entry::Document {
                    path: path.clone(),
                    info: Info { policies: info.policies.clone(), ..Default::default() },
                    integration: None,
                    wellknown: None,
                }),
                _ => None,
            })
            .collect();
        managed_policies.reverse();
        let managed_settings: Vec<Entry> = managed
            .into_iter()
            .map(|entry| match entry {
                Entry::Document { path, mut info, integration, wellknown } if info.policies.is_some() => {
                    info.policies = None;
                    Entry::Document { path, info, integration, wellknown }
                }
                other => other,
            })
            .collect();
        // `integration.use` decides whether an integration may supply anything. Only managed policies can withhold
        // the documents an integration delivers, so a project file can never strip the Console document carrying org
        // policy. A withheld document keeps its policies, so denying an integration never lifts the restrictions it
        // carries.
        let lockdown = crate::policy::statements(&managed_policies);
        let withhold = |entry: Entry| match entry {
            Entry::Document { path, info, integration, wellknown } => Entry::Document {
                path,
                info: Info { policies: info.policies, ..Default::default() },
                integration,
                wellknown,
            },
            other => other,
        };
        let integrated: Vec<Entry> = self
            .integrations
            .iter()
            .cloned()
            .map(|entry| {
                let denied = entry.integration().is_some_and(|source| {
                    crate::policy::integration_denied(&lockdown, &source.integration_id, source.account.as_deref())
                });
                if denied { withhold(entry) } else { entry }
            })
            .collect();
        let wellknown: Vec<Entry> = self
            .load_wellknown_with(references)
            .await?
            .into_iter()
            .flat_map(|(origin, documents)| {
                let denied = crate::policy::integration_denied(&lockdown, &origin, None);
                documents.into_iter().map(move |d| if denied { withhold(d) } else { d })
            })
            .collect();
        // Integration documents load right after managed policies: every remote, user, and project layer
        // overrides their settings, and since policies evaluate earliest-loaded first, only managed policies
        // outrank theirs.
        let (local, content) = self.load_local_parts(sources, references)?;
        let below = [managed_policies, integrated, wellknown, local].concat();
        let above = [content, managed_settings].concat();
        // The flag service reads config, so `project_overlay` resolves from everything but the overlay itself.
        let overlay = if crate::flag::enabled(&[below.as_slice(), above.as_slice()].concat(), "project_overlay") {
            self.overlay()
        } else {
            None
        };
        let overlaid = match overlay.as_ref().filter(|root| root.present) {
            Some(root) => load_directory_with(&root.path, references)?,
            None => vec![],
        };
        let mut effective = sources.clone();
        effective.project.extend(overlay);
        Ok(([below, overlaid, above].concat(), effective))
    }

    /// Wellknown-less, managed-less local entries, in priority order.
    pub fn load_local(&self, sources: &Sources) -> Result<Vec<Entry>, LoadError> {
        self.load_local_with(sources, &References::default())
    }

    fn load_local_with(&self, sources: &Sources, references: &References) -> Result<Vec<Entry>, LoadError> {
        let (local, content) = self.load_local_parts(sources, references)?;
        Ok([local, content].concat())
    }

    /// The local entries below the project overlay (global, explicit, direct, `.opencode` dirs) and above it (content).
    fn load_local_parts(&self, sources: &Sources, references: &References) -> Result<(Vec<Entry>, Vec<Entry>), LoadError> {
        let mut direct = Vec::new();
        for file in &sources.direct {
            if let Some(entry) = load_file_with(file, references)? {
                direct.push(entry);
            }
        }
        let explicit = match &sources.explicit {
            Some(file) => load_file_with(file, references)?.into_iter().collect(),
            None => vec![],
        };
        let content = match &self.options.content {
            Some(content) => load_content_with(content, &self.directory, references)?.into_iter().collect(),
            None => vec![],
        };
        let global = match &sources.global {
            Some(dir) => load_directory_with(dir, references)?,
            None => vec![],
        };
        let mut project = Vec::new();
        for root in sources.project.iter().filter(|r| r.present) {
            project.extend(load_directory_with(&root.path, references)?);
        }
        Ok(([global, explicit, direct, project].concat(), content))
    }

    /// Discover and load in one step.
    pub async fn entries(&self) -> Result<(Sources, Vec<Entry>), LoadError> {
        let (sources, entries, _) = self.entries_with_inputs().await?;
        Ok((sources, entries))
    }

    /// [`Loader::entries`] with the paths whose changes feed the loaded config (`ConfigWatch.inputs`).
    pub async fn entries_with_inputs(&self) -> Result<(Sources, Vec<Entry>, crate::discovery::Inputs), LoadError> {
        let discovered = self.discover();
        let references = References::default();
        let (entries, sources) = self.load_effective(&discovered, &references).await?;
        let references = references.into_inner().unwrap_or_else(|e| e.into_inner());
        let inputs = crate::discovery::inputs(&sources, &references);
        Ok((sources, entries, inputs))
    }
}

/// Reload decision: publish `config.updated` only when entries or compatibility roots changed.
pub fn changed(previous: (&Sources, &[Entry]), next: (&Sources, &[Entry])) -> bool {
    previous.1 != next.1 || previous.0.claude != next.0.claude || previous.0.agents != next.0.agents
}

/// `Config.Patch`: each field is absent (left alone), `Some(None)` (removed) or `Some(Some(value))` (set).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Patch {
    pub shell: Option<Option<String>>,
    /// `agents.<id>.model` for any agent (2.5.1 #69420, a record in place of 2.4.5's `title` only), in the order the
    /// request named them; each a short model reference, `model#variant` allowed.
    pub agents: Vec<(String, Option<Option<String>>)>,
    /// `experimental.mcp_apps` (2.5.1 #69209).
    pub mcp_apps: Option<Option<bool>>,
    /// `experimental.env_secrets` (2.5.1 #68325).
    pub env_secrets: Option<Option<bool>>,
}

/// `PATCH /api/experimental/config` (`Config.update`): applies the patch to the last existing of
/// `<dir>/opencode.json`, `<dir>/opencode.jsonc` (else `opencode.jsonc`), preserving comments.
/// `directory` is the initial global dir (or `Global.config`). Returns the written path.
pub fn update(directory: &Path, patch: &Patch) -> std::io::Result<PathBuf> {
    let file = NAMES
        .iter()
        .map(|n| directory.join(n))
        .filter(|p| p.is_file())
        .last()
        .unwrap_or_else(|| directory.join("opencode.jsonc"));
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => {
            "{}\n".to_string()
        }
        Err(e) => return Err(e),
    };
    let updated = apply_patch(&text, patch).map_err(std::io::Error::other)?;
    let updated = if updated.ends_with('\n') { updated } else { format!("{updated}\n") };
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&file, updated)?;
    Ok(file)
}

/// [`update`] with only `shell`.
pub fn update_shell(directory: &Path, shell: Option<&str>) -> std::io::Result<PathBuf> {
    update(directory, &Patch { shell: Some(shell.map(str::to_string)), ..Default::default() })
}

/// Whether `key` is an array index, which a JavaScript object lists before its other keys, in numeric order.
fn array_index(key: &str) -> Option<u32> {
    key.parse::<u32>().ok().filter(|n| *n != u32::MAX && n.to_string() == key)
}

/// `applyPatch(text, patch)`
fn apply_patch(text: &str, patch: &Patch) -> Result<String, String> {
    let mut text = match &patch.shell {
        Some(shell) => edit_config_json(text, &["shell"], shell.clone().map(Value::String).as_ref())?,
        None => text.to_string(),
    };
    // `Object.entries` of the decoded record: array indices first, then the rest in order.
    let mut agents: Vec<&(String, Option<Option<String>>)> = patch.agents.iter().collect();
    agents.sort_by_key(|(id, _)| array_index(id).map_or((1, 0), |n| (0, n)));
    for (id, model) in agents {
        if let Some(model) = model {
            text = apply_agent_model_patch(&text, id, model.as_deref())?;
        }
    }
    for (key, value) in [("mcp_apps", patch.mcp_apps), ("env_secrets", patch.env_secrets)] {
        if let Some(value) = value {
            text = edit_config_json(&text, &["experimental", key], value.map(Value::Bool).as_ref())?;
        }
    }
    Ok(text)
}

fn parse_loose(text: &str) -> Option<serde_json::Map<String, Value>> {
    let options = crate::jsonc_edit::ParseOptions { allow_trailing_comma: true, ..Default::default() };
    match crate::jsonc_edit::parse(text, options).0 {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// `ownRecord(parent, key)`: `parent[key]` when both are objects.
fn own_record<'a>(parent: Option<&'a Value>, key: &str) -> Option<&'a serde_json::Map<String, Value>> {
    parent?.as_object()?.get(key)?.as_object()
}

/// `legacyAgentRoots`: the V1 blocks holding `<id>`, `mode` first since it outranks `agent` in normalizing.
fn legacy_agent_roots(parsed: &serde_json::Map<String, Value>, id: &str) -> Vec<&'static str> {
    ["mode", "agent"].into_iter().filter(|root| own_record(parsed.get(*root), id).is_some()).collect()
}

/// `hasLegacyAgentModel`: `small_model` for `title`, or a model in a V1 block.
fn has_legacy_agent_model(parsed: &serde_json::Map<String, Value>, id: &str) -> bool {
    if id == "title" && parsed.get("small_model").is_some_and(Value::is_string) {
        return true;
    }
    legacy_agent_roots(parsed, id).into_iter().any(|root| own_record(parsed.get(root), id).is_some_and(|e| e.contains_key("model")))
}

/// `splitModelVariant`: `provider/model#variant` → the model and a non-empty variant.
fn split_model_variant(model: &str) -> (&str, Option<&str>) {
    match model.split_once('#') {
        None => (model, None),
        Some((base, variant)) => (base, Some(variant).filter(|v| !v.is_empty())),
    }
}

/// `applyAgentModelPatch(text, id, model)` (2.5.1 #69420). A V1 `mode.<id>` or `agent.<id>` block is edited in place
/// when there is no native `agents.<id>` (a duplicate native block would shadow later edits to it), with a
/// `model#variant` split into `model` and `variant`. A cleared model keeps an explicit empty native `agents.<id>`
/// while legacy keys still supply one (`small_model` for `title`, or a V1 block beside a native one), so normalizing
/// clears it without deleting them.
fn apply_agent_model_patch(text: &str, id: &str, model: Option<&str>) -> Result<String, String> {
    let Some(parsed) = parse_loose(text) else {
        return match model {
            Some(model) => edit_config_json(text, &["agents", id, "model"], Some(&Value::String(model.into()))),
            None => Ok(text.to_string()),
        };
    };
    let native = own_record(parsed.get("agents"), id);
    let roots = legacy_agent_roots(&parsed, id);
    if native.is_none() && !roots.is_empty() {
        if let Some(model) = model {
            let target = roots[0];
            let entry = own_record(parsed.get(target), id);
            let (base, variant) = split_model_variant(model);
            let with_model = edit_config_json(text, &[target, id, "model"], Some(&Value::String(base.into())))?;
            return match variant {
                Some(variant) => edit_config_json(&with_model, &[target, id, "variant"], Some(&Value::String(variant.into()))),
                None if entry.is_some_and(|e| e.contains_key("variant")) => edit_config_json(&with_model, &[target, id, "variant"], None),
                None => Ok(with_model),
            };
        }
        let mut cleared = text.to_string();
        for root in roots {
            let entry = own_record(parsed.get(root), id);
            if entry.is_some_and(|e| e.contains_key("model")) {
                cleared = edit_config_json(&cleared, &[root, id, "model"], None)?;
            }
            if entry.is_some_and(|e| e.contains_key("variant")) {
                cleared = edit_config_json(&cleared, &[root, id, "variant"], None)?;
            }
            cleared = prune_empty_object_path(&cleared, root, id)?;
        }
        if id == "title" && parsed.get("small_model").is_some_and(Value::is_string) {
            return edit_config_json(&cleared, &["agents", "title"], Some(&Value::Object(Default::default())));
        }
        return Ok(cleared);
    }
    if let Some(model) = model {
        return edit_config_json(text, &["agents", id, "model"], Some(&Value::String(model.into())));
    }
    let without_model = match native {
        Some(agent) if agent.contains_key("model") => edit_config_json(text, &["agents", id, "model"], None)?,
        _ => text.to_string(),
    };
    if has_legacy_agent_model(&parsed, id) {
        return match native {
            Some(_) => Ok(without_model),
            None => edit_config_json(&without_model, &["agents", id], Some(&Value::Object(Default::default()))),
        };
    }
    match native {
        Some(_) => prune_empty_object_path(&without_model, "agents", id),
        None => Ok(without_model),
    }
}

/// `pruneEmptyObjectPath(text, [root, child])`: removes `root.child` when it is `{}`, then `root` when nothing is
/// left in it.
fn prune_empty_object_path(text: &str, root_key: &str, child_key: &str) -> Result<String, String> {
    let Some(parsed) = parse_loose(text) else { return Ok(text.to_string()) };
    let Some(root) = parsed.get(root_key).and_then(Value::as_object) else { return Ok(text.to_string()) };
    let empty_child = root.get(child_key).and_then(Value::as_object).is_some_and(|c| c.is_empty());
    let without_child = if empty_child { edit_config_json(text, &[root_key, child_key], None)? } else { text.to_string() };
    let remaining = root.keys().filter(|k| k.as_str() != child_key || !empty_child).count();
    if remaining == 0 { edit_config_json(&without_child, &[root_key], None) } else { Ok(without_child) }
}

/// `editConfigJson(text, path, value)`: `None` removes the property.
fn edit_config_json(text: &str, path: &[&str], value: Option<&Value>) -> Result<String, String> {
    let segments: Vec<crate::jsonc_edit::Segment> = path.iter().map(|p| crate::jsonc_edit::Segment::from(*p)).collect();
    let edits = crate::jsonc_edit::modify(text, &segments, value, &crate::jsonc_edit::ModifyOptions::formatted())
        .map_err(|e| e.to_string())?;
    crate::jsonc_edit::apply_edits(text, &edits).map_err(|e| e.to_string())
}
