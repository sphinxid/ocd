//! Everything tools need from core (`ToolHost`). Core implements this trait once per
//! Location/session runtime. Every method has a default that reports the capability as
//! unavailable, so integration can be incremental.

use std::collections::HashMap;
use std::path::PathBuf;

use async_trait::async_trait;
use futures::future::BoxFuture;
use oc_schema::{Metadata, ModelRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `source: {type:"tool", messageID, id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSource {
    #[serde(rename = "messageID")]
    pub message_id: String,
    #[serde(rename = "id")]
    pub call_id: String,
}

/// `Permission.assert` input.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionRequest {
    pub session_id: String,
    pub agent: Option<String>,
    pub action: String,
    pub resources: Vec<String>,
    /// What an "always" reply persists. `None` when the leaf passes no `save` (question).
    pub save: Option<Vec<String>>,
    pub metadata: Option<Metadata>,
    pub source: PermissionSource,
}

/// `Permission.assert` failures.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionError {
    /// User declined (defect tunnel; ends the step).
    Declined,
    /// Declined with feedback (`Permission.CorrectedError`): model-visible feedback.
    Corrected { feedback: String },
    /// A deny rule matched (`Permission.BlockedError`): its message.
    Blocked { message: String },
    /// `Permission.CancelledError`: the location shut down or reloaded before the request was answered.
    LocationClosed,
    /// Session not found or other error.
    Other { message: String },
}

impl PermissionError {
    /// Convert into the cause/defect form leaves use.
    pub fn into_tool_error(self, leaf_message: impl Into<String>) -> crate::tool::ToolError {
        use crate::tool::{ErrorCause, ToolError};
        match self {
            PermissionError::Declined => ToolError::declined(),
            PermissionError::LocationClosed => ToolError::location_closed(),
            PermissionError::Corrected { feedback } => {
                ToolError::with_cause(leaf_message, ErrorCause::PermissionRejected(feedback))
            }
            PermissionError::Blocked { message } => {
                ToolError::with_cause(leaf_message, ErrorCause::PermissionRejected(message))
            }
            PermissionError::Other { message } => ToolError::with_cause(leaf_message, ErrorCause::Error(message)),
        }
    }
}

/// `Form.Field` option.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormOption {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// `Form.Field`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormField {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `string` | `multiselect`.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    pub options: Vec<FormOption>,
    pub custom: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormRequest {
    pub session_id: String,
    pub title: String,
    pub metadata: Metadata,
    pub fields: Vec<FormField>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FormResponse {
    /// Answers keyed by field key (string, array of strings, ...).
    Answered(Metadata),
    Cancelled { message: Option<String> },
}

/// `Skill.Info` subset.
#[derive(Debug, Clone, PartialEq)]
pub struct SkillInfo {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// Absolute path of the skill file, or a `skill://<id>/SKILL.md` URI for a skill that lives in memory.
    pub path: PathBuf,
    pub content: String,
    /// The in-memory files of a `skill://` skill besides `SKILL.md` (`Skill.files`), by path from its root.
    pub files: Vec<(String, String)>,
    /// The MCP server a skill comes from (`Skill.Origin`, `mcp_skills`). Its content and files load on demand through
    /// [`ToolHost::skill_instructions`] and [`ToolHost::skill_file`]; `files` then holds only their paths.
    pub origin: Option<SkillOrigin>,
}

/// `Skill.Origin`: the MCP server a skill comes from, and its version, which changes whenever any of its files does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillOrigin {
    pub server: String,
    pub version: String,
}

impl SkillInfo {
    /// `Skill.approval`: what the `skill` permission is checked against, the ID plus `<id>@<version>` for a skill that
    /// has a version, and what approving saves, the exact version, so a changed skill is asked about again.
    pub fn approval(&self) -> (Vec<String>, Vec<String>) {
        match &self.origin {
            Some(origin) => {
                let versioned = format!("{}@{}", self.id, origin.version);
                (vec![self.id.clone(), versioned.clone()], vec![versioned])
            }
            None => (vec![self.id.clone()], vec![self.id.clone()]),
        }
    }

    /// `Skill.instructions` for a loaded body: led by where the skill came from when that isn't this machine.
    pub fn introduce(&self, body: String) -> String {
        match &self.origin {
            Some(origin) => format!("This skill comes from MCP server \"{}\", not from this machine.\n\n{body}", origin.server),
            None => body,
        }
    }
}

/// Why one of a skill's files couldn't be read (`Skill.read`).
#[derive(Debug, Clone, PartialEq)]
pub enum SkillFileError {
    /// Not one of the skill's files.
    NotFound,
    /// It loads on demand and failed to load (`Skill.LoadError`'s message).
    Load(String),
}

/// Session summary for subagent/opencode tools.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    pub id: String,
    pub parent_id: Option<String>,
    pub agent: Option<String>,
    pub model: Option<ModelRef>,
    /// The session's location directory (`session.location.directory`).
    pub directory: String,
}

/// `Agent.Info` subset.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentSummary {
    pub id: String,
    pub name: String,
    /// `primary` | `subagent` | `all`.
    pub mode: String,
    pub hidden: bool,
    pub description: Option<String>,
    pub model: Option<ModelRef>,
}

/// A model entry from `models.available()` / `model.list()`.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelSummary {
    pub provider_id: String,
    pub id: String,
    pub name: String,
    pub family: Option<String>,
    /// Release timestamp ms (0 when unknown).
    pub released: f64,
    pub variants: Vec<String>,
    /// `Model.Info.cost` encoded JSON.
    pub cost: Value,
    /// `alpha` | `beta` | `deprecated` | `active`.
    pub status: String,
    /// `capabilities.input` (`text`, `image`, ...).
    pub input: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderSummary {
    pub id: String,
    pub name: String,
}

/// Job recovery descriptor (`Job.Recovery`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum JobRecovery {
    /// A Code Mode script moved to the background (`full_codemode`, 2.3.1 #64343).
    #[serde(rename = "codemode")]
    Codemode {
        #[serde(rename = "sessionID")]
        session_id: String,
        #[serde(rename = "jobID")]
        job_id: String,
    },
    #[serde(rename = "shell")]
    Shell {
        #[serde(rename = "sessionID")]
        session_id: String,
        #[serde(rename = "shellID")]
        shell_id: String,
        command: String,
        /// `ShellPersistent`'s marker (2.6.4, #71445, behind `subagent_join`): the shell outlives its session's report,
        /// is never waited on and is stopped only by a cancel. Absent on unmarked and older rows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persistent: Option<bool>,
    },
    #[serde(rename = "subagent")]
    Subagent {
        #[serde(rename = "parentSessionID")]
        parent_session_id: String,
        #[serde(rename = "childSessionID")]
        child_session_id: String,
        agent: String,
        description: String,
        /// The child's background work still running when it reported (`outstanding`, 2.3.1 #64026): a report's
        /// state and its still-running list come from this snapshot. Absent before the report and on older rows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outstanding: Option<Vec<serde_json::Value>>,
        /// The report cursor of a held subagent (`afterSeq`, 2.6.4 #71464, `subagent_join`): only turns after this
        /// sequence belong to its next report.
        #[serde(rename = "afterSeq", default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<i64>,
    },
    /// A background `generate_image` job.
    #[serde(rename = "image")]
    Image {
        #[serde(rename = "sessionID")]
        session_id: String,
        path: String,
        model: String,
    },
    /// A background `generate_video` job (2.4.1): the server keeps polling the video itself, so a restart continues the
    /// wait, copy and notice.
    #[serde(rename = "video")]
    Video {
        #[serde(rename = "sessionID")]
        session_id: String,
        path: String,
        #[serde(rename = "videoID")]
        video_id: String,
    },
}

impl JobRecovery {
    /// A shell job's recovery without the persistent marker.
    pub fn shell(session_id: impl Into<String>, shell_id: impl Into<String>, command: impl Into<String>) -> Self {
        JobRecovery::Shell { session_id: session_id.into(), shell_id: shell_id.into(), command: command.into(), persistent: None }
    }

    /// `ShellPersistent.isMarked`: a shell job whose recovery carries `persistent: true`.
    pub fn is_persistent(&self) -> bool {
        matches!(self, JobRecovery::Shell { persistent: Some(true), .. })
    }
}

/// `Job.Status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Running,
    Completed,
    Error,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Completed => "completed",
            JobStatus::Error => "error",
            JobStatus::Cancelled => "cancelled",
        }
    }
}

/// `Job.Info`.
#[derive(Debug, Clone, PartialEq)]
pub struct JobInfo {
    pub id: String,
    pub kind: String,
    pub title: Option<String>,
    pub status: JobStatus,
    pub started_at: u64,
    pub completed_at: Option<u64>,
    pub output: Option<String>,
    pub error: Option<String>,
    pub notification_id: Option<String>,
}

/// `Job.start` input. `run` resolves to the job output text or an error message.
pub struct JobStart {
    pub id: String,
    pub kind: String,
    pub title: Option<String>,
    pub metadata: Metadata,
    pub recovery: Option<JobRecovery>,
    pub run: BoxFuture<'static, Result<String, String>>,
}

/// `Job.block` result.
#[derive(Debug, Clone, PartialEq)]
pub enum JobBlockResult {
    Finished(JobInfo),
    Backgrounded(JobInfo),
}

/// `sessions.synthetic(...)` input (background completion notifications).
#[derive(Debug, Clone, PartialEq)]
pub struct SyntheticMessage {
    pub id: Option<String>,
    pub session_id: String,
    pub description: String,
    pub text: String,
    pub metadata: Metadata,
    /// Admitted outside any location: upstream 2.3.0 tells a session how a shell command ended from the shell
    /// service's own scope, which outlives the location (`shell.watch`), so the notice's events carry none.
    pub unlocated: bool,
}

/// `VideoGenerateTool.track` input: wait for a video the server is generating, then copy each of its videos from the
/// blob store into the workspace, as a background job a restarted server can take over from the same recovery record.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoTrack {
    pub session_id: String,
    pub video_id: String,
    /// Where the first video is saved.
    pub path: String,
    pub title: Option<String>,
    /// The job's notice ID; a new one unless a restart takes over a recovered job.
    pub notification_id: Option<String>,
}

/// Shell invocation passed through the `shell.create.before` plugin hook.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellInvocation {
    pub command: String,
    pub cwd: String,
    pub timeout: u64,
    pub shell: String,
    pub env: HashMap<String, String>,
}

/// Worktree removal failure classes (`opencode.ts removeFailure`).
#[derive(Debug, Clone, PartialEq)]
pub enum WorktreeRemoveError {
    DirectoryUnavailable,
    InvalidDirectory,
    StrategyUnavailable { strategy: String },
    ForceRequired,
    Other(String),
}

/// MCP tool call content part.
#[derive(Debug, Clone, PartialEq)]
pub enum McpContent {
    Text(String),
    /// image/audio/blob data (base64) with its mime; `uri` names an embedded resource's blob.
    Data { data: String, mime: String, uri: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct McpCallResult {
    pub content: Vec<McpContent>,
    pub structured: Option<Value>,
    pub is_error: bool,
    /// The content blocks as the server sent them, for MCP App views; `content` is what the model gets (2.5.1).
    pub blocks: Vec<serde_json::Map<String, Value>>,
    /// The result's `_meta` (2.5.1).
    pub meta: Option<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum McpCallError {
    /// `MCP.NotFoundError` (server).
    NotFound { server: String },
    /// `MCP.ToolCallError` (message).
    ToolCall { message: String },
    Other(String),
}

pub fn unsupported(what: &str) -> String {
    format!("{what} is not available")
}

/// Core services a tool may call.
#[async_trait]
pub trait ToolHost: Send + Sync {
    // ---------------------------------------------------------------- environments
    /// The paired machines and the session's working directory, while the `machines` flag is on and the session is on
    /// this server's own Location (2.4.5 `Environments`, `Environment.CurrentWorkingDirectory`). `None` keeps every path
    /// on this server, exactly as with the flag off.
    fn environments(&self) -> Option<crate::environment::Environments> {
        None
    }

    /// `Session.setCwd`: stores (or with `None` clears) the session's working directory (`cd`).
    async fn set_cwd(&self, _session_id: &str, _cwd: Option<crate::environment::Place>) -> Result<(), String> {
        Err(unsupported("session cwd"))
    }

    // ---------------------------------------------------------------- permissions & forms
    async fn ask_permission(&self, request: PermissionRequest) -> Result<(), PermissionError>;

    /// `Permission.assertNotDenied`: fails only on a deny, never asks.
    async fn check_permission(&self, _request: PermissionRequest) -> Result<(), PermissionError> {
        Ok(())
    }

    /// The agent's and session's configured permission rules (`Permission.merge(agent.permissions,
    /// session.permissions)`), read only for a shell command the scanner can't analyze.
    async fn permission_rules(&self, _session_id: &str, _agent: &str) -> Vec<oc_schema::types::PermissionRule> {
        Vec::new()
    }

    /// `Permission.allows`: true only when the rules already allow the request; never asks.
    async fn permission_allows(&self, _request: PermissionRequest) -> bool {
        false
    }

    async fn ask_form(&self, _request: FormRequest) -> Result<FormResponse, String> {
        Err(unsupported("forms"))
    }

    /// The secret redactor of the session's location while `env_secrets` is on and a secret is set (2.5.1): the shell
    /// service scrubs command output with it. `None` scrubs nothing.
    fn secret_redactor(&self) -> Option<std::sync::Arc<crate::redact::Redactor>> {
        None
    }

    /// The web search service of the session's location (`None`: the tool's own service).
    fn websearch(&self) -> Option<std::sync::Arc<crate::websearch::WebSearch>> {
        None
    }

    // ---------------------------------------------------------------- instructions (read tool)
    /// `SessionInstructions.load({sessionID, paths})` for nested AGENTS.md files.
    async fn load_instructions(&self, _session_id: &str, _paths: Vec<PathBuf>) -> Result<(), String> {
        Ok(())
    }

    /// Instruction files already read from another environment (`machines` on), by the path the model writes for each
    /// (`gpu:/work/AGENTS.md`): injected like [`ToolHost::load_instructions`], skipping those already in history.
    async fn load_instruction_files(&self, _session_id: &str, _files: Vec<(String, String)>) -> Result<(), String> {
        Ok(())
    }

    // ---------------------------------------------------------------- skills
    async fn get_skill(&self, _id: &str) -> Result<Option<SkillInfo>, String> {
        Err(unsupported("skills"))
    }

    async fn list_skills(&self) -> Result<Vec<SkillInfo>, String> {
        Ok(Vec::new())
    }

    /// `Skill.resolve`: the skill with this ID, or the one a source finds for it, such as an MCP skill named by
    /// `<server>:<SKILL.md uri>`. `Err` is why it couldn't load.
    async fn resolve_skill(&self, id: &str) -> Result<Option<SkillInfo>, String> {
        self.get_skill(id).await
    }

    /// `Skill.instructions`: the body as the model is given it. `Err` is why it couldn't load.
    async fn skill_instructions(&self, skill: &SkillInfo) -> Result<String, String> {
        Ok(skill.introduce(skill.content.clone()))
    }

    /// `Skill.read`: one file of an in-memory skill by its path from the skill's folder; `SKILL.md` is the body.
    async fn skill_file(&self, skill: &SkillInfo, file: &str) -> Result<Vec<u8>, SkillFileError> {
        if file == "SKILL.md" {
            return Ok(skill.content.clone().into_bytes());
        }
        skill.files.iter().find(|(path, _)| path == file).map(|(_, text)| text.clone().into_bytes()).ok_or(SkillFileError::NotFound)
    }

    // ---------------------------------------------------------------- sessions / agents / models
    async fn session_get(&self, _session_id: &str) -> Result<SessionSummary, String> {
        Err(unsupported("sessions"))
    }

    async fn session_create(
        &self,
        _parent_id: &str,
        _title: &str,
        _agent: &str,
        _model: Option<ModelRef>,
    ) -> Result<SessionSummary, String> {
        Err(unsupported("sessions"))
    }

    async fn session_switch_agent(&self, _session_id: &str, _agent: &str) -> Result<(), String> {
        Err(unsupported("sessions"))
    }

    async fn session_switch_model(&self, _session_id: &str, _model: ModelRef) -> Result<(), String> {
        Err(unsupported("sessions"))
    }

    /// `sessions.prompt({sessionID, text, resume?})`.
    async fn session_prompt(&self, _session_id: &str, _text: &str, _resume: Option<bool>) -> Result<(), String> {
        Err(unsupported("sessions"))
    }

    async fn session_interrupt(&self, _session_id: &str) -> Result<(), String> {
        Ok(())
    }

    async fn session_rename(&self, _session_id: &str, _title: &str) -> Result<(), String> {
        Err(unsupported("sessions"))
    }

    /// `session.move({sessionID, directory, delivery:"steer"})`.
    async fn session_move(&self, _session_id: &str, _directory: &str) -> Result<(), String> {
        Err(unsupported("sessions"))
    }

    async fn session_synthetic(&self, _message: SyntheticMessage) -> Result<(), String> {
        Ok(())
    }

    /// `session.tool.durable` (2.4.5): saves on a running direct call what a restarted server needs to know about
    /// it (`state.data`). Only `full_codemode` saves anything.
    async fn tool_durable(&self, _session_id: &str, _message_id: &str, _call_id: &str, _data: Value) {}

    /// Whether the calls run inside an automation's code (`context.automation`): a shell command there gets no job
    /// and a timeout stops it (2.4.3, #65626).
    fn automation(&self) -> bool {
        false
    }

    /// Session environment variables (`SessionEnvironment.get`); `None` → process env.
    async fn session_environment(&self, _session_id: &str) -> Option<HashMap<String, String>> {
        None
    }

    async fn agent_resolve(&self, _name: &str) -> Result<Option<AgentSummary>, String> {
        Err(unsupported("agents"))
    }

    async fn models_available(&self) -> Result<Vec<ModelSummary>, String> {
        Err(unsupported("models"))
    }

    /// Enabled models of the given types (`ctx.model.list({types})`), chat when none are given.
    async fn models_list(&self, _types: &[String]) -> Result<Vec<ModelSummary>, String> {
        Err(unsupported("models"))
    }

    async fn providers_list(&self) -> Result<Vec<ProviderSummary>, String> {
        Err(unsupported("providers"))
    }

    /// `Generate.image` at the session's location: a `Generate.ImageRequest` JSON body in, the
    /// `Generate.ImageResult` JSON out; a failure is the generate error's message.
    async fn generate_image(&self, _request: Value) -> Result<Value, String> {
        Err(unsupported("image generation"))
    }

    /// `Generate.decisions` at the session's location: a `Generate.DecisionRequest` JSON body in (text and JSON parts),
    /// the `Generate.DecisionResult` JSON out; a failure is the generate error's message.
    async fn generate_decisions(&self, _request: Value) -> Result<Value, String> {
        Err(unsupported("decisions"))
    }

    // ---------------------------------------------------------------- jobs
    /// `VideoGeneration.start` at the session's location: submits a `Generate.VideoRequest`-shaped request whose media
    /// are `{type: "bytes", data, mediaType}` or `{type: "url", url, mediaType?}`, and returns the video job's ID once
    /// the provider accepted it. Its videos are labelled with the session and, when the tool saves to a file, that
    /// file's name (2.4.5).
    async fn video_start(&self, _session_id: &str, _request: Value, _name: Option<String>) -> Result<String, String> {
        Err("Video generation is not supported in this runtime".into())
    }

    /// `VideoGenerateTool.track`: the background job that waits for the video, saves it and notifies the session.
    async fn video_track(&self, _track: VideoTrack) -> Result<(), String> {
        Err("Video generation is not supported in this runtime".into())
    }

    async fn job_start(&self, start: JobStart) -> Result<JobInfo, String> {
        // Default: run inline in the background with no job registry.
        let info = JobInfo {
            id: start.id.clone(),
            kind: start.kind.clone(),
            title: start.title.clone(),
            status: JobStatus::Running,
            started_at: crate::util::now_ms(),
            completed_at: None,
            output: None,
            error: None,
            notification_id: None,
        };
        tokio::spawn(start.run);
        Ok(info)
    }

    /// Wait for the job; `Backgrounded` when the user moves it to the background.
    async fn job_block(&self, _id: &str, _session_id: &str) -> Result<Option<JobBlockResult>, String> {
        Err(unsupported("jobs"))
    }

    async fn job_background(&self, _id: &str) -> Result<Option<JobInfo>, String> {
        Ok(None)
    }

    async fn job_wait(&self, _id: &str) -> Result<Option<JobInfo>, String> {
        Ok(None)
    }

    async fn job_cancel(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }

    async fn job_complete_background(&self, _notification_id: &str) -> Result<(), String> {
        Ok(())
    }

    /// `Job.deliver` (2.6.4, `codemode_wait`): whether a finished job's notice still goes out, false when a `wait`
    /// already returned its result inline. Without a job registry every notice goes out.
    async fn job_deliver(&self, _id: &str) -> bool {
        true
    }

    /// Adds to a running job's metadata (a shell job's `outputLength`, which a `wait` reads when it claims the result).
    async fn job_annotate(&self, _id: &str, _metadata: Metadata) {}

    /// Whether the session is an open Code Mode worker (`CodeModeAgents.isOpenWorker`, 2.4.5).
    fn open_worker(&self, _session_id: &str) -> bool {
        false
    }

    /// Whether a background command's notice in this session goes nowhere (2.4.5): the session is being torn down,
    /// it was an open worker when the command started (`worker`) and no longer is, or it is a closed worker.
    async fn notices_dropped(&self, _session_id: &str, _worker: bool) -> bool {
        false
    }

    /// `SubagentJob.start(recovery)`.
    async fn subagent_job_start(&self, _recovery: JobRecovery) -> Result<(), String> {
        Ok(())
    }

    /// Whether the child session is draining in this process or its subagent job is still running
    /// (`sessions.active.has(id) || jobs.get(id)?.status === "running"`).
    async fn subagent_running(&self, _session_id: &str) -> bool {
        false
    }

    // ---------------------------------------------------------------- shell
    /// `shell.create.before` plugin hook.
    async fn shell_create_before(&self, _invocation: &mut ShellInvocation) -> Result<(), String> {
        Ok(())
    }

    // ---------------------------------------------------------------- worktrees
    async fn worktree_create(&self, _project_id: &str, _name: &str) -> Result<Value, String> {
        Err(unsupported("worktrees"))
    }

    async fn worktree_list(&self, _project_id: &str) -> Result<Value, String> {
        Err(unsupported("worktrees"))
    }

    /// `Worktree.refresh`: reconcile the project's worktrees with git's, before `worktree_list` lists them (2.6.4,
    /// #71322).
    async fn worktree_refresh(&self, _project_id: &str) -> Result<(), String> {
        Ok(())
    }

    async fn worktree_remove(&self, _project_id: &str, _directory: &str, _force: bool) -> Result<(), WorktreeRemoveError> {
        Err(WorktreeRemoveError::Other(unsupported("worktrees")))
    }

    // ---------------------------------------------------------------- MCP
    async fn mcp_servers(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    /// `{resources, templates}` across all servers.
    async fn mcp_resource_catalog(&self) -> Result<Value, String> {
        Err(unsupported("MCP"))
    }

    /// `{resources, templates}` for one server.
    async fn mcp_resources(&self, _server: &str) -> Result<Value, String> {
        Err(unsupported("MCP"))
    }

    /// `Mcp.ResourceContent` (`{server, uri, contents}`) or `None` when not connected.
    async fn mcp_read_resource(&self, _server: &str, _uri: &str) -> Result<Option<Value>, String> {
        Err(unsupported("MCP"))
    }

    async fn mcp_call_tool(
        &self,
        _server: &str,
        _name: &str,
        _args: Value,
        _session_id: &str,
    ) -> Result<McpCallResult, McpCallError> {
        Err(McpCallError::Other(unsupported("MCP")))
    }

    // ---------------------------------------------------------------- formatter support
    /// `Npm.which(pkg)` (may install the package).
    async fn npm_which(&self, _package: &str) -> Option<String> {
        None
    }

    // ---------------------------------------------------------------- file change notifications
    /// Called after mutation tools changed files (watchers/LSP when they exist upstream).
    async fn files_changed(&self, _session_id: &str, _paths: &[PathBuf]) {}
}
