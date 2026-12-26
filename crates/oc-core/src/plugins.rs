//! Server plugins (`core/src/plugin.ts`, `core/src/plugin/{supervisor,host,hooks}.ts`) over the
//! oc-plugin Bun sidecar.
//!
//! One [`Plugins`] per server process (owned by [`crate::app::App`]). The [`PluginHost`] is created
//! the first time a location configures plugin operations; the Bun sidecar itself only starts when
//! an operation needs a package or local plugin. With no plugins configured nothing here does any
//! work: hooks and transforms return their input unchanged.
//!
//! Locations are named by the directory string they were requested with (the location cache key,
//! [`Location::key`]), like upstream's `Location.Ref`.
//!
//! Domain transforms run between the native transforms that upstream registers before the plugins
//! (`pre` internal plugins) and the ones after them (`post`); see the `*_with_plugins` helpers. A
//! transform result is cached per (location, domain) until the plugin registrations change
//! (`domain_revision`) or the native input changes.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use futures::future::BoxFuture;
use oc_plugin::{
    ApiError, ApiRequest, HookError, HostEvent, HostOptions, InternalPlugins, LoadRequest, LoadResult, LocationRef, Operation,
    PluginApi, PluginHost, StorageEntry, StorageScan,
};
use oc_schema::{Metadata, ToolContent};
use oc_tools::tool::{DefinitionContext, ToolOptions};
use oc_tools::{Registry, Tool, ToolContext, ToolDefinition, ToolError, ToolResult};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::bus::Bus;
use crate::location::Location;

/// Built-in (internal) plugin ids in activation order (`core/src/plugin/internal.ts` `pre`, the
/// provider and web-search plugins, `post`), as `plugin.list` reports them.
pub const BUILTIN_PLUGINS: [&str; 116] = [
    "opencode.tool.input.repair",
    "opencode.config.worktree",
    "opencode.config.mcp",
    "opencode.mcp.codemode.defaults",
    "opencode.wellknown",
    "opencode.vcs.git",
    "opencode.agent",
    "opencode.fork-notice",
    // 2.4.1: the `home_memory` workspace, nothing without that flag.
    "opencode.home-memory",
    "opencode.plan",
    "opencode.command",
    "opencode.goal",
    "opencode.skill",
    "opencode.vcs.hg",
    "opencode.models.dev",
    "opencode.provider.amazon.bedrock",
    "opencode.provider.azure",
    // 2.6.4: Bifrost, nothing without the `bifrost` flag.
    "opencode.provider.bifrost",
    "opencode.provider.cerebras",
    "opencode.provider.chatgpt",
    "opencode.provider.cloudflare.ai.gateway",
    "opencode.provider.cloudflare.workers.ai",
    "opencode.provider.databricks",
    "opencode.provider.digitalocean",
    "opencode.provider.github.copilot",
    "opencode.provider.gitlab",
    // Sign in with Google (AI Ultra): 2.4.5 behind `google_ai_plan` (local builds only), on in every build since 2.5.1.
    "opencode.provider.google-ai-plan",
    "opencode.provider.google.vertex",
    "opencode.provider.kilo",
    // 2.6.4: Kong AI Gateway, between Kilo and LiteLLM.
    "opencode.provider.kong",
    "opencode.provider.litellm",
    "opencode.provider.llmgateway",
    "opencode.provider.lmstudio",
    "opencode.provider.modal",
    "opencode.provider.neon",
    "opencode.provider.nvidia",
    "opencode.provider.ollama",
    "opencode.provider.opencode",
    "opencode.provider.snowflake.cortex",
    "opencode.provider.openai",
    // 2.6.4: Persistent mode's deadline and time reminders.
    "opencode.provider.openai.persistent-reminders",
    "opencode.provider.openai-context-caps",
    "opencode.provider.openrouter",
    "opencode.provider.poe",
    // 2.6.4: Portkey, nothing without the `portkey` flag.
    "opencode.provider.portkey",
    "opencode.provider.prompt-cache-key",
    "opencode.provider.sap.ai.core",
    "opencode.provider.vllm",
    "opencode.provider.xai",
    "opencode.provider.zenmux",
    // 2.6.4: caps Claude models at 432k context.
    "opencode.provider.claude-context-caps",
    "opencode.provider.claude-agent",
    "opencode.websearch.exa",
    "opencode.websearch.firecrawl",
    "opencode.websearch.parallel",
    "opencode.websearch.perplexity",
    "opencode.websearch.tavily",
    "opencode.websearch.tinyfish",
    "opencode.tool.patch",
    "opencode.prompt.openai",
    "opencode.prompt.anthropic",
    "opencode.prompt.arcee",
    "opencode.prompt.meta",
    // 2.6.4: appends Kimi's prompt for Kimi models.
    "opencode.prompt.kimi",
    "opencode.prompt.verbosity",
    "opencode.prompt.identity",
    "opencode.tool.edit",
    "opencode.tool.glob",
    "opencode.tool.grep",
    "opencode.tool.image-generate",
    // 2.4.1: on in releases (`generate_video`, while a video model is available).
    "opencode.tool.video-generate",
    // 2.4.6: `classify` in Code Mode, while a decision model is available.
    "opencode.tool.classify",
    "opencode.tools",
    // 2.4.1: adds `list_mcp_events` (2.3.0's `watch_mcp_event` behind the `mcp_events` flag before).
    "opencode.tools.mcp-events",
    "opencode.tools.mcp-resources",
    "opencode.tool.question",
    "opencode.tool.read",
    "opencode.tool.artifact",
    // 2.3.1: replaces `opencode.tool.schedule`; its tools and `/automation` need automations enabled (top-level `automations`, 2.4.1).
    "opencode.tool.automation",
    // 2.4.5: the `cancel` tool for background work, added only with `full_codemode`.
    "opencode.tool.cancel",
    // 2.4.3: the `cd` tool (`machines`). 2.4.1: machine paths (`machines`), `opencode.session.interrupt` (a Code
    // Mode tool, `full_codemode` until 2.4.6) and session search (`sqlite_fts`).
    "opencode.tool.cd",
    "opencode.tool.machine",
    // 2.6.4: `opencode.session.create` and `prompt` for local sessions.
    "opencode.tool.cross-session",
    "opencode.tool.session-interrupt",
    "opencode.tool.session-search",
    "opencode.tool.shell",
    "opencode.tool.skill",
    "opencode.tool.subagent",
    // 2.4.3: `agent()` and `llm()` in Code Mode (`codemode_agents`); nothing without its flag.
    "opencode.tool.codemode-agents",
    "opencode.tool.todo",
    "opencode.tool.webfetch",
    "opencode.tool.websearch",
    "opencode.tool.write",
    "opencode.warming",
    "opencode.config.instruction",
    "opencode.config.reference",
    "opencode.config.agent",
    "opencode.browser",
    "opencode.config.command",
    "opencode.config.compaction",
    "opencode.config.formatter",
    "opencode.config.image",
    "opencode.config.location-watcher",
    "opencode.config.shell",
    // 2.4.1: builds the session search index with `sqlite_fts`.
    "opencode.config.session-search",
    "opencode.config.snapshot",
    "opencode.config.tool-output",
    "opencode.config.compatibility",
    "opencode.config.skill",
    // 2.4.3: skills from MCP servers (on in every build since 2.6.4 dropped the `mcp_skills` flag).
    "opencode.mcp.skill",
    "opencode.config.identity",
    "opencode.config.provider",
    // 2.6.4: after config's plugin, so the providers it discovers for already carry their configured settings and
    // headers.
    "opencode.provider.discovery",
    // Runs the dynamic npm SDK loader after SDK, instance and external plugins registered their `sdk` hooks (#60380).
    "opencode.provider.dynamic",
    "opencode.config.websearch",
    "opencode.config.policy",
];

/// Index of the first `post` internal plugin in [`BUILTIN_PLUGINS`].
const POST_START: usize = 94;

/// The ocd-native internal plugins in upstream order.
pub fn internal_plugins() -> InternalPlugins {
    InternalPlugins {
        pre: BUILTIN_PLUGINS[..POST_START].iter().map(|s| s.to_string()).collect(),
        post: BUILTIN_PLUGINS[POST_START..].iter().map(|s| s.to_string()).collect(),
    }
}

/// `Plugin.Info` of a built-in plugin.
pub fn builtin_info(id: &str) -> Value {
    json!({ "id": id, "source": { "type": "builtin" }, "features": { "server": true }, "state": { "status": "active" } })
}

/// The domains a restart notifies, in order: `policy` and `provider` say whether `opencode.config.policy` and
/// `opencode.config.provider` restarted (both transform providers).
fn activation_notifications(policy: bool, provider: bool) -> impl Iterator<Item = &'static str> {
    let order = if policy { ACTIVATION_NOTIFICATIONS } else { ACTIVATION_NOTIFICATIONS_WITHOUT_POLICY };
    order.into_iter().filter(move |domain| policy || provider || !matches!(*domain, "provider" | "model"))
}

/// Domains whose `*.updated` notify runs through `State.changes` (#56267): it fires only when the
/// domain's public projection changed since the last notification. Provider and model notify always.
pub const GATED_DOMAINS: [&str; 8] = ["integration", "agent", "command", "skill", "websearch", "reference", "plugin", "artifact"];

/// The notifications of a plugin (re)activation after the first, in the order upstream's registry batch
/// publishes them (gated domains only when their projection changed), before `plugin.updated`. A batch notifies
/// each State in the order it first changed, and the restart first closes the restarted plugins' scopes, last
/// plugin first: `opencode.config.policy` (the last one) drops its registrations in reverse, so skill, then web
/// search (2.2.5 added that transform), then provider. Recorded from the 2.2.5 binary.
const ACTIVATION_NOTIFICATIONS: [&str; 8] = ["skill", "websearch", "provider", "model", "integration", "command", "agent", "reference"];

/// [`ACTIVATION_NOTIFICATIONS`] when the restart leaves `opencode.config.policy` alone (it is disabled or did not
/// restart): no web search registration closes before the providers' (the 2.2.2 order).
const ACTIVATION_NOTIFICATIONS_WITHOUT_POLICY: [&str; 8] =
    ["skill", "provider", "model", "websearch", "integration", "command", "agent", "reference"];

/// How long a configuration reload's activation waits for the reload's notifications (a safety net for a lost
/// `config.updated`).
const RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Computes a domain's public projection at a location (serialized JSON), for [`Plugins::domain_changed`].
pub type Projector = Arc<dyn Fn(String, &'static str) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// `<domain>.updated` event published when a domain changes (the domain State's `notify`).
pub fn domain_event(domain: &str) -> Option<&'static str> {
    Some(match domain {
        "agent" => "agent.updated",
        "command" => "command.updated",
        "skill" => "skill.updated",
        "model" => "model.updated",
        "provider" => "provider.updated",
        "integration" => "integration.updated",
        "websearch" => "websearch.updated",
        "reference" => "reference.updated",
        "artifact" => "artifact.updated",
        _ => return None,
    })
}

/// Turns a configured operation into the sidecar's [`Operation`].
pub fn operations(location: &Location) -> Vec<Operation> {
    let worktree = matches!(location.project.vcs, Some(crate::project::Vcs::Git { .. })).then(|| oc_config::sources::GitWorktree {
        canonical: &location.project.canonical,
        directory: &location.project.directory,
    });
    match oc_config::sources::plugin_operations_in(&location.entries, &location.directory, worktree) {
        Ok(ops) => ops
            .into_iter()
            .map(|op| match op {
                oc_config::sources::PluginOperation::Add { target, options } => Operation::Add { target, options, mtime: None },
                oc_config::sources::PluginOperation::Remove { target } => Operation::Remove { target },
            })
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "invalid plugin configuration");
            vec![]
        }
    }
}

/// Inserts a built-in plugin's tools where the plugin registers them: after the tools of the built-in plugins
/// before it, before those after it (`internal.ts` order).
pub fn insert_tools(registry: &mut oc_tools::Registry, plugin: &str, tools: Vec<std::sync::Arc<dyn Tool>>) {
    let rank = |id: &str| BUILTIN_PLUGINS.iter().position(|p| *p == id);
    let own = rank(plugin).unwrap_or(usize::MAX);
    let position = registry
        .list()
        .iter()
        .position(|(_, tool)| tool_plugin(tool.as_ref()).and_then(rank).is_none_or(|r| r > own))
        .unwrap_or(registry.list().len());
    for (offset, tool) in tools.into_iter().enumerate() {
        let _ = registry.insert(position + offset, tool);
    }
}

/// The built-in plugin that registers a native tool (by registered, un-namespaced name).
pub fn tool_plugin(tool: &dyn Tool) -> Option<&'static str> {
    Some(match tool.name() {
        "patch" => "opencode.tool.patch",
        "edit" => "opencode.tool.edit",
        "glob" => "opencode.tool.glob",
        "grep" => "opencode.tool.grep",
        oc_tools::tools::image_generate::NAME => "opencode.tool.image-generate",
        oc_tools::tools::video_generate::NAME => "opencode.tool.video-generate",
        oc_tools::tools::classify::NAME => oc_tools::tools::classify::PLUGIN_ID,
        "list_mcp_resources" | "read_mcp_resource" => "opencode.tools.mcp-resources",
        "question" => "opencode.tool.question",
        "read" => "opencode.tool.read",
        "shell" => "opencode.tool.shell",
        "skill" => "opencode.tool.skill",
        "subagent" => "opencode.tool.subagent",
        "todowrite" => "opencode.tool.todo",
        "webfetch" => "opencode.tool.webfetch",
        "websearch" => "opencode.tool.websearch",
        "write" => "opencode.tool.write",
        _ if tool.options().namespace.as_deref() == Some(crate::automation::tools::NAMESPACE) => crate::automation::PLUGIN_ID,
        name if crate::artifact::tools::is_artifact_tool(name) => crate::artifact::tools::PLUGIN_ID,
        name if tool.options().namespace.as_deref() == Some("opencode") && crate::mcp_events::is_events_tool(name) => {
            crate::mcp_events::PLUGIN_ID
        }
        _ if crate::console_watches::is_watch_tool(tool) => crate::console_config::PLUGIN_ID,
        _ if crate::session_interrupt_tool::is_interrupt_tool(tool) => crate::session_interrupt_tool::PLUGIN_ID,
        _ if crate::cross_session::is_cross_session_tool(tool) => crate::cross_session::PLUGIN_ID,
        "cd" if tool.options().namespace.is_none() => oc_tools::tools::machine::CD_PLUGIN_ID,
        _ if oc_tools::tools::machine::is_machine_tool(tool) => oc_tools::tools::machine::MACHINE_PLUGIN_ID,
        crate::cancel_tool::NAME if tool.options().namespace.is_none() && !tool.options().codemode => crate::cancel_tool::PLUGIN_ID,
        _ if crate::session_search::tools::is_search_tool(tool) => crate::session_search::tools::PLUGIN_ID,
        _ if matches!(tool.options().namespace.as_deref(), Some("opencode" | "opencode.session")) => "opencode.tools",
        _ => return None,
    })
}

/// Native function handle of a tool executor.
pub fn tool_handle(id: &str) -> String {
    format!("rs:tool.{id}")
}

/// The native function behind a plugin tool's `context.tool.call(name, input)` (2.4.3): the helper calls it with the
/// calling tool's call ID, the name and the input.
pub const TOOL_CALL_HANDLE: &str = "rs:tool-call";

/// Native function handle of a command.
pub fn command_handle(name: &str) -> String {
    format!("rs:command.{name}")
}

fn hash_value(value: &Value) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.to_string().hash(&mut hasher);
    hasher.finish()
}

#[derive(Default)]
struct LocState {
    /// Latest location, the one `fingerprint` belongs to (watch → reload mapping, replays).
    location: Option<Arc<Location>>,
    /// Operations of the latest requested configuration.
    fingerprint: Option<String>,
    /// Operations the last activation handed to the host (`result` belongs to them).
    loaded: Option<String>,
    /// Local plugin targets (directories) of the last load.
    locals: Vec<PathBuf>,
    result: Option<LoadResult>,
    /// Activations requested/settled (counts; settled when equal).
    progress: Option<watch::Sender<(u64, u64)>>,
    /// Serializes the location's activations, like the supervisor's single consumer.
    gate: Arc<tokio::sync::Mutex<()>>,
    /// Starts the activation a configuration reload requested, once the reload notified (see
    /// [`Plugins::ensure_reload`]).
    release: Option<tokio::sync::oneshot::Sender<()>>,
    /// The configured plugins the report skill lists, captured when `opencode.skill` last (re)started.
    report_plugins: Option<Vec<String>>,
    /// Inventory last announced with `plugin.updated` (`None` until the first activation settled).
    announced: Option<Vec<Value>>,
    /// The active plugins' `./gui-experimental` revisions when `announced` was recorded: a changed manifest alone
    /// restarts nothing, but tells the app to reload it (`plugin.updated`).
    announced_gui: Vec<Option<String>>,
}

impl LocState {
    fn progress(&mut self) -> &watch::Sender<(u64, u64)> {
        self.progress.get_or_insert_with(|| watch::channel((0, 0)).0)
    }

    /// Requests an activation: [`Plugins::await_activation`] waits until it settles. Returns the
    /// location's progress channel and gate for [`Plugins::activate`].
    fn request(&mut self) -> PendingActivation {
        let progress = self.progress().clone();
        progress.send_modify(|(requested, _)| *requested += 1);
        PendingActivation { progress, gate: self.gate.clone(), settled: false }
    }

    /// Whether an activation is requested but not settled yet.
    fn pending(&self) -> bool {
        self.progress.as_ref().is_some_and(|p| {
            let (requested, settled) = *p.borrow();
            settled < requested
        })
    }
}

/// A requested activation of a location's plugins; settled once (at the latest when dropped, so an
/// aborted activation cannot leave [`Plugins::await_activation`] waiting).
struct PendingActivation {
    progress: watch::Sender<(u64, u64)>,
    gate: Arc<tokio::sync::Mutex<()>>,
    settled: bool,
}

impl PendingActivation {
    /// The activation is done (ran, skipped or superseded).
    fn settle(&mut self) {
        if !std::mem::replace(&mut self.settled, true) {
            self.progress.send_modify(|(_, settled)| *settled += 1);
        }
    }
}

impl Drop for PendingActivation {
    fn drop(&mut self) {
        self.settle();
    }
}

/// A native function the core exposes to plugins through `{"$fn": "rs:..."}` handles.
/// Re-checks a location's Console config after a Go-active refusal ([`Plugins::set_go_refusal`]).
pub type GoRefusalFn = Arc<dyn Fn(String) -> BoxFuture<'static, ()> + Send + Sync>;

pub type NativeFn = Arc<dyn Fn(Vec<Value>) -> BoxFuture<'static, Result<Value, ApiError>> + Send + Sync>;

/// Supplies the current tool domain value of a location (`tool.list`).
pub trait ToolSource: Send + Sync {
    fn tool_value(&self, key: String) -> BoxFuture<'static, Option<Value>>;
}

/// Domain change notifications for consumers of plugin-shaped state (e.g. MCP reconciliation).
#[derive(Debug, Clone)]
pub struct DomainChange {
    pub key: String,
    pub domain: String,
}

pub struct Plugins {
    global: Arc<oc_util::Global>,
    db: oc_storage::Database,
    bus: Bus,
    app_info: Value,
    /// The built-in GitHub Copilot plugin's runtime state and hooks.
    pub copilot: Arc<crate::copilot::Copilot>,
    /// The Sign in with ChatGPT account list and the OpenRouter user models (2.4.5).
    pub account_models: Arc<crate::account_models::AccountModels>,
    /// The built-in OpenAI provider plugins' loaded sign-in state.
    pub openai: Arc<crate::openai::OpenAi>,
    /// The built-in Azure provider plugin's Entra ID token hooks.
    pub azure: Arc<crate::azure::Azure>,
    /// The built-in Google AI plan plugin's session hooks.
    pub google_ai_plan: Arc<crate::google_ai_plan::GoogleAiPlan>,
    /// The built-in browser plugin's desktop attachments (`opencode.browser`).
    pub browsers: Arc<crate::browser::Browsers>,
    /// The built-in session warming plugin (`opencode.warming`).
    pub warming: Arc<crate::warming::Warming>,
    /// The built-in Claude Agent provider plugin (`opencode.provider.claude-agent`).
    pub claude: Arc<crate::claude_agent::ClaudeAgent>,
    /// The built-in LM Studio, Ollama and vLLM discovery plugins.
    pub local: Arc<crate::local_providers::LocalProviders>,
    /// The built-in LiteLLM provider plugin's discovery (2.5.1; no flag since 2.6.4).
    pub litellm: Arc<crate::litellm::LiteLlm>,
    /// The built-in gateway discovery plugin (`opencode.provider.discovery`, 2.6.4).
    pub gateway: Arc<crate::gateway::GatewayDiscovery>,
    /// The built-in Kong AI Gateway provider plugin's discovery (2.6.4).
    pub kong: Arc<crate::kong::Kong>,
    /// The built-in Portkey provider plugin's discovery (2.6.4, `portkey`).
    pub portkey: Arc<crate::portkey::Portkey>,
    /// The built-in Bifrost provider plugin's discovery (2.6.4, `bifrost`).
    pub bifrost: Arc<crate::bifrost::Bifrost>,
    /// Each location's latest model catalog, for built-in hooks that look up the request's model
    /// (`Model.Service.get` in upstream's plugins).
    catalogs: Mutex<HashMap<String, oc_ai::catalog::Catalog>>,
    api: RwLock<Option<Arc<dyn PluginApi>>>,
    host: OnceLock<PluginHost>,
    locations: Mutex<HashMap<String, LocState>>,
    cache: Mutex<HashMap<(String, String), (u64, u64, Value)>>,
    /// Native functions by location key and handle.
    natives: Mutex<HashMap<String, HashMap<String, NativeFn>>>,
    /// In-flight tool calls (call id → context) for native executors invoked by plugins.
    inflight: Mutex<HashMap<String, ToolContext>>,
    tool_source: RwLock<Option<Arc<dyn ToolSource>>>,
    /// Re-checks a location's Console config after a Go-active refusal (set by the engine).
    go_refusal: RwLock<Option<GoRefusalFn>>,
    changes: broadcast::Sender<DomainChange>,
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
    /// The location-less web search service with the built-in providers (the template every
    /// location's registry starts from).
    websearch: RwLock<Option<Arc<oc_tools::websearch::WebSearch>>>,
    /// Each location's web search registry (built-ins → plugin `websearch` transforms).
    websearch_by_key: Mutex<HashMap<String, Arc<oc_tools::websearch::WebSearch>>>,
    /// Decoded catalog transform results per (location, domain): (revision, input hash, value).
    catalog_cache: Mutex<HashMap<(String, String), (u64, u64, CatalogValue)>>,
    watched: Mutex<HashSet<PathBuf>>,
    /// Configured local plugin targets watched as trees (`watchConfiguredSources`), each folder below them except
    /// `FSUtil.ignoreGlobs`' (2.4.3, #66471).
    trees: Mutex<HashSet<PathBuf>>,
    /// Local plugins' `./gui-experimental` folders watched as trees (2.6.7 #73905), each with the entries of it the
    /// watch leaves out (`.git`, `node_modules`, `target`; like parcel's literal `ignore` paths, only directly below it).
    gui_trees: Mutex<HashMap<PathBuf, Vec<String>>>,
    /// Bumped whenever cached plugin `provider`/`model`/`integration` results are dropped (a
    /// reload, new registrations, a (re)activation): part of [`Plugins::catalog_state`].
    catalog_epoch: std::sync::atomic::AtomicU64,
    /// Projections of the gated domains (`State.changes`) per (location key, domain), as last notified.
    /// They outlive a location rebuild, as upstream reloads its States in place.
    published: Mutex<HashMap<(String, &'static str), String>>,
    projector: RwLock<Option<Projector>>,
    /// Each location's queue of notifications (see [`Plugins::notice`]).
    notices: Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<Notice>>>,
    /// Set by a server that announces configuration reloads itself: their activations wait for it.
    defer_reloads: std::sync::atomic::AtomicBool,
    /// Integrations each location's plugin transforms added in the last catalog build.
    plugin_integrations: Mutex<HashMap<String, HashSet<String>>>,
    /// The policy plugin's watch of the account behind each integration (started with the first location).
    me: Weak<Plugins>,
}

/// A location notification published in order with the location's others.
enum Notice {
    /// `<domain>.updated` unless the domain's projection is unchanged.
    Domain { domain: String, kind: &'static str, at: Option<oc_schema::types::LocationRef> },
    /// `plugin.updated`.
    Inventory { at: Option<oc_schema::types::LocationRef> },
    /// Answers once every notification queued before it was published.
    Flushed(tokio::sync::oneshot::Sender<()>),
}

impl Plugins {
    pub fn new(global: Arc<oc_util::Global>, db: oc_storage::Database, bus: Bus, version: &str) -> Arc<Plugins> {
        let (changes, _) = broadcast::channel(256);
        let cache = global.cache.clone();
        Arc::new_cyclic(|me| Plugins {
            global,
            claude: crate::claude_agent::ClaudeAgent::new(db.clone(), bus.clone(), me.clone()),
            local: crate::local_providers::LocalProviders::new(bus.clone(), me.clone()),
            db,
            copilot: crate::copilot::Copilot::new(bus.clone(), version),
            account_models: crate::account_models::AccountModels::new(bus.clone(), version),
            litellm: crate::litellm::new(bus.clone(), version),
            gateway: crate::gateway::GatewayDiscovery::new(bus.clone(), version),
            kong: crate::kong::new(bus.clone(), version),
            portkey: crate::portkey::new(bus.clone(), version),
            bifrost: crate::bifrost::new(bus.clone(), version),
            openai: Arc::new(crate::openai::OpenAi::new()),
            azure: Arc::default(),
            google_ai_plan: Arc::default(),
            browsers: crate::browser::Browsers::new(bus.clone(), version, cache),
            warming: crate::warming::Warming::new(),
            catalogs: Mutex::new(HashMap::new()),
            bus,
            // `App.Info` of the server (`App.configured(options.app)`: the CLI names itself "cli").
            app_info: json!({ "name": oc_util::version::ARTIFACT, "version": version, "channel": oc_util::version::CHANNEL }),
            api: RwLock::new(None),
            host: OnceLock::new(),
            locations: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
            natives: Mutex::new(HashMap::new()),
            inflight: Mutex::new(HashMap::new()),
            tool_source: RwLock::new(None),
            go_refusal: RwLock::new(None),
            changes,
            watcher: Mutex::new(None),
            websearch: RwLock::new(None),
            websearch_by_key: Mutex::new(HashMap::new()),
            catalog_cache: Mutex::new(HashMap::new()),
            watched: Mutex::new(HashSet::new()),
            trees: Mutex::new(HashSet::new()),
            gui_trees: Mutex::new(HashMap::new()),
            catalog_epoch: std::sync::atomic::AtomicU64::new(0),
            published: Mutex::new(HashMap::new()),
            projector: RwLock::new(None),
            notices: Mutex::new(HashMap::new()),
            defer_reloads: std::sync::atomic::AtomicBool::new(false),
            plugin_integrations: Mutex::new(HashMap::new()),
            me: me.clone(),
        })
    }

    /// Installs the function computing domain projections (the backend's list endpoints).
    pub fn set_projector(&self, projector: Projector) {
        *self.projector.write() = Some(projector);
    }

    fn gated(domain: &str) -> Option<&'static str> {
        GATED_DOMAINS.iter().copied().find(|d| *d == domain)
    }

    /// `State.changes`: whether `domain`'s projection at `key` differs from the last notified one (recording
    /// it). Ungated domains, and every domain without a projector, always notify.
    pub async fn domain_changed(&self, key: &str, domain: &str) -> bool {
        let Some(domain) = Self::gated(domain) else { return true };
        let projector = self.projector.read().clone();
        let Some(projector) = projector else { return true };
        let Some(projection) = projector(key.to_string(), domain).await else { return true };
        self.note_projection(key, domain, projection)
    }

    /// [`Plugins::domain_changed`] for a notify that follows the location's boot burst: with nothing recorded
    /// since the boot, the projection is compared with what the boot announced, which is taken to be the current
    /// one (recorded now, so the next notify compares with it).
    pub async fn domain_changed_since_boot(&self, key: &str, domain: &str) -> bool {
        if Self::gated(domain).is_some() && !self.has_projection(key, domain) {
            self.domain_changed(key, domain).await;
            return false;
        }
        self.domain_changed(key, domain).await
    }

    /// Waits until the notifications queued at `key` so far were published (each compares what it announces with
    /// the state at that point, like upstream's States notifying as they change).
    pub async fn flush_notices(&self, key: &str) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.notice(key, Notice::Flushed(tx));
        let _ = rx.await;
    }

    /// Records `domain`'s current projection at `key` unless one was recorded since the location's boot, so a
    /// built-in plugin's reload right after compares with what the location announced before its change.
    pub async fn baseline(&self, key: &str, domain: &str) {
        if Self::gated(domain).is_some() && !self.has_projection(key, domain) {
            self.domain_changed(key, domain).await;
        }
    }

    /// Whether a projection was recorded for `domain` at `key`.
    pub fn has_projection(&self, key: &str, domain: &str) -> bool {
        Self::gated(domain).is_some_and(|d| self.published.lock().contains_key(&(key.to_string(), d)))
    }

    /// Drops the projections recorded at `key` (a fresh boot notifies every domain again).
    pub fn forget_projections(&self, key: &str) {
        self.published.lock().retain(|(k, _), _| k != key);
    }

    /// Records a gated domain's projection at `key`; whether it differs from the last one recorded.
    pub fn note_projection(&self, key: &str, domain: &str, projection: String) -> bool {
        let Some(domain) = Self::gated(domain) else { return true };
        let mut published = self.published.lock();
        let entry = (key.to_string(), domain);
        if published.get(&entry) == Some(&projection) {
            return false;
        }
        published.insert(entry, projection);
        true
    }

    /// Publishes `<domain>.updated` at `at` unless the domain's projection is unchanged. Runs in its own task
    /// so a projection that needs the plugin host never waits on the host's event loop.
    fn notify_domain(&self, key: &str, domain: &str, at: Option<oc_schema::types::LocationRef>) {
        let Some(kind) = domain_event(domain) else { return };
        self.notice(key, Notice::Domain { domain: domain.to_string(), kind, at });
    }

    /// Queues a location notification. Each location publishes its notifications in the order they were
    /// queued, like upstream's States notifying one after another (a disabled plugin's refreshed domains,
    /// then its inventory). The queue runs in its own task, so a projection that needs the plugin host never
    /// waits on the host's event loop.
    fn notice(&self, key: &str, notice: Notice) {
        let tx = {
            let mut notices = self.notices.lock();
            notices
                .entry(key.to_string())
                .or_insert_with(|| {
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Notice>();
                    let (me, key) = (self.me.clone(), key.to_string());
                    tokio::spawn(async move {
                        while let Some(notice) = rx.recv().await {
                            let Some(me) = me.upgrade() else { return };
                            match notice {
                                Notice::Domain { domain, kind, at } => {
                                    if me.domain_changed(&key, &domain).await {
                                        me.bus.publish(kind, json!({}), at);
                                    }
                                }
                                Notice::Inventory { at } => {
                                    // Recorded, so a later configuration reload compares with what this announced.
                                    me.domain_changed(&key, "plugin").await;
                                    me.bus.publish("plugin.updated", json!({}), at);
                                }
                                Notice::Flushed(done) => {
                                    let _ = done.send(());
                                }
                            }
                        }
                    });
                    tx
                })
                .clone()
        };
        let _ = tx.send(notice);
    }

    /// Installs the [`PluginApi`] plugins call back into (the backend's, which serves the
    /// HTTP-equivalent methods). Must happen before the first plugin loads; without it the core's
    /// own [`CoreApi`] answers (storage, events, reloads).
    pub fn set_api(&self, api: Arc<dyn PluginApi>) {
        *self.api.write() = Some(api);
    }

    pub fn set_tool_source(&self, source: Arc<dyn ToolSource>) {
        *self.tool_source.write() = Some(source);
    }

    /// What a Go-active refusal runs for location `key` (the engine's Console refresh).
    pub fn set_go_refusal(&self, refresh: GoRefusalFn) {
        *self.go_refusal.write() = Some(refresh);
    }

    /// Re-checks location `key`'s Console config after a Go-active refusal (nothing without an engine).
    pub async fn go_refusal(&self, key: &str) {
        let refresh = self.go_refusal.read().clone();
        if let Some(refresh) = refresh {
            refresh(key.to_string()).await;
        }
    }

    /// Whether the OpenCode Console plugin's `http.response` hook applies to `provider_id` at location `key`: while
    /// signed in, for `opencode` and the providers the Console config lists.
    pub fn console_hooks(&self, key: &str, provider_id: &str) -> bool {
        if !self.builtin_enabled(key, crate::console_config::PLUGIN_ID) {
            return false;
        }
        let snapshot = crate::console_config::snapshot(key);
        snapshot.connection.is_some()
            && (provider_id == crate::console_config::INTEGRATION_ID
                || snapshot.remote.as_ref().and_then(|r| r.providers.as_ref()).is_some_and(|p| p.contains_key(provider_id)))
    }

    /// The built-in web search service locations fork their registries from (the first one wins).
    pub fn add_websearch(&self, websearch: Arc<oc_tools::websearch::WebSearch>) {
        let mut base = self.websearch.write();
        if base.is_none() {
            *base = Some(websearch);
        }
    }

    /// Location `key`'s web search service (upstream `WebSearch` is a location node): the
    /// built-in providers plus the providers the location's plugins registered. `None` before a
    /// base service was installed.
    pub fn websearch_for(&self, key: &str) -> Option<Arc<oc_tools::websearch::WebSearch>> {
        let base = self.websearch.read().clone()?;
        Some(
            self.websearch_by_key
                .lock()
                .entry(key.to_string())
                .or_insert_with(|| {
                    let websearch = base.fork();
                    websearch.set_deny(Some(self.websearch_policy(key)));
                    Arc::new(websearch)
                })
                .clone(),
        )
    }

    /// The policy plugin's `websearch.transform` (a `post` plugin, so it applies after every other one): a web
    /// search provider is withheld when `websearch.use` denies its id (2.2.7), or, as it shares its integration's
    /// id, when `integration.use` denies that integration with its active account.
    fn websearch_policy(&self, key: &str) -> oc_tools::websearch::DenyFn {
        let (me, key, db) = (self.me.clone(), key.to_string(), self.db.clone());
        Arc::new(move |id: &str| {
            let Some(plugins) = me.upgrade() else { return false };
            let statements = plugins.policies_at(&key);
            if statements.is_empty() {
                return false;
            }
            if !oc_config::policy::websearch_allowed(&statements, id) {
                return true;
            }
            let accounts = crate::policy::accounts(&crate::models::DbCredentials::all_of(&db).unwrap_or_default());
            crate::policy::integration_denied(&statements, &accounts, id)
        })
    }

    pub fn subscribe_changes(&self) -> broadcast::Receiver<DomainChange> {
        self.changes.subscribe()
    }

    /// The plugin host, when one was created.
    pub fn host(&self) -> Option<&PluginHost> {
        self.host.get()
    }

    fn me(&self) -> Arc<Plugins> {
        self.me.upgrade().expect("plugins alive")
    }

    pub(crate) fn host_or_create(&self) -> &PluginHost {
        self.host.get_or_init(|| {
            let api = self.api.read().clone().unwrap_or_else(|| Arc::new(CoreApi::new(self.me.clone())) as Arc<dyn PluginApi>);
            let host = PluginHost::new(HostOptions::from_global(&self.global, self.app_info.clone()), api);
            self.spawn_listeners(&host);
            host
        })
    }

    fn spawn_listeners(&self, host: &PluginHost) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        // Host notifications.
        let mut rx = host.subscribe();
        let weak = self.me.clone();
        handle.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let Some(plugins) = weak.upgrade() else { break };
                        plugins.host_event(event).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
        // `ctx.event.subscribe()`: forward every bus event while some plugin listens.
        let mut events = self.bus.subscribe();
        let weak = self.me.clone();
        handle.spawn(async move {
            loop {
                match events.recv().await {
                    Ok(env) => {
                        let Some(plugins) = weak.upgrade() else { break };
                        let Some(host) = plugins.host.get() else { continue };
                        if !host.wants_events() {
                            continue;
                        }
                        let location = plugins
                            .bus
                            .route(&env)
                            .map(|l| LocationRef { directory: l.directory, workspace_id: l.workspace_id });
                        let wire = serde_json::to_value(&*env).unwrap_or(Value::Null);
                        host.publish_event(location.as_ref(), &wire);
                        // `session.moved` routes to the session's old and new Locations (core/src/bus.ts `prepareRoutes`).
                        if env.kind == "session.moved"
                            && let Ok(target) = serde_json::from_value::<LocationRef>(env.data["location"].clone())
                            && location.as_ref().is_none_or(|l| l.directory != target.directory || l.workspace_id != target.workspace_id)
                        {
                            host.publish_event(Some(&target), &wire);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
    }

    async fn host_event(&self, event: HostEvent) {
        match event {
            HostEvent::Watch { file, ignore } if !ignore.is_empty() => self.watch_gui(file, ignore),
            HostEvent::Watch { file, .. } => self.watch_file(file),
            // An activation announces its own changes once it finished (`Plugins::activate`).
            HostEvent::PluginsChanged { activation: true, .. } => {}
            HostEvent::PluginsChanged { location, activation: false } => self.announce(&location.key()),
            HostEvent::DomainsChanged { location, domains, activation } => {
                let key = location.key();
                let settled = self.locations.lock().get(&key).is_some_and(|s| s.announced.is_some());
                for domain in domains {
                    self.cache.lock().remove(&(key.clone(), domain.clone()));
                    self.catalog_changed(&domain);
                    if settled && !activation {
                        self.notify_domain(&key, &domain, Some(oc_schema::types::LocationRef { directory: key.clone(), workspace_id: None }));
                    }
                    if domain == "websearch" && settled {
                        self.search_providers(&key).await;
                    }
                    let _ = self.changes.send(DomainChange { key: key.clone(), domain });
                }
            }
            HostEvent::Restarted => {
                self.cache.lock().clear();
                self.catalog_changed("*");
                let keys: Vec<String> = self.locations.lock().keys().cloned().collect();
                for key in keys {
                    for domain in ["agent", "command", "skill", "tool", "mcp", "reference", "model", "provider", "integration", "websearch", "vcs", "worktree"] {
                        let _ = self.changes.send(DomainChange { key: key.clone(), domain: domain.into() });
                    }
                }
            }
            HostEvent::Crashed { status } => tracing::warn!(%status, "plugin host crashed"),
            HostEvent::HooksChanged { .. } | HostEvent::RpcChanged { .. } => {}
        }
    }

    /// Publishes `plugin.updated` when the inventory differs from the last announced one (only once
    /// the location's first activation settled; the boot notifications announce that one).
    fn announce(&self, key: &str) {
        let inventory = self.inventory(key);
        let gui = self.gui_revisions(key);
        let previous = {
            let mut locations = self.locations.lock();
            let Some(state) = locations.get_mut(key) else { return };
            match &state.announced {
                Some(previous) if *previous != inventory || state.announced_gui != gui => {
                    state.announced_gui = gui;
                    state.announced.replace(inventory.clone())
                }
                _ => None,
            }
        };
        let Some(previous) = previous else { return };
        let at = Some(oc_schema::types::LocationRef { directory: key.to_string(), workspace_id: None });
        // A plugin disabled after a failing transform: its registrations are refreshed, including
        // the domain whose rebuild failed (`State.group` refresh), before the inventory update.
        let failed = |list: &[Value], id: &str| list.iter().any(|p| p["id"] == id && p["state"]["status"] == "failed");
        for plugin in &inventory {
            let Some(id) = plugin.get("id").and_then(Value::as_str) else { continue };
            if failed(&previous, id) {
                continue;
            }
            let Some(error) = plugin.pointer("/state/error").and_then(Value::as_str) else { continue };
            let Some(domain) = error.strip_prefix("Plugin disabled after ").and_then(|r| r.split_once(".transform failed")).map(|(d, _)| d) else { continue };
            self.cache.lock().remove(&(key.to_string(), domain.to_string()));
            self.catalog_changed(domain);
            // The failed domain is compared with what it last announced. With nothing recorded since the
            // location booted, that is the boot burst (or the rebuild that failed), which upstream computes
            // after the failure disabled the plugin (`State.get` rebuilds without the failed group before its
            // notify reads the value): unchanged, so `State.changes` publishes nothing.
            if domain_event(domain).is_some() && (Self::gated(domain).is_none() || self.has_projection(key, domain)) {
                self.notify_domain(key, domain, at.clone());
            }
            let _ = self.changes.send(DomainChange { key: key.to_string(), domain: domain.to_string() });
        }
        self.notice(key, Notice::Inventory { at });
    }

    /// Rebuilds every domain plugins transform at the location, like the domain States' notify at
    /// the end of an activation batch (a failing transform disables its plugin right away).
    pub async fn rebuild(&self, location: &Arc<Location>) {
        let Some(host) = self.host.get() else { return };
        let domains = host.transform_domains(&LocationRef::new(location.key.clone()));
        let version = self.app_info["version"].as_str().unwrap_or_default().to_string();
        for domain in domains {
            match domain.as_str() {
                "agent" => {
                    self.agents(location, &self.global.home).await;
                }
                "skill" => {
                    self.skills(location, &self.global, &version).await;
                }
                "reference" => {
                    self.references(location, &self.global).await;
                }
                "mcp" => {
                    let sections = crate::mcp::sections(location);
                    self.mcp_servers(location, oc_mcp::config::merge_documents(sections.iter())).await;
                }
                "command" => {
                    self.commands(&location.key, vec![]).await;
                }
                "tool" => {
                    self.tool_list(&location.key).await;
                }
                "websearch" => self.search_providers(&location.key).await,
                _ => {}
            }
        }
    }

    fn watch_file(&self, file: PathBuf) {
        if oc_config::discovery::filewatcher_disabled() || !self.watched.lock().insert(file.clone()) {
            return;
        }
        self.watch_path(&file);
    }

    /// 2.6.7 (#73905): a local plugin's `./gui-experimental` folder is watched with everything below it except the
    /// `ignore`d entries of it, so editing any GUI file reloads the plugin (and its GUI revision) without touching the
    /// server entry. A missing folder is watched where its nearest existing ancestor is (`watchTarget`).
    fn watch_gui(&self, folder: PathBuf, ignore: Vec<String>) {
        if oc_config::discovery::filewatcher_disabled() {
            return;
        }
        if !folder.is_dir() {
            let mut ancestor = folder.as_path();
            while let Some(parent) = ancestor.parent() {
                ancestor = parent;
                if ancestor.exists() {
                    return self.watch_file(ancestor.to_path_buf());
                }
            }
            return;
        }
        {
            let mut trees = self.gui_trees.lock();
            if trees.get(&folder) == Some(&ignore) {
                return;
            }
            trees.insert(folder.clone(), ignore.clone());
        }
        self.watch_gui_folders(&folder, &folder, &ignore);
    }

    /// Watches `folder` (inside the GUI tree `root`) and the folders below it, except the `ignore`d entries of `root`.
    fn watch_gui_folders(&self, root: &Path, folder: &Path, ignore: &[String]) {
        let mut pending = vec![folder.to_path_buf()];
        while let Some(next) = pending.pop() {
            if gui_ignored(root, &next, ignore) {
                continue;
            }
            self.watch_path(&next);
            let Ok(entries) = std::fs::read_dir(&next) else { continue };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    pending.push(entry.path());
                }
            }
        }
    }

    /// The GUI tree a change at `path` belongs to, outside its ignored entries.
    fn in_gui_tree(&self, path: &Path) -> Option<(PathBuf, Vec<String>)> {
        self.gui_trees
            .lock()
            .iter()
            .find(|(root, ignore)| path.starts_with(root) && !gui_ignored(root, path, ignore))
            .map(|(root, ignore)| (root.clone(), ignore.clone()))
    }

    /// `watchConfiguredSources`: a configured local plugin outside the config roots is watched where it lives, a
    /// folder with every folder below it except dependency and VCS folders (`ignore: FSUtil.ignoreGlobs`, 2.4.3
    /// #66471), so `bun install` or a commit there doesn't reload plugins. Watches start on first sighting and stay.
    fn watch_configured(&self, target: &Path) {
        if oc_config::discovery::filewatcher_disabled() || !self.trees.lock().insert(target.to_path_buf()) {
            return;
        }
        if target.is_dir() {
            self.watch_folders(target);
        } else {
            self.watch_path(target);
        }
    }

    /// Watches `folder` and the folders below it that no ignored folder holds.
    fn watch_folders(&self, folder: &Path) {
        let mut pending = vec![folder.to_path_buf()];
        while let Some(next) = pending.pop() {
            self.watch_path(&next);
            let Ok(entries) = std::fs::read_dir(&next) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let ignored = name.to_str().is_some_and(|n| oc_config::discovery::IGNORED_DIRECTORIES.contains(&n));
                if !ignored && entry.file_type().is_ok_and(|t| t.is_dir()) {
                    pending.push(entry.path());
                }
            }
        }
    }

    /// Whether a change at `path` comes from a watched tree, outside its ignored folders.
    fn in_tree(&self, path: &Path) -> bool {
        self.trees.lock().iter().any(|root| in_tree(root, path))
    }

    fn watch_path(&self, file: &Path) {
        let mut watcher = self.watcher.lock();
        if watcher.is_none() {
            let weak = self.me.clone();
            let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
            let created = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let Ok(event) = event else { return };
                if matches!(event.kind, notify::EventKind::Access(_)) {
                    return;
                }
                for path in event.paths {
                    let _ = tx.send(path);
                }
            });
            match created {
                Ok(w) => *watcher = Some(w),
                Err(error) => {
                    tracing::warn!(%error, "plugin file watcher unavailable");
                    return;
                }
            }
            handle.spawn(async move {
                while let Some(first) = rx.recv().await {
                    let mut changed = vec![first];
                    // Debounce like upstream's supervisor (100 ms).
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
                    while let Ok(Some(path)) = tokio::time::timeout_at(deadline, rx.recv()).await {
                        changed.push(path);
                    }
                    let Some(plugins) = weak.upgrade() else { break };
                    plugins.files_changed(&changed).await;
                }
            });
        }
        if let Some(w) = watcher.as_mut() {
            use notify::Watcher;
            if let Err(error) = w.watch(file, notify::RecursiveMode::NonRecursive) {
                tracing::debug!(%error, file = %file.display(), "cannot watch plugin file");
            }
        }
    }

    async fn files_changed(&self, files: &[PathBuf]) {
        // A folder created in a watched tree is watched too.
        for file in files.iter().filter(|f| f.is_dir() && self.in_tree(f)) {
            self.watch_folders(file);
        }
        for file in files.iter().filter(|f| f.is_dir()) {
            if let Some((root, ignore)) = self.in_gui_tree(file) {
                self.watch_gui_folders(&root, file, &ignore);
            }
        }
        // Changes a module the plugin loaded did not make count only outside the ignored folders of a configured
        // target (2.4.3, #66471).
        let counted: Vec<&PathBuf> = {
            let watched = self.watched.lock();
            files.iter().filter(|f| watched.contains(*f) || self.in_tree(f) || self.in_gui_tree(f).is_some()).collect()
        };
        if counted.is_empty() {
            return;
        }
        // The sidecar names a GUI folder by its real path, which a local target may reach through a link.
        let under = |file: &Path, local: &Path| {
            file.starts_with(local) || oc_util::fs::canonicalize(local).is_ok_and(|real| file.starts_with(real))
        };
        let targets: Vec<Arc<Location>> = {
            let locations = self.locations.lock();
            locations
                .values()
                .filter(|s| counted.iter().any(|f| s.locals.iter().any(|l| under(f, l))))
                .filter_map(|s| s.location.clone())
                .collect()
        };
        for location in targets {
            tracing::info!(location = %location.key, "plugin source changed; reloading plugins");
            self.load(location, true).await;
        }
    }

    /// Activates the location's plugins when its configuration changed since the last load
    /// (`PluginSupervisor.activate`). Returns immediately; activation runs in the background and
    /// [`Plugins::await_activation`] waits for it.
    pub fn ensure(&self, location: &Arc<Location>) {
        self.ensure_with(location, false);
    }

    /// [`Plugins::ensure`] for a configuration reload (`config.updated`). Upstream's supervisor activates on
    /// that event (debounced), after the reloaded configuration notified: with a server that announces reloads
    /// ([`Plugins::defer_reload_activations`]), the activation starts at [`Plugins::release_reload`].
    pub fn ensure_reload(&self, location: &Arc<Location>) {
        self.ensure_with(location, self.defer_reloads.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// Reload activations wait for [`Plugins::release_reload`] from now on.
    pub fn defer_reload_activations(&self) {
        self.defer_reloads.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// The location's configuration reload notified: start the activation it requested.
    pub fn release_reload(&self, key: &str) {
        let release = self.locations.lock().get_mut(key).and_then(|s| s.release.take());
        if let Some(release) = release {
            let _ = release.send(());
        }
    }

    fn ensure_with(&self, location: &Arc<Location>, defer: bool) {
        self.local.observe(&location.key, &location.entries);
        let ops = operations(location);
        let fingerprint = serde_json::to_string(&ops).unwrap_or_default();
        let pending = {
            let mut locations = self.locations.lock();
            let state = locations.entry(location.key.clone()).or_default();
            state.location = Some(location.clone());
            if state.fingerprint.as_deref() == Some(fingerprint.as_str()) {
                return;
            }
            if ops.is_empty()
                && self.host.get().is_none_or(|h| h.packages(&LocationRef::new(location.key.clone())).is_empty())
                && state.result.is_none()
                && !state.pending()
            {
                // Nothing configured and nothing running: built-ins only, no host needed.
                state.fingerprint = Some(fingerprint);
                let first = state.announced.is_none();
                state.announced.get_or_insert_with(Vec::new);
                state.report_plugins.get_or_insert_with(|| crate::skills::configured_plugins(location));
                drop(locations);
                // The browser plugin starts with the location: it first revokes the grants a crashed server left behind.
                if first {
                    self.browsers.reconcile_stale_grants(&oc_schema::types::LocationRef { directory: location.key.clone(), workspace_id: None });
                }
                return;
            }
            // Claim this configuration now: a second `ensure` for the same location (the runner and
            // the backend each load locations) must not start another load before this one runs.
            state.fingerprint = Some(fingerprint);
            // Only a location whose plugins already activated waits for its reload's notifications.
            let release = (defer && state.announced.is_some()).then(|| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                state.release = Some(tx);
                rx
            });
            (state.request(), release)
        };
        let me = self.me();
        let location = location.clone();
        tokio::spawn(async move {
            let (pending, release) = pending;
            if let Some(release) = release {
                // A reload whose notifications never come (a lost `config.updated`) must not stall activation.
                let _ = tokio::time::timeout(RELEASE_TIMEOUT, release).await;
            }
            me.activate(location, false, pending).await;
        });
    }

    /// Loads (or reloads) a location's plugins and waits for activation.
    pub async fn load(&self, location: Arc<Location>, force: bool) {
        let pending = self.locations.lock().entry(location.key.clone()).or_default().request();
        self.activate(location, force, pending).await;
    }

    /// Runs a requested activation once the location's earlier ones finished. Without `force` it is skipped
    /// when a later configuration superseded it (that one activates next: the supervisor activates the latest
    /// operations) or when its configuration is the one already active. A forced one activates the latest
    /// configuration.
    async fn activate(&self, mut location: Arc<Location>, force: bool, mut pending: PendingActivation) {
        let _turn = pending.gate.clone().lock_owned().await;
        let mut ops = operations(&location);
        let mut fingerprint = serde_json::to_string(&ops).unwrap_or_default();
        let key = location.key.clone();
        {
            let mut locations = self.locations.lock();
            // A location closed since the request has nothing to activate.
            let Some(state) = locations.get_mut(&key).filter(|s| s.progress.as_ref().is_some_and(|p| p.same_channel(&pending.progress)))
            else {
                return;
            };
            let superseded = state.fingerprint.as_deref() != Some(fingerprint.as_str());
            let active = state.loaded.as_deref() == Some(fingerprint.as_str()) && state.result.is_some();
            if !force && (superseded || active) {
                return;
            }
            if superseded && let Some(latest) = state.location.clone() {
                location = latest;
                ops = operations(&location);
                fingerprint = serde_json::to_string(&ops).unwrap_or_default();
            }
            state.fingerprint = Some(fingerprint.clone());
            state.loaded = Some(fingerprint);
            state.location = Some(location.clone());
            state.locals = ops
                .iter()
                .filter_map(|op| match op {
                    Operation::Add { target, .. } if Path::new(target).has_root() => Some(PathBuf::from(target)),
                    _ => None,
                })
                .collect();
        }
        let locals = self.locations.lock().get(&key).map(|s| s.locals.clone()).unwrap_or_default();
        for target in &locals {
            self.watch_configured(target);
        }
        let browser = self.browser_generation(&key);
        let warming = self.generation_through(&key, crate::warming::PLUGIN_ID);
        let before = self.generation(&key);
        let host = self.host_or_create();
        let info = json!({
            "directory": key,
            "project": {
                "id": location.project.id,
                "directory": location.project.directory.display().to_string(),
                "canonical": location.project.canonical.display().to_string(),
            },
        });
        // `PluginModule.load`: managed policy (`plugin.use` on what npm installs for the target) blocks a plugin
        // before it loads. Every config statement counts, even with `opencode.config.policy` disabled.
        let statements = crate::policy::statements(&location.entries);
        let blocked: Option<oc_plugin::host::BlockedFn> = (!statements.is_empty()).then(|| {
            Arc::new(move |target: &str| {
                oc_config::policy::plugin_blocked(&statements, target, &std::env::current_dir().unwrap_or_default())
            }) as oc_plugin::host::BlockedFn
        });
        let result = host
            .load(LoadRequest { location: LocationRef::new(key.clone()), info, operations: ops, internal: internal_plugins(), blocked })
            .await;
        let first = {
            let mut locations = self.locations.lock();
            let Some(state) = locations.get_mut(&key).filter(|s| s.progress.as_ref().is_some_and(|p| p.same_channel(&pending.progress)))
            else {
                return;
            };
            state.result = Some(result);
            state.announced.is_none()
        };
        // The registry restarts every plugin from the first one whose (id, revision) changed.
        let after = self.generation(&key);
        let restart = after.iter().zip(&before).position(|(a, b)| a != b).or((after.len() != before.len()).then(|| after.len().min(before.len())));
        let restarted = |id: &str| restart.is_some_and(|r| after.iter().position(|(p, _)| p == id).is_some_and(|i| r <= i));
        if (first || restarted("opencode.skill"))
            && let Some(state) = self.locations.lock().get_mut(&key)
        {
            state.report_plugins = Some(crate::skills::configured_plugins(&location));
        }
        // The browser plugin's attachments end when it restarts or is disabled.
        if browser.is_some() && browser != self.browser_generation(&key) {
            self.browsers.restart(&key);
        }
        // A browser plugin that started or restarted first revokes the grants a crashed server left behind, as its
        // `make` does.
        if (first || browser != self.browser_generation(&key)) && self.browser_generation(&key).is_some() {
            self.browsers.reconcile_stale_grants(&oc_schema::types::LocationRef { directory: key.clone(), workspace_id: None });
        }
        // So do the warming plugin's loops.
        if warming.is_some() && warming != self.generation_through(&key, crate::warming::PLUGIN_ID) {
            self.warming.close(&key);
        }
        // Every cached domain of this location may have changed.
        self.cache.lock().retain(|(k, _), _| *k != key);
        self.catalog_cache.lock().retain(|(k, _), _| *k != key);
        self.catalog_changed("*");
        let inventory = first.then(|| (self.inventory(&key), self.gui_revisions(&key)));
        if let Some((inventory, gui)) = inventory
            && let Some(state) = self.locations.lock().get_mut(&key)
        {
            state.announced = Some(inventory);
            state.announced_gui = gui;
        }
        // Upstream's State shows each registration as soon as it is made: plugin web search providers are listed
        // once activation settles, now that `websearch.providers` callers no longer wait behind other routes.
        if first {
            self.search_providers(&key).await;
        }
        pending.settle();
        if !first {
            // The restart runs inside one `State.batch`: the States it touched notify (the gated ones when their
            // projection changed), then the inventory.
            if restart.is_some() {
                self.search_providers(&key).await;
                let at = Some(oc_schema::types::LocationRef { directory: key.clone(), workspace_id: None });
                for domain in activation_notifications(restarted(crate::policy::PLUGIN_ID), restarted("opencode.config.provider")) {
                    self.notify_domain(&key, domain, at.clone());
                }
            }
            self.announce(&key);
            self.rebuild(&location).await;
        }
    }

    /// `Plugin.awaitActivation`: waits until every requested activation of the location settled.
    pub async fn await_activation(&self, key: &str) {
        let rx = {
            let mut locations = self.locations.lock();
            let Some(state) = locations.get_mut(key) else { return };
            state.progress().subscribe()
        };
        let mut rx = rx;
        let _ = rx.wait_for(|(requested, settled)| settled >= requested).await;
    }

    /// Whether the location's first activation finished (plugins configured or not).
    pub fn activated(&self, key: &str) -> bool {
        self.locations.lock().get(key).is_some_and(|s| s.announced.is_some())
    }

    /// Whether the location has plugin operations (so its boot is asynchronous).
    pub fn has_operations(location: &Location) -> bool {
        !operations(location).is_empty()
    }

    /// The enabled plugins up to and including `opencode.browser`, as (id, revision) in boot order;
    /// `None` when the browser plugin is disabled. Unchanged, the browser plugin keeps running across an
    /// activation (`Plugin.activate`'s prefix diff).
    fn browser_generation(&self, key: &str) -> Option<Vec<(String, String)>> {
        self.generation_through(key, crate::browser::PLUGIN_ID)
    }

    /// The enabled plugins up to and including `id` (`None` when it is disabled): the plugin restarted or stopped
    /// when this changes.
    fn generation_through(&self, key: &str, id: &str) -> Option<Vec<(String, String)>> {
        let entries = self.generation(key);
        let index = entries.iter().position(|(p, _)| p == id)?;
        Some(entries[..=index].to_vec())
    }

    /// The enabled plugins as (id, revision) in boot order.
    fn generation(&self, key: &str) -> Vec<(String, String)> {
        let locations = self.locations.lock();
        match locations.get(key).and_then(|s| s.result.as_ref()) {
            Some(result) => result
                .resolution
                .plugins
                .iter()
                .map(|p| match p {
                    oc_plugin::supervisor::Entry::Internal(id) => (id.clone(), "internal".to_string()),
                    oc_plugin::supervisor::Entry::Package(p) => (p.id.clone(), p.revision.clone()),
                })
                .collect(),
            None => BUILTIN_PLUGINS.iter().map(|id| (id.to_string(), "internal".to_string())).collect(),
        }
    }

    /// Closes a location's plugins (cleanup functions run) and forgets its state.
    pub async fn close(&self, key: &str) {
        self.browsers.close_location(key);
        self.copilot.close(key);
        self.account_models.close(key);
        self.litellm.close(key);
        self.gateway.close(key);
        self.kong.close(key);
        self.portkey.close(key);
        self.bifrost.close(key);
        // The Claude Agent plugin's scope ends; live `claude` processes are handed over to the next owner.
        self.claude.close(key);
        self.local.close(key);
        let state = self.locations.lock().remove(key);
        self.websearch_by_key.lock().remove(key);
        self.plugin_integrations.lock().remove(key);
        self.cache.lock().retain(|(k, _), _| k != key);
        self.catalog_cache.lock().retain(|(k, _), _| k != key);
        self.catalog_changed("*");
        self.natives.lock().remove(key);
        if state.is_some_and(|s| s.result.is_some())
            && let Some(host) = self.host.get()
        {
            host.close_location(&LocationRef::new(key.to_string())).await;
        }
        // The location's AI SDK models and SDKs (`AISDK` is a location node upstream).
        if let Some(host) = self.host.get() {
            host.aisdk_close(&LocationRef::new(key.to_string())).await;
        }
    }

    /// Stops the sidecar (server exit).
    pub async fn shutdown(&self) {
        if let Some(host) = self.host.get() {
            host.shutdown().await;
        }
    }

    /// `plugin.list`: the location's inventory in upstream order.
    pub fn inventory(&self, key: &str) -> Vec<Value> {
        let locations = self.locations.lock();
        match locations.get(key).and_then(|s| s.result.as_ref()) {
            Some(result) => {
                // The sidecar's latest inventory (a plugin disabled after a failing transform).
                let mut result = result.clone();
                if let Some(host) = self.host.get() {
                    let packages = host.packages(&LocationRef::new(key.to_string()));
                    if !packages.is_empty() {
                        result.packages = packages;
                    }
                }
                result.inventory(builtin_info)
            }
            None => BUILTIN_PLUGINS.iter().map(|id| builtin_info(id)).collect(),
        }
    }

    /// The `./gui-experimental` revisions of the location's loaded plugins, in boot order.
    fn gui_revisions(&self, key: &str) -> Vec<Option<String>> {
        let locations = self.locations.lock();
        let Some(result) = locations.get(key).and_then(|s| s.result.as_ref()) else { return Vec::new() };
        result
            .resolution
            .packages
            .values()
            .map(|loaded| loaded.gui.as_ref().and_then(|gui| gui["revision"].as_str()).map(str::to_string))
            .collect()
    }

    /// `Plugin.gui`: the `Plugin.GuiBundle` of the active plugin `id` at the location, when it has a Psychoscript
    /// `./gui-experimental` manifest (2.6.4). With `include_files` (2.6.7 `include=files`) the folder's kept files are
    /// read now: the answer's revision covers them, and they are left out when it equals `known` (the caller's
    /// `revision`). A folder over a limit answers `filesError` with the bundle's own revision and no files.
    pub async fn gui(&self, key: &str, id: &str, include_files: bool, known: Option<&str>) -> Option<Value> {
        let active = self
            .inventory(key)
            .iter()
            .any(|plugin| plugin["id"] == id && plugin.pointer("/state/status").and_then(Value::as_str) != Some("failed"));
        if !active {
            return None;
        }
        let mut bundle = {
            let locations = self.locations.lock();
            let result = locations.get(key)?.result.as_ref()?;
            let gui = result.resolution.packages.values().find(|loaded| loaded.id == id)?.gui.as_ref()?;
            json!({
                "directory": gui["directory"],
                "manifest": gui["manifest"],
                "revision": gui["revision"],
                "options": gui["options"],
            })
        };
        if !include_files {
            return Some(bundle);
        }
        let directory = bundle["directory"].as_str().unwrap_or_default().to_string();
        let revision = bundle["revision"].as_str().unwrap_or_default().to_string();
        let read = match self.host.get() {
            Some(host) => host.gui_files(&directory, &revision, known.filter(|k| !k.is_empty())).await,
            None => Err("Plugin host is not running".to_string()),
        };
        match read {
            Ok(read) => {
                for field in ["revision", "files", "filesError"] {
                    if let Some(value) = read.get(field) {
                        bundle[field] = value.clone();
                    }
                }
            }
            Err(error) => bundle["filesError"] = Value::String(error),
        }
        Some(bundle)
    }

    /// Enabled plugin ids (built-in gating), `None` when the location loaded no operations.
    pub fn enabled(&self, key: &str) -> Option<Vec<String>> {
        self.locations.lock().get(key).and_then(|s| s.result.as_ref()).map(|r| r.resolution.enabled_ids())
    }

    /// Whether a built-in plugin is enabled at the location (`-opencode.browser`, `-*`, ...).
    pub fn builtin_enabled(&self, key: &str, id: &str) -> bool {
        self.enabled(key).is_none_or(|ids| ids.iter().any(|i| i == id))
    }

    // ---------------------------------------------------------------------------------- hooks

    /// The server version (`App.Info.version`).
    pub fn version(&self) -> &str {
        self.app_info["version"].as_str().unwrap_or_default()
    }

    /// Records the catalog location `key` serves (`None`: the location closed).
    pub fn set_catalog(&self, key: &str, catalog: Option<oc_ai::catalog::Catalog>) {
        match catalog {
            Some(catalog) => self.catalogs.lock().insert(key.to_string(), catalog),
            None => self.catalogs.lock().remove(key),
        };
    }

    /// The latest catalog of location `key`.
    pub fn catalog(&self, key: &str) -> Option<oc_ai::catalog::Catalog> {
        self.catalogs.lock().get(key).cloned()
    }

    /// Whether `provider_id` names an identity in location `key`'s latest catalog (its requests send the identity's
    /// token).
    pub fn names_identity(&self, key: &str, provider_id: &str) -> bool {
        self.catalogs
            .lock()
            .get(key)
            .and_then(|c| c.provider(provider_id))
            .and_then(|p| p.experimental.as_ref())
            .is_some_and(|e| e.identity.is_some())
    }

    /// The configuration entries of location `key`'s latest activation.
    pub fn entries(&self, key: &str) -> Option<Vec<oc_config::schema::Entry>> {
        self.locations.lock().get(key)?.location.as_ref().map(|l| l.entries.clone())
    }

    /// Whether the built-in GitHub Copilot plugin runs at the location.
    pub fn copilot_enabled(&self, key: &str) -> bool {
        self.builtin_enabled(key, crate::copilot::PLUGIN_ID)
    }

    /// Whether the built-in Azure plugin's Entra hooks apply to `provider_id`'s requests at the location.
    /// A provider that names an identity sends that identity's token instead, even with an Azure CLI connection (2.6.4).
    pub fn azure_hooks(&self, key: &str, provider_id: &str) -> bool {
        provider_id == crate::azure::PROVIDER_ID
            && self.builtin_enabled(key, crate::azure::PLUGIN_ID)
            && !self.names_identity(key, provider_id)
    }

    /// Whether the built-in Google AI plan plugin's session hooks apply to `provider_id`'s requests at the location.
    pub fn google_ai_plan_hooks(&self, key: &str, provider_id: &str) -> bool {
        provider_id == crate::google_ai_plan::PROVIDER_ID && self.builtin_enabled(key, crate::google_ai_plan::PLUGIN_ID)
    }

    pub fn has_hook(&self, key: &str, hook: &str, provider_id: Option<&str>) -> bool {
        self.host.get().is_some_and(|h| h.has_hook(&LocationRef::new(key.to_string()), hook, provider_id))
    }

    /// `PluginHooks.trigger`: runs the plugin callbacks of `hook` and returns the mutated event
    /// (the event itself, without IPC, when nothing is registered).
    pub async fn trigger(&self, key: &str, hook: &str, event: Value) -> Result<Value, HookError> {
        match self.host.get() {
            Some(host) => host.trigger_hook(&LocationRef::new(key.to_string()), hook, event).await,
            None => Ok(event),
        }
    }

    /// The latest location with this key, as the plugins last saw it.
    pub fn location(&self, key: &str) -> Option<Arc<Location>> {
        self.locations.lock().get(key).and_then(|state| state.location.clone())
    }

    /// `shell.create.before`: plugins may rewrite the command, cwd, timeout, shell and env.
    pub async fn shell_before(&self, key: &str, invocation: &mut oc_tools::host::ShellInvocation) -> Result<(), String> {
        if !self.has_hook(key, "shell.create.before", None) {
            return Ok(());
        }
        let event = json!({
            "command": invocation.command,
            "cwd": invocation.cwd,
            "timeout": invocation.timeout,
            "shell": invocation.shell,
            "env": invocation.env,
        });
        let out = self.trigger(key, "shell.create.before", event).await.map_err(|e| e.to_string())?;
        if let Some(v) = out.get("command").and_then(Value::as_str) {
            invocation.command = v.to_string();
        }
        if let Some(v) = out.get("cwd").and_then(Value::as_str) {
            invocation.cwd = v.to_string();
        }
        if let Some(v) = out.get("timeout").and_then(Value::as_f64) {
            invocation.timeout = v.max(0.0) as u64;
        }
        if let Some(v) = out.get("shell").and_then(Value::as_str) {
            invocation.shell = v.to_string();
        }
        if let Some(env) = out.get("env").and_then(Value::as_object) {
            invocation.env = env.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect();
        }
        Ok(())
    }

    /// The session's location key.
    pub fn session_key(&self, session_id: &str) -> Option<String> {
        self.db.session_get(session_id).ok().flatten().map(|s| s.location.directory)
    }

    // ---------------------------------------------------------------------------- transforms

    /// Applies the plugin transforms of `domain` (registration order) to the native `pre` value.
    /// Cached until the registrations or the input change.
    pub async fn transform(&self, key: &str, domain: &str, value: Value) -> Value {
        let Some(host) = self.host.get() else { return value };
        let location = LocationRef::new(key.to_string());
        if !host.transform_domains(&location).iter().any(|d| d == domain) {
            return value;
        }
        let revision = host.domain_revision(&location, domain);
        let input = hash_value(&value);
        let cache_key = (key.to_string(), domain.to_string());
        if let Some((r, h, out)) = self.cache.lock().get(&cache_key)
            && *r == revision
            && *h == input
        {
            return out.clone();
        }
        match host.transform_ref(&location, domain, &value).await {
            Ok(Some(out)) => {
                // The catalog domains keep their decoded result instead (`catalog_cache`): a raw
                // copy of every provider record and model would only double the memory held.
                if !matches!(domain, "provider" | "model") {
                    self.cache.lock().insert(cache_key, (revision, input, out.clone()));
                }
                out
            }
            Ok(None) => value,
            Err(error) => {
                tracing::error!(%error, domain, "plugin transform failed");
                value
            }
        }
    }

    /// [`Plugins::transform`] of a catalog domain (`provider`, `model`), whose input holds every
    /// provider record and model: the sidecar keeps the input under its fingerprint `input`, so a
    /// rebuild with unchanged native records (e.g. after a plugin's `provider.reload()`) neither
    /// builds nor sends it again. `None` when no plugin transforms the domain or the transform failed.
    async fn transform_catalog(&self, key: &str, domain: &str, input: u64, value: impl FnOnce() -> Value) -> Option<Value> {
        let host = self.host.get()?;
        match host.transform_keyed(&LocationRef::new(key.to_string()), domain, input, value).await {
            Ok(out) => out,
            Err(error) => {
                tracing::error!(%error, domain, "plugin transform failed");
                None
            }
        }
    }

    /// A built-in plugin changed location `key`'s integrations (a connection status): `integration.updated` when
    /// the integration list's projection changed.
    pub fn integrations_changed(&self, key: &str) {
        self.notify_domain(key, "integration", Some(oc_schema::types::LocationRef { directory: key.to_string(), workspace_id: None }));
    }

    /// A built-in plugin's `ctx.provider.reload()` at location `key` (as a plugin's `provider.reload`).
    /// The model state depends on the providers, so it notifies too.
    pub fn provider_reload(&self, key: &str) {
        self.invalidate(key, "provider");
        let at = oc_schema::types::LocationRef { directory: key.to_string(), workspace_id: None };
        self.notify_domain(key, "provider", Some(at.clone()));
        self.notify_domain(key, "model", Some(at));
        let _ = self.changes.send(DomainChange { key: key.to_string(), domain: "provider".into() });
    }

    /// Drops a cached domain (`<domain>.reload`).
    pub fn invalidate(&self, key: &str, domain: &str) {
        self.catalog_cache.lock().remove(&(key.to_string(), domain.to_string()));
        self.cache.lock().remove(&(key.to_string(), domain.to_string()));
        self.catalog_changed(domain);
    }

    /// Marks cached catalog inputs stale when `domain` (`*`: every domain) feeds the catalog.
    fn catalog_changed(&self, domain: &str) {
        if matches!(domain, "*" | "provider" | "model" | "integration") {
            self.catalog_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Fingerprint of everything plugins contribute to location `key`'s model catalog (which of
    /// `provider`/`model`/`integration` they transform, their registration revisions and reloads).
    /// [`crate::models::Models`] rebuilds a cached catalog when it changes.
    pub fn catalog_state(&self, key: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.catalog_epoch.load(std::sync::atomic::Ordering::SeqCst).hash(&mut hasher);
        if let Some(host) = self.host.get() {
            let location = LocationRef::new(key.to_string());
            let domains = host.transform_domains(&location);
            for domain in ["provider", "model", "integration"] {
                domains.iter().any(|d| d == domain).hash(&mut hasher);
                host.domain_revision(&location, domain).hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    fn register_native(&self, key: &str, handle: String, f: NativeFn) {
        self.natives.lock().entry(key.to_string()).or_default().insert(handle, f);
    }

    /// Calls a native (`rs:`) function handle on behalf of a plugin.
    pub async fn invoke_native(&self, location: &LocationRef, handle: &str, args: Vec<Value>) -> Result<Value, ApiError> {
        if handle == TOOL_CALL_HANDLE {
            return self.call_tool(args).await;
        }
        let f = self.natives.lock().get(&location.key()).and_then(|m| m.get(handle).cloned());
        match f {
            Some(f) => f(args).await,
            None => Err(ApiError::new(format!("Unknown function handle: {handle}"))),
        }
    }

    /// Agents: built-in (`opencode.agent`, `opencode.plan`) → plugins → configuration and browser.
    pub async fn agents(&self, location: &Location, home: &Path) -> crate::agent::Agents {
        let mut builtin = crate::agent::Agents::builtin_with(home, crate::runner::full_codemode(&location.entries));
        // Built-in plugins removed by configuration (`-opencode.agent`, `-opencode.plan`).
        if !self.builtin_enabled(&location.key, "opencode.agent") {
            builtin.items.retain(|id, _| id == "plan");
        }
        if !self.builtin_enabled(&location.key, "opencode.plan") {
            builtin.items.shift_remove("plan");
        }
        let builtin = if self.host.get().is_some() {
            let value = json!({
                "agents": builtin.items.values().collect::<Vec<_>>(),
                "default": builtin.default,
            });
            let out = self.transform(&location.key, "agent", value).await;
            let mut agents = crate::agent::Agents::default();
            for item in out.get("agents").and_then(Value::as_array).cloned().unwrap_or_default() {
                match serde_json::from_value::<crate::agent::Agent>(item.clone()) {
                    Ok(agent) => {
                        agents.items.insert(agent.id.clone(), agent);
                    }
                    Err(error) => tracing::warn!(%error, agent = %item, "invalid plugin agent"),
                }
            }
            agents.default = out.get("default").and_then(Value::as_str).map(String::from);
            agents
        } else {
            builtin
        };
        let browser = self.builtin_enabled(&location.key, "opencode.browser");
        if !self.builtin_enabled(&location.key, "opencode.config.agent") {
            let mut out = builtin;
            if browser {
                for agent in out.items.values_mut() {
                    agent.permissions.extend(crate::location::browser_denies());
                }
            }
            return out;
        }
        location.agents_from(builtin, home, browser)
    }

    /// Skills: built-ins (`opencode.skill`) → plugins → compatibility roots and configuration.
    pub async fn skills(&self, location: &Location, global: &oc_util::Global, version: &str) -> Vec<oc_config::sources::Skill> {
        let captured = self.locations.lock().get(&location.key).and_then(|s| s.report_plugins.clone());
        let mut builtin = crate::skills::builtin_with(version, &captured.unwrap_or_else(|| crate::skills::configured_plugins(location)));
        if !self.builtin_enabled(&location.key, "opencode.skill") {
            builtin.clear();
        }
        // The OpenCode Console plugin (a provider plugin, after `opencode.skill`) adds the workspace's skills.
        if self.builtin_enabled(&location.key, crate::console_config::PLUGIN_ID) {
            for item in crate::console_config::skills(&location.key) {
                let mut skill = item.skill;
                skill.files = item.files.into_iter().filter(|(path, _)| path != "SKILL.md").collect();
                crate::skills::add(&mut builtin, skill);
            }
        }
        // `opencode.tool.codemode-agents` (with `codemode_agents`) adds the "Code Mode agents" skill.
        if oc_config::flag::enabled(&location.entries, "codemode_agents") && self.builtin_enabled(&location.key, crate::codemode_agents::PLUGIN_ID) {
            crate::skills::add(&mut builtin, crate::codemode_agents::skill());
        }
        let builtin = if self.host.get().is_some() {
            // The files travel with the snapshot: a plugin's `add` (which takes no files) or `remove` drops a skill's
            // files, `update` keeps them (`Skill` editor).
            let value = json!({ "skills": builtin.iter().map(skill_json).collect::<Vec<_>>(), "files": skill_files_json(&builtin) });
            let out = self.transform(&location.key, "skill", value).await;
            let mut files = skill_files_from_json(out.get("files"));
            out.get("skills")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(skill_from_json)
                .map(|mut skill| {
                    skill.files = files.remove(&skill.id).unwrap_or_default();
                    skill
                })
                .collect()
        } else {
            builtin
        };
        // `opencode.browser` (a `post` plugin before the compatibility and skill config plugins) adds its skill.
        let mut builtin = builtin;
        if self.builtin_enabled(&location.key, "opencode.browser") {
            crate::skills::add(&mut builtin, crate::skills::browser());
        }
        let compat = self.builtin_enabled(&location.key, "opencode.config.compatibility");
        let config = self.builtin_enabled(&location.key, "opencode.config.skill");
        let mut skills = crate::skills::with_sources(builtin, location, global, compat, config).await;
        // `opencode.mcp.skill` registers the skills MCP servers serve after every other source,
        // under IDs no other skill has.
        if self.builtin_enabled(&location.key, "opencode.mcp.skill")
            && let Some(mcp) = crate::mcp_skills::get(&location.key)
        {
            let local: std::collections::HashSet<String> = skills.iter().map(|s| s.id.clone()).collect();
            skills.extend(mcp.skills(&|id| local.contains(id)));
        }
        let policies = self.policies(location);
        skills.retain(|skill| crate::policy::skill_allowed(&policies, &skill.id));
        skills
    }

    /// References: plugins → configuration (`opencode.config.reference` is a `post` plugin).
    pub async fn references(&self, location: &Location, global: &oc_util::Global) -> Vec<crate::reference::Info> {
        let configured =
            if self.builtin_enabled(&location.key, "opencode.config.reference") { crate::reference::list(location, global) } else { vec![] };
        // `opencode.home-memory` (a `pre` plugin) adds the `files` workspace first; a configured `files` replaces it.
        let configured = if self.builtin_enabled(&location.key, crate::home_memory::PLUGIN_ID)
            && oc_config::flag::enabled(&location.entries, "home_memory")
        {
            let mut out = vec![crate::home_memory::reference(global)];
            for info in configured {
                match out.iter_mut().find(|i| i.name == info.name) {
                    Some(existing) => *existing = info,
                    None => out.push(info),
                }
            }
            out
        } else {
            configured
        };
        if self.host.get().is_none() {
            return configured;
        }
        let out = self.transform(&location.key, "reference", json!({ "sources": [] })).await;
        let mut sources: indexmap::IndexMap<String, oc_config::fold::ReferenceSource> = indexmap::IndexMap::new();
        for item in out.get("sources").and_then(Value::as_array).cloned().unwrap_or_default() {
            let (Some(name), Some(source)) = (item.get(0).and_then(Value::as_str), item.get(1)) else { continue };
            match serde_json::from_value::<oc_config::fold::ReferenceSource>(source.clone()) {
                Ok(source) => {
                    sources.insert(name.to_string(), source);
                }
                Err(error) => tracing::warn!(%error, "invalid plugin reference source"),
            }
        }
        if sources.is_empty() {
            return configured;
        }
        let mut out = crate::reference::infos(sources.into_iter().collect(), global);
        for info in configured {
            match out.iter_mut().find(|i| i.name == info.name) {
                Some(existing) => *existing = info,
                None => out.push(info),
            }
        }
        out
    }

    /// MCP servers: configuration (`opencode.config.mcp`, a `pre` plugin) → plugins.
    pub async fn mcp_servers(
        &self,
        location: &Location,
        servers: indexmap::IndexMap<String, oc_mcp::config::ServerConfig>,
    ) -> indexmap::IndexMap<String, oc_mcp::config::ServerConfig> {
        let servers = if self.builtin_enabled(&location.key, "opencode.config.mcp") { servers } else { indexmap::IndexMap::new() };
        let policies = self.policies(location);
        let allowed = |servers: indexmap::IndexMap<String, oc_mcp::config::ServerConfig>| {
            servers.into_iter().filter(|(name, _)| crate::policy::mcp_allowed(&policies, name)).collect()
        };
        if self.host.get().is_none() {
            return allowed(servers);
        }
        let value = json!({
            "servers": servers.iter().map(|(name, config)| json!([name, config])).collect::<Vec<_>>(),
            "removed": [],
        });
        let out = self.transform(&location.key, "mcp", value).await;
        let mut result = indexmap::IndexMap::new();
        for item in out.get("servers").and_then(Value::as_array).cloned().unwrap_or_default() {
            let (Some(name), Some(config)) = (item.get(0).and_then(Value::as_str), item.get(1)) else { continue };
            match serde_json::from_value::<oc_mcp::config::ServerConfig>(config.clone()) {
                Ok(config) => {
                    result.insert(name.to_string(), config);
                }
                Err(error) => tracing::warn!(%error, server = name, "invalid plugin MCP server"),
            }
        }
        allowed(result)
    }

    /// `opencode.config.policy` statements of a location (none when the plugin is disabled).
    pub fn policies(&self, location: &Location) -> Vec<oc_config::policy::Statement> {
        if !self.builtin_enabled(&location.key, crate::policy::PLUGIN_ID) {
            return vec![];
        }
        crate::policy::statements(&location.entries)
    }

    /// [`Plugins::policies`] for the location last loaded under `key`.
    pub fn policies_at(&self, key: &str) -> Vec<oc_config::policy::Statement> {
        let location = self.locations.lock().get(key).and_then(|s| s.location.clone());
        location.map(|l| self.policies(&l)).unwrap_or_default()
    }

    /// Commands: the native `pre` value (`{commands: [{name, description?, execute}]}`) → plugins.
    /// Returns the transformed list of (name, description, handle).
    pub async fn commands(&self, key: &str, native: Vec<(String, Option<String>)>) -> Vec<(String, Option<String>, String)> {
        let value = json!({
            "commands": native
                .iter()
                .map(|(name, description)| {
                    let mut v = json!({ "name": name });
                    if let Some(d) = description {
                        v["description"] = json!(d);
                    }
                    v["execute"] = json!({ "$fn": command_handle(name) });
                    v
                })
                .collect::<Vec<_>>(),
        });
        let out = self.transform(key, "command", value).await;
        out.get("commands")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|item| {
                let name = item.get("name")?.as_str()?.to_string();
                let description = item.get("description").and_then(Value::as_str).map(String::from);
                let handle = oc_plugin::protocol::function_handle(item.get("execute")?).map(String::from).unwrap_or_default();
                Some((name, description, handle))
            })
            .collect()
    }

    /// Whether a plugin transforms `domain` at the location.
    pub fn transforms(&self, key: &str, domain: &str) -> bool {
        self.host.get().is_some_and(|h| h.transform_domains(&LocationRef::new(key.to_string())).iter().any(|d| d == domain))
    }

    /// Provider records → plugin `provider` transforms → records.
    pub async fn provider_records(
        &self,
        key: &str,
        records: indexmap::IndexMap<String, oc_ai::catalog::ProviderRecord>,
    ) -> indexmap::IndexMap<String, oc_ai::catalog::ProviderRecord> {
        if !self.transforms(key, "provider") {
            return records;
        }
        // Catalog values are large: reuse the decoded result while the registrations and the
        // native records are unchanged.
        let revision = self.revision(key, "provider");
        let input = {
            let mut hasher = HashWriter::default();
            for record in records.values() {
                let _ = serde_json::to_writer(&mut hasher, &record.provider);
                let _ = serde_json::to_writer(&mut hasher, &record.models);
                let _ = serde_json::to_writer(&mut hasher, &record.source_connection);
            }
            hasher.0.finish()
        };
        if let Some((r, h, CatalogValue::Providers(cached))) = self.catalog_cache.lock().get(&(key.to_string(), "provider".to_string()))
            && *r == revision
            && *h == input
        {
            return cached.clone();
        }
        let value = || json!({ "records": records.values().map(record_json).collect::<Vec<_>>() });
        let Some(mut out) = self.transform_catalog(key, "provider", input, value).await else { return records };
        let mut next = indexmap::IndexMap::new();
        let items = match out.get_mut("records").map(Value::take) {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        };
        for item in items {
            // A record no transform touched comes back as `{"$same": id}` (the sidecar decodes
            // catalog records lazily): keep the native one.
            if let Some(id) = item.get("$same").and_then(Value::as_str) {
                if let Some(record) = records.get(id) {
                    next.insert(id.to_string(), record.clone());
                }
                continue;
            }
            match record_from_json(&item) {
                Some(record) => {
                    next.insert(record.provider.id.clone(), record);
                }
                None => tracing::warn!(record = %item, "invalid plugin provider record"),
            }
        }
        self.catalog_cache.lock().insert((key.to_string(), "provider".to_string()), (revision, input, CatalogValue::Providers(next.clone())));
        next
    }

    fn revision(&self, key: &str, domain: &str) -> u64 {
        self.host.get().map(|h| h.domain_revision(&LocationRef::new(key.to_string()), domain)).unwrap_or(0)
    }

    /// Available models (and the default) → plugin `model` transforms.
    pub async fn model_records(
        &self,
        key: &str,
        models: indexmap::IndexMap<String, indexmap::IndexMap<String, oc_ai::catalog::ModelInfo>>,
        default: Option<(String, String)>,
        records: indexmap::IndexMap<String, oc_ai::catalog::ProviderRecord>,
    ) -> (indexmap::IndexMap<String, indexmap::IndexMap<String, oc_ai::catalog::ModelInfo>>, Option<(String, String)>) {
        if !self.transforms(key, "model") {
            return (models, default);
        }
        let revision = self.revision(key, "model");
        let input = {
            let mut hasher = HashWriter::default();
            let _ = serde_json::to_writer(&mut hasher, &models);
            let _ = serde_json::to_writer(&mut hasher, &default);
            // The whole value sent to the sidecar, which keeps it under this fingerprint.
            for record in records.values() {
                let _ = serde_json::to_writer(&mut hasher, &record.provider);
                let _ = serde_json::to_writer(&mut hasher, &record.models);
                let _ = serde_json::to_writer(&mut hasher, &record.source_connection);
            }
            hasher.0.finish()
        };
        if let Some((r, h, CatalogValue::Models(cached, cached_default))) = self.catalog_cache.lock().get(&(key.to_string(), "model".to_string()))
            && *r == revision
            && *h == input
        {
            return (cached.clone(), cached_default.clone());
        }
        let value = || {
            let mut value = json!({
                "models": models.iter().map(|(pid, ms)| json!([pid, ms.values().collect::<Vec<_>>()])).collect::<Vec<_>>(),
                "providers": records.values().map(record_json).collect::<Vec<_>>(),
            });
            if let Some((p, m)) = &default {
                value["default"] = json!({ "providerID": p, "modelID": m });
            }
            value
        };
        let Some(mut out) = self.transform_catalog(key, "model", input, value).await else { return (models, default) };
        let mut next: indexmap::IndexMap<String, indexmap::IndexMap<String, oc_ai::catalog::ModelInfo>> = indexmap::IndexMap::new();
        let items = match out.get_mut("models").map(Value::take) {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        };
        for mut item in items {
            let Some(pid) = item.get(0).and_then(Value::as_str).map(String::from) else { continue };
            // Models no transform touched come back as `{"$same": true}`: keep the native ones.
            if item.get(1).is_some_and(|m| m.get("$same").is_some()) {
                let same = models.get(&pid).cloned().unwrap_or_default();
                next.insert(pid, same);
                continue;
            }
            let entry = next.entry(pid).or_default();
            let models = match item.get_mut(1).map(Value::take) {
                Some(Value::Array(models)) => models,
                _ => Vec::new(),
            };
            for model in models {
                match serde_json::from_value::<oc_ai::catalog::ModelInfo>(model) {
                    Ok(model) => {
                        entry.insert(model.id.clone(), model);
                    }
                    Err(error) => tracing::warn!(%error, "invalid plugin model"),
                }
            }
        }
        let default = out
            .get("default")
            .and_then(|d| Some((d.get("providerID")?.as_str()?.to_string(), d.get("modelID")?.as_str()?.to_string())));
        self.catalog_cache.lock().insert((key.to_string(), "model".to_string()), (revision, input, CatalogValue::Models(next.clone(), default.clone())));
        (next, default)
    }

    /// Integrations: the native registrations (models.dev, provider and web-search plugins) →
    /// plugin `integration` transforms. Plugin OAuth methods authorize through their handles.
    /// The configured-provider registrations (`post`) follow in the caller.
    pub async fn integrations(&self, key: &str, integrations: &oc_ai::credentials::Integrations) {
        // The registry outlives catalog builds, where upstream rebuilds the State from its transforms: the
        // integrations plugins added last time go first, so a removed transform takes its additions with it.
        let added = self.plugin_integrations.lock().remove(key).unwrap_or_default();
        for id in &added {
            integrations.remove(id);
        }
        if !self.transforms(key, "integration") {
            return;
        }
        let refs = integrations.refs();
        let value = json!({
            "integrations": refs
                .iter()
                .map(|r| {
                    let methods = integrations.methods(&r.id);
                    json!({
                        "ref": { "id": r.id, "name": r.name },
                        "methods": methods.iter().map(|m| m.to_json()).collect::<Vec<_>>(),
                        "implementations": methods
                            .iter()
                            .filter(|m| m.kind() == "oauth")
                            .map(|m| json!({
                                "integrationID": r.id,
                                "method": m.to_json(),
                                "authorize": { "$fn": format!("rs:integration.{}.{}", r.id, m.id().unwrap_or_default()) },
                            }))
                            .collect::<Vec<_>>(),
                    })
                })
                .collect::<Vec<_>>(),
        });
        let out = self.transform(key, "integration", value).await;
        let items = out.get("integrations").and_then(Value::as_array).cloned().unwrap_or_default();
        let kept: HashSet<String> = items.iter().filter_map(|i| i.pointer("/ref/id").and_then(Value::as_str).map(String::from)).collect();
        let new: HashSet<String> = kept.iter().filter(|id| !refs.iter().any(|r| r.id == **id)).cloned().collect();
        self.plugin_integrations.lock().insert(key.to_string(), new);
        for r in &refs {
            if !kept.contains(&r.id) {
                integrations.remove(&r.id);
            }
        }
        for item in items {
            let Some(id) = item.pointer("/ref/id").and_then(Value::as_str).map(String::from) else { continue };
            let name = item.pointer("/ref/name").and_then(Value::as_str).unwrap_or(&id).to_string();
            if refs.iter().find(|r| r.id == id).is_none_or(|r| r.name != name) {
                integrations.update(&id, |r| r.name = name.clone());
            }
            let methods: Vec<oc_ai::credentials::Method> =
                item.get("methods").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter_map(|m| serde_json::from_value(m).ok()).collect();
            for existing in integrations.methods(&id) {
                if !methods.iter().any(|m| m.same_slot(&existing)) {
                    integrations.remove_method(&id, &existing);
                }
            }
            let implementations = item.get("implementations").and_then(Value::as_array).cloned().unwrap_or_default();
            for method in methods {
                if method.kind() != "oauth" {
                    integrations.register_method(&id, method);
                    continue;
                }
                let implementation = implementations.iter().find(|i| i.pointer("/method/id").and_then(Value::as_str) == method.id());
                let handle = |k: &str| implementation.and_then(|i| i.get(k)).and_then(oc_plugin::protocol::function_handle).map(String::from);
                let Some(authorize) = handle("authorize").filter(|h| oc_plugin::protocol::is_plugin_handle(h)) else { continue };
                let oc_ai::credentials::Method::Oauth { id: method_id, label, form } = method else { continue };
                integrations.register_oauth(Arc::new(PluginOAuth {
                    plugins: self.me.clone(),
                    key: key.to_string(),
                    integration_id: id.clone(),
                    info: oc_ai::credentials::integration::OAuthMethodInfo { id: method_id, label, form },
                    authorize,
                    refresh: handle("refresh"),
                    revoke: handle("revoke"),
                }));
            }
        }
    }

    /// Web search providers of location `key`: the built-in providers → plugin `websearch`
    /// transforms (a provider with an existing id replaces it in place; `default.set` sets the
    /// selection, which config still overrides). Providers a plugin adds execute through their
    /// handle; built-ins it kept (or wrapped) through `rs:websearch.<id>`.
    pub async fn search_providers(&self, key: &str) {
        let Some(base) = self.websearch.read().clone() else { return };
        let Some(ws) = self.websearch_for(key) else { return };
        let mut builtins = base.provider_list();
        // opencode.provider.claude-agent, a provider plugin, adds its web search provider before the web search plugins'.
        if self.builtin_enabled(key, crate::claude_agent::PLUGIN_ID)
            && let Some(claude) = self.claude.websearch_provider(key)
        {
            builtins.insert(0, claude);
        }
        if !self.transforms(key, "websearch") {
            ws.set_providers(builtins);
            return;
        }
        for provider in &builtins {
            let handle = format!("rs:websearch.{}", provider.info().id);
            let provider = provider.clone();
            let f: NativeFn = Arc::new(move |args: Vec<Value>| {
                let provider = provider.clone();
                Box::pin(async move {
                    let query = args.first().and_then(|a| a.get("query")).and_then(Value::as_str).unwrap_or_default().to_string();
                    match provider.execute(&query).await {
                        Ok(results) => Ok(serde_json::to_value(results).unwrap_or(Value::Null)),
                        Err(error) => Err(ApiError::new(error.message)),
                    }
                })
            });
            self.register_native(key, handle, f);
        }
        let value = json!({
            "providers": builtins
                .iter()
                .map(|p| {
                    let info = p.info();
                    json!({ "id": info.id, "name": info.name, "execute": { "$fn": format!("rs:websearch.{}", info.id) } })
                })
                .collect::<Vec<_>>(),
        });
        let out = self.transform(key, "websearch", value).await;
        let mut providers: Vec<Arc<dyn oc_tools::websearch::SearchProvider>> = Vec::new();
        for p in out.get("providers").and_then(Value::as_array).cloned().unwrap_or_default() {
            let (Some(id), Some(handle)) = (p.get("id").and_then(Value::as_str), p.get("execute").and_then(oc_plugin::protocol::function_handle)) else {
                continue;
            };
            let name = p.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            let info = oc_tools::websearch::ProviderInfo { id: id.to_string(), name };
            let native = handle.strip_prefix("rs:websearch.").and_then(|n| builtins.iter().find(|b| b.info().id == n).cloned());
            let provider: Arc<dyn oc_tools::websearch::SearchProvider> = match native {
                // An untouched built-in keeps its own executor; a re-registered one runs it under its new id/name.
                Some(builtin) if builtin.info() == info => builtin,
                Some(builtin) => Arc::new(RenamedSearch { inner: builtin, info }),
                None => Arc::new(PluginSearch { plugins: self.me.clone(), key: key.to_string(), info, handle: handle.to_string() }),
            };
            providers.push(provider);
        }
        ws.set_providers(providers);
        if let Some(selection) = out.get("selection").and_then(oc_tools::websearch::Selection::from_json) {
            ws.set_config_selection(Some(selection));
        }
    }

    /// `ctx.websearch.reload()` from a built-in plugin: the location's providers are rebuilt and `websearch.updated`
    /// announced when the list changed.
    pub async fn websearch_reload(&self, key: &str) {
        self.search_providers(key).await;
        self.notify_domain(key, "websearch", Some(oc_schema::types::LocationRef { directory: key.to_string(), workspace_id: None }));
    }

    /// Calls a function handle: native (`rs:`) ones in process, plugin ones in the sidecar.
    pub(crate) async fn call_handle(&self, key: &str, handle: &str, args: Vec<Value>) -> Result<Value, oc_plugin::protocol::WireError> {
        let location = LocationRef::new(key.to_string());
        if !oc_plugin::protocol::is_plugin_handle(handle) {
            return self.invoke_native(&location, handle, args).await.map_err(|e| {
                let mut w = oc_plugin::protocol::WireError::new(e.message);
                w.name = e.name;
                w.data = e.data;
                w
            });
        }
        let host = self.host.get().ok_or_else(|| oc_plugin::protocol::WireError::new("Plugin host is not running"))?;
        host.invoke(&location, handle, args, None).await.map_err(|e| match e {
            oc_plugin::CallError::Remote(w) => *w,
            other => oc_plugin::protocol::WireError::new(other.to_string()),
        })
    }

    /// Location `key`'s VCS registry (`core/src/vcs.ts` State): the built-in providers (`pre`),
    /// then plugin `vcs` transforms. `vcs` is the location's detected VCS type.
    pub async fn vcs(&self, key: &str, vcs: Option<&str>) -> crate::vcs::Registry {
        let mut native = crate::vcs::Registry::native(vcs);
        native.providers.retain(|provider| self.builtin_enabled(key, &format!("opencode.vcs.{}", provider.id())));
        if !self.transforms(key, "vcs") {
            return native;
        }
        let mut providers = Vec::new();
        for provider in &native.providers {
            let id = provider.id().to_string();
            let mut entry = json!({ "id": id, "name": provider.name() });
            let ops = ["init", "info", "base", "branches", "status", "diff"];
            for op in ops {
                if (op == "init" && !provider.has_init()) || (op == "base" && !provider.has_base()) {
                    continue;
                }
                let handle = format!("rs:vcs.{id}.{op}");
                let provider = provider.clone();
                let f: NativeFn = Arc::new(move |args: Vec<Value>| {
                    let provider = provider.clone();
                    Box::pin(async move { native_vcs(provider.as_ref(), op, args.into_iter().next().unwrap_or(Value::Null)).await })
                });
                self.register_native(key, handle.clone(), f);
                entry[op] = json!({ "$fn": handle });
            }
            providers.push(entry);
        }
        let out = self.transform(key, "vcs", json!({ "providers": providers })).await;
        let mut registry = crate::vcs::Registry { providers: Vec::new(), selection: out.get("selection").and_then(Value::as_str).map(String::from) };
        for entry in out.get("providers").and_then(Value::as_array).cloned().unwrap_or_default() {
            let Some(id) = entry.get("id").and_then(Value::as_str) else { continue };
            let handle = |op: &str| entry.get(op).and_then(oc_plugin::protocol::function_handle).map(String::from);
            let (Some(info), Some(branches), Some(status), Some(diff)) = (handle("info"), handle("branches"), handle("status"), handle("diff")) else {
                continue;
            };
            // An untouched built-in keeps its native implementation.
            let untouched = native.get(id).filter(|n| {
                entry.get("name").and_then(Value::as_str) == Some(n.name())
                    && ["init", "info", "base", "branches", "status", "diff"].iter().all(|op| {
                        handle(op) == ((*op != "init" || n.has_init()) && (*op != "base" || n.has_base())).then(|| format!("rs:vcs.{id}.{op}"))
                    })
            });
            let provider: Arc<dyn crate::vcs::Provider> = match untouched {
                Some(native) => native,
                None => Arc::new(PluginVcs {
                    plugins: self.me.clone(),
                    key: key.to_string(),
                    id: id.to_string(),
                    name: entry.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                    init: handle("init"),
                    info,
                    base: handle("base"),
                    branches,
                    status,
                    diff,
                }),
            };
            registry.providers.push(provider);
        }
        registry
    }

    /// Location `key`'s worktree strategies (`core/src/worktree/strategies.ts` State): the git
    /// strategy, then plugin `worktree` transforms (an added strategy becomes the selected one).
    pub async fn worktree_strategies(&self, key: &str) -> crate::worktree::Strategies {
        let native = crate::worktree::Strategies::default();
        if !self.transforms(key, "worktree") {
            return native;
        }
        let mut strategies = Vec::new();
        for strategy in &native.strategies {
            let id = strategy.id().to_string();
            let mut entry = json!({ "id": id });
            for op in ["create", "remove", "list"] {
                let handle = format!("rs:worktree.{id}.{op}");
                let strategy = strategy.clone();
                let f: NativeFn = Arc::new(move |args: Vec<Value>| {
                    let strategy = strategy.clone();
                    Box::pin(async move { native_worktree(strategy.as_ref(), op, args.into_iter().next().unwrap_or(Value::Null)).await })
                });
                self.register_native(key, handle.clone(), f);
                entry[op] = json!({ "$fn": handle });
            }
            strategies.push(entry);
        }
        let out = self.transform(key, "worktree", json!({ "strategies": strategies, "selected": native.selected })).await;
        let mut result = crate::worktree::Strategies {
            strategies: Vec::new(),
            selected: out.get("selected").and_then(Value::as_str).unwrap_or(&native.selected).to_string(),
        };
        for entry in out.get("strategies").and_then(Value::as_array).cloned().unwrap_or_default() {
            let Some(id) = entry.get("id").and_then(Value::as_str) else { continue };
            let handle = |op: &str| entry.get(op).and_then(oc_plugin::protocol::function_handle).map(String::from);
            let (Some(create), Some(remove), Some(list)) = (handle("create"), handle("remove"), handle("list")) else { continue };
            let untouched = native.strategies.iter().find(|n| {
                n.id() == id && [("create", &create), ("remove", &remove), ("list", &list)].iter().all(|(op, h)| **h == format!("rs:worktree.{id}.{op}"))
            });
            let strategy: Arc<dyn crate::worktree::Strategy> = match untouched {
                Some(native) => native.clone(),
                None => Arc::new(PluginStrategy { plugins: self.me.clone(), key: key.to_string(), id: id.to_string(), create, remove, list }),
            };
            result.strategies.push(strategy);
        }
        result
    }

    /// `context.tool.call` from a running plugin tool (2.4.3, #66919): `args` are the calling call's ID, the tool's
    /// name and its input. The call runs nested in the caller's, with the request's checks and hooks; a failure
    /// crosses as the `Tool.Error` (or decline) a native tool's would.
    async fn call_tool(&self, args: Vec<Value>) -> Result<Value, ApiError> {
        let parent = args.first().and_then(Value::as_str).unwrap_or_default().to_string();
        let name = args.get(1).and_then(Value::as_str).unwrap_or_default().to_string();
        let input = args.get(2).cloned().unwrap_or(Value::Null);
        let ctx = self.inflight.lock().get(&parent).cloned().ok_or_else(|| ApiError::new(format!("Tool call context is unavailable: {parent}")))?;
        let result = match ctx.calls.clone() {
            Some(calls) => calls.call(&ctx, &name, input).await,
            None => Err(ToolError::new(format!("No tool named \"{name}\" is available to this call."))),
        };
        result.map(|result| result_json(&result)).map_err(native_tool_error)
    }

    /// Executes a plugin command handle (`Command.execute`).
    pub async fn execute_command(&self, key: &str, handle: &str, invocation: Value) -> Result<(), String> {
        let host = self.host.get().ok_or_else(|| "Plugin host is not running".to_string())?;
        host.invoke(&LocationRef::new(key.to_string()), handle, vec![invocation], None).await.map(|_| ()).map_err(|e| match e {
            oc_plugin::CallError::Remote(e) => e.message,
            other => other.to_string(),
        })
    }

    /// Tools: the native registry (built-ins and MCP tools, upstream's `pre` registrations) →
    /// plugins. Plugin tools execute in the sidecar; native tools a plugin edited keep their
    /// executor.
    pub async fn tools(&self, key: &str, registry: Registry) -> Registry {
        let Some(host) = self.host.get() else { return registry };
        let location = LocationRef::new(key.to_string());
        if !host.transform_domains(&location).iter().any(|d| d == "tool") {
            return registry;
        }
        let value = tool_value(&registry);
        // Native executors a plugin may call back (`rs:tool.<id>`).
        let me = self.me.clone();
        for (id, tool) in registry.list() {
            let me = me.clone();
            let name = id.clone();
            let f: NativeFn = Arc::new(move |args: Vec<Value>| {
                let me = me.clone();
                let tool = tool.clone();
                let name = name.clone();
                Box::pin(async move {
                    let plugins = me.upgrade().ok_or_else(|| ApiError::new("plugin host is shutting down"))?;
                    let input = args.first().cloned().unwrap_or(Value::Null);
                    let call = args.get(1).and_then(|c| c.get("id")).and_then(Value::as_str).unwrap_or_default().to_string();
                    let ctx = plugins.inflight.lock().get(&call).cloned().ok_or_else(|| ApiError::new(format!("Tool call context is unavailable: {name}")))?;
                    match oc_tools::registry::run(tool.as_ref(), &name, input, ctx).await {
                        Ok(result) => Ok(result_json(&result)),
                        Err(error) => Err(native_tool_error(error)),
                    }
                })
            });
            self.register_native(key, tool_handle(&id), f);
        }
        let out = self.transform(key, "tool", value.clone()).await;
        let native: HashMap<String, Arc<dyn Tool>> = registry.list().into_iter().collect();
        let sent: HashMap<String, Value> = value["tools"]
            .as_array()
            .map(|a| a.iter().filter_map(|t| Some((t.get("id")?.as_str()?.to_string(), t.clone()))).collect())
            .unwrap_or_default();
        let mut next = Registry::new();
        for namespace in out.get("namespaces").and_then(Value::as_array).cloned().unwrap_or_default() {
            let (Some(name), Some(description)) = (namespace.get("name").and_then(Value::as_str), namespace.get("description").and_then(Value::as_str)) else { continue };
            let _ = next.namespace(oc_tools::tool::Namespace { name: name.into(), description: description.into() });
        }
        for item in out.get("tools").and_then(Value::as_array).cloned().unwrap_or_default() {
            if item.get("id").and_then(Value::as_str).is_none() {
                continue;
            }
            let handle = item.get("execute").and_then(oc_plugin::protocol::function_handle).unwrap_or_default().to_string();
            let tool: Arc<dyn Tool> = if !oc_plugin::protocol::is_plugin_handle(&handle)
                && let Some(original) = handle.strip_prefix("rs:tool.").and_then(|n| native.get(n))
            {
                let before = handle.strip_prefix("rs:tool.").and_then(|n| sent.get(n));
                if before.is_some_and(|b| same_definition(b, &item)) {
                    original.clone()
                } else {
                    Arc::new(EditedTool::new(original.clone(), &item))
                }
            } else {
                Arc::new(PluginTool::new(self.me.clone(), key.to_string(), handle, &item))
            };
            let _ = next.add(tool);
        }
        next
    }

    /// `tool.list`: the current tool domain value of a location.
    pub async fn tool_list(&self, key: &str) -> Value {
        let source = self.tool_source.read().clone();
        match source {
            Some(source) => source.tool_value(key.to_string()).await.unwrap_or_else(|| json!({ "tools": [], "namespaces": [] })),
            None => json!({ "tools": [], "namespaces": [] }),
        }
    }

    /// Answers the host-service API methods that have no HTTP endpoint (`<domain>.reload`,
    /// `tool.list`, `event.publish`, `rpc.call`); `None` for everything else.
    pub async fn core_call(&self, request: &ApiRequest) -> Option<Result<Value, ApiError>> {
        let key = request.location.key();
        let method = request.method.as_str();
        if let Some(domain) = method.strip_suffix(".reload") {
            self.invalidate(&key, domain);
            if domain_event(domain).is_some() {
                self.notify_domain(&key, domain, Some(oc_schema::types::LocationRef { directory: request.location.directory.clone(), workspace_id: request.location.workspace_id.clone() }));
            }
            let _ = self.changes.send(DomainChange { key, domain: domain.to_string() });
            return Some(Ok(Value::Null));
        }
        match method {
            "tool.list" => Some(Ok(self.tool_list(&key).await)),
            "event.publish" => {
                let kind = request.input.get("type").and_then(Value::as_str).unwrap_or_default().to_string();
                let data = request.input.get("data").cloned().unwrap_or(json!({}));
                self.bus.publish(&kind, data, Some(oc_schema::types::LocationRef { directory: request.location.directory.clone(), workspace_id: request.location.workspace_id.clone() }));
                Some(Ok(Value::Null))
            }
            "rpc.call" => {
                let id = request.input.get("rpcID").and_then(Value::as_str).unwrap_or_default();
                // The built-in goal plugin's RPC.
                if id == crate::goal::RPC_ID && self.builtin_enabled(&key, crate::goal::PLUGIN_ID) {
                    let method = request.input.get("method").and_then(Value::as_str).unwrap_or_default();
                    let input = request.input.get("input").cloned().unwrap_or(Value::Null);
                    return Some(crate::goal::rpc(&self.db, method, &input).map_err(|(kind, message)| ApiError::named(kind, message)));
                }
                // The built-in browser plugin's RPC.
                if id == crate::browser::RPC_ID && self.builtin_enabled(&key, crate::browser::PLUGIN_ID) {
                    let method = request.input.get("method").and_then(Value::as_str).unwrap_or_default();
                    let input = request.input.get("input").cloned().unwrap_or(Value::Null);
                    let at = oc_schema::types::LocationRef { directory: key.clone(), workspace_id: request.location.workspace_id.clone() };
                    return Some(self.browsers.call(&key, &at, method, input, None).await.map_err(|f| ApiError::named(f.kind, f.message)));
                }
                Some(Err(ApiError::named("rpc.unavailable", format!("RPC is unavailable: {id}"))))
            }
            _ => None,
        }
    }

    fn kv(&self) -> &oc_storage::Database {
        &self.db
    }

    /// The server database.
    pub fn db(&self) -> &oc_storage::Database {
        &self.db
    }
}

/// Decoded catalog transform results.
enum CatalogValue {
    Providers(indexmap::IndexMap<String, oc_ai::catalog::ProviderRecord>),
    Models(indexmap::IndexMap<String, indexmap::IndexMap<String, oc_ai::catalog::ModelInfo>>, Option<(String, String)>),
}

/// An `io::Write` that hashes what is written (fingerprints without building the JSON text).
#[derive(Default)]
struct HashWriter(std::collections::hash_map::DefaultHasher);

impl std::io::Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A provider record as the `provider` domain value carries it.
fn record_json(record: &oc_ai::catalog::ProviderRecord) -> Value {
    let mut v = json!({
        "provider": record.provider,
        "models": record.models.values().collect::<Vec<_>>(),
    });
    if let Some(key) = &record.source_connection {
        v["sourceConnection"] = match key.split_once(':') {
            Some(("credential", id)) => json!({ "type": "credential", "id": id }),
            Some(("env", name)) => json!({ "type": "env", "name": name }),
            _ => json!(key),
        };
    }
    v
}

fn record_from_json(v: &Value) -> Option<oc_ai::catalog::ProviderRecord> {
    let provider: oc_ai::catalog::ProviderInfo = serde_json::from_value(v.get("provider")?.clone()).ok()?;
    let mut models = indexmap::IndexMap::new();
    for model in v.get("models").and_then(Value::as_array).cloned().unwrap_or_default() {
        if let Ok(mut model) = serde_json::from_value::<oc_ai::catalog::ModelInfo>(model) {
            model.provider_id = provider.id.clone();
            models.insert(model.id.clone(), model);
        }
    }
    let source_connection = v.get("sourceConnection").and_then(|c| match c {
        Value::String(s) => Some(s.clone()),
        Value::Object(o) => match o.get("type").and_then(Value::as_str) {
            Some("credential") => Some(format!("credential:{}", o.get("id")?.as_str()?)),
            Some("env") => Some(format!("env:{}", o.get("name")?.as_str()?)),
            _ => None,
        },
        _ => None,
    });
    Some(oc_ai::catalog::ProviderRecord { provider, models, source_connection })
}

/// `Skill.Info` JSON.
pub fn skill_json(skill: &oc_config::sources::Skill) -> Value {
    let mut v = json!({ "id": skill.id, "name": skill.name });
    if let Some(d) = &skill.description {
        v["description"] = json!(d);
    }
    if let Some(a) = skill.autoinvoke {
        v["autoinvoke"] = json!(a);
    }
    v["path"] = json!(skill.path.display().to_string());
    v["content"] = json!(skill.content);
    v
}

fn skill_from_json(v: &Value) -> Option<oc_config::sources::Skill> {
    Some(oc_config::sources::Skill {
        id: v.get("id")?.as_str()?.to_string(),
        name: v.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
        description: v.get("description").and_then(Value::as_str).map(String::from),
        autoinvoke: v.get("autoinvoke").and_then(Value::as_bool),
        path: PathBuf::from(v.get("path").and_then(Value::as_str).unwrap_or_default()),
        content: v.get("content").and_then(Value::as_str).unwrap_or_default().to_string(),
        files: Vec::new(),
        origin: None,
    })
}

/// The skill domain's virtual files as they cross the sidecar: `[[id, [[path, text], ...]], ...]` (`Skill.Data.files`).
fn skill_files_json(skills: &[oc_config::sources::Skill]) -> Value {
    Value::Array(skills.iter().filter(|s| !s.files.is_empty()).map(|s| json!([s.id, s.files])).collect())
}

fn skill_files_from_json(v: Option<&Value>) -> HashMap<String, Vec<(String, String)>> {
    let mut out = HashMap::new();
    for item in v.and_then(Value::as_array).into_iter().flatten() {
        let (Some(id), Some(entries)) = (item.get(0).and_then(Value::as_str), item.get(1).and_then(Value::as_array)) else { continue };
        let files: Vec<(String, String)> =
            entries.iter().filter_map(|e| Some((e.get(0)?.as_str()?.to_string(), e.get(1)?.as_str()?.to_string()))).collect();
        if !files.is_empty() {
            out.insert(id.to_string(), files);
        }
    }
    out
}

fn options_json(options: &ToolOptions) -> Value {
    let mut v = serde_json::Map::new();
    if let Some(ns) = &options.namespace {
        v.insert("namespace".into(), json!(ns));
    }
    if let Some(p) = &options.permission {
        v.insert("permission".into(), json!(p));
    }
    // 2.4.1 pins a tool with `codemode: { pinned: true }` (#65208); 2.4.5 marks one safe to repeat with
    // `idempotent: true`.
    if options.codemode && (options.pinned || options.idempotent) {
        let mut codemode = serde_json::Map::new();
        if options.pinned {
            codemode.insert("pinned".into(), json!(true));
        }
        if options.idempotent {
            codemode.insert("idempotent".into(), json!(true));
        }
        v.insert("codemode".into(), Value::Object(codemode));
    } else {
        v.insert("codemode".into(), json!(options.codemode));
    }
    Value::Object(v)
}

/// `options`: `codemode` is a boolean or, since 2.4.1, an object (`{ pinned?, description?, input?, output? }`) that
/// keeps the tool in Code Mode; `pinned` there wins over the older top-level `pinned`.
fn options_from_json(v: Option<&Value>) -> ToolOptions {
    let get = |k: &str| v.and_then(|o| o.get(k));
    let codemode = get("codemode");
    let pinned = codemode.and_then(|c| c.get("pinned")).and_then(Value::as_bool).or_else(|| get("pinned").and_then(Value::as_bool));
    ToolOptions {
        namespace: get("namespace").and_then(Value::as_str).map(String::from),
        permission: get("permission").and_then(Value::as_str).map(String::from),
        codemode: codemode.and_then(Value::as_bool) != Some(false),
        pinned: pinned == Some(true),
        idempotent: codemode.and_then(|c| c.get("idempotent")).and_then(Value::as_bool) == Some(true),
    }
}

/// A plugin tool's Code Mode definition (`definition(tool, true)`): `options.codemode`'s description and JSON
/// Schemas over the direct ones.
fn codemode_overrides(definition: ToolDefinition, options: Option<&Value>) -> Option<ToolDefinition> {
    let overrides = options.and_then(|o| o.get("codemode")).filter(|c| c.is_object())?;
    if ["description", "input", "output"].iter().all(|k| overrides.get(*k).is_none_or(Value::is_null)) {
        return None;
    }
    let mut definition = definition;
    if let Some(description) = overrides.get("description").and_then(Value::as_str) {
        definition.description = description.to_string();
    }
    if let Some(input) = overrides.get("input").filter(|v| v.is_object()) {
        definition.input_schema = input.clone();
    }
    if let Some(output) = overrides.get("output").filter(|v| v.is_object()) {
        definition.output_schema = Some(output.clone());
    }
    Some(definition)
}

/// One registered tool as it crosses the sidecar (`Tool.Info & { id }`): its executor is a native handle, or a
/// plugin tool's own sidecar handle.
pub fn tool_json(id: &str, tool: &dyn Tool) -> Value {
    let definition = tool.definition(&DefinitionContext::default());
    let mut v = json!({
        "id": id,
        "name": tool.name(),
        "description": definition.description,
        "input": definition.input_schema,
    });
    if let Some(freeform) = &definition.freeform {
        v["freeform"] = json!(freeform);
    }
    if let Some(output) = definition.output_schema {
        v["output"] = output;
    }
    v["options"] = options_json(&tool.options());
    v["execute"] = json!({ "$fn": tool.plugin_handle().map_or_else(|| tool_handle(id), String::from) });
    v
}

/// The tool domain value of a registry (`{tools, namespaces}`).
pub fn tool_value(registry: &Registry) -> Value {
    let tools: Vec<Value> = registry.list().into_iter().map(|(id, tool)| tool_json(&id, tool.as_ref())).collect();
    let namespaces: Vec<Value> =
        registry.namespaces().iter().map(|n| json!({ "name": n.name, "description": n.description })).collect();
    json!({ "tools": tools, "namespaces": namespaces })
}

fn same_definition(before: &Value, after: &Value) -> bool {
    // A helper bundle that predates `freeform` sends no such key; that keeps the native tool's encoding.
    ["name", "description", "input", "output", "options"].iter().all(|k| before.get(*k) == after.get(*k))
        && (after.get("freeform").is_none() || before.get("freeform") == after.get("freeform"))
}

fn result_json(result: &ToolResult) -> Value {
    let mut v = serde_json::Map::new();
    if let Some(output) = &result.output {
        v.insert("output".into(), output.clone());
    }
    v.insert("content".into(), serde_json::to_value(&result.content).unwrap_or(json!([])));
    if let Some(metadata) = &result.metadata {
        v.insert("metadata".into(), Value::Object(metadata.clone().into_iter().collect()));
    }
    Value::Object(v)
}

fn metadata_of(v: Option<&Value>) -> Option<Metadata> {
    v.and_then(Value::as_object).map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
}

/// A native tool whose registration a plugin edited (description, schema or options) without
/// replacing its executor.
pub struct EditedTool {
    inner: Arc<dyn Tool>,
    description: String,
    input: Value,
    output: Option<Value>,
    /// `Some` when the edited registration names its `freeform` encoding (`null` drops it); `None` keeps the
    /// native tool's.
    freeform: Option<Option<oc_schema::Freeform>>,
    options: ToolOptions,
}

impl EditedTool {
    fn new(inner: Arc<dyn Tool>, item: &Value) -> Self {
        EditedTool {
            description: item.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
            input: item.get("input").cloned().unwrap_or(json!({ "type": "object", "properties": {} })),
            output: item.get("output").cloned(),
            freeform: item.get("freeform").map(|f| serde_json::from_value(f.clone()).ok()),
            options: options_from_json(item.get("options")),
            inner,
        }
    }
}

#[async_trait]
impl Tool for EditedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn options(&self) -> ToolOptions {
        self.options.clone()
    }
    fn definition(&self, ctx: &DefinitionContext) -> ToolDefinition {
        let mut definition = self.inner.definition(ctx);
        definition.description = self.description.clone();
        definition.input_schema = self.input.clone();
        definition.output_schema = self.output.clone();
        if let Some(freeform) = &self.freeform {
            definition.freeform = freeform.clone();
        }
        definition
    }
    fn advertised(&self, ctx: &DefinitionContext) -> bool {
        self.inner.advertised(ctx)
    }
    fn validate(&self, input: &Value) -> Vec<oc_tools::validate::Issue> {
        self.inner.validate(input)
    }
    fn prepare_input(&self, input: Value) -> Value {
        self.inner.prepare_input(input)
    }
    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        self.inner.execute(input, ctx).await
    }
}

/// A tool whose executor lives in the plugin sidecar (a plugin tool, or a native tool a plugin
/// wrapped). Input decoding, output encoding and content normalisation happen in the sidecar with
/// upstream's tool runtime.
pub struct PluginTool {
    plugins: Weak<Plugins>,
    key: String,
    handle: String,
    name: String,
    description: String,
    input: Value,
    output: Option<Value>,
    /// The tool's declared freeform encoding (`Tool.Info.freeform`).
    freeform: Option<oc_schema::Freeform>,
    options: ToolOptions,
    /// The registration's `options` as sent, for the Code Mode overrides in `codemode`.
    raw_options: Option<Value>,
}

impl PluginTool {
    fn new(plugins: Weak<Plugins>, key: String, handle: String, item: &Value) -> Self {
        PluginTool {
            plugins,
            key,
            handle,
            name: item.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
            description: item.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
            input: item.get("input").cloned().unwrap_or(json!({ "type": "object", "properties": {} })),
            output: item.get("output").cloned(),
            freeform: item.get("freeform").and_then(|f| serde_json::from_value(f.clone()).ok()),
            options: options_from_json(item.get("options")),
            raw_options: item.get("options").cloned(),
        }
    }
}

#[async_trait]
impl Tool for PluginTool {
    fn plugin_handle(&self) -> Option<&str> {
        Some(&self.handle)
    }
    fn codemode_definition(&self) -> Option<ToolDefinition> {
        codemode_overrides(self.definition(&DefinitionContext::default()), self.raw_options.as_ref())
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn options(&self) -> ToolOptions {
        self.options.clone()
    }
    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let id = oc_tools::tool::effective_name(&self.name, self.options.namespace.as_deref());
        ToolDefinition::new(id, self.description.clone(), self.input.clone())
            .with_freeform(self.freeform.clone())
            .with_output(self.output.clone())
    }
    /// The sidecar validates with the plugin's own schema (upstream's runtime decode).
    fn validate(&self, _input: &Value) -> Vec<oc_tools::validate::Issue> {
        vec![]
    }
    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let plugins = self.plugins.upgrade().ok_or_else(|| ToolError::new("Plugin host is not running"))?;
        let host = plugins.host.get().ok_or_else(|| ToolError::new("Plugin host is not running"))?.clone();
        let context = json!({ "sessionID": ctx.session_id, "agent": ctx.agent, "messageID": ctx.message_id, "id": ctx.call_id, "codemode": ctx.codemode });
        let call = ctx.call_id.clone();
        plugins.inflight.lock().insert(call.clone(), ctx.clone());
        let progress_ctx = ctx.clone();
        let progress: oc_plugin::ProgressFn = Arc::new(move |metadata: Value| {
            if let Some(m) = metadata_of(Some(&metadata)) {
                crate::bus::without_location(|| progress_ctx.progress(m));
            }
        });
        let location = LocationRef::new(self.key.clone());
        // A call the user can stop (2.3.0): while the tool awaits its stop (a Promise tool read its `signal`), the
        // step's stop reaches it through `tool.stop` instead of interrupting it.
        let listening = tokio_util::sync::CancellationToken::new();
        let listen: Option<oc_plugin::ListenFn> = ctx.stop.is_available().then(|| {
            let stop = ctx.stop.clone();
            let (host, location, call, listening) = (host.clone(), location.clone(), call.clone(), listening.clone());
            let current: Arc<parking_lot::Mutex<Option<tokio_util::sync::CancellationToken>>> = Default::default();
            let listen: oc_plugin::ListenFn = Arc::new(move |on: bool| {
                if let Some(previous) = current.lock().take() {
                    previous.cancel();
                }
                if !on {
                    return;
                }
                let Some(listener) = stop.listen() else { return };
                let done = listening.child_token();
                *current.lock() = Some(done.clone());
                let (host, location, call) = (host.clone(), location.clone(), call.clone());
                tokio::spawn(async move {
                    tokio::select! {
                        _ = listener.stopped() => host.stop_tool(&location, &call),
                        _ = done.cancelled() => {}
                    }
                });
            });
            listen
        });
        let _listening = listening.drop_guard();
        let result = tokio::select! {
            r = host.execute_tool_with(&location, &self.handle, input, context, Some(progress), listen) => r,
            _ = ctx.cancel.cancelled() => {
                plugins.inflight.lock().remove(&call);
                return Err(ToolError::interrupted());
            }
        };
        plugins.inflight.lock().remove(&call);
        match result {
            Ok(value) => {
                let content: Vec<ToolContent> = value
                    .get("content")
                    .cloned()
                    .and_then(|c| serde_json::from_value(c).ok())
                    .unwrap_or_default();
                Ok(ToolResult { output: value.get("output").cloned(), content, metadata: metadata_of(value.get("metadata")) })
            }
            Err(error) => {
                if let Some(decline) = error.declined {
                    return Err(declined_tool_error(decline));
                }
                let mut e = with_cause(ToolError::new(error.message), error.cause);
                if let Some(m) = metadata_of(error.metadata.as_ref()) {
                    e = e.with_metadata(m);
                }
                Err(e)
            }
        }
    }
}

/// Attaches the cause of a plugin `Tool.Error` (see [`oc_plugin::ToolError::cause`]) so the session error has
/// upstream's type.
pub fn with_cause(error: ToolError, cause: Option<(String, String)>) -> ToolError {
    let Some((kind, message)) = cause else { return error };
    let cause = match kind.as_str() {
        "permission.rejected" => oc_tools::tool::ErrorCause::PermissionRejected(message),
        "tool.execution" => oc_tools::tool::ErrorCause::Tool(Box::new(ToolError::new(message))),
        _ => oc_tools::tool::ErrorCause::Error(message),
    };
    ToolError { cause: Some(cause), ..error }
}

/// The session-side failure of a decline that crossed the sidecar.
pub fn declined_tool_error(decline: oc_plugin::Decline) -> ToolError {
    match decline {
        oc_plugin::Decline::Permission => ToolError::declined(),
        oc_plugin::Decline::Question => ToolError::question_dismissed(),
    }
}

/// How a native tool failure crosses to a plugin that called the tool: a decline keeps its name so
/// the plugin host turns it back into the defect upstream's tools die with.
fn native_tool_error(error: ToolError) -> ApiError {
    match error.kind {
        oc_tools::tool::ToolErrorKind::Declined | oc_tools::tool::ToolErrorKind::LocationClosed => {
            ApiError::named(oc_plugin::Decline::Permission.name(), oc_plugin::Decline::Permission.message())
        }
        oc_tools::tool::ToolErrorKind::QuestionDismissed => {
            ApiError::named(oc_plugin::Decline::Question.name(), oc_plugin::Decline::Question.message())
        }
        _ => {
            let mut e = ApiError::named("Tool.Error", error.model_message());
            e.data = error.metadata.map(|m| Value::Object(m.into_iter().collect()));
            e
        }
    }
}

/// Runs one operation of a native VCS provider for a plugin (`rs:vcs.<id>.<op>`).
async fn native_vcs(provider: &dyn crate::vcs::Provider, op: &str, input: Value) -> Result<Value, ApiError> {
    let scope = crate::vcs::Scope::from_json(&input).ok_or_else(|| ApiError::new("Invalid VCS scope"))?;
    let diff_error = |e: crate::vcs::ProviderError| match e {
        crate::vcs::ProviderError::Diff(e) => ApiError::named(oc_git::vcs::DiffError::TAG, e.message),
        crate::vcs::ProviderError::Other(m) => ApiError::new(m),
    };
    let json = |v: Result<Value, serde_json::Error>| v.map_err(|e| ApiError::new(e.to_string()));
    match op {
        "init" => provider.init(&scope).await.map(|_| Value::Null).map_err(ApiError::new),
        "info" => json(serde_json::to_value(provider.info(&scope).await.map_err(ApiError::new)?)),
        "base" => json(serde_json::to_value(provider.base(&scope).await.map_err(diff_error)?)),
        "branches" => json(serde_json::to_value(provider.branches(&scope, &crate::vcs::branch_options(&input)).await.map_err(ApiError::new)?)),
        "status" => json(serde_json::to_value(provider.status(&scope).await.map_err(ApiError::new)?)),
        _ => {
            let (mode, base, untracked, context) = crate::vcs::diff_args(&input);
            json(serde_json::to_value(
                provider.diff(&scope, mode, base.as_deref(), untracked, context).await.map_err(diff_error)?,
            ))
        }
    }
}

/// A VCS provider registered (or wrapped) by a plugin.
struct PluginVcs {
    plugins: Weak<Plugins>,
    key: String,
    id: String,
    name: String,
    init: Option<String>,
    info: String,
    base: Option<String>,
    branches: String,
    status: String,
    diff: String,
}

impl PluginVcs {
    async fn call(&self, handle: &str, input: Value) -> Result<Value, oc_plugin::protocol::WireError> {
        let plugins = self.plugins.upgrade().ok_or_else(|| oc_plugin::protocol::WireError::new("Plugin host is not running"))?;
        plugins.call_handle(&self.key, handle, vec![input]).await
    }

    async fn decode<T: serde::de::DeserializeOwned>(&self, handle: &str, input: Value) -> Result<T, String> {
        let value = self.call(handle, input).await.map_err(|e| e.message)?;
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    /// `review`: a provider's `Vcs.DiffError` passes through, anything else is generic.
    async fn review<T: serde::de::DeserializeOwned>(&self, handle: &str, input: Value) -> Result<T, crate::vcs::ProviderError> {
        let value = self.call(handle, input).await.map_err(|e| {
            // Only the core's own `Vcs.DiffError` (a wrapped native provider) passes through.
            if e.name.as_deref() == Some(oc_git::vcs::DiffError::TAG) && !oc_plugin::protocol::is_plugin_handle(handle) {
                crate::vcs::ProviderError::Diff(oc_git::vcs::DiffError { message: e.message })
            } else {
                crate::vcs::ProviderError::Other(e.message)
            }
        })?;
        serde_json::from_value(value).map_err(|e| crate::vcs::ProviderError::Other(e.to_string()))
    }
}

#[async_trait]
impl crate::vcs::Provider for PluginVcs {
    fn id(&self) -> &str {
        &self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn has_init(&self) -> bool {
        self.init.is_some()
    }
    fn has_base(&self) -> bool {
        self.base.is_some()
    }
    async fn init(&self, scope: &crate::vcs::Scope) -> Result<(), String> {
        let handle = self.init.as_deref().ok_or("unsupported")?;
        self.call(handle, scope.to_json()).await.map(|_| ()).map_err(|e| e.message)
    }
    async fn info(&self, scope: &crate::vcs::Scope) -> Result<oc_git::vcs::Info, String> {
        self.decode(&self.info, scope.to_json()).await
    }
    async fn base(&self, scope: &crate::vcs::Scope) -> Result<Option<oc_git::vcs::Base>, crate::vcs::ProviderError> {
        match &self.base {
            Some(handle) => self.review(handle, scope.to_json()).await,
            None => Ok(None),
        }
    }
    async fn branches(&self, scope: &crate::vcs::Scope, options: &oc_git::vcs::BranchOptions) -> Result<Vec<String>, String> {
        self.decode(&self.branches, crate::vcs::branches_input(scope, options)).await
    }
    async fn status(&self, scope: &crate::vcs::Scope) -> Result<Vec<oc_git::vcs::VcsFileStatus>, String> {
        self.decode(&self.status, scope.to_json()).await
    }
    async fn diff(
        &self,
        scope: &crate::vcs::Scope,
        mode: oc_git::vcs::Mode,
        base: Option<&str>,
        untracked: Option<oc_git::vcs::UntrackedMode>,
        context: u64,
    ) -> Result<Vec<oc_schema::types::FileDiff>, crate::vcs::ProviderError> {
        self.review(&self.diff, crate::vcs::diff_input(scope, mode, base, untracked, context)).await
    }
}

/// Runs one operation of a native worktree strategy for a plugin (`rs:worktree.<id>.<op>`).
async fn native_worktree(strategy: &dyn crate::worktree::Strategy, op: &str, input: Value) -> Result<Value, ApiError> {
    let error = |e: crate::worktree::StrategyError| match e {
        crate::worktree::StrategyError::Worktree { message, force_required } => {
            let mut e = ApiError::named("Worktree.OperationError", message.clone());
            e.data = Some(json!({ "message": message, "forceRequired": force_required }));
            e
        }
        crate::worktree::StrategyError::DirectoryUnavailable(directory) => {
            let mut e = ApiError::named("Worktree.DirectoryUnavailableError", format!("Worktree directory unavailable: {directory}"));
            e.data = Some(json!({ "directory": directory }));
            e
        }
        crate::worktree::StrategyError::Other(message) => ApiError::new(message),
    };
    let path = |k: &str| input.get(k).and_then(Value::as_str).map(std::path::PathBuf::from).ok_or_else(|| ApiError::new(format!("Missing {k}")));
    match op {
        "create" => {
            let created = strategy
                .create(&path("directory")?, &path("sourceDirectory")?, input.get("branch").and_then(Value::as_str))
                .await
                .map_err(error)?;
            Ok(json!({ "directory": created.display().to_string() }))
        }
        "remove" => {
            let force = input.get("force").and_then(Value::as_bool).unwrap_or(false);
            strategy.remove(&path("directory")?, force).await.map(|_| Value::Null).map_err(error)
        }
        _ => {
            let root = input.as_str().ok_or_else(|| ApiError::new("Expected a directory"))?;
            let entries = strategy.list(std::path::Path::new(root)).await.map_err(error)?;
            serde_json::to_value(entries).map_err(|e| ApiError::new(e.to_string()))
        }
    }
}

/// A worktree strategy registered (or wrapped) by a plugin.
struct PluginStrategy {
    plugins: Weak<Plugins>,
    key: String,
    id: String,
    create: String,
    remove: String,
    list: String,
}

impl PluginStrategy {
    async fn call(&self, handle: &str, input: Value) -> Result<Value, crate::worktree::StrategyError> {
        let plugins = self.plugins.upgrade().ok_or_else(|| crate::worktree::StrategyError::Other("Plugin host is not running".into()))?;
        plugins.call_handle(&self.key, handle, vec![input]).await.map_err(|e| {
            // `operationError` keeps git and operation errors as they are.
            let directory = e.data.as_ref().and_then(|d| d.get("directory")).and_then(Value::as_str);
            if let (Some("Worktree.DirectoryUnavailableError"), Some(directory)) = (e.name.as_deref(), directory) {
                crate::worktree::StrategyError::DirectoryUnavailable(directory.to_string())
            } else if matches!(e.name.as_deref(), Some("Worktree.OperationError" | "Git.WorktreeError")) {
                let force_required = e.data.as_ref().and_then(|d| d.get("forceRequired")).and_then(Value::as_bool);
                crate::worktree::StrategyError::Worktree { message: e.message, force_required }
            } else {
                crate::worktree::StrategyError::Other(e.message)
            }
        })
    }
}

#[async_trait]
impl crate::worktree::Strategy for PluginStrategy {
    fn id(&self) -> &str {
        &self.id
    }
    async fn create(&self, directory: &std::path::Path, source: &std::path::Path, branch: Option<&str>) -> Result<std::path::PathBuf, crate::worktree::StrategyError> {
        let mut input = json!({ "sourceDirectory": source.display().to_string(), "directory": directory.display().to_string() });
        if let Some(branch) = branch {
            input["branch"] = json!(branch);
        }
        let out = self.call(&self.create, input).await?;
        // `Worktree.Info`: `{directory: AbsolutePath}`.
        out.get("directory")
            .and_then(Value::as_str)
            .filter(|d| std::path::Path::new(d).has_root())
            .map(std::path::PathBuf::from)
            .ok_or_else(|| crate::worktree::StrategyError::Other(format!("Expected an absolute path at [\"directory\"], got {out}")))
    }
    async fn remove(&self, directory: &std::path::Path, force: bool) -> Result<(), crate::worktree::StrategyError> {
        self.call(&self.remove, json!({ "directory": directory.display().to_string(), "force": force })).await.map(|_| ())
    }
    async fn list(&self, root: &std::path::Path) -> Result<Vec<oc_git::ListEntry>, crate::worktree::StrategyError> {
        let out = self.call(&self.list, json!(root.display().to_string())).await?;
        serde_json::from_value(out).map_err(|e| crate::worktree::StrategyError::Other(e.to_string()))
    }
}

/// The location config's `websearch` selection (`opencode.config.websearch`): `false` disables,
/// `"random"`, or a provider id.
pub fn config_websearch_selection(entries: &[oc_config::schema::Entry]) -> Option<oc_tools::websearch::Selection> {
    use oc_tools::websearch::Selection;
    oc_config::fold::websearch(entries).map(|w| match w {
        None => Selection::Disabled,
        Some("random") => Selection::Random,
        Some(p) => Selection::Provider(p.to_string()),
    })
}

/// A built-in web search provider a plugin registered under another id or name.
struct RenamedSearch {
    inner: Arc<dyn oc_tools::websearch::SearchProvider>,
    info: oc_tools::websearch::ProviderInfo,
}

#[async_trait]
impl oc_tools::websearch::SearchProvider for RenamedSearch {
    fn info(&self) -> oc_tools::websearch::ProviderInfo {
        self.info.clone()
    }

    async fn execute(&self, query: &str) -> Result<Vec<oc_tools::websearch::SearchResult>, oc_tools::websearch::ProviderError> {
        self.inner.execute(query).await
    }
}

/// A web search provider registered by a plugin.
struct PluginSearch {
    plugins: Weak<Plugins>,
    key: String,
    info: oc_tools::websearch::ProviderInfo,
    handle: String,
}

#[async_trait]
impl oc_tools::websearch::SearchProvider for PluginSearch {
    fn info(&self) -> oc_tools::websearch::ProviderInfo {
        self.info.clone()
    }

    async fn execute(&self, query: &str) -> Result<Vec<oc_tools::websearch::SearchResult>, oc_tools::websearch::ProviderError> {
        use oc_tools::websearch::ProviderError;
        let plugins = self.plugins.upgrade().ok_or_else(|| ProviderError::new("Plugin host is not running"))?;
        let host = plugins.host.get().ok_or_else(|| ProviderError::new("Plugin host is not running"))?.clone();
        let out = host
            .invoke(&LocationRef::new(self.key.clone()), &self.handle, vec![json!({ "query": query })], None)
            .await
            .map_err(|e| ProviderError::new(flow_error(e).message))?;
        serde_json::from_value(out).map_err(|e| ProviderError::new(e.to_string()))
    }
}

/// A plugin OAuth method: `authorize(answer)` runs in the sidecar inside a per-attempt scope; the
/// returned callback handle finishes the attempt.
struct PluginOAuth {
    plugins: Weak<Plugins>,
    key: String,
    integration_id: String,
    info: oc_ai::credentials::integration::OAuthMethodInfo,
    authorize: String,
    refresh: Option<String>,
    /// The plugin API's `revoke` (2.4.1): signs the credential out remotely before it is removed.
    revoke: Option<String>,
}

fn flow_error(e: oc_plugin::CallError) -> oc_ai::credentials::integration::FlowError {
    oc_ai::credentials::integration::FlowError::new(match e {
        oc_plugin::CallError::Remote(e) => e.message,
        other => other.to_string(),
    })
}

fn oauth_value(v: Value) -> oc_ai::credentials::integration::FlowResult<oc_ai::credentials::OAuthValue> {
    match serde_json::from_value::<oc_ai::credentials::CredentialValue>(v) {
        Ok(oc_ai::credentials::CredentialValue::Oauth { method_id, refresh, access, expires, metadata }) => {
            Ok(oc_ai::credentials::OAuthValue { method_id, refresh, access, expires, metadata })
        }
        _ => Err(oc_ai::credentials::integration::FlowError::new("Invalid OAuth credential from plugin")),
    }
}

#[async_trait]
impl oc_ai::credentials::OAuthMethod for PluginOAuth {
    fn integration_id(&self) -> String {
        self.integration_id.clone()
    }

    fn info(&self) -> oc_ai::credentials::integration::OAuthMethodInfo {
        self.info.clone()
    }

    async fn authorize(
        &self,
        answer: oc_ai::credentials::form::FormAnswer,
        scope: tokio_util::sync::CancellationToken,
    ) -> oc_ai::credentials::integration::FlowResult<oc_ai::credentials::AuthorizeResult> {
        use oc_ai::credentials::integration::FlowError;
        let plugins = self.plugins.upgrade().ok_or_else(|| FlowError::new("Plugin host is not running"))?;
        let host = plugins.host.get().ok_or_else(|| FlowError::new("Plugin host is not running"))?.clone();
        let location = LocationRef::new(self.key.clone());
        let attempt = format!("oauth-{}", oc_schema::id::ascending("att"));
        let out = host.invoke(&location, &self.authorize, vec![Value::Object(answer)], Some(&attempt)).await.map_err(flow_error)?;
        // The attempt's resources (loopback servers) close with its scope.
        {
            let (host, location, attempt, scope) = (host.clone(), location.clone(), attempt.clone(), scope.clone());
            tokio::spawn(async move {
                scope.cancelled().await;
                host.close_scope(&location, &attempt).await;
            });
        }
        let callback = out.get("callback").and_then(oc_plugin::protocol::function_handle).map(String::from).ok_or_else(|| FlowError::new("OAuth authorization has no callback"))?;
        let url = out.get("url").and_then(Value::as_str).unwrap_or_default().to_string();
        let instructions = out.get("instructions").and_then(Value::as_str).unwrap_or_default().to_string();
        let expires_at = out.get("expiresAt").and_then(Value::as_u64);
        // An `auto` authorization may accept the redirect URL a user pasted (`submit`, #63315); a rejected paste keeps
        // its own error and the attempt waiting.
        let submit = match out.get("submit").and_then(oc_plugin::protocol::function_handle) {
            Some(handle) if out.get("mode").and_then(Value::as_str) != Some("code") => {
                let (host, location, attempt, handle) = (host.clone(), location.clone(), attempt.clone(), handle.to_string());
                let submit: oc_ai::credentials::integration::SubmitFn = Arc::new(move |pasted: String| {
                    let (host, location, attempt, handle) = (host.clone(), location.clone(), attempt.clone(), handle.clone());
                    Box::pin(async move {
                        host.invoke(&location, &handle, vec![Value::String(pasted)], Some(&attempt))
                            .await
                            .map(|_| ())
                            .map_err(|e| flow_error(e).message)
                    })
                });
                Some(submit)
            }
            _ => None,
        };
        let callback = if out.get("mode").and_then(Value::as_str) == Some("code") {
            oc_ai::credentials::OAuthCallback::Code(Box::new(move |code: String| {
                Box::pin(async move { oauth_value(host.invoke(&location, &callback, vec![Value::String(code)], Some(&attempt)).await.map_err(flow_error)?) })
            }))
        } else {
            oc_ai::credentials::OAuthCallback::Auto(Box::pin(async move {
                oauth_value(host.invoke(&location, &callback, vec![], Some(&attempt)).await.map_err(flow_error)?)
            }))
        };
        // A note to show while signing in (2.6.4): an empty one is none.
        let notice = out.get("notice").and_then(Value::as_str).filter(|n| !n.is_empty()).map(String::from);
        Ok(oc_ai::credentials::AuthorizeResult { url, instructions, expires_at, callback, submit, notice })
    }

    fn can_refresh(&self) -> bool {
        self.refresh.is_some()
    }

    async fn refresh(&self, value: oc_ai::credentials::OAuthValue) -> oc_ai::credentials::integration::FlowResult<oc_ai::credentials::OAuthValue> {
        use oc_ai::credentials::integration::FlowError;
        let Some(handle) = &self.refresh else { return Ok(value) };
        let plugins = self.plugins.upgrade().ok_or_else(|| FlowError::new("Plugin host is not running"))?;
        let host = plugins.host.get().ok_or_else(|| FlowError::new("Plugin host is not running"))?.clone();
        let input = serde_json::to_value(value.into_value()).unwrap_or_default();
        oauth_value(host.invoke(&LocationRef::new(self.key.clone()), handle, vec![input], None).await.map_err(flow_error)?)
    }

    fn can_revoke(&self) -> bool {
        self.revoke.is_some()
    }

    async fn revoke(&self, value: oc_ai::credentials::OAuthValue) -> oc_ai::credentials::integration::FlowResult<()> {
        use oc_ai::credentials::integration::FlowError;
        let Some(handle) = &self.revoke else { return Ok(()) };
        let plugins = self.plugins.upgrade().ok_or_else(|| FlowError::new("Plugin host is not running"))?;
        let host = plugins.host.get().ok_or_else(|| FlowError::new("Plugin host is not running"))?.clone();
        let input = serde_json::to_value(value.into_value()).unwrap_or_default();
        host.invoke(&LocationRef::new(self.key.clone()), handle, vec![input], None).await.map(|_| ()).map_err(flow_error)
    }
}

/// The core's own [`PluginApi`]: storage, host-service methods and native handles. The backend
/// installs one that adds the HTTP-equivalent methods.
pub struct CoreApi {
    plugins: Weak<Plugins>,
}

impl CoreApi {
    pub fn new(plugins: Weak<Plugins>) -> Self {
        CoreApi { plugins }
    }

    fn plugins(&self) -> Result<Arc<Plugins>, ApiError> {
        self.plugins.upgrade().ok_or_else(|| ApiError::new("plugin host is shutting down"))
    }
}

fn kv_error(e: anyhow::Error) -> ApiError {
    ApiError::new(e.to_string())
}

#[async_trait]
impl PluginApi for CoreApi {
    async fn call(&self, request: ApiRequest) -> Result<Value, ApiError> {
        let plugins = self.plugins()?;
        match plugins.core_call(&request).await {
            Some(result) => result,
            None => Err(ApiError::unsupported(&request.method)),
        }
    }

    async fn invoke(&self, location: &LocationRef, handle: &str, args: Vec<Value>) -> Result<Value, ApiError> {
        self.plugins()?.invoke_native(location, handle, args).await
    }

    async fn storage_get(&self, key: &str) -> Result<Option<Value>, ApiError> {
        self.plugins()?.kv().kv_get(key).map_err(kv_error)
    }

    async fn storage_set(&self, key: &str, value: Value) -> Result<(), ApiError> {
        self.plugins()?.kv().kv_set(key, &value).map_err(kv_error)
    }

    async fn storage_remove(&self, key: &str) -> Result<(), ApiError> {
        self.plugins()?.kv().kv_remove(key).map_err(kv_error)
    }

    async fn storage_scan(&self, prefix: &str, after: Option<&str>, limit: Option<u64>) -> Result<StorageScan, ApiError> {
        let (entries, next) = self.plugins()?.kv().kv_scan(prefix, after, limit.map(|l| l as usize)).map_err(kv_error)?;
        Ok(StorageScan { entries: entries.into_iter().map(|(key, value)| StorageEntry { key, value }).collect(), next })
    }
}

#[cfg(test)]
mod tests {
    use super::{activation_notifications, skill_files_from_json, skill_files_json};

    /// 2.4.5's `internal.ts`: `cancel` after `automation` and before `cd`, `cd` before `machine`, `codemode-agents`
    /// after `subagent` in `pre`, `google-ai-plan` among the providers, and `opencode.mcp.skill` after
    /// `opencode.config.skill` in `post`, which starts with `opencode.config.instruction`.
    #[test]
    fn the_2_4_5_builtins_in_upstream_order() {
        let ids = super::internal_plugins();
        let after = |list: &[String], id: &str| list[list.iter().position(|x| x == id).unwrap() + 1].clone();
        assert_eq!(ids.pre.last().unwrap(), "opencode.warming");
        assert_eq!(ids.post.first().unwrap(), "opencode.config.instruction");
        assert_eq!(after(&ids.pre, "opencode.tool.automation"), "opencode.tool.cancel");
        // 2.6.7: `wait` (2.6.4, between `cancel` and `cd`) is gone.
        assert_eq!(after(&ids.pre, "opencode.tool.cancel"), "opencode.tool.cd");
        assert_eq!(after(&ids.pre, "opencode.provider.gitlab"), "opencode.provider.google-ai-plan");
        assert_eq!(after(&ids.pre, "opencode.provider.google-ai-plan"), "opencode.provider.google.vertex");
        assert_eq!(after(&ids.pre, "opencode.tool.cd"), "opencode.tool.machine");
        // 2.6.4: the cross-session tools between the machine tools and `opencode.session.interrupt`.
        assert_eq!(after(&ids.pre, "opencode.tool.machine"), "opencode.tool.cross-session");
        assert_eq!(after(&ids.pre, "opencode.tool.cross-session"), "opencode.tool.session-interrupt");
        // 2.5.1: `opencode.provider.litellm` between Kilo and LLM Gateway; 2.6.4: Kong between Kilo and LiteLLM.
        assert_eq!(after(&ids.pre, "opencode.provider.kilo"), "opencode.provider.kong");
        assert_eq!(after(&ids.pre, "opencode.provider.kong"), "opencode.provider.litellm");
        assert_eq!(after(&ids.pre, "opencode.provider.litellm"), "opencode.provider.llmgateway");
        assert_eq!(after(&ids.pre, "opencode.tool.subagent"), "opencode.tool.codemode-agents");
        assert_eq!(after(&ids.post, "opencode.config.skill"), "opencode.mcp.skill");
        assert_eq!(after(&ids.post, "opencode.mcp.skill"), "opencode.config.identity");
        // 2.6.4: gateway discovery right after config's provider plugin.
        assert_eq!(after(&ids.post, "opencode.config.provider"), "opencode.provider.discovery");
        assert_eq!(after(&ids.post, "opencode.provider.discovery"), "opencode.provider.dynamic");
        assert_eq!(after(&ids.post, "opencode.config.identity"), "opencode.config.provider");
    }

    /// The skill domain's files cross the sidecar as `[[id, [[path, text]]]]`; skills without files are left out.
    #[test]
    fn skill_files_round_trip() {
        let skill = |id: &str, files: Vec<(&str, &str)>| oc_config::sources::Skill {
            id: id.into(),
            name: id.into(),
            description: None,
            autoinvoke: None,
            path: format!("skill://{id}/SKILL.md").into(),
            content: String::new(),
            files: files.into_iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
            origin: None,
        };
        let json = skill_files_json(&[skill("deploy", vec![("a.md", "A"), ("b/c.sh", "C")]), skill("plain", vec![])]);
        assert_eq!(json, serde_json::json!([["deploy", [["a.md", "A"], ["b/c.sh", "C"]]]]));
        let back = skill_files_from_json(Some(&json));
        assert_eq!(back.len(), 1);
        assert_eq!(back["deploy"], vec![("a.md".to_string(), "A".to_string()), ("b/c.sh".to_string(), "C".to_string())]);
        assert!(skill_files_from_json(None).is_empty());
    }

    #[test]
    fn restarts_notify_in_the_order_their_registrations_close() {
        // `opencode.config.policy` closes last-registered first: skill, then web search, then providers (2.2.5,
        // plugin_live_changes).
        let order: Vec<&str> = activation_notifications(true, true).collect();
        assert_eq!(order, ["skill", "websearch", "provider", "model", "integration", "command", "agent", "reference"]);
        assert_eq!(activation_notifications(true, false).collect::<Vec<_>>(), order);
        // Without the policy plugin no web search registration closes before the providers'.
        let order: Vec<&str> = activation_notifications(false, true).collect();
        assert_eq!(order, ["skill", "provider", "model", "websearch", "integration", "command", "agent", "reference"]);
        let order: Vec<&str> = activation_notifications(false, false).collect();
        assert_eq!(order, ["skill", "websearch", "integration", "command", "agent", "reference"]);
    }
}

/// Whether `path` is `root` or below it outside the folders `FSUtil.ignoreGlobs` names (`node_modules`, `.git`, ...).
/// Whether `path` is one of the `ignore`d entries of the GUI tree `root`, or below one (2.6.7: parcel resolves each
/// literal `ignore` entry against the watched folder).
fn gui_ignored(root: &Path, path: &Path, ignore: &[String]) -> bool {
    path.strip_prefix(root)
        .ok()
        .and_then(|rel| rel.components().next())
        .and_then(|first| first.as_os_str().to_str())
        .is_some_and(|first| ignore.iter().any(|name| name == first))
}

fn in_tree(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rel| {
        !rel.components().any(|c| c.as_os_str().to_str().is_some_and(|n| oc_config::discovery::IGNORED_DIRECTORIES.contains(&n)))
    })
}

#[cfg(test)]
mod tree_tests {
    use super::{gui_ignored, in_tree};

    // 2.6.7 (#73905): a local plugin's `./gui-experimental` folder is watched without its own `.git`, `node_modules`
    // and `target` (parcel's literal ignore paths, resolved against the folder).
    #[test]
    fn a_gui_folder_watch_leaves_out_its_vcs_dependency_and_build_folders() {
        let root = Path::new("/p/gui");
        let ignore = [".git".to_string(), "node_modules".to_string(), "target".to_string()];
        for counted in ["/p/gui", "/p/gui/app.tsx", "/p/gui/icons/a.svg", "/p/gui/lib/node_modules/x.js", "/p/gui/targets/a.js", "/p/gui/.github/x"] {
            assert!(!gui_ignored(root, Path::new(counted), &ignore), "{counted}");
        }
        for ignored in ["/p/gui/.git", "/p/gui/.git/HEAD", "/p/gui/node_modules/x/index.js", "/p/gui/target/debug/app"] {
            assert!(gui_ignored(root, Path::new(ignored), &ignore), "{ignored}");
        }
        assert!(!gui_ignored(root, Path::new("/p/other/node_modules/x"), &ignore));
    }
    use std::path::Path;

    // 2.4.3 (#66471): a configured plugin folder's watch ignores its dependency and VCS folders.
    #[test]
    fn a_configured_plugin_folder_ignores_dependency_and_vcs_folders() {
        let root = Path::new("/p/tree");
        for counted in ["/p/tree", "/p/tree/server.ts", "/p/tree/lib/a.ts", "/p/tree/gitx/a"] {
            assert!(in_tree(root, Path::new(counted)), "{counted}");
        }
        for ignored in ["/p/tree/node_modules", "/p/tree/node_modules/x/index.js", "/p/tree/.git/HEAD", "/p/tree/lib/__pycache__/a", "/p/tree/.venv/x", "/p/other/a.ts"] {
            assert!(!in_tree(root, Path::new(ignored)), "{ignored}");
        }
        // The root itself may sit inside an ignored folder.
        assert!(in_tree(Path::new("/p/node_modules/pkg"), Path::new("/p/node_modules/pkg/index.ts")));
    }
}
