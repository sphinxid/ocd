//! `ToolHost` implementation: how tools call back into core.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use oc_schema::types::ModelRef;
use oc_tools::host::*;

use crate::app::App;
use crate::permission::{AssertInput, PermissionError as CoreError, Source};

pub struct CoreHost {
    pub app: Arc<App>,
    /// Skills visible to this session's location.
    pub skills: Arc<Vec<SkillInfo>>,
    /// MCP manager of the session's location.
    pub mcp: Option<Arc<oc_mcp::manager::McpManager>>,
    /// Plugin location key of the session (`shell.create.before`).
    pub location: Option<String>,
    /// The engine, for generation calls tools make at the session's location (`Generate.image`).
    pub engine: Option<std::sync::Weak<crate::runner::Engine>>,
    /// The background Code Mode job the tools run inside (`Job.BlockingParent`): their own waits don't hold the
    /// session.
    pub blocking_parent: Option<String>,
    /// `full_codemode` at the session's location: direct durable calls save their data (`session.tool.durable`).
    pub durable: bool,
    /// The calls run inside an automation's code.
    pub automation: bool,
    /// The paired machines and the session's cwd, while `machines` is on and the session is on this server's own
    /// Location; `None` keeps every path on this server.
    pub environments: Option<oc_tools::environment::Environments>,
    /// Whether the location the calls borrow has closed (a reload or shutdown): a new permission prompt is then
    /// cancelled, while allow and deny rules keep applying (2.6.4, #71748).
    pub location_closed: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// A session failure as a tool's cause: `Session.NotFoundError` has no message of its own, so the session shows the
/// tool's (2.6.7, #72674).
fn session_cause(error: crate::session::SessionError) -> String {
    match error {
        crate::session::SessionError::NotFound(_) => String::new(),
        error => error.to_string(),
    }
}

impl CoreHost {
    /// Injects instruction files not already in the session's history as one synthetic message: each a local path
    /// read here, or a file already read elsewhere (a paired machine's, `gpu:/work/AGENTS.md`) with its content.
    fn inject_instructions(&self, session_id: &str, paths: Vec<(String, Option<String>)>) -> Result<(), String> {
        let session = self.app.sessions.get(session_id).map_err(|e| e.to_string())?;
        // Dedupe against paths already loaded into current history.
        let loaded: Vec<String> = self
            .app
            .db
            .session_messages(session_id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter_map(|(_, m)| match m {
                oc_schema::Message::Synthetic { metadata: Some(meta), .. } => meta
                    .get("instruction")
                    .and_then(|i| i.get("paths"))
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|p| p.as_str().map(str::to_string)).collect::<Vec<_>>()),
                _ => None,
            })
            .flatten()
            .collect();
        let files: Vec<crate::instructions::File> = paths
            .into_iter()
            .filter(|(p, _)| !loaded.contains(p))
            .filter_map(|(p, content)| match content {
                Some(content) => Some(crate::instructions::File { path: p, content }),
                None => std::fs::read_to_string(&p).ok().map(|content| crate::instructions::File { path: p, content }),
            })
            .collect();
        if files.is_empty() {
            return Ok(());
        }
        let project = crate::project::get(&self.app.bus, &session.project_id)
            .ok()
            .flatten()
            .and_then(|p| p.get("canonical").and_then(Value::as_str).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(&session.location.directory));
        let (text, description, metadata) = crate::discovery::nested_synthetic(&files, &project);
        self.app
            .bus
            .commit_one(oc_schema::event::SessionEvent::Synthetic {
                session_id: session_id.into(),
                text,
                description: Some(description),
                metadata: metadata.as_object().cloned(),
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The MCP skills of the session's Location, while `mcp_skills` is on.
    fn mcp_skills(&self) -> Option<Arc<crate::mcp_skills::McpSkills>> {
        crate::mcp_skills::active(&self.app.plugins, self.location.as_deref()?)
    }
}

/// A registered skill as tools see it.
pub fn skill_info(skill: &oc_config::sources::Skill) -> SkillInfo {
    SkillInfo {
        id: skill.id.clone(),
        name: skill.name.clone(),
        description: skill.description.clone(),
        path: skill.path.clone(),
        content: skill.content.clone(),
        files: skill.files.clone(),
        origin: skill.origin.as_ref().map(|o| SkillOrigin { server: o.server.clone(), version: o.version.clone() }),
    }
}

#[async_trait]
impl ToolHost for CoreHost {
    async fn tool_durable(&self, session_id: &str, message_id: &str, call_id: &str, data: Value) {
        if !self.durable {
            return;
        }
        let event = oc_schema::event::SessionEvent::ToolDurable {
            session_id: session_id.into(),
            assistant_message_id: message_id.into(),
            id: call_id.into(),
            data,
        };
        if let Err(error) = self.app.bus.commit_one(event) {
            tracing::warn!(sessionID = session_id, callID = call_id, error = %error, "failed to save a durable call's data");
        }
    }

    fn automation(&self) -> bool {
        self.automation
    }

    fn websearch(&self) -> Option<Arc<oc_tools::websearch::WebSearch>> {
        self.app.plugins.websearch_for(self.location.as_deref()?)
    }

    async fn check_permission(&self, r: PermissionRequest) -> Result<(), PermissionError> {
        let input = AssertInput {
            id: None,
            session_id: r.session_id,
            action: r.action,
            resources: r.resources,
            save: r.save,
            metadata: r.metadata,
            source: Some(Source { kind: "tool".into(), message_id: r.source.message_id, id: r.source.call_id }),
            agent: r.agent,
            location: self.location.clone(),
        };
        self.app.permissions.assert_not_denied(input).await.map_err(|e| match e {
            CoreError::Declined => PermissionError::Declined,
            CoreError::Cancelled => PermissionError::LocationClosed,
            CoreError::Corrected { feedback } => PermissionError::Corrected { feedback },
            blocked @ CoreError::Blocked { .. } => PermissionError::Blocked { message: blocked.to_string() },
        })
    }

    async fn permission_rules(&self, session_id: &str, agent: &str) -> Vec<oc_schema::types::PermissionRule> {
        self.app.permissions.configured_rules(session_id, Some(agent), self.location.as_deref()).await
    }

    async fn permission_allows(&self, r: PermissionRequest) -> bool {
        let input = AssertInput {
            id: None,
            session_id: r.session_id,
            action: r.action,
            resources: r.resources,
            save: r.save,
            metadata: r.metadata,
            source: Some(Source { kind: "tool".into(), message_id: r.source.message_id, id: r.source.call_id }),
            agent: r.agent,
            location: self.location.clone(),
        };
        self.app.permissions.allows(input).await
    }

    async fn ask_permission(&self, r: PermissionRequest) -> Result<(), PermissionError> {
        let input = AssertInput {
            id: None,
            session_id: r.session_id,
            action: r.action,
            resources: r.resources,
            save: r.save,
            metadata: r.metadata,
            source: Some(Source { kind: "tool".into(), message_id: r.source.message_id, id: r.source.call_id }),
            agent: r.agent,
            location: self.location.clone(),
        };
        // A running step still borrows its location after a reload: only a new prompt needs the location open.
        let location_closed = self.location_closed.clone();
        let closed = move || location_closed.as_ref().is_some_and(|closed| closed());
        self.app.permissions.assert_at(input, &closed).await.map_err(|e| match e {
            CoreError::Declined => PermissionError::Declined,
            CoreError::Cancelled => PermissionError::LocationClosed,
            CoreError::Corrected { feedback } => PermissionError::Corrected { feedback },
            blocked @ CoreError::Blocked { .. } => PermissionError::Blocked { message: blocked.to_string() },
        })
    }

    async fn ask_form(&self, request: FormRequest) -> Result<FormResponse, String> {
        let input = serde_json::json!({
            "sessionID": request.session_id,
            "title": request.title,
            "metadata": request.metadata,
            "fields": request.fields,
        });
        match self.app.forms.ask(&input).await.map_err(|e| e.to_string())? {
            crate::form::State::Answered(a) => Ok(FormResponse::Answered(a)),
            crate::form::State::Cancelled(message) => Ok(FormResponse::Cancelled { message }),
            crate::form::State::Pending => Ok(FormResponse::Cancelled { message: None }),
        }
    }

    async fn load_instructions(&self, session_id: &str, paths: Vec<PathBuf>) -> Result<(), String> {
        self.inject_instructions(session_id, paths.into_iter().map(|p| (p.display().to_string(), None)).collect())
    }

    async fn load_instruction_files(&self, session_id: &str, files: Vec<(String, String)>) -> Result<(), String> {
        self.inject_instructions(session_id, files.into_iter().map(|(path, content)| (path, Some(content))).collect())
    }

    fn environments(&self) -> Option<oc_tools::environment::Environments> {
        self.environments.clone()
    }

    /// `SessionCwd.write`: kept in the session's metadata under `$opencode_experimental_cwd`.
    async fn set_cwd(&self, session_id: &str, cwd: Option<oc_tools::environment::Place>) -> Result<(), String> {
        self.app.db.session_cwd_set(session_id, cwd.map(|c| c.to_json()).as_ref()).map_err(|e| e.to_string())
    }

    async fn get_skill(&self, id: &str) -> Result<Option<SkillInfo>, String> {
        Ok(self.skills.iter().find(|s| s.id == id).cloned())
    }

    async fn list_skills(&self) -> Result<Vec<SkillInfo>, String> {
        Ok(self.skills.as_ref().clone())
    }

    /// `Skill.resolve`: a listed skill, or an MCP skill named by `<server>:<SKILL.md uri>` that its server confirms.
    async fn resolve_skill(&self, id: &str) -> Result<Option<SkillInfo>, String> {
        if let Some(known) = self.skills.iter().find(|s| s.id == id) {
            return Ok(Some(known.clone()));
        }
        let Some(mcp) = self.mcp_skills() else { return Ok(None) };
        let taken = |id: &str| self.skills.iter().any(|s| s.origin.is_none() && s.id == id);
        let Some(found) = mcp.resolve(id, &taken).await.map_err(|e| e.to_string())? else { return Ok(None) };
        // The policy plugin runs after `opencode.mcp.skill`, so a skill it denies isn't registered.
        let key = self.location.as_deref().unwrap_or_default();
        if !crate::policy::skill_allowed(&self.app.plugins.policies_at(key), &found) {
            return Ok(None);
        }
        Ok(mcp.skill(&found).map(|s| skill_info(&s)))
    }

    async fn skill_instructions(&self, skill: &SkillInfo) -> Result<String, String> {
        match (&skill.origin, self.mcp_skills()) {
            (Some(_), Some(mcp)) if skill.content.is_empty() => Ok(skill.introduce(mcp.content(&skill.id).await.map_err(|e| e.to_string())?)),
            _ => Ok(skill.introduce(skill.content.clone())),
        }
    }

    async fn skill_file(&self, skill: &SkillInfo, file: &str) -> Result<Vec<u8>, SkillFileError> {
        let Some(mcp) = skill.origin.as_ref().and(self.mcp_skills()) else {
            if file == "SKILL.md" {
                return Ok(skill.content.clone().into_bytes());
            }
            return skill.files.iter().find(|(path, _)| path == file).map(|(_, text)| text.clone().into_bytes()).ok_or(SkillFileError::NotFound);
        };
        mcp.read_file(&skill.id, file).await.map_err(|error| match error {
            crate::mcp_skills::ReadError::Load(error) => SkillFileError::Load(error.to_string()),
            _ => SkillFileError::NotFound,
        })
    }

    async fn mcp_servers(&self) -> Result<Vec<String>, String> {
        Ok(self.mcp.as_ref().map(|m| m.servers().into_iter().map(|s| s.name).collect()).unwrap_or_default())
    }

    async fn mcp_resource_catalog(&self) -> Result<Value, String> {
        let Some(m) = &self.mcp else { return Err(unsupported("MCP")) };
        serde_json::to_value(m.resource_catalog().await).map_err(|e| e.to_string())
    }

    async fn mcp_resources(&self, server: &str) -> Result<Value, String> {
        let Some(m) = &self.mcp else { return Err(unsupported("MCP")) };
        let r = m.resources(server).await.map_err(|e| e.to_string())?;
        serde_json::to_value(r).map_err(|e| e.to_string())
    }

    async fn mcp_read_resource(&self, server: &str, uri: &str) -> Result<Option<Value>, String> {
        let Some(m) = &self.mcp else { return Err(unsupported("MCP")) };
        let r = m.read_resource(server, uri).await.map_err(|e| e.to_string())?;
        Ok(r.map(|r| serde_json::to_value(r).unwrap_or(Value::Null)))
    }

    async fn mcp_call_tool(&self, server: &str, name: &str, args: Value, session_id: &str) -> Result<McpCallResult, McpCallError> {
        let Some(m) = &self.mcp else { return Err(McpCallError::Other(unsupported("MCP"))) };
        match m.call_tool(server, name, Some(args), Some(session_id)).await {
            Ok(r) => Ok(McpCallResult {
                content: r
                    .content
                    .into_iter()
                    .map(|c| match c {
                        oc_mcp::types::CallToolContent::Text { text } => McpContent::Text(text),
                        oc_mcp::types::CallToolContent::Media { data, mime_type, uri } => McpContent::Data { data, mime: mime_type, uri },
                    })
                    .collect(),
                structured: r.structured,
                is_error: r.is_error,
                blocks: r.blocks,
                meta: r.meta,
            }),
            Err(oc_mcp::manager::ManagerError::NotFound(s)) => Err(McpCallError::NotFound { server: s }),
            Err(oc_mcp::manager::ManagerError::ToolCall { message, .. }) => Err(McpCallError::ToolCall { message }),
            Err(e) => Err(McpCallError::Other(e.to_string())),
        }
    }

    async fn session_get(&self, session_id: &str) -> Result<SessionSummary, String> {
        let s = self.app.sessions.get(session_id).map_err(session_cause)?;
        Ok(SessionSummary { id: s.id, parent_id: s.parent_id, agent: s.agent, model: s.model, directory: s.location.directory })
    }

    async fn session_create(
        &self,
        parent_id: &str,
        title: &str,
        agent: &str,
        model: Option<ModelRef>,
    ) -> Result<SessionSummary, String> {
        let s = self
            .app
            .sessions
            .create(crate::session::CreateInput {
                parent_id: Some(parent_id.into()),
                title: Some(title.into()),
                agent: Some(agent.into()),
                model,
                ..Default::default()
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(SessionSummary { id: s.id, parent_id: s.parent_id, agent: s.agent, model: s.model, directory: s.location.directory })
    }

    async fn session_switch_agent(&self, session_id: &str, agent: &str) -> Result<(), String> {
        self.app.sessions.switch_agent(session_id, agent).map_err(|e| e.to_string())
    }

    async fn session_switch_model(&self, session_id: &str, model: ModelRef) -> Result<(), String> {
        self.app.sessions.switch_model(session_id, model).map_err(|e| e.to_string())
    }

    async fn session_prompt(&self, session_id: &str, text: &str, resume: Option<bool>) -> Result<(), String> {
        // `SessionPrompt.prepare`'s `session.prompt` hook of the browser plugin: a subagent's session drops the grant it
        // copied from its parent.
        if let Some(key) = self.app.plugins.session_key(session_id)
            && self.app.plugins.builtin_enabled(&key, crate::browser::PLUGIN_ID)
        {
            self.app.plugins.browsers.prompted(session_id);
        }
        self.app
            .sessions
            .prompt(session_id, crate::session::PromptInput { text: text.into(), resume, ..Default::default() })
            .await
            .map_err(|e| e.to_string())?;
        if resume != Some(false) {
            if let Some(c) = self.app.coordinator.get() {
                c.poke(session_id);
            }
        }
        Ok(())
    }

    async fn session_interrupt(&self, session_id: &str) -> Result<(), String> {
        self.app.stop_execution(session_id, crate::coordinator::Reason::User).await;
        Ok(())
    }

    async fn session_rename(&self, session_id: &str, title: &str) -> Result<(), String> {
        self.app.sessions.rename(session_id, title).map_err(session_cause)
    }

    async fn session_move(&self, session_id: &str, directory: &str) -> Result<(), String> {
        let Some(mover) = self.app.session_mover.get() else { return Err("Session moves are not available".into()) };
        mover(session_id.to_string(), directory.to_string()).await
    }

    async fn session_synthetic(&self, m: SyntheticMessage) -> Result<(), String> {
        let admit = self.app.sessions.synthetic(&m.session_id, m.id, m.text, Some(m.description), Some(m.metadata), None, true);
        let admitted = if m.unlocated { crate::bus::without_location_async(admit).await } else { admit.await };
        admitted.map_err(|e| e.to_string())?;
        if self.app.sessions.pokeable(&m.session_id)
            && let Some(c) = self.app.coordinator.get()
        {
            c.poke(&m.session_id);
        }
        Ok(())
    }

    async fn job_start(&self, start: JobStart) -> Result<JobInfo, String> {
        let metadata_session = start.metadata.get("sessionID").and_then(|v| v.as_str()).map(str::to_string);
        Ok(self.app.jobs.start_with(start.id, start.kind, start.title, metadata_session, start.recovery, start.run))
    }

    async fn job_block(&self, id: &str, session_id: &str) -> Result<Option<JobBlockResult>, String> {
        Ok(self.app.jobs.block_under(id, session_id, self.blocking_parent.as_deref()).await)
    }

    async fn job_background(&self, id: &str) -> Result<Option<JobInfo>, String> {
        Ok(self.app.jobs.background(id))
    }

    async fn job_wait(&self, id: &str) -> Result<Option<JobInfo>, String> {
        Ok(self.app.jobs.wait(id).await)
    }

    async fn job_cancel(&self, id: &str) -> Result<(), String> {
        self.app.jobs.cancel(id);
        Ok(())
    }

    fn open_worker(&self, session_id: &str) -> bool {
        crate::codemode_agents::is_open_worker(session_id)
    }

    async fn notices_dropped(&self, session_id: &str, worker: bool) -> bool {
        crate::codemode_agents::is_stopping(session_id)
            || (worker && !crate::codemode_agents::is_open_worker(session_id))
            || self.app.sessions.get(session_id).is_ok_and(|s| crate::codemode_agents::is_closed_worker(&s.id, s.metadata.as_ref()))
    }

    async fn job_complete_background(&self, notification_id: &str) -> Result<(), String> {
        self.app.jobs.complete_background(notification_id);
        Ok(())
    }

    async fn subagent_job_start(&self, recovery: JobRecovery) -> Result<(), String> {
        if !matches!(recovery, JobRecovery::Subagent { .. }) {
            return Err("not a subagent".into());
        }
        crate::job::start_subagent(&self.app, recovery, None, false);
        Ok(())
    }

    async fn subagent_running(&self, session_id: &str) -> bool {
        self.app.coordinator.get().is_some_and(|c| c.is_active(session_id))
            || self.app.jobs.get(session_id).is_some_and(|j| j.status == JobStatus::Running)
    }

    async fn session_environment(&self, session_id: &str) -> Option<std::collections::HashMap<String, String>> {
        self.app.environments.lock().get(session_id).cloned()
    }

    async fn shell_create_before(&self, invocation: &mut ShellInvocation) -> Result<(), String> {
        match &self.location {
            Some(key) => self.app.plugins.shell_before(key, invocation).await,
            None => Ok(()),
        }
    }

    async fn worktree_create(&self, project_id: &str, name: &str) -> Result<Value, String> {
        let strategies = crate::worktree::strategies(&self.app.plugins, &self.app.bus, project_id).await;
        let dir = crate::worktree::create(&self.app.bus, &self.app.global, project_id, None, None, None, Some(name), None, &strategies)
            .await
            .map_err(|e| e.to_string())?;
        Ok(serde_json::json!({"directory": dir.display().to_string()}))
    }

    async fn worktree_list(&self, project_id: &str) -> Result<Value, String> {
        crate::worktree::list(&self.app.bus, project_id).map(Value::Array).map_err(|e| e.to_string())
    }

    async fn worktree_refresh(&self, project_id: &str) -> Result<(), String> {
        let strategies = crate::worktree::strategies(&self.app.plugins, &self.app.bus, project_id).await;
        crate::worktree::refresh(&self.app.bus, project_id, &strategies).await.map_err(|e| e.to_string())
    }

    async fn worktree_remove(&self, project_id: &str, directory: &str, force: bool) -> Result<(), WorktreeRemoveError> {
        let strategies = crate::worktree::strategies(&self.app.plugins, &self.app.bus, project_id).await;
        crate::worktree::remove(&self.app.bus, project_id, directory, force, &strategies).await.map_err(|e| match e {
            crate::worktree::WorktreeError::InvalidDirectory(_) => WorktreeRemoveError::InvalidDirectory,
            crate::worktree::WorktreeError::Git { force_required: Some(true), .. } => WorktreeRemoveError::ForceRequired,
            other => WorktreeRemoveError::Other(other.to_string()),
        })
    }

    async fn models_available(&self) -> Result<Vec<ModelSummary>, String> {
        let catalog = self.location.as_deref().and_then(|key| self.app.plugins.catalog(key)).ok_or("models are unavailable")?;
        Ok(catalog.available_models().into_iter().map(model_summary).collect())
    }

    async fn models_list(&self, types: &[String]) -> Result<Vec<ModelSummary>, String> {
        let catalog = self.location.as_deref().and_then(|key| self.app.plugins.catalog(key)).ok_or("models are unavailable")?;
        Ok(catalog.available_models_of(types).into_iter().map(model_summary).collect())
    }

    async fn generate_image(&self, request: Value) -> Result<Value, String> {
        let engine = self.engine.as_ref().and_then(std::sync::Weak::upgrade).ok_or("image generation is unavailable")?;
        let key = self.location.clone().ok_or("image generation is unavailable")?;
        engine.generate_image(&key, &request).await.map_err(|e| e.to_string())
    }

    async fn generate_decisions(&self, request: Value) -> Result<Value, String> {
        let engine = self.engine.as_ref().and_then(std::sync::Weak::upgrade).ok_or("decisions are unavailable")?;
        let key = self.location.clone().ok_or("decisions are unavailable")?;
        engine.generate_decisions(&key, &request).await.map_err(|e| e.to_string())
    }

    async fn video_start(&self, session_id: &str, request: Value, name: Option<String>) -> Result<String, String> {
        let engine = self.engine.as_ref().and_then(std::sync::Weak::upgrade).ok_or("video generation is unavailable")?;
        let location = self.app.sessions.get(session_id).map_err(|e| e.to_string())?.location;
        let input = crate::video::tool_input(&request).map_err(|e| e.to_string())?;
        let label = crate::video::Label { session_id: Some(session_id.to_string()), name };
        engine.videos.start(input, Some(location), label).await.map_err(|e| e.to_string())
    }

    async fn video_track(&self, track: oc_tools::host::VideoTrack) -> Result<(), String> {
        let engine = self.engine.as_ref().and_then(std::sync::Weak::upgrade).ok_or("video generation is unavailable")?;
        engine.track_video(track);
        Ok(())
    }

    async fn providers_list(&self) -> Result<Vec<ProviderSummary>, String> {
        let catalog = self.location.as_deref().and_then(|key| self.app.plugins.catalog(key)).ok_or("providers are unavailable")?;
        Ok(catalog.available_providers().into_iter().map(|p| ProviderSummary { id: p.id.clone(), name: p.name.clone() }).collect())
    }

    async fn agent_resolve(&self, name: &str) -> Result<Option<AgentSummary>, String> {
        let agents = self.app.agents.read();
        Ok(agents.at(self.location.as_deref().unwrap_or_default()).and_then(|agents| agents.items.get(name)).map(|a| AgentSummary {
            id: a.id.clone(),
            name: a.name.clone(),
            mode: serde_json::to_value(a.mode).unwrap().as_str().unwrap_or("primary").to_string(),
            hidden: a.hidden,
            description: a.description.clone(),
            model: a.model.clone(),
        }))
    }
}

/// A catalog model as the `opencode_models` tool lists it.
fn model_summary(model: &oc_ai::catalog::ModelInfo) -> ModelSummary {
    ModelSummary {
        provider_id: model.provider_id.clone(),
        id: model.id.clone(),
        name: model.name.clone(),
        family: model.family.clone(),
        released: model.time.released,
        variants: model.variants.iter().map(|v| v.id.clone()).collect(),
        cost: serde_json::to_value(&model.cost).unwrap_or(Value::Array(vec![])),
        status: serde_json::to_value(model.status).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "active".into()),
        input: model.capabilities.input.clone(),
    }
}
