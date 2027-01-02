//! The core runtime: shared services for one server process.

use std::sync::{Arc, OnceLock};

use parking_lot::RwLock;
use rusqlite::params;
use serde_json::Value;

use oc_schema::types::{Effect, PermissionRule, Ruleset};
use oc_storage::Database;
use oc_util::Global;

use crate::agent::{Agents, LocationAgents};
use crate::bus::Bus;
use crate::coordinator::Coordinator;
use crate::permission::{PermissionContext, Permissions};
use crate::session::Sessions;

pub struct App {
    pub global: Arc<Global>,
    pub db: Database,
    pub bus: Bus,
    pub sessions: Sessions,
    pub permissions: Arc<Permissions>,
    /// Each location's agents, whose rules decide the permission requests made there.
    pub agents: Arc<RwLock<LocationAgents>>,
    pub coordinator: OnceLock<Coordinator>,
    pub jobs: Arc<crate::job::Jobs>,
    pub forms: crate::form::Forms,
    pub ptys: crate::pty::Ptys,
    /// `SessionEnvironment`: full replacement environments per session.
    pub environments: Arc<parking_lot::Mutex<std::collections::HashMap<String, std::collections::HashMap<String, String>>>>,
    /// Server plugins (Bun sidecar, started on demand).
    pub plugins: Arc<crate::plugins::Plugins>,
    /// `SessionModelTransport`: per-session Responses WebSockets.
    pub model_transport: Arc<crate::model_transport::SessionModelTransport>,
    pub version: String,
    /// Well-known organization sources for config loading (set by the server, which owns the service).
    pub wellknown: OnceLock<Arc<dyn oc_config::load::WellKnown>>,
    /// `Session.move(sessionID, directory)` with steer delivery (set by the server, which owns the locations a move
    /// loads); the `opencode.session_move` tool moves sessions through it.
    pub session_mover: OnceLock<SessionMover>,
    /// `Project.activate`'s once-a-minute throttle, per project.
    pub project_activity: crate::project::Activity,
    /// MCP connections shared across this process's Locations (`McpPool`, servers with `pool: true`).
    pub mcp_pool: oc_mcp::McpPool,
    /// `ServerHandoff`: raised while this server hands its Code Mode scripts to the next one (2.4.5); only
    /// `full_codemode` reads it.
    pub server_handoff: Arc<crate::handoff::ServerHandoff>,
    /// `SessionSearchBuild`: the session search build, which a location with `sqlite_fts` on lets go.
    pub search_build: Arc<crate::session_search::build::SearchBuild>,
    /// The `home_memory` maintenance tick.
    pub home_memory: crate::home_memory::HomeMemory,
    /// Subagent reports per busy period, held across idle turns with `subagent_join` (2.6.4, #71464).
    pub subagent_report: Arc<crate::subagent_report::SubagentReport>,
    /// The machines this server works on (2.4.5 `Machines.Service`, behind the `machines` flag), made on first use.
    machines: OnceLock<Arc<oc_machine::Machines>>,
}

/// Moves a session to an absolute directory; the error is the move's failure message.
pub type SessionMover =
    Arc<dyn Fn(String, String) -> futures::future::BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// How long a permission request waits for its location's config and plugins to load before it is denied: a plugin
/// that asks while its own location activates would otherwise wait for itself.
const AGENTS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

struct PermCtx {
    db: Database,
    bus: Bus,
    agents: Arc<RwLock<LocationAgents>>,
    plugins: Arc<crate::plugins::Plugins>,
}

impl PermCtx {
    fn project_of(&self, session: Option<&str>) -> Option<String> {
        let session = session?;
        self.db.session_get(session).ok().flatten().map(|s| s.project_id)
    }
}

impl PermissionContext for PermCtx {
    fn prepare(&self, session_id: &str, location: Option<&str>) -> futures::future::BoxFuture<'static, ()> {
        let session = || self.db.session_get(session_id).ok().flatten().map(|s| s.location.directory);
        let Some(directory) = location.map(str::to_string).or_else(session) else { return Box::pin(async {}) };
        let Some(loader) = self.agents.read().missing(&directory) else { return Box::pin(async {}) };
        Box::pin(async move {
            let error = match tokio::time::timeout(AGENTS_TIMEOUT, loader(directory.clone())).await {
                Ok(Ok(())) => return,
                Ok(Err(error)) => error,
                Err(_) => "timed out".to_string(),
            };
            tracing::warn!(%directory, %error, "permission rules could not be loaded; the request is denied");
        })
    }

    fn configured(&self, session_id: &str, agent: Option<&str>, location: Option<&str>) -> Option<Ruleset> {
        let session = self.db.session_get(session_id).ok().flatten()?;
        let agents = self.agents.read();
        let id = agent.map(str::to_string).or(session.agent.clone());
        let agents = agents.at(location.unwrap_or(&session.location.directory));
        let base = agents.and_then(|agents| agents.select(id.as_deref())).map(|a| a.permissions.clone()).unwrap_or_else(crate::permission::missing_agent_permissions);
        Some(crate::permission::merge(&[&base, session.permissions.as_deref().unwrap_or(&[])]))
    }

    fn saved(&self, session_id: &str) -> Vec<PermissionRule> {
        let Some(project) = self.project_of(Some(session_id)) else { return vec![] };
        self.db
            .with(|c| {
                let mut s = c.prepare("SELECT action, resource FROM permission WHERE project_id = ? ORDER BY time_created, id")?;
                let r = s
                    .query_map([project], |r| {
                        Ok(PermissionRule { action: r.get(0)?, resource: r.get(1)?, effect: Effect::Allow })
                    })?
                    .collect();
                r
            })
            .unwrap_or_default()
    }

    fn save(&self, session_id: &str, action: &str, resources: &[String]) {
        let Some(project) = self.project_of(Some(session_id)) else { return };
        let now = oc_schema::id::now_ms() as i64;
        let _ = self.db.with(|c| {
            for r in resources {
                c.execute(
                    "INSERT INTO permission (id, project_id, action, resource, time_created, time_updated) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
                    params![oc_schema::id::permission_saved(), project, action, r, now, now],
                )?;
            }
            Ok(())
        });
    }

    fn evaluate_hook(&self, session_id: &str, event: Value) -> futures::future::BoxFuture<'static, Value> {
        let plugins = self.plugins.clone();
        let key = plugins.session_key(session_id);
        Box::pin(async move {
            let Some(key) = key else { return event };
            let mut out = if !plugins.has_hook(&key, "permission.evaluate", None) {
                event
            } else {
                match plugins.trigger(&key, "permission.evaluate", event.clone()).await {
                    Ok(out) => out,
                    Err(error) => {
                        tracing::error!(%error, "permission.evaluate hook failed");
                        event
                    }
                }
            };
            // opencode.browser's hook (a `post` plugin) applies the agent's own rules over an attachment's grant.
            if plugins.builtin_enabled(&key, crate::browser::PLUGIN_ID) {
                plugins.browsers.evaluate(&mut out);
            }
            out
        })
    }

    fn policies(&self, session_id: &str) -> Vec<oc_config::policy::Statement> {
        // `ManagedPolicy.statements(config.entries())`: the location's config, whichever plugins run.
        let key = self.plugins.session_key(session_id);
        key.and_then(|key| self.plugins.entries(&key)).map(|entries| crate::policy::statements(&entries)).unwrap_or_default()
    }

    fn publish(&self, kind: &str, data: Value) {
        let session = data.get("sessionID").and_then(Value::as_str).map(str::to_string);
        match session {
            Some(s) => {
                self.bus.publish_session_ephemeral(&s, kind, data);
            }
            None => {
                self.bus.publish(kind, data, None);
            }
        }
    }

    fn publish_at(&self, kind: &str, data: Value, location: Option<oc_schema::types::LocationRef>) {
        self.bus.publish(kind, data, location);
    }
}

/// `RECLAIM_INTERVAL`: how often released blob files are removed.
const RECLAIM_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

impl Drop for App {
    fn drop(&mut self) {
        self.reclaim_blobs();
    }
}

impl App {
    /// The machines service: known names read from the `machine` table on first use, and the home key under the
    /// state directory, made only when a link or an invite first needs it.
    pub fn machines(&self) -> Arc<oc_machine::Machines> {
        self.machines
            .get_or_init(|| {
                let identity = Arc::new(oc_machine::identity::Identity::new(&self.global.state));
                oc_machine::Machines::new(self.db.clone(), identity).expect("the machine table is readable")
            })
            .clone()
    }

    pub fn new(global: Global, db: Database, version: impl Into<String>) -> Arc<App> {
        let version = version.into();
        let bus = Bus::new(db.clone());
        crate::project::register_scratch_root(&global.data);
        // The blob store keeps its files in the app's data folder whatever database it uses (2.6.4: session media).
        if db.blob_files().is_none_or(|files| files.dir() != global.data.join(oc_storage::blob_files::DIRECTORY)) {
            db.set_blob_dir(&global.data);
        }
        let agents = Arc::new(RwLock::new(LocationAgents::new(Agents::builtin(&global.home))));
        let global = Arc::new(global);
        let plugins = crate::plugins::Plugins::new(global.clone(), db.clone(), bus.clone(), &version);
        {
            let (db, agents) = (db.clone(), agents.clone());
            plugins.browsers.set_rules(Arc::new(move |session_id: &str, agent: Option<&str>| {
                let session = db.session_get(session_id).ok().flatten()?;
                let agents = agents.read();
                let id = agent.map(str::to_string).or(session.agent.clone()).unwrap_or_default();
                let rules = agents.at(&session.location.directory).and_then(|agents| agents.items.get(&id)).map(|a| a.permissions.as_slice());
                Some(crate::browser::configured_rules(rules, session.permissions.as_deref().unwrap_or(&[])))
            }));
        }
        {
            // `Flag.enabled("browser_stream_tunnel")` at the attachment's location: off in a release build unless named.
            let weak = Arc::downgrade(&plugins);
            plugins.browsers.set_stream_flag(Arc::new(move |key: &str| {
                let entries = weak.upgrade().and_then(|plugins| plugins.entries(key)).unwrap_or_default();
                oc_config::flag::enabled(&entries, "browser_stream_tunnel")
            }));
        }
        let permissions = Arc::new(Permissions::new(Arc::new(PermCtx {
            db: db.clone(),
            bus: bus.clone(),
            agents: agents.clone(),
            plugins: plugins.clone(),
        })));
        let jobs = Arc::new(crate::job::Jobs::new(db.clone()));
        let updates = bus.clone();
        let sessions = db.clone();
        jobs.on_updated(Arc::new(move |listed, located| {
            // Published where the change happened: the job's session's location, or none for a global request. A
            // subagent's job runs in the global context (`SubagentJob.start`), so 2.4.3 publishes its updates with
            // no location.
            let location = (located && listed.kind() != "subagent")
                .then(|| sessions.session_get(listed.session_id()).ok().flatten())
                .flatten()
                .map(|s| oc_schema::types::LocationRef { directory: s.location.directory, workspace_id: s.location.workspace_id });
            updates.publish("experimental.job.updated", serde_json::json!({ "info": listed.to_value() }), location);
        }));
        let search_build = crate::session_search::build::SearchBuild::new(db.clone());
        let app = Arc::new(App {
            search_build,
            home_memory: Default::default(),
            plugins,
            global,
            sessions: Sessions::new(bus.clone(), version.clone()),
            jobs,
            forms: crate::form::Forms::new(bus.clone()),
            ptys: crate::pty::Ptys::new(bus.clone()),
            environments: Default::default(),
            db,
            bus,
            permissions,
            agents,
            coordinator: OnceLock::new(),
            model_transport: Arc::default(),
            version,
            wellknown: OnceLock::new(),
            session_mover: OnceLock::new(),
            project_activity: Default::default(),
            mcp_pool: oc_mcp::McpPool::new(),
            server_handoff: Arc::default(),
            subagent_report: Arc::default(),
            machines: OnceLock::new(),
        });
        app.subagent_report.bind(&app);
        // Quiet and teardown cancels send no notice: held reports recheck whether that was their last blocking work.
        let report = Arc::downgrade(&app.subagent_report);
        app.jobs.on_settled(Arc::new(move |_| {
            let report = report.clone();
            Box::pin(async move {
                if let Some(report) = report.upgrade() {
                    report.recheck_all().await;
                }
            })
        }));
        app.reclaim_blobs_every(RECLAIM_INTERVAL);
        app
    }

    /// The blob store's `reclaim` loop (2.6.4): files of session media whose last row went are removed every few
    /// seconds, and once more when the app goes away.
    fn reclaim_blobs_every(self: &Arc<Self>, interval: std::time::Duration) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        if self.db.blob_files().is_none() {
            return;
        }
        let app = Arc::downgrade(self);
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(app) = app.upgrade() else { return };
                app.reclaim_blobs();
            }
        });
    }

    /// Removes the files of released session media no `blob_v2` row names anymore.
    pub fn reclaim_blobs(&self) {
        if let Some(files) = self.db.blob_files() {
            files.reclaim(&self.db);
        }
    }

    /// `Session.cancelInbox`: cancels a pending inbox row; held subagent reports then recheck their blocking work
    /// (2.6.4, #71864).
    pub async fn cancel_inbox(&self, session: &str, inbox_id: &str) -> anyhow::Result<()> {
        crate::inbox::cancel(&self.bus, &self.sessions.locks, session, inbox_id).await?;
        self.subagent_report.recheck_all().await;
        Ok(())
    }

    pub fn coordinator(&self) -> &Coordinator {
        self.coordinator.get().expect("coordinator installed")
    }

    /// `SessionExecution.stop` (2.6.7, #67630): stops the session's execution as `reason` and silences its doorbell in
    /// one transaction, even when nothing runs, so pending work never revives on its own; work admitted afterwards
    /// rings again. False when nothing runs or the execution is already being stopped.
    pub async fn stop_execution(&self, session_id: &str, reason: crate::coordinator::Reason) -> bool {
        self.interrupt_execution(session_id, Some(reason), false)
    }

    /// `SessionExecution.interrupt(sessionID, {resume})` (2.6.7): a user stop that silences the doorbell even when
    /// idle. With `resume`, when the control boundary has work (steered input, or a compaction or move) the doorbell
    /// rings again in the same transaction and the session is poked once the stop is accepted: queued prompts then
    /// drain in normal order after that work, with `input` scope. Returns whether an active execution was interrupted.
    pub fn interrupt_execution(&self, session_id: &str, reason: Option<crate::coordinator::Reason>, resume: bool) -> bool {
        let Some(c) = self.coordinator.get() else { return false };
        let reason = reason.or(Some(crate::coordinator::Reason::User));
        let stopped = self.db.immediate(|conn| {
            let resumable = resume && crate::inbox::boundary(conn, session_id, crate::inbox::Reach::Control)?.drainable();
            crate::doorbell::silence(conn, session_id)?;
            if resumable {
                crate::doorbell::ring(conn, session_id)?;
            }
            Ok((c.interrupt(session_id, reason), resumable))
        });
        match stopped {
            // An interrupted execution starts the successor when it settles. Otherwise the session was idle, settling
            // or already stopping: poke it so the ring is heard.
            Ok((interrupted, resumable)) => {
                if resumable {
                    c.poke(session_id);
                }
                interrupted
            }
            Err(error) => {
                tracing::error!(sessionID = session_id, %error, "failed to silence the session doorbell");
                c.interrupt(session_id, reason)
            }
        }
    }

    /// `InteractionSettlement.settle` (2.4.5, #68080): cancels the session's pending forms and rejects its pending
    /// permission requests, as a location's close does, when the session is deleted or moves away from `location`.
    pub fn settle_interactions(&self, session_id: &str, location: Option<oc_schema::types::LocationRef>) {
        self.forms.cancel_where(|s| s == session_id);
        self.permissions.reject_session(session_id, location);
    }

    /// After `session.moved`: the source location settles what the session left behind there, unless the move
    /// stayed in that location (`LocationLifecycle`'s `session.moved` subscriber).
    pub fn settle_moved(&self, session_id: &str, from: &oc_schema::types::LocationRef, to: &oc_schema::types::LocationRef) {
        let same = crate::location::canonical_directory(&from.directory) == crate::location::canonical_directory(&to.directory)
            && from.workspace_id == to.workspace_id;
        if !same {
            self.settle_interactions(session_id, Some(from.clone()));
        }
    }
}
