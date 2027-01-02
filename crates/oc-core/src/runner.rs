//! The session runner (`core/session/runner/llm.ts`, `context.ts`, `model-request.ts`) and the
//! execution driver (`core/session/execution.ts`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use oc_ai::types::{ContentPart, GenerationOptions, HttpOptions, Message as LlmMessage, ToolDefinition, ToolEntry};
use oc_ai::{Client, LLMRequest};
use oc_schema::event::{InterruptReason, SessionEvent};
use oc_schema::message::{CompactionStatus, ToolState};
use oc_schema::types::{Effect, Metadata, ModelRef, SessionError, SessionInfo};
use oc_schema::Message;
use oc_tools::tool::{DefinitionContext, ToolConfig, ToolContext, ToolErrorKind};
use oc_tools::{Registry, Snapshot};

use crate::agent::{Agent, Agents};
use crate::app::App;
use crate::bus::{Bus, Durable1};
use crate::coordinator::{DrainError, Driver, Exit, Reason};
use crate::inbox::{self, Scope};
use crate::instructions::{self, Source};
use crate::location::Location;
use crate::models::Models;
use crate::permission::evaluate;
use crate::retry::Policy;
use crate::step::{self, Outcome, StepError, ToolCall, ToolRun, ToolRunner};

/// How many times a step trims older media and retries after a media-count or payload-too-large rejection.
const MAX_MEDIA_RECOVERIES: u32 = 4;

pub const CONTINUE_AFTER_EMPTY_RESPONSE: &str = "Your previous response had no visible output. Continue and produce a visible response.";
pub const CONTINUE_AFTER_OUTPUT_LIMIT: &str = "Your last response hit the output token limit (stop reason: length). Do not apologize, recap, or repeat yourself. Break the remaining work into smaller pieces.";

/// The Go-active Console refreshes' state (2.6.4).
#[derive(Default)]
struct GoRefresh {
    /// Locations whose forced Console refresh is running.
    running: std::collections::HashSet<String>,
    /// When each location's last Go-active refusal checked the Console config.
    refused: HashMap<String, i64>,
    /// When usage limits last reported Go for each workspace.
    announced: HashMap<String, i64>,
}

pub struct Engine {
    pub app: Arc<App>,
    pub models: Models,
    pub client: Client,
    pub registry: Registry,
    pub shell: Arc<oc_tools::shell::service::ShellService>,
    locations: Mutex<HashMap<String, Arc<Location>>>,
    snapshots: Mutex<HashMap<String, Arc<oc_git::Snapshots>>>,
    mcps: tokio::sync::Mutex<HashMap<String, Arc<oc_mcp::manager::McpManager>>>,
    titles: Mutex<std::collections::HashSet<String>>,
    /// Config watch task per location directory.
    watches: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    /// OpenCode Console config task per location directory (polling and `credential.switched`).
    consoles: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    /// The Go-active Console refreshes (2.6.4): which locations run one, and when they last ran.
    go_refresh: Mutex<GoRefresh>,
    /// The OpenCode Console skill download in flight per location.
    console_skill_downloads: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    /// The built-in `opencode.goal` plugin (`/goal`).
    pub goals: crate::goal::Goals,
    /// Background summaries held per session (`compaction.background`).
    pub(crate) precomputed: Mutex<HashMap<String, crate::compaction::Precomputed>>,
    /// The session clock (`Clock`), which background summaries, the `core/date` source and Persistent mode's
    /// reminders read. (2.6.4's idle compaction kept its timers here too; 2.6.7 removed it.)
    pub idle: crate::compaction::Idle,
    /// Automations (the top-level `automations` setting).
    pub automations: Arc<crate::automation::Automations>,
    /// Durable video jobs (`VideoGeneration`); its check loop starts with the server.
    pub videos: Arc<crate::video::VideoGeneration>,
    /// Tools tests register in every location after the built-ins (a stand-in for a plugin's tool transform).
    #[doc(hidden)]
    pub extra_tools: Mutex<Vec<Arc<dyn oc_tools::Tool>>>,
    /// Turns Persistent mode's instruction sync off while its reminders stay on: the prompt-cache test's stand-in for
    /// upstream's harness, whose plugin host refuses the sync's writes.
    #[doc(hidden)]
    pub persistent_sync_off: std::sync::atomic::AtomicBool,
    me: std::sync::Weak<Engine>,
}

#[derive(Clone)]
pub struct Selected {
    pub session: SessionInfo,
    pub location: Arc<Location>,
    pub agents: Agents,
    pub agent: Agent,
    pub permissions: Vec<oc_schema::types::PermissionRule>,
    pub snapshot: Snapshot,
    pub sources: Arc<Vec<Source>>,
    pub skills: Vec<oc_config::sources::Skill>,
    pub mcp: Arc<oc_mcp::manager::McpManager>,
    /// Web search is unavailable for this request (the model policy hid `websearch`).
    pub websearch_disabled: bool,
    /// The model the session selected before any hook routed it (`id`, `modelID`), when one could be found: what
    /// the tool policy read.
    pub policy_model: Option<(String, String)>,
}

#[derive(Clone)]
pub struct Loaded {
    pub sel: Selected,
    pub resolved: oc_ai::catalog::ResolvedModel,
    pub messages: Vec<Message>,
    pub initial: String,
    /// `initial` per instruction source (key, text).
    pub rendered: Vec<(String, String)>,
    /// The web search tool's context/compaction/generate hook: no tool while web search is disabled or policy
    /// removed every provider (2.2.7).
    pub websearch_disabled: bool,
    /// The model the session selected before any hook routed it (`id`, `modelID`): what the tool policy reads.
    pub policy_model: (String, String),
    /// Where pasted attachments are stored, for the request to name (2.6.4); see [`Engine::attachment_paths`].
    pub attachment_paths: Option<Arc<crate::lower::AttachmentPaths>>,
}

/// `modelTools({model, websearch, fullCodeMode})` (`tool/model-policy.ts`, 2.4.1 #64515, 2.4.5): the built-in tools
/// hidden for a request with `model`: `edit` and `write` for GPT-5+, which edits with `patch`, `patch` for every other
/// model, `websearch` while web search is unavailable, and `glob`, `grep` and `webfetch` where full Code Mode applies
/// (programs search and fetch through shell and their `fetch` global).
pub fn model_hidden_tools(model: Option<(&str, &str)>, websearch_disabled: bool, full_codemode: bool) -> Vec<&'static str> {
    let mut hidden = Vec::new();
    if websearch_disabled {
        hidden.push("websearch");
    }
    if full_codemode {
        hidden.extend(oc_tools::tools::code_mode::HIDDEN);
    }
    if let Some((id, model_id)) = model {
        if oc_tools::tools::patch::uses_patch(id, model_id) {
            hidden.extend(["edit", "write"]);
        } else {
            hidden.push("patch");
        }
    }
    hidden
}

/// `SessionRunnerModel.resolve` for a session without a model: the selected agent's configured model (and
/// variant) when it is available, before the default.
pub(crate) fn agent_model(catalog: &oc_ai::catalog::Catalog, agent: &Agent) -> Option<ModelRef> {
    let m = agent.model.as_ref()?;
    catalog
        .available_models()
        .iter()
        .any(|info| info.provider_id == m.provider_id && info.id == m.id)
        .then(|| m.clone())
}

/// `Flag.enabled("full_codemode")` at a location: off in a release build unless named or turned on by `all` or
/// `all_flags` (no longer opt-in only since 2.4.1).
pub fn full_codemode(entries: &[oc_config::schema::Entry]) -> bool {
    oc_config::flag::enabled(entries, "full_codemode")
}

fn agent_not_found(id: &str) -> anyhow::Error {
    crate::errors::StepFailed(SessionError::new("unknown", format!("Agent not found: \"{id}\""))).into()
}

impl Engine {
    pub fn new(app: Arc<App>, services: &oc_tools::tools::Services) -> Arc<Engine> {
        let mut registry = Registry::default();
        oc_tools::tools::register_builtins(&mut registry, services);
        let models = Models::new(app.db.clone(), app.bus.clone(), oc_util::version::CHANNEL, &app.version);
        models.set_plugins(app.plugins.clone());
        models.set_lock_root(app.global.locks());
        app.plugins.add_websearch(services.websearch.clone());
        let automations = crate::automation::Automations::new(&app);
        let engine = Arc::new_cyclic(|me| Engine {
            app,
            models,
            client: Client::new(),
            registry,
            shell: services.shell.clone(),
            locations: Mutex::new(HashMap::new()),
            snapshots: Mutex::new(HashMap::new()),
            mcps: tokio::sync::Mutex::new(HashMap::new()),
            titles: Mutex::new(Default::default()),
            watches: Mutex::new(HashMap::new()),
            consoles: Mutex::new(HashMap::new()),
            go_refresh: Mutex::new(GoRefresh::default()),
            console_skill_downloads: Mutex::new(HashMap::new()),
            goals: Default::default(),
            precomputed: Mutex::new(HashMap::new()),
            idle: Default::default(),
            automations: {
                automations.set_engine(me.clone());
                automations
            },
            videos: Arc::new(crate::video::VideoGeneration::new(me.clone())),
            extra_tools: Mutex::new(Vec::new()),
            persistent_sync_off: std::sync::atomic::AtomicBool::new(false),
            me: me.clone(),
        });
        // Permission requests made before a location's first step load its agents here.
        let me = Arc::downgrade(&engine);
        engine.app.agents.write().set_loader(Arc::new(move |directory: String| {
            let engine = me.upgrade();
            Box::pin(async move {
                let engine = engine.ok_or("the server is shutting down")?;
                engine.use_location_agents(&directory).await.map_err(|e| e.to_string())
            })
        }));
        engine
    }

    /// Install this engine as the app's execution driver.
    pub fn install(self: &Arc<Self>) {
        self.app.subagent_report.bind_engine(self);
        let driver: Arc<dyn Driver> = Arc::new(ExecutionDriver { engine: self.clone(), report: self.app.subagent_report.clone() });
        let doorbell = Arc::new(crate::doorbell::Durable(self.app.db.clone()));
        if self.app.coordinator.set(crate::coordinator::Coordinator::with_doorbell(driver, doorbell)).is_ok() {
            self.goal_spawn();
            // The OpenAI plugin keeps Persistent mode's instruction in step with the selected model.
            self.persistent_spawn();
            // The warming plugin pings through this engine and learns of request ends and deletions from the bus.
            self.app.plugins.warming.set_generator(Arc::new(crate::warming::EngineGenerator(Arc::downgrade(self))));
            self.app.plugins.warming.listen(self.app.bus.subscribe());
            self.app.plugins.set_tool_source(Arc::new(RunnerTools(Arc::downgrade(self))));
            // A Go-active refusal re-checks the location's Console config (2.6.4).
            let me = Arc::downgrade(self);
            self.app.plugins.set_go_refusal(Arc::new(move |key: String| {
                let me = me.clone();
                Box::pin(async move {
                    if let Some(engine) = me.upgrade() {
                        engine.go_refusal(&key).await;
                    }
                })
            }));
            // Plugin MCP transforms changed: reconcile the location's servers.
            let mut changes = self.app.plugins.subscribe_changes();
            let me = Arc::downgrade(self);
            tokio::spawn(async move {
                loop {
                    let change = match changes.recv().await {
                        Ok(c) => c,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    };
                    if change.domain != "mcp" {
                        continue;
                    }
                    let Some(engine) = me.upgrade() else { break };
                    let Some(location) = engine.locations.lock().get(&change.key).cloned() else { continue };
                    let key = location.directory.display().to_string();
                    let mcp = engine.mcps.lock().await.get(&key).cloned();
                    if let Some(mcp) = mcp {
                        engine.models.identities(Some(&location.key)).configure(&location.entries);
                        mcp.set_servers(crate::mcp::servers(&engine.app.plugins, &location).await).await;
                    }
                }
            });
            // Hourly retention sweeps (`tool-output.ts`, `shell.ts`).
            let data = self.app.global.data.clone();
            let shell = Arc::downgrade(&self.shell);
            let me = self.me.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
                loop {
                    tick.tick().await;
                    // The Code Mode snapshot sweep repeats hourly while a location has full Code Mode on.
                    if let Some(engine) = me.upgrade()
                        && engine.locations.lock().values().any(|l| full_codemode(&l.entries))
                    {
                        engine.sweep_codemode_snapshots();
                    }
                    let d = data.clone();
                    let _ = tokio::task::spawn_blocking(move || oc_tools::tool_output::cleanup(&d)).await;
                    // Keeps the files of commands the process daemon still runs.
                    let Some(shell) = shell.upgrade() else { return };
                    shell.cleanup_all().await;
                }
            });
        }
    }

    /// `CodeModeSnapshotSweep.sweep`: deletes the Code Mode snapshots no running call or job refers to.
    fn sweep_codemode_snapshots(&self) {
        let (db, cache) = (self.app.db.clone(), self.app.global.cache.clone());
        tokio::task::spawn_blocking(move || crate::codemode_snapshots::sweep(&db, &cache));
    }

    /// `subagent_join` at a session's location (`subagentJoinEnabledFor`); `require_live` reads only a location already
    /// loaded. A workspace session, or one whose folder is gone, reads it off.
    pub async fn subagent_join_for(&self, session: &oc_schema::types::SessionInfo, require_live: bool) -> bool {
        if require_live
            && !self.locations.lock().contains_key(&crate::location::canonical_directory(&session.location.directory))
        {
            return false;
        }
        self.subagent_join_at(session).await.unwrap_or(false)
    }

    /// `subagent_join` at the session's location, or `None` when the location can't be loaded.
    pub(crate) async fn subagent_join_at(&self, session: &oc_schema::types::SessionInfo) -> Option<bool> {
        if session.location.workspace_id.is_some() {
            return Some(false);
        }
        // A folder that is gone builds no location (and reading one would announce its project again).
        if !std::path::Path::new(&session.location.directory).is_dir() {
            return None;
        }
        let location = self.location(&session.location.directory).await.ok()?;
        Some(oc_config::flag::enabled(&location.entries, crate::subagent_report::FLAG))
    }

    pub async fn location(&self, directory: &str) -> anyhow::Result<Arc<Location>> {
        // Equivalent placements (`/p/`, `/p//`) share one location (`LocationServiceMap.canonical`).
        let directory = &crate::location::canonical_directory(directory);
        if let Some(l) = self.locations.lock().get(directory).cloned() {
            return Ok(l);
        }
        // `FileSystem.node` refuses to build a Location for a directory that is gone (a session whose folder was
        // deleted still admits input since 2.2.7, and its execution then fails with this).
        if !std::path::Path::new(directory).is_dir() {
            // `LocationLifecycle` still builds alongside it and records the project's activity: the Location
            // resolves the project without persisting it, and an existing row is touched and announced.
            let project = crate::project::resolve(std::path::Path::new(directory)).await;
            let at = oc_schema::types::LocationRef { directory: directory.to_string(), workspace_id: None };
            crate::project::activate(&self.app.bus, &self.app.project_activity, &project.id, Some(at));
            anyhow::bail!("Directory not found: {directory}");
        }
        // The OpenCode Console plugin loads the workspace config before the location's config is first read.
        self.console_refresh(directory).await;
        let loc = Arc::new(Location::load_with(&self.app.global, &self.app.bus, std::path::Path::new(directory), self.app.wellknown.get().cloned()).await?);
        loc.fetch_instructions(None).await;
        crate::reference::refresh(&self.app, crate::reference::list(&loc, &self.app.global));
        let (loc, inserted) = {
            let mut locations = self.locations.lock();
            // A concurrent load may have won; keep one location per key.
            match locations.get(directory) {
                Some(existing) => (existing.clone(), false),
                None => {
                    locations.insert(directory.to_string(), loc.clone());
                    (loc, true)
                }
            }
        };
        self.app.plugins.ensure(&loc);
        // `CodeModeSnapshotSweep.node`: a location with full Code Mode boots one snapshot sweep (2.4.5).
        if inserted && full_codemode(&loc.entries) {
            self.sweep_codemode_snapshots();
        }
        self.search_build_check(&loc);
        self.home_memory_check(&loc);
        // The goal plugin's activation pauses goals an earlier process left active.
        if inserted && self.app.plugins.builtin_enabled(&loc.key, crate::goal::PLUGIN_ID) {
            self.goal_scan().await;
        }
        self.watch(directory, &loc);
        self.console_watch(directory);
        self.console_skills(directory);
        // Part of the location's boot: its burst announces the artifact providers.
        self.console_features(directory, false).await;
        Ok(loc)
    }

    /// `OpencodePlugin.load` + `publish`: load the location's OpenCode Console config, store it as the location's
    /// integration document and offer the Console web search when the workspace selected it. True when the document
    /// changed (the location's config must reload).
    pub async fn console_refresh(&self, directory: &str) -> bool {
        let integrations = self.models.prepared_integrations(directory).await;
        let previous = crate::console_config::snapshot(directory);
        let user_agent = format!("opencode/{}/{}/{}", oc_util::version::CHANNEL, self.app.version, oc_util::version::ARTIFACT);
        let http: Arc<dyn crate::usage_limits::Http> = Arc::new(crate::usage_limits::ReqwestHttp::default());
        let next = crate::console_config::load(&integrations, http, &user_agent, &previous).await;
        if let Some(websearch) = self.app.plugins.websearch_for(directory) {
            match (&next.connection, next.offers_websearch()) {
                (Some(connection), true) => websearch
                    .add_provider(crate::console_config::websearch_provider_for(integrations.clone(), connection.clone())),
                _ => websearch.remove_provider(crate::console_config::WEBSEARCH_ID),
            }
        }
        crate::console_config::publish(directory, next)
    }

    /// `refreshGoActive` (2.6.4): fetches the location's Console config again even when the poll cached one moments
    /// ago, bounded to 8 seconds; a changed config reloads the location (that runs to completion). False when a
    /// Go-active refresh of the location is already running: it applies the same config when it finishes.
    pub async fn console_refresh_go_active(&self, directory: &str) -> bool {
        if !self.go_refresh.lock().running.insert(directory.to_string()) {
            return false;
        }
        let integrations = self.models.prepared_integrations(directory).await;
        let previous = crate::console_config::snapshot(directory);
        let user_agent = format!("opencode/{}/{}/{}", oc_util::version::CHANNEL, self.app.version, oc_util::version::ARTIFACT);
        let http: Arc<dyn crate::usage_limits::Http> = Arc::new(crate::usage_limits::ReqwestHttp::default());
        let load = crate::console_config::load_forced(&integrations, http, &user_agent, &previous);
        match tokio::time::timeout(std::time::Duration::from_secs(8), load).await {
            Ok(next) => {
                if let Some(websearch) = self.app.plugins.websearch_for(directory) {
                    match (&next.connection, next.offers_websearch()) {
                        (Some(connection), true) => websearch
                            .add_provider(crate::console_config::websearch_provider_for(integrations.clone(), connection.clone())),
                        _ => websearch.remove_provider(crate::console_config::WEBSEARCH_ID),
                    }
                }
                if crate::console_config::publish(directory, next) {
                    if let Err(error) = self.reload_location(directory).await {
                        tracing::error!(directory, error = %error, "failed to reload config");
                    }
                    self.console_skills(directory);
                    self.console_features(directory, false).await;
                }
            }
            Err(_) => tracing::warn!(cause = "TimeoutError", "failed to refresh Console config after a Go-active refusal"),
        }
        self.go_refresh.lock().running.remove(directory);
        true
    }

    /// A free-limit refusal that names OpenCode Go (2.6.4): the client is still on a free model in a workspace with Go,
    /// so the Console config is checked again now rather than at the next poll. Refusals within 30 seconds of the last
    /// check reuse its answer.
    pub async fn go_refusal(&self, directory: &str) {
        let now = oc_schema::id::now_ms() as i64;
        {
            let mut state = self.go_refresh.lock();
            if state.refused.get(directory).is_some_and(|last| now - last < 30_000) {
                return;
            }
            state.refused.insert(directory.to_string(), now);
        }
        if !self.console_refresh_go_active(directory).await {
            self.go_refresh.lock().refused.remove(directory);
        }
    }

    /// Usage limits reported Go for `workspace_id` (2.6.4): a Console config fetched before the subscription still lacks
    /// its provider, so the location's config reloads in the background. Once a minute per workspace keeps checkout
    /// polling from re-fetching while Console still lags behind the purchase; a config that lists Go needs nothing.
    pub fn usage_reports_go(&self, directory: &str, workspace_id: &str) {
        let now = oc_schema::id::now_ms() as i64;
        {
            let mut state = self.go_refresh.lock();
            if state.announced.get(workspace_id).is_some_and(|last| now - last < 60_000) {
                return;
            }
            state.announced.insert(workspace_id.to_string(), now);
        }
        if crate::console_config::lists_go(&crate::console_config::snapshot(directory)) {
            return;
        }
        let Some(engine) = self.me.upgrade() else { return };
        let directory = directory.to_string();
        tokio::spawn(async move {
            engine.console_refresh_go_active(&directory).await;
        });
    }

    /// `syncInstructionsAndSkills`: the workspace's skills download in the background, so startup and config
    /// changes never wait on them; the current ones stay until the download replaces them. A newer download
    /// replaces one still in flight. Skills apply only while the location holds the Console document unchanged
    /// (managed `integration.use: deny` withholds them).
    fn console_skills(&self, directory: &str) {
        let snapshot = crate::console_config::snapshot(directory);
        let entries = self.locations.lock().get(directory).map(|l| l.entries.clone());
        let allowed = entries.is_some_and(|entries| snapshot.allowed(&entries));
        let me = self.me.clone();
        let key = directory.to_string();
        let task = tokio::spawn(async move {
            let Some(engine) = me.upgrade() else { return };
            let changed = match (&snapshot.connection, allowed) {
                (Some(connection), true) => {
                    let integrations = engine.models.prepared_integrations(&key).await;
                    match crate::console_config::load_skills(&integrations, connection, &snapshot.skills).await {
                        Some(items) => crate::console_config::set_skills(&key, snapshot.owner(), items),
                        // A failed load keeps the skills already shown.
                        None => false,
                    }
                }
                _ => crate::console_config::clear_skills(&key),
            };
            if changed && engine.app.plugins.domain_changed(&key, "skill").await {
                engine.app.bus.publish("skill.updated", serde_json::json!({}), Some(oc_schema::types::LocationRef { directory: key, workspace_id: None }));
            }
        });
        if let Some(previous) = self.console_skill_downloads.lock().insert(directory.to_string(), task) {
            previous.abort();
        }
    }

    /// `syncWatches` and `artifacts.sync`: the Console's event watches run while the location holds the Console
    /// document unchanged, the config says the workspace has watches and the `console_watches` flag is on; the
    /// `console` artifact provider is offered while the config says the member may share artifacts (and promises
    /// comment wakes while watches run). Both stop when that no longer holds. `announce`: a change of the artifact
    /// providers announces itself (`artifact.updated`); a booting location's burst announces them instead.
    async fn console_features(&self, directory: &str, announce: bool) {
        use crate::console_config::{self, PLUGIN_ID};
        let snapshot = console_config::snapshot(directory);
        let Some(location) = self.locations.lock().get(directory).cloned() else { return };
        let allowed = self.app.plugins.builtin_enabled(directory, PLUGIN_ID) && snapshot.allowed(&location.entries);
        let watching = allowed && snapshot.watches && oc_config::flag::enabled(&location.entries, "console_watches");
        let user_agent = format!("opencode/{}/{}/{}", oc_util::version::CHANNEL, self.app.version, oc_util::version::ARTIFACT);
        let connection = snapshot.connection.clone().filter(|_| allowed);
        // Signed out, or the Console document withheld: nothing runs, and no credential is looked up.
        if connection.is_none() && !crate::console_watches::active(directory) && crate::console_artifacts::offered(directory).is_none() {
            return;
        }
        let integrations = self.models.prepared_integrations(directory).await;
        match (watching, &connection) {
            (true, Some(connection)) => match self.console_of(&integrations, connection).await {
                Ok(console) => {
                    let host = crate::console_watches::AppHost::new(&self.app, user_agent.clone());
                    crate::console_watches::sync(directory, console, host);
                }
                Err(cause) => tracing::warn!(%cause, "failed to start Console event watches"),
            },
            _ => {
                let host = crate::console_watches::AppHost::new(&self.app, user_agent.clone());
                crate::console_watches::sync(directory, None, host);
            }
        }
        let offered = connection.filter(|_| allowed && snapshot.artifacts).map(|connection| crate::console_artifacts::Current {
            connection,
            wakes: watching,
            integrations: integrations.clone(),
            user_agent,
        });
        if crate::console_artifacts::sync(directory, offered) && announce && self.app.plugins.domain_changed(directory, "artifact").await {
            let at = oc_schema::types::LocationRef { directory: directory.to_string(), workspace_id: None };
            self.app.bus.publish("artifact.updated", serde_json::json!({}), Some(at));
        }
    }

    /// The Console workspace a connection signed in to, for its event watches: `None` when the connection has no
    /// credential of its own. Every request resolves the credential again, so a refreshed token is the one sent.
    async fn console_of(
        &self,
        integrations: &Arc<oc_ai::credentials::integration::Integrations>,
        connection: &oc_ai::credentials::integration::ConnectionInfo,
    ) -> Result<Option<crate::console_watches::Console>, String> {
        use oc_ai::credentials::CredentialValue;
        use oc_ai::credentials::flows::console::{credential_headers, server_url};
        let credential = integrations.resolve(connection).await.map_err(|e| e.to_string())?;
        let credential = match credential {
            Some(c) if !matches!(c, CredentialValue::External { .. }) => c,
            _ => return Ok(None),
        };
        let server = oc_tools::websearch::normalize_server(&server_url(&credential))?;
        let key = crate::console_config::workspace_key(connection, &credential);
        let (integrations, connection) = (integrations.clone(), connection.clone());
        let headers: crate::console_watches::HeadersFn = Arc::new(move || {
            let (integrations, connection) = (integrations.clone(), connection.clone());
            Box::pin(async move {
                match integrations.resolve(&connection).await.map_err(|e| e.to_string())? {
                    Some(c) if !matches!(c, CredentialValue::External { .. }) => Ok(credential_headers(&c)),
                    _ => Err("OpenCode Console is not connected".to_string()),
                }
            })
        });
        Ok(Some(crate::console_watches::Console { key, server, headers }))
    }

    /// Check the Console config again every 5 minutes plus up to a minute of jitter while signed in, and on every
    /// `credential.switched` for `opencode`; a changed document reloads the location's config.
    fn console_watch(&self, directory: &str) {
        let mut consoles = self.consoles.lock();
        if consoles.contains_key(directory) {
            return;
        }
        let mut events = self.app.bus.subscribe();
        let me = self.me.clone();
        let key = directory.to_string();
        consoles.insert(
            directory.to_string(),
            tokio::spawn(async move {
                loop {
                    let mut connected = crate::console_config::snapshot(&key).connection.is_some();
                    // Other events leave the wait as it is.
                    let wake = tokio::time::Instant::now() + crate::console_config::next_poll();
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep_until(wake), if connected => break,
                            event = events.recv() => match event {
                                Ok(event)
                                    if event.kind == "credential.switched"
                                        && event.data.get("integrationID").and_then(serde_json::Value::as_str) == Some(crate::console_config::INTEGRATION_ID) => break,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                                _ => connected = crate::console_config::snapshot(&key).connection.is_some(),
                            },
                        }
                    }
                    let Some(engine) = me.upgrade() else { return };
                    let reloaded = engine.console_refresh(&key).await;
                    if reloaded && let Err(error) = engine.reload_location(&key).await {
                        tracing::error!(directory = %key, error = %error, "failed to reload config");
                    }
                    engine.console_skills(&key);
                    // A changed document reloads the location, whose plugins announce their artifact providers again.
                    engine.console_features(&key, !reloaded).await;
                }
            }),
        );
    }

    /// Watch the location's config sources; changes (debounced) reload it.
    fn watch(&self, directory: &str, location: &Location) {
        if oc_config::discovery::filewatcher_disabled() || self.watches.lock().contains_key(directory) {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut watch = match crate::config_watch::ConfigWatch::new(tx) {
            Ok(w) => w,
            Err(error) => {
                tracing::warn!(error = %error, "config watcher unavailable");
                return;
            }
        };
        watch.reconcile(location.sources.watch_plan(), location.inputs.clone());
        let me = self.me.clone();
        let key = directory.to_string();
        let handle = tokio::spawn(async move {
            while crate::config_watch::debounced(&mut rx).await.is_some() {
                let Some(engine) = me.upgrade() else { break };
                let reloaded = engine.reload_location(&key).await;
                // A local location whose directory is gone watches nothing, rather than its ancestor and global
                // roots (2.6.4, #72721).
                if !std::path::Path::new(&key).is_dir() {
                    watch.clear();
                    continue;
                }
                match reloaded {
                    Ok(location) => watch.reconcile(location.sources.watch_plan(), location.inputs.clone()),
                    Err(error) => tracing::error!(directory = %key, error = %error, "failed to reload config"),
                }
            }
        });
        self.watches.lock().insert(directory.to_string(), handle);
    }

    /// A location scope closed (`location.shutdown`): reject its pending permissions, cancel its forms (including
    /// MCP elicitations of its servers), shut its MCP servers down and drop the cached location.
    pub async fn close_location(&self, directory: &str) {
        let directory = crate::location::canonical_directory(directory);
        let directory = directory.as_str();
        let location = self.locations.lock().remove(directory);
        // Mark it closed before rejecting its interactions, so a step whose permission ask or question is
        // cancelled here sees the shutdown (and continues on a fresh load) rather than a user decline.
        if let Some(l) = &location {
            l.mark_closed();
        }
        if let Some(handle) = self.watches.lock().remove(directory) {
            handle.abort();
        }
        if let Some(handle) = self.consoles.lock().remove(directory) {
            handle.abort();
        }
        crate::console_config::forget(directory);
        crate::console_artifacts::sync(directory, None);
        crate::console_watches::sync(directory, None, crate::console_watches::AppHost::new(&self.app, String::new()));
        let canonical = location.as_ref().map(|l| l.directory.display().to_string()).unwrap_or_else(|| directory.to_string());
        let in_location = |session: &str| {
            self.app.sessions.get(session).is_ok_and(|s| {
                let at = crate::location::canonical_directory(&s.location.directory);
                at == directory || s.location.directory == canonical
            })
        };
        self.app.permissions.reject_where(in_location);
        self.app.forms.cancel_where(in_location);
        self.cancel_precomputed(in_location);
        self.app.model_transport.close_where(in_location);
        // `CodeModeRepl.forgetLocation` (2.4.6): the idle REPL interpreters last used here; their state stays saved.
        crate::codemode_repl::global().forget_location(directory);
        let mcp = self.mcps.lock().await.remove(&canonical);
        if let Some(mcp) = mcp {
            mcp.shutdown().await;
        }
        crate::mcp_skills::unregister(directory);
        self.app.plugins.close(directory).await;
        self.models.close_location(directory);
    }

    /// `Config.reload()`: re-run discovery and load; when the entries or compatibility roots changed, replace the
    /// cached location, reconfigure its MCP servers and publish `config.updated`.
    /// Keys of the loaded locations.
    pub fn loaded_locations(&self) -> Vec<String> {
        self.locations.lock().keys().cloned().collect()
    }

    pub async fn reload_location(&self, directory: &str) -> anyhow::Result<Arc<Location>> {
        let previous = self.locations.lock().get(directory).cloned();
        let next = Location::load_with(&self.app.global, &self.app.bus, std::path::Path::new(directory), self.app.wellknown.get().cloned()).await?;
        if let Some(previous) = &previous
            && previous.entries == next.entries
            && previous.sources.compatibility() == next.sources.compatibility()
        {
            return Ok(previous.clone());
        }
        let next = Arc::new(next);
        // Configured instruction URLs are fetched again on every config update.
        next.fetch_instructions(previous.as_deref()).await;
        crate::reference::refresh(&self.app, crate::reference::list(&next, &self.app.global));
        self.locations.lock().insert(directory.to_string(), next.clone());
        self.app.plugins.ensure_reload(&next);
        self.search_build_check(&next);
        self.home_memory_check(&next);
        let key = next.directory.display().to_string();
        let mcp = self.mcps.lock().await.get(&key).cloned();
        if let Some(mcp) = mcp {
            self.models.identities(Some(&next.key)).configure(&next.entries);
            mcp.set_servers(crate::mcp::servers(&self.app.plugins, &next).await).await;
        }
        self.app.bus.publish(
            "config.updated",
            serde_json::json!({}),
            Some(oc_schema::types::LocationRef { directory: directory.to_string(), workspace_id: None }),
        );
        Ok(next)
    }

    /// `opencode.home-memory`: a location with `home_memory` on prepares the personal workspace and keeps the hourly
    /// maintenance tick going while some loaded location has it.
    fn home_memory_check(&self, location: &Location) {
        if !crate::home_memory::active(&self.app, location) {
            return;
        }
        let me = self.me.clone();
        crate::home_memory::HomeMemory::activate(&self.app, move || {
            let Some(engine) = me.upgrade() else { return false };
            let locations: Vec<Arc<Location>> = engine.locations.lock().values().cloned().collect();
            locations.iter().any(|l| crate::home_memory::active(&engine.app, l))
        });
    }

    /// `opencode.config.session-search`: a location with `sqlite_fts` on lets the session search build go.
    fn search_build_check(&self, location: &Location) {
        if self.app.plugins.builtin_enabled(&location.key, crate::session_search::CONFIG_PLUGIN_ID)
            && oc_config::flag::enabled(&location.entries, "sqlite_fts")
        {
            self.app.search_build.start();
        }
    }

    /// The MCP manager for a location (started lazily, events forwarded to the bus).
    pub async fn mcp(&self, location: &Location) -> Arc<oc_mcp::manager::McpManager> {
        let key = location.directory.display().to_string();
        let mut mcps = self.mcps.lock().await;
        if let Some(m) = mcps.get(&key) {
            return m.clone();
        }
        // The manager publishes on the bus as it goes, like upstream's MCP service, so its startup
        // statuses come before what the location boot publishes next.
        let bus = self.app.bus.clone();
        let loc = oc_schema::types::LocationRef { directory: key.clone(), workspace_id: None };
        let (changed, mut changes) = tokio::sync::mpsc::unbounded_channel::<String>();
        let sink: oc_mcp::manager::EventSink = Arc::new(move |ev: &oc_mcp::types::McpEvent| {
            if let oc_mcp::types::McpEvent::SkillsChanged { server } = ev {
                let _ = changed.send(server.clone());
            }
            bus.publish(ev.event_type(), ev.payload(), Some(loc.clone()));
        });
        let m = crate::mcp::manager(
            self.models.credential_store(),
            self.app.global.locks(),
            &self.app.forms,
            location,
            &self.app.version,
            &self.app.plugins,
            &self.app.mcp_pool,
            Some(Arc::new(crate::mcp::McpSaved(self.app.db.clone()))),
            // MCP server skills are on in every build (2.6.4 drops the `mcp_skills` flag).
            true,
            sink,
            self.models.identities(Some(&location.key)),
        )
        .await;
        // `opencode.mcp.skill`: a reload lists the skills again and publishes `skill.updated` when what clients
        // see changed; `mcp.skills.changed` is handled in arrival order.
        let (app, location_key) = (self.app.clone(), location.key.clone());
        let reload: crate::mcp_skills::Reload = Arc::new(move || {
            let (app, key) = (app.clone(), location_key.clone());
            Box::pin(async move {
                if app.plugins.domain_changed(&key, "skill").await {
                    app.bus.publish("skill.updated", serde_json::json!({}), Some(oc_schema::types::LocationRef { directory: key, workspace_id: None }));
                }
            })
        });
        let registry = crate::mcp_skills::McpSkills::new(reload);
        registry.attach(&m);
        crate::mcp_skills::register(&location.key, registry.clone());
        tokio::spawn(async move {
            while let Some(server) = changes.recv().await {
                registry.changed(&server).await;
            }
        });
        // `Credential.Event.Switched` for a server's integration (an OAuth login through the
        // integration API) brings that server back online with the new credential.
        let mut events = self.app.bus.subscribe();
        let manager = Arc::downgrade(&m);
        tokio::spawn(async move {
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                };
                if event.kind != "credential.switched" {
                    continue;
                }
                let Some(id) = event.data.get("integrationID").and_then(serde_json::Value::as_str) else { continue };
                let Some(manager) = manager.upgrade() else { return };
                // A server's own integration, or the identity it uses (2.5.1).
                if manager.uses_credentials_of(id) {
                    manager.credential_switched(id).await;
                }
            }
        });
        mcps.insert(key, m.clone());
        m
    }

    /// Git snapshots for a session location (`Snapshot` service), honoring `snapshots: false`.
    pub fn snapshotter(&self, loaded: &Loaded) -> Option<Arc<dyn step::Snapshotter>> {
        if oc_config::fold::snapshots(&loaded.sel.location.entries) == Some(false) {
            return None;
        }
        let project = &loaded.sel.location.project;
        if !matches!(project.vcs, Some(crate::project::Vcs::Git { .. })) {
            return None;
        }
        let dir = loaded.sel.session.location.directory.clone();
        let snaps = self
            .snapshots
            .lock()
            .entry(dir.clone())
            .or_insert_with(|| {
                Arc::new(oc_git::Snapshots::new(
                    oc_git::Git::new(),
                    oc_git::snapshot::SnapshotLocation {
                        data: self.app.global.data.clone(),
                        project_id: project.id.clone(),
                        project_directory: project.directory.clone(),
                        directory: PathBuf::from(&dir),
                        vcs: Some("git".into()),
                        home: self.app.global.home.clone(),
                    },
                ))
            })
            .clone();
        Some(Arc::new(GitSnapshots(snaps)))
    }

    pub fn invalidate_locations(&self) {
        self.locations.lock().clear();
    }

    /// `context.select`
    pub async fn select(&self, session_id: &str) -> anyhow::Result<Selected> {
        let session = self.app.sessions.get(session_id)?;
        let location = self.location(&session.location.directory).await?;
        self.app.plugins.await_activation(&location.key).await;
        let agents = self.app.plugins.agents(&location, &self.app.global.home).await;
        self.app.agents.write().set(&session.location.directory, agents.clone());
        let agent_id = session.agent.clone();
        let agent = agents.select(agent_id.as_deref()).cloned().ok_or_else(|| agent_not_found(agent_id.as_deref().unwrap_or("build")))?;
        let permissions = crate::permission::merge(&[&agent.permissions, session.permissions.as_deref().unwrap_or(&[])]);
        let mcp = self.mcp(&location).await;
        // `mcpTools.flush`: give servers still connecting up to 2 s from when they began, then list what is connected.
        mcp.flush().await;
        let registry = self.artifact_registry(&location, self.base_registry(&location, &mcp).await).await;
        let registry = self.post_registry(&location.key, self.app.plugins.tools(&location.key, registry).await);
        let registry = crate::automation::tools::confine(registry, &session.location);
        let mut snapshot = registry.snapshot(&permissions);
        // `mode.full`: the flag, and Code Mode available to this agent.
        snapshot.full = full_codemode(&location.entries) && snapshot.execute_enabled;
        // `mode.agents`: the `codemode_agents` flag, and the plugin that runs agent() and llm().
        snapshot.agents = crate::codemode_agents::enabled(&self.app, &location.entries, &location.key);
        // `mode.repl` (2.4.6): the opt-in `codemode_repl` flag, with full Code Mode; a subagent's REPL idles out sooner.
        snapshot.repl = snapshot.full && oc_config::flag::enabled(&location.entries, "codemode_repl");
        snapshot.subagent = snapshot.repl && session.parent_id.is_some();
        crate::codemode_agents::shape(&self.app, &mut snapshot, &session);
        // `modelTools` (`tool/model-policy.ts`): the tools the session's model doesn't get leave the snapshot before
        // the catalog is built, so they are neither offered, listed, counted nor run. The policy reads the model the
        // session selected, before a hook routes it (Copilot Auto keeps `edit` and `write` whatever model it picks). An
        // agent that can't run `execute` (such as explore) keeps every tool direct and gets the flag-off policy.
        let websearch_disabled = self.websearch_disabled(&location).await;
        let policy_model = self.policy_model(&session, &agent, &location).await;
        let mut hidden = model_hidden_tools(policy_model.as_ref().map(|(a, b)| (a.as_str(), b.as_str())), websearch_disabled, snapshot.full);
        // A session that may not delegate, by its permissions or the subagent depth limit, isn't offered `subagent`
        // (2.6.4, #70264).
        let delegate = !oc_tools::policy::is_action_denied("subagent", &permissions)
            && crate::subagent_depth::reached(&self.app.db, &session, &location.entries).is_none();
        if !delegate {
            hidden.push("subagent");
        }
        // The cross-session tools are only for local sessions, never a workspace's (2.6.4, #71503).
        if session.location.workspace_id.is_some() {
            hidden.extend(["opencode_session_create", "opencode_session_prompt"]);
        }
        snapshot.direct.retain(|(name, _)| !hidden.contains(&name.as_str()));
        snapshot.codemode.retain(|(name, _)| !hidden.contains(&name.as_str()));
        let skills = self.app.plugins.skills(&location, &self.app.global, &self.app.version).await;
        let (cwd, cwd_instructions) = self.session_cwd(&session, &location).await;
        let mut sources = self.sources(&session, &location, &permissions, &skills, cwd.as_ref(), cwd_instructions)?;
        // MCP guidance comes first ("most to least shared").
        let summaries = instructions::mcp_summaries(mcp.instructions(), &mcp.tools(), &permissions);
        sources.insert(0, instructions::mcp_source(summaries));
        let references = self.app.plugins.references(&location, &self.app.global).await;
        sources.insert(1, crate::reference::source(&references));
        // CodeMode catalog is the most shared source.
        sources.insert(0, crate::codemode::instruction_source(&snapshot));
        sources.insert(
            1,
            crate::codemode_agents::instruction_source(snapshot.agents && snapshot.execute_enabled, delegate),
        );
        // Last: it changes whenever the user switches agents, so the sources above stay cached.
        sources.push(instructions::agent_source(&agent));
        Ok(Selected {
            session,
            location,
            agents,
            agent,
            permissions,
            snapshot,
            sources: Arc::new(sources),
            skills,
            mcp,
            websearch_disabled,
            policy_model,
        })
    }

    /// The model the tool policy reads: the one the session selected (its own, its agent's, the configured one or a
    /// fallback), else `Model.Info.default` of the session's or agent's model reference.
    async fn policy_model(&self, session: &SessionInfo, agent: &Agent, location: &Location) -> Option<(String, String)> {
        let catalog = self.models.catalog_at(&location.entries, Some(&location.key)).await.ok();
        let selected = catalog.as_ref().and_then(|catalog| {
            let config_model = oc_config::fold::model(&location.entries).map(|m| ModelRef {
                id: m.model.clone(),
                provider_id: m.provider_id.clone(),
                variant: m.variant.clone(),
            });
            let session_model = session.model.clone().or_else(|| agent_model(catalog, agent));
            let fallbacks = crate::models::Fallbacks::of(&self.app.db, &session.id);
            crate::models::selected_model(catalog, session_model.as_ref(), config_model.as_ref(), &fallbacks)
                .and_then(|r| catalog.model(&r.provider_id, &r.id).cloned())
        });
        match selected {
            Some(model) => Some((model.id.clone(), model.model_id.clone())),
            None => session.model.as_ref().or(agent.model.as_ref()).map(|r| (r.id.clone(), r.id.clone())),
        }
    }

    /// The tools the `post` built-in plugins register after the configured plugins' transforms: the
    /// browser plugin's `browser.*` tools.
    pub fn post_registry(&self, key: &str, mut registry: Registry) -> Registry {
        if self.app.plugins.builtin_enabled(key, crate::browser::PLUGIN_ID) {
            crate::browser::tools::register(&mut registry, &self.app.plugins.browsers, key);
        }
        registry
    }

    /// `registry` with the `opencode.tool.artifact` tools where `experimental.artifacts` is on (their
    /// description names the location's artifact providers, which plugins transform).
    pub async fn artifact_registry(&self, location: &Arc<Location>, mut registry: Registry) -> Registry {
        if !self.app.plugins.builtin_enabled(&location.key, crate::artifact::tools::PLUGIN_ID) {
            return registry;
        }
        let tools = crate::artifact::tools::tools(&self.app, location).await;
        crate::artifact::tools::insert(&mut registry, tools);
        registry
    }

    /// The native tool registry of a location: built-ins plus its MCP tools.
    pub async fn base_registry(&self, location: &Location, mcp: &Arc<oc_mcp::manager::McpManager>) -> Registry {
        let key = location.key.as_str();
        let mut registry = self.registry.clone();
        // `opencode.tool.todo` adds `todowrite` only while the `todo` flag is on (`Flag.enabled("todo")`).
        if !oc_config::flag::enabled(&location.entries, "todo") {
            registry.remove(oc_tools::tools::todo::NAME);
        }
        // `opencode.tool.image-generate` registers its tool only while an image model is available. It is on by
        // default; `experimental.image_generate: false` is still honored for configs from when it was opt-in.
        let image_models = match self.models.catalog_at(&location.entries, Some(key)).await {
            Ok(catalog) => !catalog.available_models_of(&["image".to_string()]).is_empty(),
            Err(_) => false,
        };
        let image_off = matches!(oc_config::fold::image_generate(&location.entries), Some(oc_config::schema::ImageGenerate::Enabled(false)));
        if !image_models || image_off {
            registry.remove(oc_tools::tools::image_generate::NAME);
        }
        // `opencode.tool.video-generate` (2.4.1) likewise registers `generate_video` only while a video model is
        // available. On by default: `experimental.video_generate: false` is honored, but permissions are the supported
        // way to turn it off.
        let video_models = match self.models.catalog_at(&location.entries, Some(key)).await {
            Ok(catalog) => !catalog.available_models_of(&["video".to_string()]).is_empty(),
            Err(_) => false,
        };
        let video_off = matches!(oc_config::fold::video_generate(&location.entries), Some(oc_config::schema::VideoGenerate::Enabled(false)));
        if !video_models || video_off {
            registry.remove(oc_tools::tools::video_generate::NAME);
        }
        // `opencode.tool.classify` (2.4.6, #68644) registers `classify` only while a decision model is available.
        let decision_models = match self.models.catalog_at(&location.entries, Some(key)).await {
            Ok(catalog) => !catalog.available_models_of(&["decision".to_string()]).is_empty(),
            Err(_) => false,
        };
        if !decision_models {
            registry.remove(oc_tools::tools::classify::NAME);
        }
        // Built-in tool plugins removed by configuration (`-opencode.tool.read`, `-*`, ...).
        if let Some(enabled) = self.app.plugins.enabled(key) {
            for (id, tool) in registry.list() {
                if crate::plugins::tool_plugin(tool.as_ref()).is_some_and(|p| !enabled.iter().any(|e| e == p)) {
                    registry.remove(&id);
                }
            }
        }
        // `experimental.full_codemode` (off in releases unless turned on): shell, read, edit, write, patch and
        // websearch register as Code Mode tools. The model policy hides grep, glob and webfetch where Code Mode
        // applies (`modelTools`); an agent that can't run `execute` keeps them.
        if full_codemode(&location.entries) {
            let shell = oc_tools::shell::select::resolve(
                oc_tools::shell::select::Priority::Compat,
                oc_config::fold::shell(&location.entries),
                Some(&self.app.global.bin),
            );
            let shell = oc_tools::shell::select::name(&shell);
            let shell_timeout = oc_config::flag::enabled(&location.entries, "codemode_shell_timeout");
            let join = oc_config::flag::enabled(&location.entries, crate::subagent_report::FLAG);
            for (_, tool) in registry.list() {
                if let Some(variant) = oc_tools::tools::code_mode::variant_with(&tool, Some(&shell), shell_timeout, join) {
                    let _ = registry.add(variant);
                }
            }
        }
        // `opencode.tool.automation` adds its tools only while automations are enabled.
        if crate::automation::settings_of(&location.entries).enabled
            && self.app.plugins.enabled(key).is_none_or(|enabled| enabled.iter().any(|e| e == crate::automation::PLUGIN_ID))
        {
            let _ = registry.namespace(crate::automation::tools::namespace());
            crate::plugins::insert_tools(&mut registry, crate::automation::PLUGIN_ID, crate::automation::tools::tools(&self.automations));
        }
        // `opencode.tool.cancel` adds `cancel` only with `full_codemode` (2.4.5).
        if full_codemode(&location.entries)
            && self.app.plugins.enabled(key).is_none_or(|enabled| enabled.iter().any(|e| e == crate::cancel_tool::PLUGIN_ID))
        {
            crate::plugins::insert_tools(&mut registry, crate::cancel_tool::PLUGIN_ID, vec![crate::cancel_tool::CancelTool::new(&self.app)]);
        }
        // `opencode.tool.cd` adds `cd`, and `opencode.tool.machine` the `machine` tools, while `machines` is on (2.4.5).
        // The machine tools are registered even with no machines, so adding the first one mid-session leaves the tool
        // catalog as it was.
        if oc_config::flag::enabled(&location.entries, "machines") {
            let enabled = |id: &str| self.app.plugins.enabled(key).is_none_or(|enabled| enabled.iter().any(|e| e == id));
            if enabled(oc_tools::tools::machine::CD_PLUGIN_ID) {
                crate::plugins::insert_tools(&mut registry, oc_tools::tools::machine::CD_PLUGIN_ID, vec![Arc::new(oc_tools::tools::machine::CdTool)]);
            }
            if enabled(oc_tools::tools::machine::MACHINE_PLUGIN_ID) {
                let _ = registry.namespace(oc_tools::tools::machine::namespace());
                crate::plugins::insert_tools(
                    &mut registry,
                    oc_tools::tools::machine::MACHINE_PLUGIN_ID,
                    oc_tools::tools::machine::machine_tools(self.app.machines()),
                );
            }
        }
        // `opencode.tool.cross-session` adds `opencode.session.create` and `prompt`, Code Mode tools of local sessions
        // (2.6.4, #71503).
        if self.app.plugins.enabled(key).is_none_or(|enabled| enabled.iter().any(|e| e == crate::cross_session::PLUGIN_ID)) {
            crate::plugins::insert_tools(&mut registry, crate::cross_session::PLUGIN_ID, crate::cross_session::tools(&self.app));
        }
        // `opencode.tool.session-interrupt` adds `opencode.session.interrupt`, a Code Mode tool (2.4.6, #68976: without
        // `full_codemode` too).
        if self.app.plugins.enabled(key).is_none_or(|enabled| enabled.iter().any(|e| e == crate::session_interrupt_tool::PLUGIN_ID))
        {
            let tool = crate::session_interrupt_tool::SessionInterruptTool::new(&self.app);
            crate::plugins::insert_tools(&mut registry, crate::session_interrupt_tool::PLUGIN_ID, vec![tool]);
        }
        // `opencode.tool.session-search` adds `opencode.session.search` and `read` while `sqlite_fts` is on.
        if oc_config::flag::enabled(&location.entries, "sqlite_fts")
            && self.app.plugins.enabled(key).is_none_or(|enabled| enabled.iter().any(|e| e == crate::session_search::tools::PLUGIN_ID))
        {
            crate::plugins::insert_tools(&mut registry, crate::session_search::tools::PLUGIN_ID, crate::session_search::tools::tools(&self.app.db));
        }
        // `opencode.tool.codemode-agents` adds `structured_output` only with `codemode_agents` (2.4.5). Each request
        // shows it only to a child that must answer with a schema (`select`).
        if crate::codemode_agents::enabled(&self.app, &location.entries, key) {
            let tool = crate::codemode_agents::StructuredOutputTool::shared(&self.app);
            crate::plugins::insert_tools(&mut registry, crate::codemode_agents::PLUGIN_ID, vec![tool]);
        }
        // `opencode.tools.mcp-events` always adds `list_mcp_events`.
        if self.app.plugins.enabled(key).is_none_or(|enabled| enabled.iter().any(|e| e == crate::mcp_events::PLUGIN_ID)) {
            let tool: Arc<dyn oc_tools::Tool> = crate::mcp_events::ListMcpEvents::new(mcp.clone());
            crate::plugins::insert_tools(&mut registry, crate::mcp_events::PLUGIN_ID, vec![tool]);
        }
        // The OpenCode Console plugin's `console_watch` tools, while the location watches (`opencode-watches.ts`).
        if let Some((namespace, tools)) = crate::console_watches::tools(key) {
            // The provider plugins register before every tool plugin, whose namespaces follow.
            let _ = registry.insert_namespace(0, namespace);
            crate::plugins::insert_tools(&mut registry, crate::console_config::PLUGIN_ID, tools);
        }
        for tool in self.extra_tools.lock().iter() {
            let _ = registry.add(tool.clone());
        }
        let apps = mcp.apps();
        for t in mcp.registered_tools() {
            // MCP Apps: a tool the server shows only to its app is never offered to the model.
            let view = apps.then(|| t.app_view());
            if view.as_ref().is_some_and(|view| !view.for_model()) {
                continue;
            }
            let _ = registry.add(Arc::new(oc_tools::tools::mcp::McpTool::new(oc_tools::tools::mcp::McpToolInfo {
                app_view: view.and_then(|view| view.resource_uri),
                server: t.server.clone(),
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: t.input_schema.clone(),
                output_schema: t.output_schema.clone(),
                codemode: t.codemode != Some(false),
                // MCP only defines `idempotentHint` for tools that write; a read-only tool is safe to repeat too.
                idempotent: ["readOnlyHint", "idempotentHint"]
                    .iter()
                    .any(|key| t.raw.get("annotations").and_then(|a| a.get(*key)) == Some(&serde_json::Value::Bool(true))),
            })));
        }
        registry
    }

    fn sources(
        &self,
        session: &SessionInfo,
        location: &Location,
        permissions: &[oc_schema::types::PermissionRule],
        all_skills: &[oc_config::sources::Skill],
        cwd: Option<&instructions::Cwd>,
        cwd_instructions: Source,
    ) -> anyhow::Result<Vec<Source>> {
        let g = &self.app.global;
        let skills: Vec<instructions::SkillSummary> = all_skills
            .iter()
            .filter(|s| evaluate("skill", &s.id, permissions).effect != Effect::Deny)
            .filter(|s| s.autoinvoke != Some(false))
            .filter_map(|s| {
                Some(instructions::SkillSummary { id: s.id.clone(), name: s.name.clone(), description: s.description.clone()? })
            })
            .collect();
        let configured = crate::discovery::configured_sources(&location.entries);
        let remote = location.remote_instructions.lock().clone();
        // The OpenCode Console plugin's workspace instructions (a provider plugin, so its files come before the
        // instruction config plugin's), while the location holds the Console document unchanged.
        let console = crate::console_config::snapshot(&location.key);
        let console = if self.app.plugins.builtin_enabled(&location.key, crate::console_config::PLUGIN_ID) && console.allowed(&location.entries) {
            console.instruction_files()
        } else {
            vec![]
        };
        let discovery = if self.app.plugins.builtin_enabled(&location.key, "opencode.config.instruction") {
            crate::discovery::discover(&crate::discovery::DiscoveryInput {
                directory: std::path::Path::new(&session.location.directory),
                project_directory: &location.project.canonical,
                home: &g.home,
                global_config: &g.config,
                project: oc_config::discovery::Options::from_env().project != Some(false),
                global: true,
                claude: oc_config::discovery::instructions_claude(),
                instructions: &configured,
                remote: &remote,
            })
        } else {
            Some(vec![])
        };
        let discovery = discovery.map(|files| console.into_iter().chain(files).collect());
        // `MachineInstructions`: the machines a tool path can name, while `machines` is on at this server's own
        // Location.
        let machines = if machines_on(&location.entries, session) { instructions::machine_entries(&self.app.machines().list()) } else { Vec::new() };
        let mut list = vec![
            instructions::skill_source(skills),
            instructions::machine_source(machines),
            instructions::discovery_source(discovery),
            // On the session clock, as the reminders are.
            instructions::date_source_at(self.idle.now()),
            instructions::environment_source_at(
                cwd,
                &session.location.directory,
                &location.project.canonical.display().to_string(),
                matches!(location.project.vcs, Some(crate::project::Vcs::Git { .. })),
            ),
            // `core/temp-dir` (2.6.4): left out, and removed, while the cwd is on a paired machine.
            instructions::temp_dir_source(cwd, &g.tmp.display().to_string()),
            cwd_instructions,
        ];
        let entries: Vec<(String, Option<String>)> = self.app.db.with(|c| {
            let mut s = c.prepare("SELECT key, value FROM instruction_entry WHERE session_id = ? ORDER BY key")?;
            let r = s.query_map([&session.id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect();
            r
        })?;
        for (key, value) in entries {
            list.push(instructions::entry_source(&key, value.and_then(|v| serde_json::from_str(&v).ok())));
        }
        Ok(list)
    }

    /// `SessionCwd.current` as the model writes it (`SessionCwd.describe`), and `SessionCwdInstructions.load`: the
    /// working directory's own AGENTS.md (or the CLAUDE.md standing in for it), unless discovery already covers it.
    async fn session_cwd(&self, session: &SessionInfo, location: &Location) -> (Option<instructions::Cwd>, Source) {
        let removed = || instructions::cwd_source(Some(Vec::new()));
        if !machines_on(&location.entries, session) {
            return (None, removed());
        }
        let Some(cwd) = self.app.db.session_cwd(&session.id).ok().flatten().and_then(|p| oc_tools::environment::Place::from_json(&p)) else {
            return (None, removed());
        };
        let described = instructions::Cwd {
            path: oc_tools::environment::format_in(&cwd.environment, &cwd.absolute),
            machine: (!cwd.is_local()).then(|| cwd.environment.clone()),
        };
        if oc_config::discovery::Options::from_env().project == Some(false) {
            return (Some(described), removed());
        }
        let names = oc_tools::tools::read::instruction_filenames(oc_config::discovery::instructions_claude());
        const MAX_BYTES: u64 = 512 * 1024;
        let directory = std::path::Path::new(&session.location.directory);
        if cwd.is_local() {
            let absolute = std::path::Path::new(&cwd.absolute);
            let covered = absolute == directory
                || (oc_tools::util::contains(&location.project.canonical, absolute) && oc_tools::util::contains(absolute, directory));
            if covered {
                return (Some(described), removed());
            }
            let found = names.iter().find_map(|name| {
                let path = absolute.join(name);
                let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file() && m.len() <= MAX_BYTES)?;
                let _ = meta;
                let content = std::fs::read(&path).ok()?;
                Some(instructions::File { path: path.display().to_string(), content: String::from_utf8_lossy(&content).into_owned() })
            });
            return (Some(described), instructions::cwd_source(Some(found.into_iter().collect())));
        }
        let machines = self.app.machines();
        let stored = || crate::instruction_state::current(&self.app.bus, &session.id).ok().flatten().is_some_and(|v| v.contains_key("core/cwd-instructions"));
        let Some(driver) = machines.get(&cwd.environment) else { return (Some(described), removed()) };
        // Do not wait on an offline machine just to probe for AGENTS.md before the model calls a tool.
        if machines.ready(&cwd.environment).is_err() {
            let source = if stored() { instructions::cwd_source(None) } else { removed() };
            return (Some(described), source);
        }
        let rules = oc_machine::path::Rules { windows: driver.rules().windows };
        let mut unavailable = false;
        let mut found = None;
        for name in names {
            let target = rules.join(&cwd.absolute, name);
            match driver.read(&target, Some((0, MAX_BYTES + 1))).await {
                Ok((info, bytes)) if info.size <= MAX_BYTES && bytes.len() as u64 <= MAX_BYTES => {
                    found = Some(instructions::File {
                        path: oc_machine::path::format(&cwd.environment, &target),
                        content: String::from_utf8_lossy(&bytes).into_owned(),
                    });
                    break;
                }
                Ok(_) => {}
                Err(oc_machine::driver::FileError::Failed { .. }) => unavailable = true,
                Err(_) => {}
            }
        }
        // On a transient error, keep what was loaded before; otherwise nothing blocks the first step.
        if found.is_none() && unavailable && stored() {
            return (Some(described), instructions::cwd_source(None));
        }
        (Some(described), instructions::cwd_source(Some(found.into_iter().collect())))
    }

    /// `context.load`
    pub async fn load(&self, sel: Selected) -> anyhow::Result<Loaded> {
        self.load_for(sel, crate::plugin_request::Kind::Primary).await
    }

    /// `context.load` with the model resolved for a request of `kind` (`resolveModel(session, {kind, agent})`).
    pub async fn load_for(&self, sel: Selected, kind: crate::plugin_request::Kind) -> anyhow::Result<Loaded> {
        let catalog = self.models.catalog_at(&sel.location.entries, Some(&sel.location.key)).await?;
        let config_model = oc_config::fold::model(&sel.location.entries).map(|m| ModelRef {
            id: m.model.clone(),
            provider_id: m.provider_id.clone(),
            variant: m.variant.clone(),
        });
        let session_model = sel.session.model.clone().or_else(|| agent_model(&catalog, &sel.agent));
        let mut resolved = self
            .models
            .resolve_for_session(Some(&sel.location.key), &catalog, &sel.session.id, session_model.as_ref(), config_model.as_ref(), kind, &sel.agent.id)
            .await
            .map_err(|e| crate::errors::StepFailed(SessionError::new(crate::models::ModelError::session_error_type(&e), e.to_string())))?;
        crate::thinking_signature::apply(&mut resolved);
        let messages = history_for_runner(&self.app.bus, &sel.session.id, &resolved.model_ref(), resolved.credential_id.as_deref())?;
        let rendered = crate::instruction_state::initial_keyed(&self.app.bus, &sel.session.id, &sel.sources)?;
        let initial = crate::instructions::join(&rendered);
        // `select` applied the model policy; without a model it could find, the request's model stands in.
        let websearch_disabled = sel.websearch_disabled;
        let policy_model = sel.policy_model.clone().unwrap_or_else(|| (resolved.model.id.clone(), resolved.model.model_id.clone()));
        let mut sel = sel;
        if sel.policy_model.is_none() {
            let hidden = model_hidden_tools(Some((&policy_model.0, &policy_model.1)), websearch_disabled, sel.snapshot.full);
            sel.snapshot.direct.retain(|(name, _)| !hidden.contains(&name.as_str()));
            sel.snapshot.codemode.retain(|(name, _)| !hidden.contains(&name.as_str()));
        }
        let attachment_paths = self.attachment_paths(&sel.location.entries, &messages);
        Ok(Loaded { sel, resolved, messages, initial, rendered, websearch_disabled, policy_model, attachment_paths })
    }

    /// `SessionContext.attachmentPaths` (2.6.4): while `media_blob` is on, where the stored file of each pasted
    /// attachment in `messages` is, by message and file. Every request built from the same history names the same
    /// files, so the runner, compaction and generate share a cacheable prefix. Inline attachments never stored as
    /// blobs, and text and folder listings, are skipped.
    pub fn attachment_paths(&self, entries: &[oc_config::Entry], messages: &[Message]) -> Option<Arc<crate::lower::AttachmentPaths>> {
        let files = self.app.db.blob_files()?;
        if !oc_config::flag::enabled(entries, "media_blob") {
            return None;
        }
        let mut paths = crate::lower::AttachmentPaths::new();
        for message in messages {
            let Message::User { id, files: Some(attached), .. } = message else { continue };
            for (index, file) in attached.iter().enumerate() {
                if !matches!(file.source, oc_schema::types::AttachmentSource::Inline) || oc_storage::stored::kept_inline(&file.mime) {
                    continue;
                }
                let Some(hash) = oc_storage::stored::stored_hash(id, index) else { continue };
                let path = files.path(&hash);
                if path.exists() {
                    paths.insert((id.clone(), index), path.display().to_string());
                }
            }
        }
        Some(Arc::new(paths))
    }

    /// `opencode.tool.websearch`'s hook: `websearch.default()` fails with `WebSearch.Disabled`, or there are no
    /// providers (policy can remove every one, and the model shouldn't be offered a tool that can't search).
    async fn websearch_disabled(&self, location: &Location) -> bool {
        let Some(websearch) = self.app.plugins.websearch_for(&location.key) else { return false };
        if let Some(selection) = crate::plugins::config_websearch_selection(&location.entries) {
            websearch.set_config_selection(Some(selection));
        }
        matches!(websearch.default_provider().await, Err(oc_tools::websearch::WebSearchError::Disabled))
            || websearch.providers().await.is_empty()
    }

    /// `loadContext` (2.4.6): `load`, and with the Code Mode REPL, when the REPL is empty after an `execute` call or
    /// a compaction, the empty-REPL notice first (once until the next such call or compaction), then `load` again.
    async fn load_context(&self, sel: Selected) -> anyhow::Result<Loaded> {
        let repl = sel.snapshot.repl.then(|| crate::codemode_repl::mode_key(sel.snapshot.agents));
        let session_id = sel.session.id.clone();
        let loaded = self.load(sel).await?;
        let Some(mode_key) = repl else { return Ok(loaded) };
        if !crate::codemode_repl::needs_empty_notice(&loaded.messages)
            || !crate::codemode_repl::global().is_empty(&self.app.db, &session_id, &mode_key)
        {
            return Ok(loaded);
        }
        let mut metadata = Metadata::new();
        metadata.insert("notice".into(), serde_json::Value::String(crate::codemode_repl::NOTICE_KIND.into()));
        self.app.bus.commit_one(SessionEvent::Synthetic {
            session_id,
            text: crate::codemode_repl::EMPTY_NOTICE.into(),
            description: Some(crate::codemode_repl::NOTICE_DESCRIPTION.into()),
            metadata: Some(metadata),
        })?;
        self.load(loaded.sel).await
    }

    async fn prepare_context(&self, session_id: &str) -> anyhow::Result<Selected> {
        let sel = self.select(session_id).await?;
        crate::instruction_state::prepare(&self.app.bus, &sel.sources, session_id)?;
        Ok(sel)
    }

    fn definition_context(&self, loaded: &Loaded) -> DefinitionContext {
        let subagents: Vec<oc_tools::tool::SubagentSummary> = loaded
            .sel
            .agents
            .items
            .values()
            .filter(|a| a.mode != crate::agent::Mode::Primary && !a.hidden)
            .filter(|a| evaluate("subagent", &a.id, &loaded.sel.agent.permissions).effect != Effect::Deny)
            .map(|a| oc_tools::tool::SubagentSummary { id: a.id.clone(), description: a.description.clone() })
            .collect();
        DefinitionContext {
            model_id: Some(loaded.policy_model.0.clone()),
            api_model_id: Some(loaded.policy_model.1.clone()),
            // The shell tool always describes the compatible shell (core/src/tool/plugin/shell.ts context
            // hook: `description(ShellSelect.name(compatibleShell))`), not only a configured one.
            shell: Some(oc_tools::shell::select::resolve(
                oc_tools::shell::select::Priority::Compat,
                oc_config::fold::shell(&loaded.sel.location.entries),
                Some(&self.app.global.bin),
            )),
            subagents: Some(subagents),
            websearch_disabled: loaded.websearch_disabled,
            subagent_join: oc_config::flag::enabled(&loaded.sel.location.entries, crate::subagent_report::FLAG),
        }
    }

    /// The tool definitions `estimatePrompt` counts: the snapshot's (`context.tools.definitions`, which the model's
    /// tool policy already narrowed: the `patch` / `edit` + `write` choice and an unavailable web search), as
    /// registered, before the session hooks that describe them for a request (the subagent list), then `execute`.
    /// Since 2.4.1 the shell registers its description with the shell's name, so the estimate counts that.
    pub fn estimate_tools(&self, loaded: &Loaded) -> Vec<ToolEntry> {
        self.selection_tools(&loaded.sel)
            .into_iter()
            .map(|d| ToolEntry::Tool(ToolDefinition::new(d.name, d.description, d.input_schema)))
            .collect()
    }

    /// A selection's tool definitions (`context.tools.definitions`) as [`Engine::estimate_tools`] counts them; the
    /// context usage routes list them too.
    pub fn selection_tools(&self, sel: &Selected) -> Vec<oc_tools::ToolDefinition> {
        let shell = oc_tools::shell::select::resolve(
            oc_tools::shell::select::Priority::Compat,
            oc_config::fold::shell(&sel.location.entries),
            Some(&self.app.global.bin),
        );
        let ctx = DefinitionContext {
            shell: Some(shell),
            subagent_join: oc_config::flag::enabled(&sel.location.entries, crate::subagent_report::FLAG),
            ..DefinitionContext::default()
        };
        sel.snapshot.definitions(&ctx, crate::codemode::execute_definition(&sel.snapshot))
    }

    /// Build the primary request (`baseTranscript` + `request.primary`).
    pub fn request(&self, loaded: &Loaded, step_limit: bool) -> (LLMRequest, Vec<String>) {
        let ctx = self.definition_context(loaded);
        let defs = loaded.sel.snapshot.definitions(&ctx, crate::codemode::execute_definition(&loaded.sel.snapshot));
        let names: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let model = &loaded.resolved;
        let model_ref = model.model_ref();
        let system = crate::prompt::system_parts(
            loaded.sel.agent.system.as_deref(),
            &name_refs,
            &crate::prompt::ModelIdentity::of(&model.model),
            &loaded.initial,
        );
        let key = model.language_model.route.provider_metadata_key.clone().unwrap_or_else(|| model.language_model.provider.clone());
        let mut messages = crate::lower::to_request_messages(
            &loaded.messages,
            &model_ref,
            Some(&key),
            model.credential_id.as_deref(),
            loaded.attachment_paths.as_deref(),
        );
        // The last step keeps its tools, so the provider's cached prefix holds; only the turn-ending tool runs
        // (2.6.4, #70023).
        if step_limit {
            let prompt = match ends_turn_tool(loaded) {
                None => MAX_STEPS_PROMPT.to_string(),
                Some(tool) => format!("This is your last step: only {tool} will run. Call {tool} now with your result."),
            };
            messages.push(LlmMessage::assistant(vec![ContentPart::text(prompt)]));
        }
        crate::prompt::unsupported_parts(&mut messages, &model.capabilities().input, &model.model.provider_id, Some(model.language_model.route.api_name()));
        crate::prompt::bound_media(&mut messages, crate::media_limit::bounds(&loaded.sel.session.id, model).as_ref());
        let mut req = LLMRequest::new(model.language_model.clone());
        req.system = crate::prompt::system_request(system, &loaded.initial, &loaded.rendered);
        req.messages = messages;
        req.tools = defs.into_iter().map(|d| ToolEntry::Tool(request_tool(d))).collect();
        let estimate = crate::compaction::estimate_prompt(loaded, &self.estimate_tools(loaded));
        let max = crate::prompt::output_limit(model.output_limit().max(0) as u64, model.context_limit().max(0) as u64, Some(estimate), crate::prompt::WINDOW_HEADROOM);
        req.generation = Some(GenerationOptions { max_tokens: Some(max as f64), ..Default::default() });
        self.session_http(&loaded.sel.session, &mut req);
        req.cache = request_cache(model);
        (req, names)
    }

    /// The per-session request headers and prompt cache key every model request of a session carries
    /// (`SessionModelRequest.prepare`: primary, compaction, title and generate requests alike).
    pub(crate) fn session_http(&self, s: &SessionInfo, req: &mut LLMRequest) {
        let affinity = s.parent_id.clone().or_else(|| s.fork.as_ref().map(|f| f.session_id.clone())).unwrap_or_else(|| s.id.clone());
        let mut headers = indexmap::IndexMap::new();
        headers.insert("x-opencode-session-id".into(), s.id.clone());
        if let Some(p) = &s.parent_id {
            headers.insert("x-opencode-parent-session-id".into(), p.clone());
        }
        headers.insert("x-session-affinity".into(), affinity.clone());
        headers.insert("X-Session-Id".into(), affinity.clone());
        if let Some(p) = &s.parent_id {
            headers.insert("x-parent-session-id".into(), p.clone());
        }
        headers.insert("x-opencode-session".into(), affinity.clone());
        // The client headers follow the session's own, as the `model.request` hooks see them (2.6.7, #73209).
        headers.extend(crate::plugin_request::client_headers(&self.app.version, &s.project_id));
        req.http = Some(HttpOptions { headers: Some(headers), ..Default::default() });
        let re = regex::Regex::new(r"^ses_[0-9a-f]{64}$").unwrap();
        req.prompt_cache_key = Some(if re.is_match(&affinity) { affinity[4..].to_string() } else { affinity });
    }

    /// Runs the `session.context` (and `session.model.request`) plugin hooks on a primary request.
    pub async fn shape_primary(&self, loaded: &Loaded, req: &mut LLMRequest) -> anyhow::Result<crate::plugin_request::Shaped> {
        let s = &loaded.sel.session;
        crate::plugin_request::shape(
            &self.app.plugins,
            &loaded.sel.location.key,
            crate::plugin_request::Kind::Primary,
            &s.id,
            &loaded.sel.agent.id,
            &loaded.resolved.model_ref(),
            req,
            None,
            loaded.sel.agent.system.as_deref(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn tool_runner(self: &Arc<Self>, loaded: &Loaded, assistant: &str, renamed: Option<HashMap<String, String>>) -> Arc<dyn ToolRunner> {
        // The tools advertised in this request: a call to a known tool that was not offered (e.g. `patch`
        // for models that edit with `edit`/`write`) fails with "Tool is not available for this request"
        // (core/src/tool.ts Snapshot.execute `input.definitions`).
        let ctx = self.definition_context(loaded);
        let advertised: HashMap<String, String> = renamed.unwrap_or_else(|| {
            loaded
                .sel
                .snapshot
                .definitions(&ctx, crate::codemode::execute_definition(&loaded.sel.snapshot))
                .into_iter()
                .map(|d| (d.name.clone(), d.name))
                .collect()
        });
        Arc::new(self.local_tools(&loaded.sel, assistant, advertised))
    }

    /// `resumeCodeModeCall` (2.4.6, S16): the session's execute tool, built as a turn builds it, re-running the run a
    /// handoff saved for its call; with the output limits its job bounds the result by. None with `full_codemode` off
    /// at the session's location, or without full Code Mode there.
    pub(crate) async fn resume_codemode(
        self: &Arc<Self>,
        session_id: &str,
        message_id: &str,
        call_id: &str,
        run_id: &str,
        state: crate::codemode_runs::State,
    ) -> anyhow::Result<Option<(futures::future::BoxFuture<'static, Result<oc_tools::ToolResult, oc_tools::ToolError>>, crate::codemode_job::Output)>> {
        let sel = self.select(session_id).await?;
        if !full_codemode(&sel.location.entries) || !sel.snapshot.full {
            return Ok(None);
        }
        // Cold-boot Locations activate plugins asynchronously; their tools and hooks take part in the re-run.
        self.app.plugins.await_activation(&sel.location.key).await;
        let tools = self.local_tools(&sel, message_id, HashMap::new());
        Ok(Some(tools.resume(call_id, run_id, state)))
    }

    fn local_tools(self: &Arc<Self>, sel: &Selected, assistant: &str, advertised: HashMap<String, String>) -> LocalTools {
        let entries = &sel.location.entries;
        // The location's web search registry with its config selection (`opencode.config.websearch`).
        if let Some(selection) = crate::plugins::config_websearch_selection(entries)
            && let Some(websearch) = self.app.plugins.websearch_for(&sel.location.key)
        {
            websearch.set_config_selection(Some(selection));
        }
        let config = ToolConfig {
            tool_output_max_lines: oc_config::fold::tool_output(entries).and_then(|t| t.max_lines).map(|v| v as usize),
            tool_output_max_bytes: oc_config::fold::tool_output(entries).and_then(|t| t.max_bytes).map(|v| v as usize),
            subagent_depth: Some(oc_config::fold::subagent_depth(entries)),
            shell: oc_config::fold::shell(entries).map(str::to_string),
            instructions_claude: oc_config::discovery::instructions_claude(),
            codemode_shell_timeout: oc_config::flag::enabled(entries, "codemode_shell_timeout"),
            subagent_join: oc_config::flag::enabled(entries, crate::subagent_report::FLAG),
            image_model: match oc_config::fold::image_generate(entries) {
                Some(oc_config::schema::ImageGenerate::Settings { model: Some(m) }) => Some(oc_tools::tools::image_generate::ConfiguredModel {
                    provider_id: m.provider_id.clone(),
                    model: m.model.clone(),
                    variant: m.variant.clone(),
                }),
                _ => None,
            },
            video_model: match oc_config::fold::video_generate(entries) {
                Some(oc_config::schema::VideoGenerate::Settings { model: Some(m), duration }) => {
                    Some(oc_tools::tools::video_generate::ConfiguredModel {
                        provider_id: m.provider_id.clone(),
                        model: m.model.clone(),
                        variant: m.variant.clone(),
                        duration: *duration,
                    })
                }
                _ => None,
            },
            ..Default::default()
        };
        LocalTools {
            key: sel.location.key.clone(),
            engine: self.clone(),
            advertised,
            snapshot: sel.snapshot.clone(),
            config: Arc::new(config),
            session: sel.session.clone(),
            agent: sel.agent.id.clone(),
            message_id: assistant.into(),
            project: sel.location.project.clone(),
            mcp: sel.mcp.clone(),
            full_codemode: full_codemode(entries),
            environments: environments(&self.app, entries, &sel.session),
            skills: Arc::new(sel.skills.iter().map(crate::host::skill_info).collect()),
            location: sel.location.clone(),
        }
    }

    /// `drain`: `Effect.fn("SessionRunner.drain", { root: true })`, so each drain is one turn under a trace of its
    /// own, whatever woke it (`oc_util::trace::root`); the work it forks keeps that trace.
    ///
    /// `continued` (`{_tag: "Continue", step: 1}`, #67880): the drain enters inside a turn a restart interrupted, so
    /// it promotes steers only and a prompt queued meanwhile waits for the turn's idle boundary.
    pub async fn drain(
        self: &Arc<Self>,
        session_id: &str,
        force: bool,
        promotable: Scope,
        continued: bool,
        cancel: CancellationToken,
    ) -> Result<(), DrainError> {
        // Boxed: the turn's future is large and is not built on the execution task's stack.
        oc_util::trace::root(Box::pin(self.drain_turn(session_id, force, promotable, continued, cancel))).await
    }

    async fn drain_turn(
        self: &Arc<Self>,
        session_id: &str,
        mut force: bool,
        promotable: Scope,
        continued: bool,
        cancel: CancellationToken,
    ) -> Result<(), DrainError> {
        let bus = &self.app.bus;
        let locks = &self.app.sessions.locks;
        let mut continuing = continued;
        let mut step: u32 = 1;
        let mut entering = true;
        // A control can take over a boundary after its step hook ran; the rerun isn't the first step again.
        let mut hooked = false;
        // Whether a step ran in this drain: only drains that ran the model reach the idle hook.
        let mut stepped = false;
        if !force {
            let Some(pending) = inbox::next_promotable(bus, session_id, Scope::Input)? else { return Ok(()) };
            if promotable == Scope::Steer && pending.delivery == oc_schema::event::Delivery::Queue && !pending.is_control() {
                return Ok(());
            }
        }
        // The execution runs inside the session's Location (`instances.provide(session)`): one whose directory is
        // gone fails before anything is delivered.
        if let Ok(session) = self.app.sessions.get(session_id) {
            self.location(&session.location.directory).await.map_err(DrainError::Failed)?;
        }
        settle_stale(bus, session_id)?;
        loop {
            if cancel.is_cancelled() {
                return Err(DrainError::Interrupted);
            }
            // ---- advanceToStep ----
            let ready = loop {
                let pending = {
                    let lock = locks.get(session_id);
                    let _g = lock.lock().await;
                    let next = inbox::next_promotable(bus, session_id, if entering || !continuing { Scope::Input } else { Scope::Steer })?;
                    if let Some(n) = &next {
                        if n.kind == "compaction" {
                            bus.commit(vec![
                                Durable1::from(SessionEvent::InboxDelivered { session_id: session_id.into(), inbox_id: n.id.clone() }),
                                Durable1::from(SessionEvent::CompactionStarted {
                                    session_id: session_id.into(),
                                    reason: oc_schema::message::CompactionReason::Manual,
                                    input_id: Some(n.id.clone()),
                                }),
                            ])?;
                        } else if n.kind == "move" {
                            self.app.model_transport.close(session_id);
                            let p = &n.payload;
                            let from = self.app.sessions.get(session_id).ok().map(|s| s.location);
                            let to: oc_schema::types::LocationRef = serde_json::from_value(p["location"].clone())?;
                            bus.commit(vec![
                                Durable1::from(SessionEvent::InboxDelivered { session_id: session_id.into(), inbox_id: n.id.clone() }),
                                Durable1::from(SessionEvent::Moved {
                                    session_id: session_id.into(),
                                    location: to.clone(),
                                    project_id: p["projectID"].as_str().unwrap_or_default().into(),
                                    subpath: p["subpath"].as_str().map(str::to_string),
                                }),
                            ])?;
                            // What the session left behind in its source location is settled there (#68080).
                            if let Some(from) = from {
                                self.app.settle_moved(session_id, &from, &to);
                            }
                        }
                    }
                    next
                };
                if !continuing && pending.as_ref().map(|p| p.delivery) != Some(oc_schema::event::Delivery::Steer) {
                    entering = true;
                    step = 1;
                }
                if let Some(p) = &pending {
                    if p.kind == "move" {
                        self.invalidate_locations();
                        // Upstream returns `DrainResult.Moved` and drains again: a new root span.
                        oc_util::trace::reroot();
                        force = false;
                        continue;
                    }
                    if p.kind == "compaction" {
                        let input_id = p.id.clone();
                        let fail = |error: SessionError| {
                            bus.commit_one(SessionEvent::CompactionFailed {
                                session_id: session_id.into(),
                                reason: oc_schema::message::CompactionReason::Manual,
                                error,
                                input_id: Some(input_id.clone()),
                                cost: None,
                                tokens: None,
                            })
                        };
                        let result = async {
                            let sel = self.select(session_id).await?;
                            let loaded = self.load_for(sel, crate::plugin_request::Kind::Compaction).await?;
                            self.compact(&loaded, crate::compaction::Trigger::Manual { input_id: input_id.clone() }, cancel.clone()).await
                        }
                        .await;
                        match result {
                            // A completed compaction shrank the history, so the media caps learned for it lapse.
                            Ok(crate::compaction::CompactOutcome::Completed) => crate::media_limit::clear_session(session_id),
                            Ok(_) => {}
                            Err(e) if e.downcast_ref::<crate::compaction::Interrupted>().is_some() || cancel.is_cancelled() => {
                                fail(SessionError::new("aborted", "Compaction cancelled"))?;
                                return Err(DrainError::Interrupted);
                            }
                            Err(e) => {
                                fail(crate::errors::unknown(&e))?;
                            }
                        }
                        force = false;
                        continue;
                    }
                }
                if !force && !continuing && (pending.is_none() || (pending.as_ref().unwrap().delivery == oc_schema::event::Delivery::Queue && promotable == Scope::Steer)) {
                    // Control-only drains such as a manual compaction never ran the model, so they skip the hook.
                    if pending.is_some() || !stepped {
                        return Ok(());
                    }
                    // The session would go idle; a plugin may admit input to keep this execution working.
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(DrainError::Interrupted),
                        result = Box::pin(self.idle_hook(session_id)) => result.map_err(DrainError::Failed)?,
                    }
                    if !inbox::has(bus, session_id, None)? {
                        return Ok(());
                    }
                    continue;
                }
                let selected = self.prepare_context(session_id).await?;
                // Before the prompt this step delivers, so taking back an interrupted prompt still finds it
                // unanswered. The first step is a fresh drain's, or a new turn's that no steer started.
                let steered = pending.as_ref().is_some_and(|p| p.delivery == oc_schema::event::Delivery::Steer);
                self.record_step(&selected, !hooked && !continuing && (!stepped || !steered)).await.map_err(DrainError::Failed)?;
                hooked = true;
                let scope = if entering && !continuing { promotable } else { Scope::Steer };
                let Some(promoted) = inbox::promote(bus, locks, session_id, scope).await? else { continue };
                if promoted > 0
                    && selected.session.parent_id.is_none()
                    && crate::title::is_untitled(&selected.session)
                    && self.spawn_title(session_id)
                {
                    // Upstream's forked title fiber gets its turn at the step's next yield point, before the
                    // step's model context is loaded. A task spawned from a tokio worker waits in that worker's
                    // LIFO slot (not stealable) until this task yields, which can be only once the step's request
                    // is out; yield once so the title starts first.
                    tokio::task::yield_now().await;
                }
                if promoted > 0 {
                    step = 1;
                }
                break self.load_context(selected).await?;
            };
            hooked = false;
            // Boxed: a step (its compaction, the provider stream, the tools) is the turn's largest future.
            continuing = Box::pin(self.run_step(ready, step, cancel.clone())).await?;
            stepped = true;
            step += 1;
            force = false;
            entering = false;
        }
    }

    /// `hooks.trigger("session", "experimental.idle", {sessionID, background})`: the built-in goal plugin's hook,
    /// then the plugins'. A plugin hook failure fails the execution.
    async fn idle_hook(self: &Arc<Self>, session_id: &str) -> anyhow::Result<()> {
        let session = self.app.sessions.get(session_id)?;
        let key = crate::location::canonical_directory(&session.location.directory);
        let background = self.outstanding(session_id);
        if self.goal_enabled(&session) {
            self.goal_idle(session_id, &background).await;
        }
        // opencode.provider.claude-agent (2.4.3): a finished subagent is rarely messaged again, so its local agent CLI
        // process stops without waiting for the idle timer. Background work, its own or a descendant's, wakes it
        // again, so its process stays until none is left.
        if background.is_empty() && session.parent_id.is_some() && self.app.plugins.builtin_enabled(&key, crate::claude_agent::PLUGIN_ID) {
            self.app.plugins.claude.registry.retire(session_id);
        }
        if self.app.plugins.has_hook(&key, "session.experimental.idle", None) {
            let event = serde_json::json!({ "sessionID": session_id, "background": background });
            self.app.plugins.trigger(&key, "session.experimental.idle", event).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Ok(())
    }

    /// `recordStep` (2.6.4, #70824): `hooks.trigger("session", "experimental.step", {sessionID, first, messages})`, the
    /// built-in goal plugin's hook, then the plugins'. Each message a hook pushed is written straight to history as
    /// a synthetic message: hook output is context, not input, so it never wakes the session or counts as a prompt.
    /// Whether anything was recorded.
    async fn record_step(&self, sel: &Selected, first: bool) -> anyhow::Result<bool> {
        let session_id = sel.session.id.as_str();
        let mut messages: Vec<serde_json::Value> = Vec::new();
        if self.goal_enabled(&sel.session)
            && let Some((text, metadata)) = self.goal_step(sel).await
        {
            messages.push(serde_json::json!({ "text": text, "metadata": metadata }));
        }
        // `opencode.provider.openai.persistent-reminders` (2.6.4): Persistent mode's deadline and time.
        for (text, metadata) in self.persistent_step(sel, first) {
            messages.push(serde_json::json!({ "text": text, "metadata": metadata }));
        }
        if self.app.plugins.has_hook(&sel.location.key, "session.experimental.step", None) {
            let event = serde_json::json!({ "sessionID": session_id, "first": first, "messages": messages });
            let out = self.app.plugins.trigger(&sel.location.key, "session.experimental.step", event).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Some(list) = out.get("messages").and_then(serde_json::Value::as_array) {
                messages = list.clone();
            }
        }
        for item in &messages {
            let Some(text) = item.get("text").and_then(serde_json::Value::as_str) else { continue };
            self.app.bus.commit_one(SessionEvent::Synthetic {
                session_id: session_id.into(),
                text: text.into(),
                description: item.get("description").and_then(serde_json::Value::as_str).map(str::to_string),
                metadata: item.get("metadata").and_then(serde_json::Value::as_object).cloned(),
            })?;
        }
        Ok(!messages.is_empty())
    }

    /// `FiberMap.run(titles, sessionID, title.generate(sessionID), { onlyIfMissing: true })`; false when one
    /// already runs.
    fn spawn_title(self: &Arc<Self>, session_id: &str) -> bool {
        if !self.titles.lock().insert(session_id.to_string()) {
            return false;
        }
        let this = self.clone();
        let id = session_id.to_string();
        // The forked fiber keeps the drain's trace.
        tokio::spawn(oc_util::trace::inherit(async move {
            if let Err(e) = this.generate_title(&id).await {
                tracing::warn!(sessionID = %id, error = %e, "title generation failed");
            }
            this.titles.lock().remove(&id);
        }));
        true
    }

    /// `runStep`
    async fn run_step(self: &Arc<Self>, first: Loaded, step: u32, cancel: CancellationToken) -> Result<bool, DrainError> {
        let session_id = first.sel.session.id.clone();
        let mut assistant = oc_schema::id::message();
        let mut retry = Policy::default();
        let mut initial = Some(first);
        let mut recover_continuation = true;
        let mut recover_overflow = true;
        let mut recover_signature = true;
        // Trims after a media-count or payload-too-large rejection (`MAX_MEDIA_RECOVERIES`, 2.4.6 #68824).
        let mut media_recoveries = MAX_MEDIA_RECOVERIES;
        let mut retrying = false;
        let mut compacted_since_step = false;
        loop {
            let loaded = match initial.take() {
                Some(l) => l,
                None => {
                    let sel = self.prepare_context(&session_id).await?;
                    // A retry refreshes the context without the REPL notice (`retryAttempt`).
                    if std::mem::take(&mut retrying) { self.load(sel).await? } else { self.load_context(sel).await? }
                }
            };
            match self.compact(&loaded, crate::compaction::Trigger::Auto, cancel.clone()).await {
                Ok(crate::compaction::CompactOutcome::Failed(e)) => return Err(DrainError::Failed(crate::errors::StepFailed(e).into())),
                Ok(crate::compaction::CompactOutcome::Completed) => {
                    crate::media_limit::clear_session(&session_id);
                    assistant = oc_schema::id::message();
                    compacted_since_step = true;
                    continue;
                }
                Ok(crate::compaction::CompactOutcome::Skipped) => {}
                Err(e) if e.downcast_ref::<crate::compaction::Interrupted>().is_some() => return Err(DrainError::Interrupted),
                Err(e) => return Err(DrainError::Failed(e)),
            }
            // The step hook runs again right after a compaction inside the step, once the check has passed, so what
            // it records can't start another compaction.
            let loaded = if std::mem::take(&mut compacted_since_step) && self.record_step(&loaded.sel, false).await.map_err(DrainError::Failed)? {
                let sel = self.prepare_context(&session_id).await?;
                self.load(sel).await?
            } else {
                loaded
            };
            self.precompute(&loaded, false).await.map_err(DrainError::Failed)?;
            let step_limit = loaded.sel.agent.steps.is_some_and(|s| step >= s);
            let (mut request, _) = self.request(&loaded, step_limit);
            let shaped = self.shape_primary(&loaded, &mut request).await.map_err(DrainError::Failed)?;
            let key = loaded.sel.location.key.clone();
            // `webSocket: "session"` + `model.transport === "websocket"` (model-request.ts): the session's socket
            // carries the step when the route offers one; HTTP hooks still wrap any HTTP fallback.
            let web_socket = (loaded.resolved.transport.as_deref() == Some("websocket")).then(|| {
                let interceptor = crate::plugin_request::ws_hooks(
                    &self.app.plugins,
                    &key,
                    crate::plugin_request::Kind::Primary,
                    &session_id,
                    &loaded.sel.agent.id,
                    &loaded.resolved.model_ref(),
                );
                let idle = crate::model_transport::IdleTimeout::from_chunk_timeout(loaded.resolved.chunk_timeout);
                self.app.model_transport.bind(&session_id, interceptor, idle)
            });
            let retry_hook: Option<step::RetryHook> = crate::plugin_request::has_retry_hook(&self.app.plugins, &key, &loaded.resolved.model.provider_id).then(|| {
                let plugins = self.app.plugins.clone();
                let (session, agent, model) = (session_id.clone(), loaded.sel.agent.id.clone(), loaded.resolved.model_ref());
                let hook: step::RetryHook = Arc::new(move |error, attempt, decision| {
                    let (plugins, key, session, agent, model) = (plugins.clone(), key.clone(), session.clone(), agent.clone(), model.clone());
                    Box::pin(async move { crate::plugin_request::retry(&plugins, &key, &session, &agent, &model, &error, attempt, decision).await })
                });
                hook
            });
            let cost: Vec<crate::usage::Cost> = loaded
                .resolved
                .cost()
                .iter()
                .map(|c| crate::usage::Cost {
                    tier_size: c.tier.as_ref().map(|t| t.size.max(0) as u64),
                    input: c.input,
                    output: c.output,
                    cache_read: c.cache.read,
                    cache_write: c.cache.write,
                })
                .collect();
            let resolved = &loaded.resolved;
            let key = resolved.language_model.route.provider_metadata_key.clone().unwrap_or_else(|| resolved.language_model.provider.clone());
            let outcome = step::attempt(step::Input {
                bus: self.app.bus.clone(),
                client: self.client.clone(),
                session_id: session_id.clone(),
                assistant_message_id: assistant.clone(),
                agent: loaded.sel.agent.id.clone(),
                model: resolved.model_ref(),
                credential_id: resolved.credential_id.clone(),
                provider_metadata_key: key,
                cost,
                request,
                last_step: step_limit,
                tools: self.tool_runner(&loaded, &assistant, shaped.tools),
                retry_hook,
                http_hook: shaped.http,
                web_socket,
                snapshots: self.snapshotter(&loaded),
                recover_continuation,
                retry: &mut retry,
                cancel: cancel.clone(),
                location_closed: {
                    let location = loaded.sel.location.clone();
                    Arc::new(move || location.is_closed())
                },
                interruption: {
                    let app = self.app.clone();
                    let key = session_id.clone();
                    Some(Arc::new(move || app.coordinator.get().and_then(|c| c.interruption(&key))))
                },
                stop_reason: {
                    let app = self.app.clone();
                    let key = session_id.clone();
                    let stop: step::StopReason = Arc::new(move || {
                        let (app, key) = (app.clone(), key.clone());
                        Box::pin(async move {
                            app.stop_execution(&key, crate::coordinator::Reason::User).await;
                        })
                    });
                    Some(stop)
                },
                recover_overflow: {
                    let this = self.clone();
                    let loaded_ref = &loaded;
                    let cancel = cancel.clone();
                    let enabled = recover_overflow;
                    Box::new(move || {
                        Box::pin(async move {
                            enabled
                                && matches!(
                                    this.compact(loaded_ref, crate::compaction::Trigger::Overflow, cancel).await,
                                    Ok(crate::compaction::CompactOutcome::Completed)
                                )
                        })
                    })
                },
                recover_media: {
                    let loaded_ref = &loaded;
                    let session_id = session_id.clone();
                    let remaining = media_recoveries;
                    Box::new(move |failure: &oc_ai::AIError, request: &oc_ai::LLMRequest| {
                        if remaining == 0 {
                            return false;
                        }
                        let (counts, bytes) = crate::prompt::measure_media(&request.messages);
                        if failure.classification() == Some(oc_ai::error::FailureClassification::MediaLimit) {
                            let detail = [Some(failure.message.as_str()), failure.body.as_deref()]
                                .into_iter()
                                .flatten()
                                .filter(|v| !v.is_empty())
                                .collect::<Vec<_>>()
                                .join("\n");
                            return crate::media_limit::record_count_failure(&session_id, &loaded_ref.resolved, &detail, counts);
                        }
                        crate::media_limit::record_payload_failure(&session_id, &loaded_ref.resolved, bytes)
                    })
                },
                recover_signature: {
                    let loaded_ref = &loaded;
                    let enabled = recover_signature;
                    Box::new(move || {
                        if enabled {
                            crate::thinking_signature::reject(&loaded_ref.resolved);
                        }
                        enabled
                    })
                },
                // The daemon ticket's handoff is not modelled; with `full_codemode`, a planned Code Mode handoff.
                handing_off: full_codemode(&loaded.sel.location.entries).then(|| {
                    let app = self.app.clone();
                    let handing_off: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || app.server_handoff.active());
                    handing_off
                }),
                // `codemode_agents`: a child that must answer with a schema ends its turn once `structured_output`
                // accepts the result.
                ends_turn_tool: ends_turn_tool(&loaded),
            })
            .await;
            match outcome {
                Ok(Outcome::Completed { needs_continuation }) => {
                    // The session is about to go idle, which leaves the background summary time to finish.
                    if !needs_continuation {
                        self.precompute(&loaded, true).await.map_err(DrainError::Failed)?;
                    }
                    return Ok(needs_continuation);
                }
                Ok(Outcome::Retry { error, decision, fresh_assistant }) => {
                    retrying = true;
                    crate::retry::wait(&self.app.bus, &session_id, &assistant, decision, error, &cancel).await?;
                    // Stopped while waiting, an assistant the retry would have reused has no terminal yet; a shutdown
                    // leaves it for the resumed turn (#68113).
                    if cancel.is_cancelled()
                        && !fresh_assistant
                        && self.app.coordinator.get().and_then(|c| c.interruption(&session_id)) != Some(crate::coordinator::Reason::Shutdown)
                    {
                        self.app.bus.commit_one(settle_assistant(&session_id, &assistant))?;
                    }
                    // A failure after output started keeps that message; the retry streams into a new one and history
                    // replays the failed one cut at its last local call that ran (no continuation prompt since 2.3.0).
                    if fresh_assistant {
                        assistant = oc_schema::id::message();
                    }
                }
                Ok(Outcome::OutputLimit { needs_continuation }) => {
                    // The current response is included. User input or any other finish breaks the streak.
                    if self.output_limit_exhausted(&session_id).map_err(DrainError::Failed)? {
                        return Err(DrainError::Failed(
                            crate::errors::StepFailed(SessionError::new(
                                "output-limit",
                                "Response still truncated after two output token limit continuations",
                            ))
                            .into(),
                        ));
                    }
                    if needs_continuation {
                        return Ok(true);
                    }
                    self.app.bus.commit_one(SessionEvent::Synthetic {
                        session_id: session_id.clone(),
                        text: CONTINUE_AFTER_OUTPUT_LIMIT.into(),
                        description: None,
                        metadata: None,
                    })?;
                    assistant = oc_schema::id::message();
                }
                Ok(Outcome::EmptyResponse) => {
                    // The current response is included. User input or any step with visible output breaks the streak.
                    if self.empty_response_exhausted(&session_id).map_err(DrainError::Failed)? {
                        return Err(DrainError::Failed(
                            crate::errors::StepFailed(SessionError::new(
                                "empty-response",
                                "Response remained empty after two continuations",
                            ))
                            .into(),
                        ));
                    }
                    self.app.bus.commit_one(SessionEvent::Synthetic {
                        session_id: session_id.clone(),
                        text: CONTINUE_AFTER_EMPTY_RESPONSE.into(),
                        description: None,
                        metadata: None,
                    })?;
                    assistant = oc_schema::id::message();
                }
                Ok(Outcome::Compacted) => {
                    recover_overflow = false;
                    crate::media_limit::clear_session(&session_id);
                    assistant = oc_schema::id::message();
                    compacted_since_step = true;
                }
                Ok(Outcome::TrimMedia) => media_recoveries -= 1,
                Ok(Outcome::RecoverFull) => recover_continuation = false,
                Ok(Outcome::RequireSignature) => recover_signature = false,
                Err(StepError::Interrupted) => return Err(DrainError::Interrupted),
                Err(StepError::Failed(f)) => return Err(DrainError::Failed(f.into())),
                Err(StepError::Defect(e)) => return Err(DrainError::Failed(e)),
            }
            if cancel.is_cancelled() {
                return Err(DrainError::Interrupted);
            }
        }
    }
}

impl Engine {
    /// Whether the three newest user/assistant messages since the latest compaction are all assistant responses that
    /// finished with `stop` and showed nothing: no non-whitespace text and no tool call.
    fn empty_response_exhausted(&self, session_id: &str) -> anyhow::Result<bool> {
        let messages = crate::history::load(&self.app.db, session_id, crate::history::Boundary::Latest)?;
        let recent: Vec<&Message> =
            messages.iter().filter(|m| matches!(m, Message::User { .. } | Message::Assistant(_))).collect();
        let recent = &recent[recent.len().saturating_sub(3)..];
        Ok(recent.len() == 3
            && recent.iter().all(|m| {
                matches!(m, Message::Assistant(a) if a.finish == Some(oc_schema::types::FinishReason::Stop)
                    && !a.content.iter().any(|part| match part {
                        oc_schema::message::AssistantContent::Tool { .. } => true,
                        oc_schema::message::AssistantContent::Text { text, .. } => !oc_tools::util::js::trim(text).is_empty(),
                        _ => false,
                    }))
            }))
    }

    /// Whether the three newest user/assistant messages are all assistant responses that finished with `length`.
    fn output_limit_exhausted(&self, session_id: &str) -> anyhow::Result<bool> {
        let rows: Vec<(String, String, String)> = self.app.db.with(|c| {
            let mut s = c.prepare(
                "SELECT id, type, data FROM session_message WHERE session_id = ? AND type IN ('user', 'assistant') ORDER BY seq DESC LIMIT 3",
            )?;
            let mut rows: Vec<(String, String, String)> =
                s.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
            oc_storage::stored::restore(c, &mut rows)?;
            Ok(rows)
        })?;
        let mut recent = Vec::with_capacity(rows.len());
        for (id, kind, data) in rows {
            recent.push(Message::from_row(&id, &kind, &data)?);
        }
        Ok(recent.len() == 3
            && recent.iter().all(|m| matches!(m, Message::Assistant(a) if a.finish == Some(oc_schema::types::FinishReason::Length))))
    }
}

/// `SessionHistory.entriesForRunner`: messages from the latest completed compaction that `model` can replay.
pub fn history_for_runner(bus: &Bus, session: &str, model: &ModelRef, credential: Option<&str>) -> anyhow::Result<Vec<Message>> {
    crate::history::load(bus.db(), session, crate::history::Boundary::Model(model, credential))
}

/// `settleStaleCompactions` + `settleStaleToolCalls`
fn settle_stale(bus: &Bus, session: &str) -> anyhow::Result<()> {
    let msgs = bus.db().session_messages(session)?;
    for (_, m) in msgs.iter().rev() {
        if let Message::Compaction(c) = m {
            if let CompactionStatus::Running { reason, .. } = &c.status {
                bus.commit_one(SessionEvent::CompactionFailed {
                    session_id: session.into(),
                    reason: *reason,
                    error: SessionError::new("compaction.interrupted", "Compaction was interrupted"),
                    input_id: Some(c.id.clone()),
                    cost: None,
                    tokens: None,
                })?;
            }
        }
    }
    // `SessionHistory.incompleteAssistants`: the assistants since the latest completed compaction that never
    // published a terminal.
    let since = msgs
        .iter()
        .filter(|(_, m)| matches!(m, Message::Compaction(c) if matches!(c.status, CompactionStatus::Completed { .. })))
        .map(|(seq, _)| *seq)
        .max();
    for (seq, m) in &msgs {
        let Message::Assistant(a) = m else { continue };
        let orphan = a.time.completed.is_none() && since.is_none_or(|since| *seq >= since);
        for item in &a.content {
            let oc_schema::message::AssistantContent::Tool { id, name, executed, state, .. } = item else { continue };
            let metadata = match state {
                ToolState::Running { metadata, .. } => Some(metadata.clone()),
                ToolState::Streaming { .. } => None,
                _ => continue,
            };
            let child = (name == "subagent")
                .then(|| metadata.as_ref().and_then(|m| m.get("sessionID")).and_then(|v| v.as_str()).map(str::to_string))
                .flatten();
            let message = match child {
                Some(c) => format!("Tool execution interrupted: {name} (sessionID: {c})"),
                None => format!("Tool execution interrupted: {name}"),
            };
            bus.commit_one(SessionEvent::ToolFailed {
                session_id: session.into(),
                assistant_message_id: a.id.clone(),
                id: id.clone(),
                error: SessionError::new("aborted", message),
                content: None,
                metadata: metadata.filter(|m| !m.is_empty()),
                executed: executed.unwrap_or(false),
                native: None,
            })?;
        }
        // `settleAssistant` (2.4.5, #68113): its row must not stay open.
        if orphan {
            bus.commit_one(settle_assistant(session, &a.id))?;
        }
    }
    Ok(())
}

/// `settleAssistant`: the terminal of an assistant whose step never published one (`Step interrupted`).
fn settle_assistant(session: &str, assistant: &str) -> SessionEvent {
    SessionEvent::StepFailed {
        session_id: session.into(),
        assistant_message_id: assistant.into(),
        error: SessionError::new("aborted", "Step interrupted"),
        finish: None,
        raw_finish: None,
        native: None,
        cost: None,
        tokens: None,
        snapshot: None,
        files: None,
    }
}

/// What an automation's work needs from a location (`automation.ts` runs it under `instances.provide` or
/// `inDirectory`).
pub struct CheckEnv {
    pub location: Arc<Location>,
    /// The location's agents (`Agent.Service`).
    pub agents: crate::agent::Agents,
    /// The session's agent id (as selected; may name a missing agent).
    pub agent_id: String,
    pub agent: Option<Agent>,
    /// The location's registered tools (`Tool.list()`).
    pub registry: Registry,
    pub mcp: Arc<oc_mcp::manager::McpManager>,
    pub home: PathBuf,
    pub bin: PathBuf,
    /// Configured `shell`.
    pub shell: Option<String>,
    config: Arc<ToolConfig>,
}

impl CheckEnv {
    /// `mcpTools.flush`: give servers still connecting up to 2 s from when they began, then list what is connected.
    pub async fn flush_mcp(&self) {
        self.mcp.flush().await;
    }
}

impl Engine {
    /// Loads the agents of the location at `directory` (its config's permissions included), which its permission asks
    /// evaluate against, for an ask made outside a session's step, such as an MCP App view's (2.5.1).
    pub async fn use_location_agents(&self, directory: &str) -> anyhow::Result<()> {
        let location = self.location(directory).await?;
        self.app.plugins.await_activation(&location.key).await;
        let agents = self.app.plugins.agents(&location, &self.app.global.home).await;
        self.app.agents.write().set(directory, agents);
        Ok(())
    }

    /// The location services an automation's work for `session` runs with in `directory`: plugins activated, the
    /// session's agent and the registered tools.
    pub async fn check_env(&self, session: &SessionInfo, directory: &str) -> anyhow::Result<CheckEnv> {
        let location = self.location(directory).await?;
        self.app.plugins.await_activation(&location.key).await;
        let agents = self.app.plugins.agents(&location, &self.app.global.home).await;
        self.app.agents.write().set(directory, agents.clone());
        let agent = agents.select(session.agent.as_deref()).cloned();
        let agent_id = agent
            .as_ref()
            .map(|a| a.id.clone())
            .or_else(|| session.agent.clone())
            .unwrap_or_else(|| crate::agent::DEFAULT_ID.to_string());
        let mcp = self.mcp(&location).await;
        let registry = self.artifact_registry(&location, self.base_registry(&location, &mcp).await).await;
        let registry = self.post_registry(&location.key, self.app.plugins.tools(&location.key, registry).await);
        let registry = crate::automation::tools::confine(registry, &session.location);
        let entries = &location.entries;
        let config = ToolConfig {
            tool_output_max_lines: oc_config::fold::tool_output(entries).and_then(|t| t.max_lines).map(|v| v as usize),
            tool_output_max_bytes: oc_config::fold::tool_output(entries).and_then(|t| t.max_bytes).map(|v| v as usize),
            subagent_depth: Some(oc_config::fold::subagent_depth(entries)),
            shell: oc_config::fold::shell(entries).map(str::to_string),
            instructions_claude: oc_config::discovery::instructions_claude(),
            codemode_shell_timeout: oc_config::flag::enabled(entries, "codemode_shell_timeout"),
            subagent_join: oc_config::flag::enabled(entries, crate::subagent_report::FLAG),
            ..Default::default()
        };
        Ok(CheckEnv {
            shell: config.shell.clone(),
            config: Arc::new(config),
            location,
            agents,
            agent_id,
            agent,
            registry,
            mcp,
            home: self.app.global.home.clone(),
            bin: self.app.global.bin.clone(),
        })
    }

    /// `Tool.check`: runs a Code Mode program with no model step over only the Code Mode tools named in `paths`
    /// (still subject to whole-tool permission filtering and each tool's own permissions), with no `fetch`. Nested
    /// calls get the ids `call_<messageID>_<n>`.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_check(
        &self,
        env: &CheckEnv,
        session: &SessionInfo,
        agent: &str,
        message_id: &str,
        code: &str,
        paths: &[String],
        bindings: Vec<(String, serde_json::Value)>,
        permissions: &[oc_schema::types::PermissionRule],
        limits: oc_codemode::codemode::ExecutionLimits,
    ) -> oc_codemode::codemode::ExecResult {
        use oc_tools::registry::wholly_disabled;
        if wholly_disabled("execute", permissions) {
            return oc_codemode::codemode::ExecResult::Failure {
                error: oc_codemode::interp::errors::Diagnostic::new(
                    oc_codemode::interp::errors::DiagnosticKind::ExecutionFailure,
                    "Code Mode is disabled for this agent",
                ),
                logs: None,
                truncated: false,
                tool_calls: Vec::new(),
            };
        }
        let tools: Vec<(String, Arc<dyn oc_tools::Tool>)> = env
            .registry
            .list()
            .into_iter()
            .filter(|(name, tool)| {
                tool.options().codemode
                    && paths.iter().any(|p| *p == crate::codemode::qualified_name(tool.as_ref()))
                    && !wholly_disabled(&tool.options().permission.unwrap_or_else(|| name.clone()), permissions)
            })
            .collect();
        let snapshot = Snapshot {
            direct: Vec::new(),
            codemode: tools,
            namespaces: env.registry.namespaces().to_vec(),
            execute_enabled: true,
            registered: env.registry.list(),
            // Automation code runs with full Code Mode's globals when the flag is on (2.4.5).
            full: full_codemode(&env.location.entries),
            // Automation code gets no agent() or llm(): its checks run without a session turn.
            agents: false,
            // Nor the REPL: each check is a program of its own.
            repl: false,
            subagent: false,
            // `CodeModeTool.check` offers no direct tool.
            offered: Some(Arc::default()),
        };
        let host: Arc<dyn oc_tools::ToolHost> = Arc::new(crate::host::CoreHost {
            app: self.app.clone(),
            skills: Arc::new(Vec::new()),
            mcp: Some(env.mcp.clone()),
            location: Some(env.location.key.clone()),
            engine: Some(self.me.clone()),
            blocking_parent: None,
            durable: false,
            // `Tool.check` runs automation code (`context.automation`).
            automation: true,
            environments: environments(&self.app, &env.location.entries, session),
            location_closed: None,
        });
        let ctx = ToolContext {
            codemode: false,
            parent_call_id: None,
            calls: None,
            session_id: session.id.clone(),
            message_id: message_id.to_string(),
            call_id: String::new(),
            agent: agent.to_string(),
            directory: env.location.directory.clone(),
            worktree: env.location.project.canonical.clone(),
            project_id: session.project_id.clone(),
            workspace_id: session.location.workspace_id.clone(),
            global: self.app.global.clone(),
            cancel: CancellationToken::new(),
            stop: Default::default(),
            progress: Arc::new(|_| {}),
            config: env.config.clone(),
            host,
        };
        let core_hooks = Arc::new(CoreHooks {
            snapshot: snapshot.clone(),
            repair: self.app.plugins.builtin_enabled(&env.location.key, oc_tools::repair::PLUGIN_ID),
            plan: (agent == "plan").then(|| PlanHooks { dir: crate::agent::plan_dir(&self.app.global.home).display().to_string() }),
            plugins: self.app.plugins.clone(),
            key: env.location.key.clone(),
            notes: Default::default(),
            in_program: Default::default(),
            top_level: Default::default(),
            nested: Default::default(),
        });
        // `tool.call` reaches only the check's tools.
        let mut ctx = ctx;
        ctx.calls = Some(Arc::new(NestedCalls { hooks: core_hooks.clone() }));
        let hooks: Arc<dyn oc_tools::registry::ExecuteHooks> = core_hooks;
        crate::codemode::check(&snapshot, code, bindings, limits, ctx, hooks).await
    }
}

struct LocalTools {
    engine: Arc<Engine>,
    /// Plugin location key.
    key: String,
    /// Advertised tool name → registered name (session hooks may rename or remove tools).
    advertised: HashMap<String, String>,
    snapshot: Snapshot,
    config: Arc<ToolConfig>,
    session: SessionInfo,
    agent: String,
    message_id: String,
    project: crate::project::Resolved,
    skills: Arc<Vec<oc_tools::host::SkillInfo>>,
    mcp: Arc<oc_mcp::manager::McpManager>,
    /// `experimental.full_codemode` at the session's location: slow `execute` calls move to the background.
    full_codemode: bool,
    /// The paired machines and the session's cwd at this step, while `machines` is on.
    environments: Option<oc_tools::environment::Environments>,
    /// The location the step borrows: once it closes, a new permission prompt is cancelled (2.6.4, #71748).
    location: Arc<crate::location::Location>,
}

impl LocalTools {
    fn host(&self, blocking_parent: Option<String>) -> Arc<dyn oc_tools::ToolHost> {
        Arc::new(crate::host::CoreHost {
            app: self.engine.app.clone(),
            skills: self.skills.clone(),
            mcp: Some(self.mcp.clone()),
            location: Some(self.key.clone()),
            engine: Some(Arc::downgrade(&self.engine)),
            blocking_parent,
            durable: self.full_codemode,
            automation: false,
            environments: self.environments.clone(),
            location_closed: Some({
                let location = self.location.clone();
                Arc::new(move || location.is_closed())
            }),
        })
    }
}

impl LocalTools {
    /// The execute call `call_id`'s job re-running the run `run_id` a handoff saved (`CodeModeJob.resume`'s
    /// `execute`): its nested calls run through this step's hooks, and the call's own `tool.execute.after` runs once
    /// when the script settles, as its before hook ran before the restart.
    fn resume(
        self,
        call_id: &str,
        run_id: &str,
        state: crate::codemode_runs::State,
    ) -> (futures::future::BoxFuture<'static, Result<oc_tools::ToolResult, oc_tools::ToolError>>, crate::codemode_job::Output) {
        let data = self.engine.app.global.data.clone();
        let (max_lines, max_bytes) = (self.config.tool_output_max_lines.unwrap_or(2000), self.config.tool_output_max_bytes.unwrap_or(51200));
        let output = crate::codemode_job::Output { max_lines, max_bytes, data };
        let ctx = ToolContext {
            codemode: false,
            parent_call_id: None,
            calls: None,
            session_id: self.session.id.clone(),
            message_id: self.message_id.clone(),
            call_id: call_id.to_string(),
            agent: self.agent.clone(),
            directory: PathBuf::from(&self.session.location.directory),
            worktree: self.project.canonical.clone(),
            project_id: self.session.project_id.clone(),
            workspace_id: self.session.location.workspace_id.clone(),
            global: self.engine.app.global.clone(),
            cancel: CancellationToken::new(),
            stop: Default::default(),
            progress: Arc::new(|_| {}),
            config: self.config.clone(),
            // Its nested waits name the job as their blocking parent.
            host: self.host(Some(run_id.to_string())),
        };
        let core_hooks = Arc::new(CoreHooks {
            snapshot: self.snapshot.clone(),
            repair: self.engine.app.plugins.builtin_enabled(&self.key, oc_tools::repair::PLUGIN_ID),
            plan: (self.agent == "plan").then(|| PlanHooks { dir: crate::agent::plan_dir(&self.engine.app.global.home).display().to_string() }),
            plugins: self.engine.app.plugins.clone(),
            key: self.key.clone(),
            notes: Default::default(),
            in_program: Default::default(),
            top_level: Default::default(),
            nested: Default::default(),
        });
        let hooks: Arc<dyn oc_tools::registry::ExecuteHooks> = core_hooks.clone();
        let mut ctx = ctx;
        ctx.calls = Some(Arc::new(NestedCalls { hooks: core_hooks }));
        let durable = Some(crate::codemode_runs::Durable { app: self.engine.app.clone(), job: Some(run_id.to_string()) });
        let repl = self.snapshot.repl.then(|| crate::codemode::ReplUse::new(Some(self.engine.app.db.clone())));
        let agents = self.snapshot.agents.then(|| crate::codemode_agents::Setup {
            app: self.engine.app.clone(),
            engine: Arc::downgrade(&self.engine),
            full_codemode: self.full_codemode,
        });
        let tool = crate::codemode::ExecuteTool(self.snapshot.clone(), hooks.clone(), true, durable, agents, repl);
        let run_id = run_id.to_string();
        let execute = Box::pin(async move {
            let input = state.input.clone();
            let limits = ctx.config.image;
            let hook_ctx = ctx.clone();
            let mut result = tool
                .resume(&run_id, state, ctx)
                .await
                .map_err(oc_tools::registry::settle_error)
                .map(|result| oc_tools::ToolResult {
                    content: oc_tools::registry::normalize_content(result.content, result.output.as_ref()),
                    ..result
                });
            hooks.after(oc_codemode::execute_tool::NAME, &input, &mut result, &hook_ctx).await;
            let mut result = result?;
            result.content = oc_tools::image::normalize_content(
                oc_tools::registry::normalize_content(result.content, result.output.as_ref()),
                &limits,
            );
            Ok(result)
        });
        (execute, output)
    }
}

/// `machines` is on and the session is on this server's own Location (no workspace).
fn machines_on(entries: &[oc_config::schema::Entry], session: &SessionInfo) -> bool {
    session.location.workspace_id.is_none() && oc_config::flag::enabled(entries, "machines")
}

/// What a session's tools reach other environments through: the paired machines and the session's cwd, read once
/// per step (`Environment.CurrentWorkingDirectory`), so a `cd` takes effect from the next step. Only while `machines`
/// is on and the session is on this server's own Location (no workspace).
fn environments(app: &App, entries: &[oc_config::schema::Entry], session: &SessionInfo) -> Option<oc_tools::environment::Environments> {
    if !machines_on(entries, session) {
        return None;
    }
    let cwd = app.db.session_cwd(&session.id).ok().flatten().and_then(|place| oc_tools::environment::Place::from_json(&place));
    Some(oc_tools::environment::Environments { machines: app.machines(), cwd })
}

#[async_trait]
impl ToolRunner for LocalTools {
    async fn run(&self, call: ToolCall, progress: step::Progress, cancel: CancellationToken, stop: oc_tools::Stop) -> ToolRun {
        // A tool call can arrive during a reload; its permission check reads the session's agent.
        self.engine.app.plugins.await_activation(&self.key).await;
        let host = self.host(None);
        let ctx = ToolContext {
            codemode: false,
            parent_call_id: None,
            calls: None,
            session_id: self.session.id.clone(),
            message_id: self.message_id.clone(),
            call_id: call.id.clone(),
            agent: self.agent.clone(),
            directory: PathBuf::from(&self.session.location.directory),
            worktree: self.project.canonical.clone(),
            project_id: self.session.project_id.clone(),
            workspace_id: self.session.location.workspace_id.clone(),
            global: self.engine.app.global.clone(),
            cancel,
            stop,
            progress: Arc::new(move |m: Metadata| progress(m)),
            config: self.config.clone(),
            host,
        };
        let data = self.engine.app.global.data.clone();
        let (max_lines, max_bytes) = (self.config.tool_output_max_lines.unwrap_or(2000), self.config.tool_output_max_bytes.unwrap_or(51200));
        let core_hooks = Arc::new(CoreHooks {
            snapshot: self.snapshot.clone(),
            repair: self.engine.app.plugins.builtin_enabled(&self.key, oc_tools::repair::PLUGIN_ID),
            plan: (self.agent == "plan").then(|| PlanHooks { dir: crate::agent::plan_dir(&self.engine.app.global.home).display().to_string() }),
            plugins: self.engine.app.plugins.clone(),
            key: self.key.clone(),
            notes: Default::default(),
            in_program: Default::default(),
            top_level: Default::default(),
            nested: Default::default(),
        });
        let hooks: Arc<dyn oc_tools::registry::ExecuteHooks> = core_hooks.clone();
        // `tool.call` (2.4.3) reaches every tool this request offers, directly or inside Code Mode.
        let mut ctx = ctx;
        ctx.calls = Some(Arc::new(NestedCalls { hooks: core_hooks.clone() }));
        // `Snapshot.execute` (core/src/tool.ts): before hook, availability for this request, then the tool.
        let (mut name, mut input) = (call.name.clone(), call.input);
        let execute_enabled = self.snapshot.execute_enabled;
        let misplaced = core_hooks.misplaced(&name);
        // A call to a tool this request offers only inside Code Mode runs its before hook as a Code Mode call, so it is
        // repaired against the tool's Code Mode input schema (2.5.1, #69414).
        let initial = self.advertised.get(&name).cloned().unwrap_or_else(|| name.clone());
        let initial_codemode = execute_enabled
            && initial != oc_codemode::execute_tool::NAME
            && self.snapshot.direct_tool(&initial).is_none()
            && self.advertised.values().any(|n| n == oc_codemode::execute_tool::NAME);
        // A Code Mode tool called by its path is repaired against that tool's schema (an alias is renamed, then
        // repaired, in the before hook).
        if let Some(note) = misplaced.as_ref().filter(|note| !note.aliased) {
            let definitions = DefinitionContext { subagent_join: ctx.config.subagent_join, ..Default::default() };
            self.snapshot.repair_input_with(&note.tool, &mut input, initial_codemode, &definitions);
        }
        let outer = ctx.codemode;
        if initial_codemode {
            ctx.codemode = true;
            core_hooks.top_level.lock().insert(ctx.call_id.clone());
        }
        let before = hooks.before(&mut name, &mut input, &ctx).await;
        core_hooks.top_level.lock().remove(&ctx.call_id);
        ctx.codemode = outer;
        let result = match before {
            Err(e) => Err(e),
            Ok(()) => {
                if let Some(note) = misplaced
                    && input.is_object()
                {
                    core_hooks.notes.lock().insert(ctx.call_id.clone(), note);
                }
                let requested = self.advertised.get(&name).cloned();
                let known = self.snapshot.direct_tool(&name).is_some() || (execute_enabled && name == oc_codemode::execute_tool::NAME);
                if requested.is_none() && known {
                    Err(oc_tools::ToolError::new(format!("Tool is not available for this request: {name}")))
                } else {
                    let real = requested.unwrap_or(name);
                    // A tool this request only offers inside Code Mode, called by the model at the top level or renamed
                    // there by a plugin, runs as a Code Mode call when the request offered execute (2.4.1, #65494).
                    let found = (execute_enabled
                        && real != oc_codemode::execute_tool::NAME
                        && self.snapshot.direct_tool(&real).is_none()
                        && self.advertised.values().any(|n| n == oc_codemode::execute_tool::NAME))
                    .then(|| crate::codemode::find(&self.snapshot, &real))
                    .flatten();
                    let script = found.is_some() || (real == oc_codemode::execute_tool::NAME && execute_enabled);
                    if script && self.snapshot.full && self.engine.app.server_handoff.active() {
                        // A planned handoff saves every running script and blocks new ones. Refuse this on the call,
                        // before a background receipt could start a job its script would never get to run (2.4.6).
                        Err(oc_tools::ToolError::new(crate::codemode::RESTARTING))
                    } else if let Some((id, tool)) = found {
                        core_hooks.in_program.lock().insert(ctx.call_id.clone());
                        let mut ctx = ctx;
                        ctx.codemode = true;
                        if self.full_codemode {
                            // Like an execute program, it moves to the background when it runs long.
                            let job = crate::codemode_job::id();
                            let mut ctx = ctx;
                            ctx.host = self.host(Some(job.clone()));
                            let output = crate::codemode_job::Output { max_lines, max_bytes, data: data.clone() };
                            let hooks = hooks.clone();
                            let execute: crate::codemode_job::Execute = Box::new(move |ctx| {
                                Box::pin(async move { oc_tools::registry::execute_tool(tool.as_ref(), &id, input, ctx, hooks.as_ref()).await })
                            });
                            let options = crate::codemode_job::Options::default();
                            crate::codemode_job::run(self.engine.app.clone(), job, ctx, output, options, execute).await
                        } else {
                            oc_tools::registry::execute_tool(tool.as_ref(), &id, input, ctx, hooks.as_ref()).await
                        }
                    } else if real == oc_codemode::execute_tool::NAME && execute_enabled {
                        let durable = |job: Option<String>| {
                            self.full_codemode.then(|| crate::codemode_runs::Durable { app: self.engine.app.clone(), job })
                        };
                        // `mode.repl` (2.4.6): the call runs as a cell of the session's REPL, saved to this database.
                        let repl = self.snapshot.repl.then(|| crate::codemode::ReplUse::new(Some(self.engine.app.db.clone())));
                        let agents = self.snapshot.agents.then(|| crate::codemode_agents::Setup {
                            app: self.engine.app.clone(),
                            engine: Arc::downgrade(&self.engine),
                            full_codemode: self.full_codemode,
                        });
                        // A program may also call the direct tools this request advertised (`DirectOffers`, 2.6.4).
                        let mut snapshot = self.snapshot.clone();
                        snapshot.offered = Some(Arc::new(self.advertised.values().cloned().collect()));
                        let mut tool = crate::codemode::ExecuteTool(snapshot, hooks.clone(), self.full_codemode, durable(None), agents, repl);
                        // Decoded as the tool will and prepared before a job starts, so bad code or invalid input fails
                        // on this call and starts no job (2.4.5).
                        let prepared = || {
                            oc_tools::Tool::validate(&tool, &input).is_empty()
                                && input
                                    .get("code")
                                    .and_then(serde_json::Value::as_str)
                                    .is_some_and(|code| oc_codemode::input_blocks::prepare(code).is_ok())
                        };
                        if self.full_codemode && prepared() {
                            let options =
                                if self.snapshot.full { crate::codemode_job::Options::of(&input) } else { Default::default() };
                            // `CodeModeJob.Current`: only a session drain hands a slow script to the background.
                            let id = crate::codemode_job::id();
                            // Inside the job the run is the job (`CodeModeJob.RunID`).
                            tool.3 = durable(Some(id.clone()));
                            let mut ctx = ctx;
                            ctx.host = self.host(Some(id.clone()));
                            // `runDurable` saves the run as it starts: before the receipt of a script started in the
                            // background, and before a foreground script's wait.
                            if !ctx.codemode && ctx.parent_call_id.is_none() {
                                let data = serde_json::json!({ "runID": id });
                                ctx.host.tool_durable(&ctx.session_id, &ctx.message_id, &ctx.call_id, data).await;
                            }
                            let output = crate::codemode_job::Output { max_lines, max_bytes, data: data.clone() };
                            let hooks = hooks.clone();
                            let execute: crate::codemode_job::Execute = Box::new(move |ctx| {
                                Box::pin(async move { oc_tools::registry::execute_tool(&tool, &real, input, ctx, hooks.as_ref()).await })
                            });
                            crate::codemode_job::run(self.engine.app.clone(), id, ctx, output, options, execute).await
                        } else {
                            oc_tools::registry::execute_tool(&tool, &real, input, ctx, hooks.as_ref()).await
                        }
                    } else if let Some(tool) = self.snapshot.direct_tool(&real) {
                        oc_tools::registry::execute_tool(tool.as_ref(), &real, input, ctx, hooks.as_ref()).await
                    } else {
                        Err(oc_tools::ToolError::new(format!(
                            "No tool named \"{real}\" is currently available. Please use a tool from the available tool list."
                        )))
                    }
                }
            }
        };
        match result {
            Ok(result) => {
                let result = oc_tools::tool_output::truncate(result, max_lines, max_bytes, &data);
                ToolRun::Ok { content: result.content, metadata: result.metadata }
            }
            Err(e) => match e.kind {
                ToolErrorKind::Failure => failed_run(&e, max_lines, max_bytes, &data),
                ToolErrorKind::Declined => ToolRun::Declined { question: None },
                ToolErrorKind::LocationClosed => ToolRun::Cancelled(e.message.clone()),
                ToolErrorKind::QuestionDismissed => ToolRun::Declined { question: Some(e.message.clone()) },
                ToolErrorKind::Interrupted => ToolRun::Interrupted,
            },
        }
    }
}

/// A failed tool call as the session stores it: its resolved failure (`toSessionError`: the cause's message, or the
/// tool's own when the cause has none, 2.6.7 #72674), whose message reaches the model like output does and so gets the
/// same limits (2.6.0, #69535).
fn failed_run(e: &oc_tools::ToolError, max_lines: usize, max_bytes: usize, data: &std::path::Path) -> ToolRun {
    let failure = e.to_session_error();
    let bounded = oc_tools::tool_output::truncate(oc_tools::ToolResult::text(failure.message), max_lines, max_bytes, data);
    let message = bounded
        .content
        .iter()
        .filter_map(|item| match item {
            oc_schema::ToolContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    ToolRun::Failed { error: SessionError::new(failure.kind, message), metadata: e.metadata.clone() }
}

/// `tool.list` for plugins: the location's tool domain after every transform.
struct RunnerTools(std::sync::Weak<Engine>);

impl crate::plugins::ToolSource for RunnerTools {
    fn tool_value(&self, key: String) -> futures::future::BoxFuture<'static, Option<serde_json::Value>> {
        let engine = self.0.upgrade();
        Box::pin(async move {
            let engine = engine?;
            let location = engine.location(&key).await.ok()?;
            let mcp = engine.mcp(&location).await;
            let registry = engine.artifact_registry(&location, engine.base_registry(&location, &mcp).await).await;
            let registry = engine.app.plugins.tools(&key, registry).await;
            let registry = engine.post_registry(&key, registry);
            Some(crate::plugins::tool_value(&registry))
        })
    }
}

struct GitSnapshots(Arc<oc_git::Snapshots>);

#[async_trait]
impl step::Snapshotter for GitSnapshots {
    async fn capture(&self) -> Option<String> {
        self.0.capture().await.map(|t| t.0)
    }
    async fn files(&self, from: &str, to: &str) -> Option<Vec<String>> {
        self.0.files(&oc_git::TreeId(from.into()), &oc_git::TreeId(to.into())).await.ok()
    }
}

/// `tool.execute.before/after`: the native internal hooks in their upstream order (input repair and
/// the tools' own rewrites before, the plan agent after), then the plugin callbacks.
struct CoreHooks {
    /// The request's tools: the repair schemas and the tool-owned `execute.before` rewrites
    /// ([`oc_tools::Tool::prepare_input`], e.g. subagent's).
    snapshot: Snapshot,
    /// `opencode.tool.input.repair` (the first internal plugin) runs: the location did not remove it.
    repair: bool,
    plan: Option<PlanHooks>,
    plugins: Arc<crate::plugins::Plugins>,
    key: String,
    /// The repair plugin's notes for calls that ran under another tool or inside Code Mode, by call id.
    notes: parking_lot::Mutex<HashMap<String, Misplaced>>,
    /// Top-level calls that ran as Code Mode calls.
    in_program: parking_lot::Mutex<std::collections::HashSet<String>>,
    /// Top-level calls whose before hook runs as a Code Mode call (2.5.1, #69414): it names no tool (`info`).
    top_level: parking_lot::Mutex<std::collections::HashSet<String>>,
    /// Calls a tool made through `context.tool.call` (2.4.3), running now: their hook events' `info` is the called
    /// tool's registration wherever the request offers it.
    nested: parking_lot::Mutex<std::collections::HashSet<String>>,
}

/// A top-level call to a name that is not one of the request's direct tools but resolves to a registered tool
/// (`plugin/tool-input-repair.ts` `notes`, 2.4.1 #65494): another harness's name for it, or a Code Mode tool's path
/// or registry ID.
struct Misplaced {
    /// The name the model called.
    called: String,
    /// The registered tool's ID.
    tool: String,
    /// The expression a program calls the tool by.
    expression: String,
    aliased: bool,
}

impl Misplaced {
    /// The `<tool-repair>` note, or `None` for a call to a tool's own name that ran as a direct call.
    fn note(&self, in_program: bool) -> Option<String> {
        let text = if !in_program {
            if !self.aliased {
                return None;
            }
            format!("There is no \"{}\" tool, so this ran as \"{}\". Call \"{}\" next time.", self.called, self.tool, self.tool)
        } else if self.aliased {
            format!("There is no \"{}\" tool, so this ran inside execute as {}(input). Call it there next time.", self.called, self.expression)
        } else {
            format!("{} is a Code Mode tool, so this ran inside execute as {}(input). Call it there next time.", self.called, self.expression)
        };
        Some(format!("<tool-repair>\n{text}\n</tool-repair>"))
    }
}

/// Every tool a request offers, directly or inside Code Mode (`reachable` in upstream's `Tool.snapshot`).
fn reachable(snapshot: &Snapshot) -> impl Iterator<Item = &(String, Arc<dyn oc_tools::Tool>)> {
    // Without Code Mode its tools are direct tools already.
    snapshot.direct.iter().chain(snapshot.codemode.iter().filter(|_| snapshot.execute_enabled))
}

/// `Tool.Context.tool` (2.4.3, #66919): `calls` in upstream's `Tool` service, over the request's tools and hooks.
struct NestedCalls {
    hooks: Arc<CoreHooks>,
}

/// Keeps a call listed among [`CoreHooks::nested`] while it runs.
struct NestedCall<'a>(&'a CoreHooks, String);

impl Drop for NestedCall<'_> {
    fn drop(&mut self) {
        self.0.nested.lock().remove(&self.1);
    }
}

#[async_trait]
impl oc_tools::ToolCalls for NestedCalls {
    async fn call(
        &self,
        parent: &ToolContext,
        name: &str,
        input: serde_json::Value,
    ) -> Result<oc_tools::ToolResult, oc_tools::ToolError> {
        let snapshot = &self.hooks.snapshot;
        // `CodeModeTool.find`: a registry ID, else a Code Mode path.
        let found = reachable(snapshot)
            .find(|(id, _)| id == name)
            .or_else(|| reachable(snapshot).find(|(_, tool)| crate::codemode::qualified_name(tool.as_ref()) == name))
            .cloned();
        let Some((id, tool)) = found else {
            return Err(oc_tools::ToolError::new(format!("No tool named \"{name}\" is available to this call.")));
        };
        let mut ctx = parent.clone();
        ctx.call_id = oc_schema::id::ascending("call");
        // Its permission requests show on the call the model made.
        let _nested = crate::permission::nested(&ctx.call_id, &parent.call_id);
        // The call the transcript shows, which tools such as shell record their work under, as in Code Mode.
        ctx.parent_call_id = Some(parent.parent_call_id.clone().unwrap_or_else(|| parent.call_id.clone()));
        // Progress belongs to the outer call, and a stop is its to handle.
        ctx.progress = Arc::new(|_| {});
        ctx.stop = oc_tools::Stop::none();
        self.hooks.nested.lock().insert(ctx.call_id.clone());
        let _listed = NestedCall(&self.hooks, ctx.call_id.clone());
        // A plugin may rename the call to another tool the request offers.
        let (mut hooked, mut input) = (id.clone(), input);
        oc_tools::registry::ExecuteHooks::before(self.hooks.as_ref(), &mut hooked, &mut input, &ctx).await?;
        let (name, tool) = if hooked == id {
            (id, tool)
        } else {
            match reachable(snapshot).find(|(id, _)| *id == hooked) {
                Some((id, tool)) => (id.clone(), tool.clone()),
                None => return Err(oc_tools::ToolError::new(format!("Tool is not available for this request: {hooked}"))),
            }
        };
        oc_tools::registry::execute_tool(tool.as_ref(), &name, input, ctx, self.hooks.as_ref()).await
    }
}

impl CoreHooks {
    /// The hook events' `info` (2.4.1): the registration of the tool a call names. A call from inside Code Mode
    /// names a Code Mode tool; a top-level call names `execute` or a direct tool, so a model's top-level call to a
    /// Code Mode tool has none (upstream `Tool.snapshot`'s `initial`). A call made through `context.tool.call`
    /// (2.4.3) names any tool the request offers.
    fn info(&self, name: &str, ctx: &ToolContext) -> Option<serde_json::Value> {
        if self.nested.lock().contains(&ctx.call_id) {
            let (_, tool) = reachable(&self.snapshot).find(|(id, _)| id == name)?;
            return Some(crate::plugins::tool_json(name, tool.as_ref()));
        }
        if self.top_level.lock().contains(&ctx.call_id) {
            return None;
        }
        if ctx.codemode {
            // A program may call the direct tools its request offers too (2.6.4, #69434).
            let tool = self.snapshot.codemode_tool(name).or_else(|| self.snapshot.direct_tool(name))?;
            return Some(crate::plugins::tool_json(name, tool.as_ref()));
        }
        if name == oc_codemode::execute_tool::NAME {
            let tool = crate::codemode::ExecuteTool(self.snapshot.clone(), Arc::new(oc_tools::registry::NoHooks), false, None, None, None);
            return Some(crate::plugins::tool_json(name, &tool));
        }
        let tool = self.snapshot.direct_tool(name)?;
        Some(crate::plugins::tool_json(name, tool.as_ref()))
    }

    /// What the repair plugin's `execute.before` notes for a top-level call to `name`: the registered tool it is
    /// another harness's name for, or the registered tool with that ID or Code Mode path.
    fn misplaced(&self, name: &str) -> Option<Misplaced> {
        if !self.repair || name == oc_codemode::execute_tool::NAME || self.snapshot.direct_tool(name).is_some() {
            return None;
        }
        let aliased = self.snapshot.alias(name);
        let (id, tool) = self.snapshot.registered.iter().find(|(id, tool)| match aliased {
            Some(target) => id == target,
            None => id == name || crate::codemode::qualified_name(tool.as_ref()) == name,
        })?;
        Some(Misplaced {
            called: name.to_string(),
            tool: id.clone(),
            expression: oc_codemode::tool_runtime::tool_expression(&crate::codemode::qualified_name(tool.as_ref())),
            aliased: aliased.is_some(),
        })
    }
}

#[async_trait]
impl oc_tools::registry::ExecuteHooks for CoreHooks {
    async fn before(&self, tool: &mut String, input: &mut serde_json::Value, ctx: &ToolContext) -> Result<(), oc_tools::ToolError> {
        if self.repair {
            if let Some(target) = self.snapshot.alias(tool) {
                *tool = target.to_string();
            }
            // Against the Code Mode input schema for a call inside Code Mode (`definition(tool, event.codemode)`).
            // The flags that shape a registered input (`subagent_join`'s `persistent`), as the location has them.
            let definitions = DefinitionContext { subagent_join: ctx.config.subagent_join, ..Default::default() };
            self.snapshot.repair_input_with(tool, input, ctx.codemode, &definitions);
        }
        if let Some(found) = self.snapshot.direct_tool(tool) {
            *input = found.prepare_input(std::mem::take(input));
        }
        if !self.plugins.has_hook(&self.key, "tool.execute.before", None) {
            return Ok(());
        }
        let mut event = serde_json::json!({ "tool": tool });
        if let Some(info) = self.info(tool, ctx) {
            event["info"] = info;
        }
        event["codemode"] = ctx.codemode.into();
        for (key, value) in [("sessionID", &ctx.session_id), ("agent", &ctx.agent), ("messageID", &ctx.message_id), ("id", &ctx.call_id)] {
            event[key] = value.clone().into();
        }
        event["input"] = input.clone();
        match self.plugins.trigger(&self.key, "tool.execute.before", event).await {
            Ok(out) => {
                if let Some(t) = out.get("tool").and_then(|t| t.as_str()) {
                    *tool = t.to_string();
                }
                *input = out.get("input").cloned().unwrap_or(serde_json::Value::Null);
                Ok(())
            }
            Err(oc_plugin::HookError::Tool { message, metadata, cause }) => {
                let mut e = crate::plugins::with_cause(oc_tools::ToolError::new(message), cause);
                if let Some(m) = metadata.and_then(|m| m.as_object().cloned()) {
                    e = e.with_metadata(m.into_iter().collect());
                }
                Err(e)
            }
            Err(oc_plugin::HookError::Declined(decline)) => Err(crate::plugins::declined_tool_error(decline)),
            Err(oc_plugin::HookError::Failed(message)) => Err(oc_tools::ToolError::new(message)),
        }
    }

    async fn after(
        &self,
        tool: &str,
        input: &serde_json::Value,
        result: &mut Result<oc_tools::ToolResult, oc_tools::ToolError>,
        ctx: &ToolContext,
    ) {
        // The repair plugin is the first internal plugin: tell the model how to call a misplaced call's tool next
        // time. First, so the note survives when a long result is cut at the tool output limit.
        let misplaced = self.notes.lock().remove(&ctx.call_id);
        let in_program = self.in_program.lock().remove(&ctx.call_id);
        if let Some(note) = misplaced.and_then(|m| m.note(in_program)) {
            match result {
                Ok(r) => {
                    let mut content = vec![oc_schema::ToolContent::Text { text: note }];
                    content.extend(oc_tools::registry::normalize_content(std::mem::take(&mut r.content), r.output.as_ref()));
                    r.content = content;
                }
                // The note comes before the resolved failure, whose type, cause and metadata stay (2.6.7).
                Err(e) if e.kind == ToolErrorKind::Failure => *e = std::mem::replace(e, oc_tools::ToolError::new("")).with_note(&note),
                Err(_) => {}
            }
        }
        if let Some(plan) = &self.plan {
            plan.after(tool, input, result, ctx).await;
        }
        // The OpenCode Console plugin watches what a finished shell command started.
        if tool == "shell"
            && let Ok(r) = result
        {
            crate::console_watches::shell_completed(&self.key, &ctx.session_id, input, r.output.as_ref());
        }
        if !self.plugins.has_hook(&self.key, "tool.execute.after", None) {
            return;
        }
        let mut event = serde_json::json!({ "tool": tool });
        if let Some(info) = self.info(tool, ctx) {
            event["info"] = info;
        }
        event["codemode"] = ctx.codemode.into();
        for (key, value) in [("sessionID", &ctx.session_id), ("agent", &ctx.agent), ("messageID", &ctx.message_id), ("id", &ctx.call_id)] {
            event[key] = value.clone().into();
        }
        event["input"] = input.clone();
        match result {
            Ok(r) => {
                let mut v = serde_json::Map::new();
                if let Some(o) = &r.output {
                    v.insert("output".into(), o.clone());
                }
                v.insert("content".into(), serde_json::to_value(&r.content).unwrap_or_default());
                if let Some(m) = &r.metadata {
                    v.insert("metadata".into(), serde_json::Value::Object(m.clone().into_iter().collect()));
                }
                event["status"] = "completed".into();
                event["result"] = serde_json::Value::Object(v);
            }
            Err(e) if e.kind == ToolErrorKind::Failure => {
                let mut v = serde_json::json!({ "message": e.message });
                if let Some(m) = &e.metadata {
                    v["metadata"] = serde_json::Value::Object(m.clone().into_iter().collect());
                }
                event["status"] = "error".into();
                event["error"] = v;
            }
            // Declines, interrupts and defects are not `Tool.Error`s: no hook.
            Err(_) => return,
        }
        let out = match self.plugins.trigger(&self.key, "tool.execute.after", event.clone()).await {
            Ok(out) => out,
            Err(error) => {
                *result = Err(oc_tools::ToolError::new(error.to_string()));
                return;
            }
        };
        match result {
            Ok(r) => {
                if out.get("result") == event.get("result") {
                    return;
                }
                let next = out.get("result").cloned().unwrap_or_default();
                r.output = next.get("output").cloned();
                r.content = next.get("content").cloned().and_then(|c| serde_json::from_value(c).ok()).unwrap_or_default();
                r.metadata = next.get("metadata").and_then(|m| m.as_object()).map(|m| m.clone().into_iter().collect());
            }
            Err(e) => {
                if out.get("error") == event.get("error") {
                    return;
                }
                let next = out.get("error").cloned().unwrap_or_default();
                let mut error = oc_tools::ToolError::new(next.get("message").and_then(|m| m.as_str()).unwrap_or_default());
                if let Some(m) = next.get("metadata").and_then(|m| m.as_object()) {
                    error = error.with_metadata(m.clone().into_iter().collect());
                }
                *e = error;
            }
        }
    }
}

/// `tool.execute.after` for the plan agent (`plugin/plan.ts`).
struct PlanHooks {
    dir: String,
}

#[async_trait]
impl oc_tools::registry::ExecuteHooks for PlanHooks {
    async fn after(
        &self,
        tool: &str,
        _input: &serde_json::Value,
        result: &mut Result<oc_tools::ToolResult, oc_tools::ToolError>,
        _ctx: &ToolContext,
    ) {
        if !matches!(tool, "edit" | "write" | "patch") {
            return;
        }
        if let Err(e) = result {
            let blocked = matches!(&e.cause, Some(oc_tools::tool::ErrorCause::PermissionRejected(m)) if m.starts_with("Permission denied:"));
            if blocked {
                *e = oc_tools::ToolError::new(format!("Cannot use {tool} to modify files outside the Plan directory: {}", self.dir));
            }
        }
    }
}

// ---------- execution driver (execution.ts) ----------

struct ExecutionDriver {
    engine: Arc<Engine>,
    report: Arc<crate::subagent_report::SubagentReport>,
}

/// `Silenced`: rolls back `session.execution.started` when a stop silenced the doorbell before the start could take it.
#[derive(Debug, thiserror::Error)]
#[error("the session's doorbell was silenced before its execution started")]
struct Silenced;

#[async_trait]
impl Driver for ExecutionDriver {
    /// Write-ahead claim: starting records the durable intent that a turn is in flight, in the same transaction as the
    /// started event, and moves the doorbell into it. Terminals release it, except shutdown interruption, which keeps
    /// the claim so the next server start resumes the turn. An unforced start with nothing to take was silenced by a
    /// stop: it rolls back and publishes nothing. A start that a stop overtook (`live` is false) takes nothing: the
    /// doorbell belongs to the stop, and settlement reads it for any successor.
    async fn started(&self, key: &str, force: bool, live: crate::coordinator::Live, continued: bool) -> crate::coordinator::Started {
        use crate::coordinator::Started;
        let jobs = &self.engine.app.jobs;
        // Bind before the started commit so a cancel arriving in that window still matches this generation.
        let before = jobs.current_generation(key);
        let r = self.engine.app.bus.commit_with(vec![SessionEvent::ExecutionStarted { session_id: key.into() }.into()], |c, _, _| {
            // Continuing an interrupted turn keeps any doorbell admitted after the crash, so a failed continuation
            // does not strand queued work behind a parked prompt.
            if continued {
                crate::session::Sessions::claim(c, key)?;
                return Ok(());
            }
            if !live() {
                if !force {
                    return Err(Silenced.into());
                }
                crate::session::Sessions::claim(c, key)?;
                return Ok(());
            }
            let taken = crate::doorbell::claim_and_take(c, key, oc_schema::id::now_ms() as i64)?;
            if !force && !taken {
                return Err(Silenced.into());
            }
            if !taken {
                crate::session::Sessions::claim(c, key)?;
            }
            Ok(())
        });
        match r {
            Ok(events) => {
                let seq = events.first().and_then(|e| e.durable.as_ref()).map(|d| d.seq).unwrap_or(0);
                let bound = if before.is_some_and(|b| b.1) { before } else { jobs.current_generation(key) };
                self.report.started(
                    key,
                    crate::subagent_report::Period {
                        started_seq: seq,
                        bound_generation: bound.filter(|b| b.1).map(|b| b.0),
                        subagent_join: None,
                    },
                );
                Started::Took
            }
            Err(e) if e.downcast_ref::<Silenced>().is_some() => Started::Silenced,
            Err(e) => {
                tracing::error!(sessionID = key, error = %e, "Failed to publish Session execution lifecycle");
                Started::Took
            }
        }
    }

    /// Drains with `input` scope: a resume after an interrupt only rings when control work is left, and the boolean
    /// doorbell then drains queued prompts in order after it (2.6.7, #67630).
    async fn drain(&self, key: &str, force: bool, continued: bool, cancel: CancellationToken) -> Result<(), DrainError> {
        // `setJoin`: the settlement reads `subagent_join` as the drain saw it at the session's location.
        if let Some(session) = self.engine.app.db.session_get(key).ok().flatten()
            && let Some(join) = self.engine.subagent_join_at(&session).await
        {
            self.report.set_join(key, join);
        }
        let db = &self.engine.app.db;
        let reach = if continued { inbox::Reach::Control } else { inbox::Reach::Input };
        let before = db.with(|c| inbox::boundary(c, key, reach)).ok();
        let r = self.engine.drain(key, force, Scope::Input, continued, cancel).await;
        if let Err(DrainError::Failed(e)) = &r {
            tracing::error!(sessionID = key, error = %e, "Failed to drain Session");
            // A failed drain that consumed work can leave a control item or a queued prompt behind with no ring of its
            // own, so settlement would end the busy period and strand it. Ring for it; an untouched head would only
            // repeat what just failed. Serialized with a stop in one transaction, so a user interrupt that raced the
            // failure cannot be rung again.
            let coordinator = self.engine.app.coordinator.get();
            let rearmed = db.transaction(|c| {
                if coordinator.and_then(|co| co.interruption(key)).is_some() {
                    return Ok(());
                }
                let after = inbox::boundary(c, key, reach)?;
                if before.as_ref().and_then(|b| b.head()) != after.head() && after.drainable() {
                    crate::doorbell::ring(c, key)?;
                }
                Ok(())
            });
            if let Err(error) = rearmed {
                tracing::error!(sessionID = key, %error, "failed to re-ring the doorbell after a failed drain");
            }
        }
        r
    }

    fn silence_idle(&self, key: &str) -> bool {
        crate::doorbell::silence_idle(&self.engine.app.db, key).unwrap_or_else(|error| {
            tracing::error!(sessionID = key, %error, "failed to silence an idle doorbell");
            false
        })
    }

    /// One terminal observation per busy period: the terminal event, the claim release and the subagent report
    /// commit together; the report is delivered after the commit.
    async fn settled(&self, key: &str, exit: &Exit, reason: Option<Reason>) {
        use crate::subagent_report::Outcome;
        let app = &self.engine.app;
        let bus = &app.bus;
        let (event, outcome) = match exit {
            Exit::Success => (SessionEvent::ExecutionSucceeded { session_id: key.into() }, Outcome::Succeeded),
            Exit::Interrupted => {
                let reason = match reason.unwrap_or(Reason::Shutdown) {
                    Reason::User => InterruptReason::User,
                    Reason::Shutdown => InterruptReason::Shutdown,
                    Reason::Inactivity => InterruptReason::Inactivity,
                };
                // Not an error, but the one trace of who stopped a run: the reason is not stored with the session.
                tracing::info!(sessionID = key, reason = ?reason, "Session execution interrupted");
                if reason == InterruptReason::Shutdown {
                    self.report.clear(key);
                    // Shutdown keeps the claim and the running job row for restart continuity.
                    let ev = vec![SessionEvent::ExecutionInterrupted { session_id: key.into(), reason }.into()];
                    if let Err(e) = bus.commit(ev) {
                        tracing::error!(sessionID = key, error = %e, "Failed to publish Session execution lifecycle");
                    }
                    return;
                }
                (SessionEvent::ExecutionInterrupted { session_id: key.into(), reason }, Outcome::Interrupted)
            }
            Exit::Failure(e) => {
                let error = crate::errors::unknown(e);
                let message = error.message.clone();
                (SessionEvent::ExecutionFailed { session_id: key.into(), error }, Outcome::Failed(message))
            }
        };
        let interrupted = outcome == Outcome::Interrupted;
        // Claim the job generation before cancelling it so the settlement commit owns its outbox row.
        let settlement = self.report.prepare(app, key, outcome).await;
        if interrupted {
            // `jobs.cancel(sessionID)`: the job named after the session, i.e. a subagent run of this child. Upstream's
            // `settled` hook runs outside any Location, so its `experimental.job.updated` has none.
            app.jobs.cancel_unlocated(key);
        }
        if let Err(e) = crate::subagent_report::publish_terminal(app, key, event, &settlement).await {
            tracing::error!(sessionID = key, error = %e, "Failed to publish Session execution lifecycle");
            return;
        }
        // Best effort: a retained outbox row is recovered on the next restart.
        if let Err(e) = settlement.deliver(app).await {
            tracing::error!(sessionID = key, error = %e, "Subagent report delivery failed");
        }
    }
}


/// The prompt-cache policy of a session model request (`SessionModelRequest.prepare`): `{ttl}` when the
/// provider or model settings set `cache.ttl`, else the protocol default.
pub(crate) fn request_cache(model: &oc_ai::catalog::ResolvedModel) -> Option<oc_ai::CachePolicy> {
    let ttl = model.cache_ttl()?;
    Some(oc_ai::CachePolicy::Object(oc_ai::CachePolicyObject { ttl: Some(ttl.to_string()), ..Default::default() }))
}

/// A tool definition as the model request carries it (`SessionModelRequest.prepare`). Its declared `freeform`
/// format goes along: the AI package matches it against the formats the model takes, so other models get the
/// tool's JSON form.
pub(crate) fn request_tool(definition: oc_tools::ToolDefinition) -> ToolDefinition {
    ToolDefinition::new(definition.name, definition.description, definition.input_schema).with_freeform(definition.freeform)
}

#[cfg(test)]
mod freeform_tests {
    use super::*;
    use oc_schema::Freeform;
    use serde_json::{json, Value};

    /// session-model-request-hooks.test.ts "passes declared freeform formats through for the AI package to match
    /// against the model" (2.4.3).
    #[test]
    fn passes_declared_freeform_formats_through() {
        let input_schema = json!({ "type": "object", "properties": { "value": { "type": "string" } }, "required": ["value"] });
        let formats = [Freeform::text(), Freeform::regex("[0-9]+"), Freeform::lark("start: \"x\"")];
        let definitions: Vec<oc_tools::ToolDefinition> = formats
            .iter()
            .map(|f| oc_tools::ToolDefinition::new(f.format().as_str(), "", input_schema.clone()).with_freeform(Some(f.clone())))
            .collect();
        // Whatever formats the model lists, the request carries each tool's declared one.
        let tools: Vec<(String, Value, Option<Freeform>)> = definitions
            .iter()
            .cloned()
            .map(request_tool)
            .map(|t| (t.name, Value::Object(t.input_schema), t.freeform))
            .collect();
        let expected: Vec<(String, Value, Option<Freeform>)> =
            formats.iter().map(|f| (f.format().as_str().to_string(), input_schema.clone(), Some(f.clone()))).collect();
        assert_eq!(tools, expected);
        // The shared definitions keep their encoding.
        assert!(definitions.iter().all(|d| d.freeform.is_some()));
    }
}

#[cfg(test)]
mod failed_tool_tests {
    use super::*;
    use oc_tools::tool::ErrorCause;
    use oc_tools::ToolError;

    fn stored(error: &ToolError, data: &std::path::Path) -> SessionError {
        match failed_run(error, 2000, 51200, data) {
            ToolRun::Failed { error, .. } => error,
            _ => unreachable!(),
        }
    }

    /// session-step.test.ts "reports the cause even when its text also appears in the command" (2.6.7, #72674).
    #[test]
    fn reports_the_cause_even_when_its_text_also_appears_in_the_command() {
        let data = tempfile::tempdir().unwrap();
        let error = ToolError::caused_by("Unable to execute command: echo denied", "denied");
        assert_eq!(stored(&error, data.path()).message, "denied");
        // A cause with no message leaves the tool's own (`Tool.Error` without a cause is `tool.execution`).
        let silent = ToolError::with_cause("Unable to read locked.txt", ErrorCause::Error(String::new()));
        let error = stored(&silent, data.path());
        assert_eq!((error.kind.as_str(), error.message.as_str()), ("tool.execution", "Unable to read locked.txt"));
    }

    /// session-step.test.ts "cuts a failed tool's message to the tool output limits" (2.6.7: the long text is the
    /// cause's).
    #[test]
    fn cuts_a_failed_tools_message_to_the_tool_output_limits() {
        let data = tempfile::tempdir().unwrap();
        let lines: Vec<String> = (1..=2400).map(|index| format!("line {index}")).collect();
        let error = ToolError::caused_by("Command failed", lines.join("\n"));
        let message = stored(&error, data.path()).message;
        let cut = regex::Regex::new(r"\nline 1000\n\n\[lines 1001-1400 of 2400 cut \(.+\); full output saved to .+\]\n\nline 1401\n[\s\S]+\nline 2400$").unwrap();
        assert!(cut.is_match(&message), "{message}");
    }

    /// tool-input-repair-integration.test.ts "runs a top-level call to a Code Mode tool and says to call it inside
    /// execute" (2.6.7): the note comes before the resolved message, and the metadata stays.
    #[test]
    fn the_repair_note_comes_before_the_resolved_message() {
        let note = "<tool-repair>\nacme_fails is a Code Mode tool.\n</tool-repair>";
        let metadata: serde_json::Map<String, serde_json::Value> = [("exitCode".to_string(), serde_json::json!(1))].into_iter().collect();
        let failed = ToolError::caused_by("Command failed", "boom").with_metadata(metadata.clone()).with_note(note);
        assert!(failed.message.starts_with(note));
        assert_eq!(failed.to_session_error().message, format!("{note}\n\nboom"));
        assert_eq!(failed.to_session_error().kind, "unknown");
        assert_eq!(failed.metadata, Some(metadata));
        let data = tempfile::tempdir().unwrap();
        assert_eq!(stored(&failed, data.path()).message, format!("{note}\n\nboom"));
        // A failure with no cause keeps its own message after the note.
        let plain = ToolError::new("boom").with_note(note);
        assert_eq!((plain.message.as_str(), plain.to_session_error().kind.as_str()), (format!("{note}\n\nboom").as_str(), "tool.execution"));
    }
}

/// What the last step of an agent's step allowance tells the model (`MAX_STEPS_PROMPT`, 2.6.4).
const MAX_STEPS_PROMPT: &str = "This is your last step: tools won't run. Reply with what you did, what's left, and what to do next.";

/// `endsTurnTool`: with `codemode_agents`, a child that must answer with a schema ends its turn once
/// `structured_output` accepts the result.
fn ends_turn_tool(loaded: &Loaded) -> Option<String> {
    (oc_config::flag::enabled(&loaded.sel.location.entries, "codemode_agents")
        && crate::codemode_agents::session_marker(&loaded.sel.session.id, loaded.sel.session.metadata.as_ref()).is_some_and(|m| m.structured))
    .then(|| crate::codemode_agents::OUTPUT_TOOL.to_string())
}
