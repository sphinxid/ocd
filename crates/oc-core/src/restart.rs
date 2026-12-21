//! Restart recovery (`core/session/execution/restart.ts`, 2.3.0): resume sessions whose execution claim survived a
//! process exit, and settle background jobs that were pending at that time. Shell and image outcomes are admitted
//! first, then subagent rows: a finished row replays its formatted report, a running child only counts its restart
//! attempt. Wakes from replayed reports wait until every suspended session counted its attempt; directly driven
//! children resume like root sessions; recovered subagent jobs start last.
//!
//! Shell commands that survived the restart in the process daemon are taken back: a running shell job is watched
//! again (`ShellTool.reattach`), and a foreground shell call the previous server left unsettled is settled as moved
//! to the background (`settleBackgroundedCalls`). A shell job whose command is gone is reported cancelled.
//!
//! Code Mode (2.4.6): with `full_codemode`, a script a planned handoff saved (`codemode_runs`) is resumed by replay
//! (S16): a running script job, or a running execute call whose run has no job row, re-runs as a background job under
//! the run's ID, its call settled as still running, and its result arriving later as a notice. A script that can't be
//! resumed (nothing saved, another build's, or the flag off) is reported interrupted, its saved run discarded and its
//! running call failed with "Interrupted by server restart."; the commands such a call started are stopped. With
//! `full_codemode`, the interruption notice of a script that was still running wakes its idle owner unless the owner
//! is a Code Mode worker. Under `subagent_join` a resumed script's job starts only once surviving subagent jobs are
//! restored and rehydrated (2.6.4, #71470), its call still settled before any session continues its turn.

use std::collections::HashSet;
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};

use oc_schema::event::SessionEvent;
use oc_schema::message::{AssistantContent, ToolState};
use oc_schema::types::SessionError;
use oc_tools::host::{JobRecovery, JobStatus};

use crate::job::{parse_status, subagent_notice_with, SubagentNotice};
use crate::session::SessionError as Admission;
use crate::runner::Engine;

pub const DEFAULT_MAX_ATTEMPTS: i64 = 10;
pub const RESTART_TEXT: &str =
    "The server restarted while you were working. Continue from where you left off without repeating completed work.";
const RESUME_EXHAUSTED: &str = "Execution was interrupted repeatedly and will not be resumed automatically.";

const CODEMODE_INTERRUPTED: &str = "Interrupted by server restart.";

/// An execute call (`codeModeCall`): running with the run it saved, or completed with the job it moved to.
#[derive(Clone)]
struct CodeModeCall {
    message_id: String,
    call_id: String,
    executed: bool,
    running: bool,
    run_id: String,
}

fn code_mode_call(message_id: &str, part: &AssistantContent) -> Option<CodeModeCall> {
    let AssistantContent::Tool { id, name, executed, state, .. } = part else { return None };
    if name != oc_codemode::execute_tool::NAME {
        return None;
    }
    let (running, run_id) = match state {
        ToolState::Running { data, .. } => (true, data.as_ref()?.get("runID")?.as_str()?),
        ToolState::Completed { metadata, .. } => (false, metadata.as_ref()?.get("jobID")?.as_str()?),
        _ => return None,
    };
    Some(CodeModeCall {
        message_id: message_id.to_string(),
        call_id: id.clone(),
        executed: executed == &Some(true),
        running,
        run_id: run_id.to_string(),
    })
}

/// The execute calls in `messages`, in order.
fn code_mode_calls<'a>(messages: impl IntoIterator<Item = &'a oc_schema::message::Assistant>) -> Vec<CodeModeCall> {
    messages.into_iter().flat_map(|a| a.content.iter().filter_map(|part| code_mode_call(&a.id, part))).collect()
}

/// A script this boot resumes (`ResumableCodeModeScript`): started once the shell sweeps are done.
struct ResumedScript {
    session_id: String,
    call: CodeModeCall,
    /// A job that was in the background keeps its row's notification ID.
    notification_id: Option<String>,
    execute: futures::future::BoxFuture<'static, Result<oc_tools::ToolResult, oc_tools::ToolError>>,
    output: crate::codemode_job::Output,
    worker: bool,
}

/// `resumeCodeModeCall`'s outcome.
enum Resume {
    FlagOff,
    Unavailable,
    Resumed(futures::future::BoxFuture<'static, Result<oc_tools::ToolResult, oc_tools::ToolError>>, crate::codemode_job::Output),
}

/// A persisted `job.background/*` record.
struct Background {
    id: String,
    notification_id: String,
    recovery: JobRecovery,
    status: JobStatus,
    output: Option<String>,
    error: Option<String>,
}

fn background(v: &Value) -> Option<Background> {
    Some(Background {
        id: v.get("id")?.as_str()?.to_string(),
        notification_id: v.get("notificationID")?.as_str()?.to_string(),
        recovery: serde_json::from_value(v.get("recovery")?.clone()).ok()?,
        status: parse_status(v.get("status").and_then(Value::as_str).unwrap_or("cancelled")),
        output: v.get("output").and_then(Value::as_str).map(str::to_string),
        error: v.get("error").and_then(Value::as_str).map(str::to_string),
    })
}

impl Engine {
    /// `SessionStore.listSuspended`: sessions with an unreleased claim, including directly driven children.
    fn list_suspended(&self) -> anyhow::Result<Vec<String>> {
        self.app.db.with(|c| {
            let mut s = c.prepare("SELECT id FROM session_v2 WHERE time_suspended IS NOT NULL")?;
            let r = s.query_map([], |r| r.get(0))?.collect();
            r
        })
    }

    /// `prepareResume`: count the attempt durably; terminalize past the budget, else admit the restart notice.
    async fn prepare_resume(&self, id: &str) -> anyhow::Result<bool> {
        let attempts: Option<i64> = self.app.db.with(|c| {
            c.query_row(
                "UPDATE session_v2 SET resume_attempts = resume_attempts + 1 WHERE id = ? RETURNING resume_attempts",
                [id],
                |r| r.get(0),
            )
            .optional()
        })?;
        let Some(attempts) = attempts else { return Ok(false) };
        if attempts > DEFAULT_MAX_ATTEMPTS {
            let session = id.to_string();
            self.app.bus.commit_with(
                vec![SessionEvent::ExecutionFailed { session_id: session.clone(), error: SessionError::new("aborted", RESUME_EXHAUSTED) }
                    .into()],
                |c, _, seq| Ok(crate::session::Sessions::release_through(c, &session, Some(seq))?),
            )?;
            return Ok(false);
        }
        // Published straight to the session and outside any location, as upstream's boot does, not through its inbox:
        // a Code Mode notice this boot admitted ahead of it would otherwise hold it behind itself.
        crate::bus::without_location(|| {
            self.app.bus.commit_one(SessionEvent::Synthetic {
                session_id: id.to_string(),
                text: RESTART_TEXT.into(),
                description: Some("Continuing after restart".into()),
                metadata: json!({"notice": "restart"}).as_object().cloned(),
            })
        })?;
        Ok(true)
    }

    /// `shellOf(sessionID)`: the shell service once the session's location took back the commands the daemon still
    /// runs for it, with the location's output limits; `None` for a session that is gone, a remote workspace or a
    /// directory that is gone (whose commands are reported like any lost background work).
    async fn shell_of(&self, session_id: &str) -> Option<(usize, usize)> {
        let session = self.app.sessions.get(session_id).ok()?;
        if session.location.workspace_id.is_some() || !std::path::Path::new(&session.location.directory).is_dir() {
            return None;
        }
        // Commands are kept under the location's canonical directory, as the shell tool started them.
        let location = self.location(&session.location.directory).await.ok()?;
        self.shell.recover(&location.directory.to_string_lossy(), None, &session.project_id).await;
        let limits = oc_config::fold::tool_output(&location.entries).map(|t| (t.max_lines, t.max_bytes));
        let (lines, bytes) = limits.unwrap_or_default();
        Some((
            lines.map(|v| v as usize).unwrap_or(oc_tools::tool_output::MAX_LINES),
            bytes.map(|v| v as usize).unwrap_or(oc_tools::tool_output::MAX_BYTES),
        ))
    }

    /// `ShellTool.reattach`: watches a command taken over from a previous server as a background job of its session,
    /// and notifies the session when it finishes, as for a command the model ran in the background. A finished
    /// command's notice is admitted before this returns.
    async fn reattach_shell(
        self: &Arc<Self>,
        notices: &Notices,
        session_id: &str,
        info: oc_schema::message::ShellInfo,
        notification_id: Option<String>,
        limits: (usize, usize),
    ) {
        // Reattaching is idempotent per shell (2.6.4, #71479): a shell that already has a job keeps its one watcher.
        if self.app.jobs.get(&info.id).is_some() {
            return;
        }
        let key = self.app.sessions.get(session_id).ok().map(|s| s.location.directory).unwrap_or_default();
        let redaction = crate::env_secret::redaction(&self.app.plugins, &key);
        let job = oc_tools::tools::shell::job(self.shell.clone(), info.clone(), limits.0, limits.1, None, Some(redaction));
        let started = self.app.jobs.start_input(crate::job::StartInput {
            id: info.id.clone(),
            kind: "shell".into(),
            title: Some(info.command.clone()),
            metadata_session: Some(session_id.to_string()),
            // A persistent shell keeps its marker (2.6.4, #71445).
            recovery: Some(JobRecovery::Shell {
                session_id: session_id.into(),
                shell_id: info.id.clone(),
                command: info.command.clone(),
                persistent: (info.metadata.get("persistent").and_then(Value::as_bool) == Some(true)).then_some(true),
            }),
            notification_id,
            background: true,
            run: oc_tools::tools::shell::annotate_on_settle(job.run, job.settled.clone(), {
                let (app, id) = (self.app.clone(), info.id.clone());
                move |metadata| {
                    app.jobs.annotate(&id, metadata);
                    Box::pin(async {})
                }
            }),
        });
        let finished = self.shell.get(&info.id).is_ok_and(|current| current.status != oc_schema::message::ShellStatus::Running);
        let notify = {
            let app = self.app.clone();
            let mut settled = job.settled;
            let (job_id, shell_id, command, session) = (started.id.clone(), info.id.clone(), info.command.clone(), session_id.to_string());
            async move {
                let job = app.jobs.wait(&job_id).await?;
                if job.status == JobStatus::Running {
                    return None;
                }
                // A `wait` already returned this result inline, so its notice is skipped (2.6.4).
                if !app.jobs.deliver(&job_id).await {
                    if let Some(id) = &job.notification_id {
                        app.jobs.complete_background(id);
                    }
                    return None;
                }
                let output = if job.status == JobStatus::Completed {
                    settled.wait_for(Option::is_some).await.ok().and_then(|o| o.clone())
                } else {
                    None
                };
                let note = oc_tools::tools::shell::job_notice(&shell_id, &job, &command, output.as_ref());
                Some((SubagentNotice { id: job.notification_id.clone(), session_id: session, text: note.text, description: command, metadata: note.metadata }, job.notification_id))
            }
        };
        if finished {
            if let Some((notice, notification)) = notify.await {
                // A session deleted while its command ran has no one left to tell.
                match notices.synthetic(&self.app, notice, true).await {
                    Ok(()) | Err(Admission::NotFound(_)) => {
                        if let Some(id) = notification {
                            self.app.jobs.complete_background(&id);
                        }
                    }
                    Err(error) => tracing::warn!(id = %info.id, error = %error, "failed to report a recovered shell command"),
                }
            }
            return;
        }
        let engine = self.clone();
        tokio::spawn(async move {
            let Some((notice, notification)) = notify.await else { return };
            let session = notice.session_id.clone();
            let admitted = engine
                .app
                .sessions
                .synthetic(&session, notice.id, notice.text, Some(notice.description), Some(notice.metadata), None)
                .await;
            match admitted {
                Ok(_) => engine.wake_owner(&session),
                Err(Admission::NotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(sessionID = %session, error = %error, "failed to report a recovered shell command");
                    return;
                }
            }
            if let Some(id) = notification {
                engine.app.jobs.complete_background(&id);
            }
        });
    }

    /// `recoverShellJob`: a shell job the previous server left running is watched again if its command is still
    /// known (running, or finished during the restart); otherwise it is reported as lost.
    async fn recover_shell_job(self: &Arc<Self>, bg: &Background, notices: &Notices, reattached: &mut HashSet<String>) {
        let JobRecovery::Shell { session_id, shell_id, .. } = &bg.recovery else { return };
        if bg.status == JobStatus::Running
            && let Some(limits) = self.shell_of(session_id).await
            && let Ok(info) = self.shell.get(shell_id)
        {
            reattached.insert(info.id.clone());
            self.reattach_shell(notices, session_id, info, Some(bg.notification_id.clone()), limits).await;
            return;
        }
        self.recover_shell(bg).await;
    }

    /// `settleBackgroundedCalls`: a server that stopped (shut down or killed) during a foreground shell call leaves
    /// the call unsettled, its command still running in the daemon. Settle the call as moved to the background and
    /// watch the command.
    async fn settle_backgrounded_calls(self: &Arc<Self>, session_id: &str, notices: &Notices, reattached: &HashSet<String>) -> anyhow::Result<()> {
        let messages = self.app.db.session_messages(session_id)?;
        let since = messages
            .iter()
            .filter(|(_, m)| matches!(m, oc_schema::Message::Compaction(c) if matches!(c.status, oc_schema::message::CompactionStatus::Completed { .. })))
            .map(|(seq, _)| *seq)
            .max();
        let calls: Vec<(String, String, bool)> = messages
            .iter()
            .filter(|(seq, _)| since.is_none_or(|since| *seq >= since))
            .filter_map(|(_, m)| match m {
                oc_schema::Message::Assistant(a) if a.time.completed.is_none() => Some(a),
                _ => None,
            })
            .flat_map(|a| {
                a.content.iter().filter_map(|part| match part {
                    oc_schema::message::AssistantContent::Tool { id, name, executed, state: oc_schema::message::ToolState::Running { .. }, .. }
                        if name == "shell" =>
                    {
                        Some((a.id.clone(), id.clone(), executed == &Some(true)))
                    }
                    _ => None,
                })
            })
            .collect();
        if calls.is_empty() {
            return Ok(());
        }
        let Some(limits) = self.shell_of(session_id).await else { return Ok(()) };
        let wait = self.wait_offered_for(session_id).await;
        for (assistant, call, executed) in calls {
            let tool_call = oc_tools::shell::daemon::ToolCall {
                session_id: session_id.into(),
                assistant_message_id: assistant.clone(),
                call_id: call.clone(),
            };
            let Some(info) = self.shell.by_tool_call(&tool_call) else { continue };
            let (content, metadata) = oc_tools::tools::shell::background_tool_result_with(&info, wait);
            self.app.bus.commit_one(SessionEvent::ToolSuccess {
                session_id: session_id.into(),
                assistant_message_id: assistant,
                id: call,
                content,
                metadata: Some(metadata),
                executed,
                native: None,
            })?;
            // Backgrounded but stopped before the call was settled: its job row was already reattached (and, for a
            // command that already finished, may even be done).
            if reattached.contains(&info.id) {
                continue;
            }
            self.reattach_shell(notices, session_id, info, None, limits).await;
        }
        Ok(())
    }

    async fn recover_shell(&self, bg: &Background) {
        let JobRecovery::Shell { session_id, shell_id, command, .. } = &bg.recovery else { return };
        let state = if bg.status == JobStatus::Running { "cancelled" } else { bg.status.as_str() };
        let text = match (bg.status, state) {
            (JobStatus::Running, _) => "Command cancelled because the server restarted".to_string(),
            (_, "completed") => bg.output.clone().unwrap_or_else(|| "Command completed".into()),
            (_, "error") => bg.error.clone().unwrap_or_else(|| "Command failed".into()),
            _ => "Command cancelled".into(),
        };
        let notice = oc_tools::shell::result::notification(shell_id, Some(&bg.id), command, state, &text, None);
        // Restart notices must not revive idle owners of long-lived shells.
        let _ = self
            .app
            .sessions
            .synthetic(session_id, Some(bg.notification_id.clone()), notice.text, Some(command.clone()), Some(notice.metadata), None)
            .await;
        self.app.jobs.complete_background(&bg.notification_id);
    }

    /// `recoverImage`: an image job pending at the restart becomes its `<background-result kind="image">` notice.
    async fn recover_image(&self, bg: &Background) {
        let JobRecovery::Image { session_id, path, model } = &bg.recovery else { return };
        let body = match bg.status {
            JobStatus::Running => format!("Image request for {path} was cancelled because the server restarted."),
            JobStatus::Completed => bg.output.clone().unwrap_or_else(|| format!("Image request finished. Saved image: {path} ({model}).")),
            JobStatus::Error => bg.error.clone().unwrap_or_else(|| format!("Image request failed for {path}.")),
            _ => format!("Image request for {path} was cancelled."),
        };
        let state = if bg.status == JobStatus::Running { "cancelled" } else { bg.status.as_str() };
        let text = oc_tools::tools::image_generate::notice(&bg.id, state, &body);
        let metadata = json!({ "source": "generate_image", "jobID": bg.id, "state": state, "path": path });
        let _ = self
            .app
            .sessions
            .synthetic(session_id, Some(bg.notification_id.clone()), text, Some("Image generation".into()), metadata.as_object().cloned(), None)
            .await;
        self.app.jobs.complete_background(&bg.notification_id);
    }

    /// `recoverVideoJob`: the video service keeps polling a running video itself, here or in another server, so the
    /// tool's wait, copy and notice just continue. Without the session's location, or once the job settled, it becomes
    /// its `<background-result kind="video">` notice.
    async fn recover_video(self: &Arc<Self>, bg: &Background) {
        let JobRecovery::Video { session_id, path, video_id } = &bg.recovery else { return };
        // Why a still-running job could not be recovered, reported instead of guessing a cause (2.6.4, #71647).
        let session = self.app.sessions.get(session_id).ok();
        let failure = match &session {
            None => "its session no longer exists",
            Some(session) if !std::path::Path::new(&session.location.directory).is_dir() => "its project folder no longer exists",
            Some(session) if session.location.workspace_id.is_some() => "an unexpected recovery error",
            Some(_) => "",
        };
        if bg.status == JobStatus::Running && failure.is_empty() {
            self.track_video(oc_tools::host::VideoTrack {
                session_id: session_id.clone(),
                video_id: video_id.clone(),
                path: path.clone(),
                title: None,
                notification_id: Some(bg.notification_id.clone()),
            });
            return;
        }
        let body = match bg.status {
            JobStatus::Running => {
                format!("Video request for {path} couldn't be saved after the server restarted: {failure}.")
            }
            JobStatus::Completed => bg.output.clone().unwrap_or_else(|| format!("Video request finished. Saved video: {path}.")),
            JobStatus::Error => bg.error.clone().unwrap_or_else(|| format!("Video request failed for {path}.")),
            _ => format!("Video request for {path} was cancelled."),
        };
        let state = if bg.status == JobStatus::Running { "cancelled" } else { bg.status.as_str() };
        let text = oc_tools::tools::video_generate::notice(&bg.id, state, &body);
        let metadata = json!({ "source": oc_tools::tools::video_generate::NAME, "jobID": bg.id, "state": state, "path": path });
        // Restart notices must not revive idle owners of background tools.
        let _ = self
            .app
            .sessions
            .synthetic(session_id, Some(bg.notification_id.clone()), text, Some("Video generation".into()), metadata.as_object().cloned(), None)
            .await;
        self.app.jobs.complete_background(&bg.notification_id);
    }

    /// `recoverCodeModeJob` / `failJob` (2.4.6): no boot resumes a script here, so its saved run is discarded through
    /// the execute call's cancel and the job reported (`CodeModeJob.notice`): one still running as interrupted by the
    /// restart, a settled one with its result. Once the notice is in, a call still running is failed, so a second
    /// crash cannot report it again. Returns the call it settled.
    async fn recover_codemode(self: &Arc<Self>, bg: &Background, notices: &Notices) -> (Option<String>, Option<ResumedScript>) {
        let JobRecovery::Codemode { session_id, .. } = &bg.recovery else { return (None, None) };
        let session = self.app.sessions.get(session_id).ok();
        let found = session.as_ref().and_then(|_| self.code_mode_call_for_run(session_id, &bg.id));
        // A running job whose run a handoff saved resumes (S16); any other is reported.
        if bg.status == JobStatus::Running
            && let (Some(session), Some(call)) = (&session, found.as_ref())
            && let Resume::Resumed(execute, output) = self.resume_code_mode_call(session_id, call).await
        {
            let worker = crate::codemode_agents::is_worker_session(session);
            let call = call.clone();
            return (None, Some(ResumedScript { session_id: session_id.clone(), call, notification_id: Some(bg.notification_id.clone()), execute, output, worker }));
        }
        // A run left in this process can't be; the snapshot goes when its header names this run and session.
        crate::codemode_runs::cancel(&self.app.global.cache, &bg.id, session_id);
        let (description, text, metadata) = crate::codemode_job::notice(&bg.id, bg.status, bg.output.as_deref(), bg.error.as_deref());
        // A running job this boot cannot resume has no execution left to report it, so its interruption notice wakes
        // an idle non-worker like the job's own delivery would (2.4.6, #68382). A worker is never revived, and with
        // the flag off the notice stays admit-only like every restart notice of a background tool.
        let resume = bg.status == JobStatus::Running
            && session.as_ref().is_some_and(|session| !crate::codemode_agents::is_worker_session(session))
            && self.full_codemode_for(session_id).await;
        let notice = SubagentNotice {
            id: Some(bg.notification_id.clone()),
            session_id: session_id.clone(),
            text,
            description,
            metadata,
        };
        // Admitted outside any location, as upstream's boot sweep admits it.
        let delivered = match crate::bus::without_location_async(notices.synthetic(&self.app, notice, resume)).await {
            // A deleted owner is owed nothing: the row is acknowledged.
            Ok(_) | Err(Admission::NotFound(_)) => {
                self.app.jobs.complete_background(&bg.notification_id);
                true
            }
            // Another item owns the ID, or the admission failed: the row stays for the next boot.
            Err(error) => {
                tracing::warn!(notificationID = %bg.notification_id, sessionID = %session_id, error = %error, "failed to admit a recovered Code Mode notice");
                false
            }
        };
        // The call counts as settled either way, so the shell sweep stops the commands it started instead of sparing
        // them for a job that will never wait on them.
        let Some(call) = found else { return (None, None) };
        if delivered && call.running {
            self.fail_code_mode_call(session_id, &call);
        }
        (Some(call.call_id), None)
    }

    /// `resumeCodeModeCall` (2.4.6, S16): builds the session's execute tool the way a turn does and has it re-run the
    /// call's saved run. Flag off and an unavailable run are distinct: the first is a restart that doesn't resume Code
    /// Mode, the second a run that can't be (nothing saved, another build's, or no full Code Mode at the session).
    async fn resume_code_mode_call(self: &Arc<Self>, session_id: &str, call: &CodeModeCall) -> Resume {
        if !self.full_codemode_for(session_id).await {
            return Resume::FlagOff;
        }
        let Some(state) = crate::codemode_runs::read_saved(&self.app.global.cache, &call.run_id, session_id) else { return Resume::Unavailable };
        match self.resume_codemode(session_id, &call.message_id, &call.call_id, &call.run_id, state).await {
            Ok(Some((execute, output))) => Resume::Resumed(execute, output),
            Ok(None) => Resume::Unavailable,
            Err(error) => {
                tracing::debug!(sessionID = session_id, runID = %call.run_id, error = %error, "Code Mode run cannot resume from its session");
                Resume::Unavailable
            }
        }
    }

    /// `CodeModeJob.resume`: starts a resumed script as a background job under its run's ID and settles its call as
    /// still running (`backgrounded`) before its result can be delivered, so the session's continued turn sees it
    /// moved on rather than finding it still running and settling it interrupted.
    fn start_resumed(self: &Arc<Self>, script: ResumedScript, settled: bool) {
        let ResumedScript { session_id, call, notification_id, execute, output, worker } = script;
        let this = self.clone();
        let (run_id, session) = (call.run_id.clone(), session_id.clone());
        let started = move || {
            if !settled {
                this.settle_resumed_call(&session_id, &call);
            }
        };
        crate::codemode_job::resume(self.app.clone(), run_id, session, notification_id, output, execute, worker, started);
    }

    /// Settles a resumed script's running call as moved to the background job of its run.
    fn settle_resumed_call(&self, session_id: &str, call: &CodeModeCall) {
        if !call.running {
            return;
        }
        let mut metadata = oc_schema::Metadata::new();
        metadata.insert("jobID".into(), json!(call.run_id));
        let settled = crate::bus::without_location(|| {
            self.app.bus.commit_one(SessionEvent::ToolSuccess {
                session_id: session_id.to_string(),
                assistant_message_id: call.message_id.clone(),
                id: call.call_id.clone(),
                content: vec![oc_schema::ToolContent::Text { text: crate::codemode_job::backgrounded(&call.run_id) }],
                metadata: Some(metadata),
                executed: call.executed,
                native: None,
            })
        });
        if let Err(error) = settled {
            tracing::warn!(sessionID = %session_id, callID = %call.call_id, error = %error, "failed to settle a resumed Code Mode call");
        }
    }

    /// `codeModeCallForRun`: the execute call of a run, by the run its running part saved or the job its completed
    /// part moved to, including one a compaction has hidden.
    fn code_mode_call_for_run(&self, session_id: &str, run_id: &str) -> Option<CodeModeCall> {
        let messages = self.app.db.session_messages(session_id).ok()?;
        let assistants = messages.iter().filter_map(|(_, m)| match m {
            oc_schema::Message::Assistant(a) => Some(a.as_ref()),
            _ => None,
        });
        code_mode_calls(assistants).into_iter().find(|call| call.run_id == run_id)
    }

    /// `failCodeModeCall`: settles a running execute part whose run no boot will wait on again.
    fn fail_code_mode_call(&self, session_id: &str, call: &CodeModeCall) {
        // Published outside any location, as upstream's boot sweep publishes it.
        let failed = crate::bus::without_location(|| self.app.bus.commit_one(SessionEvent::ToolFailed {
            session_id: session_id.into(),
            assistant_message_id: call.message_id.clone(),
            id: call.call_id.clone(),
            error: SessionError::new("aborted", CODEMODE_INTERRUPTED),
            content: None,
            metadata: None,
            executed: call.executed,
            native: None,
        }));
        if let Err(error) = failed {
            tracing::warn!(sessionID = session_id, callID = %call.call_id, error = %error, "failed to settle an interrupted Code Mode call");
        }
    }

    /// `waitOfferedFor`: whether the `wait` tool is offered at a session's location (2.6.4, `codemode_wait`).
    async fn wait_offered_for(&self, session_id: &str) -> bool {
        let Ok(session) = self.app.sessions.get(session_id) else { return false };
        if session.location.workspace_id.is_some() {
            return false;
        }
        match self.location(&session.location.directory).await {
            Ok(location) => crate::runner::wait_offered(&location.entries),
            Err(_) => false,
        }
    }

    /// Whether `full_codemode` is on at a session's location.
    async fn full_codemode_for(&self, session_id: &str) -> bool {
        let Ok(session) = self.app.sessions.get(session_id) else { return false };
        if session.location.workspace_id.is_some() {
            return false;
        }
        match self.location(&session.location.directory).await {
            Ok(location) => crate::runner::full_codemode(&location.entries),
            Err(_) => false,
        }
    }

    /// `recoverCodeModeCalls` (2.4.5, 2.4.6): a running execute call whose run has no job row (a foreground script, whose
    /// row is written only once it moves to the background) still names its run. With `full_codemode` on, a run a
    /// handoff saved resumes as a new background job with the run's ID (S16); any other is discarded, the session told
    /// and the call failed. With the flag off it is discarded silently, as a restart did before. A dead Code Mode
    /// worker's call is failed without a notice, which would wake it for a turn nobody waits on (`cleanupDeadWorker`,
    /// 2.4.6 #68401). Returns the calls it settled, and the scripts it resumes.
    async fn recover_code_mode_calls(
        self: &Arc<Self>,
        session_id: &str,
        notices: &Notices,
        pending: &HashSet<String>,
        dead: bool,
        resumed: &mut Vec<ResumedScript>,
    ) -> anyhow::Result<Vec<String>> {
        let Ok(session) = self.app.sessions.get(session_id) else {
            return Ok(Vec::new());
        };
        let messages = self.app.db.session_messages(session_id)?;
        let incomplete = messages.iter().filter_map(|(_, m)| match m {
            oc_schema::Message::Assistant(a) if a.time.completed.is_none() => Some(a.as_ref()),
            _ => None,
        });
        // A turn can run several execute calls at once; each running call is a script to report.
        let mut calls: indexmap::IndexMap<String, CodeModeCall> = indexmap::IndexMap::new();
        for call in code_mode_calls(incomplete).into_iter().filter(|c| c.running && !pending.contains(&c.run_id)) {
            calls.insert(call.run_id.clone(), call);
        }
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let full = self.full_codemode_for(session_id).await;
        let worker = crate::codemode_agents::is_worker_session(&session);
        let mut settled = Vec::new();
        for call in calls.into_values() {
            if self.app.jobs.get(&call.run_id).is_some_and(|j| j.status == JobStatus::Running) {
                continue;
            }
            if !dead && full && let Resume::Resumed(execute, output) = self.resume_code_mode_call(session_id, &call).await {
                resumed.push(ResumedScript { session_id: session_id.to_string(), call, notification_id: None, execute, output, worker });
                continue;
            }
            crate::codemode_runs::cancel(&self.app.global.cache, &call.run_id, session_id);
            if dead {
                self.fail_code_mode_call(session_id, &call);
                settled.push(call.call_id);
                continue;
            }
            if !full {
                continue;
            }
            // The notice ID is the run's own, so a later boot that still sees the part cannot admit a second one.
            let (description, text, metadata) = crate::codemode_job::notice(&call.run_id, JobStatus::Running, None, None);
            let notice = SubagentNotice {
                id: Some(crate::codemode_job::notice_id(&call.run_id)),
                session_id: session_id.to_string(),
                text,
                description,
                metadata,
            };
            // A worker's owner waits on its result, so its notice stays admit-only instead of waking a worker nobody
            // asked for (2.4.6).
            let delivered = match crate::bus::without_location_async(notices.synthetic(&self.app, notice, !worker)).await {
                Ok(()) | Err(Admission::NotFound(_)) | Err(Admission::PromptConflict(_)) => true,
                Err(error) => {
                    tracing::warn!(sessionID = session_id, runID = %call.run_id, error = %error, "failed to deliver a Code Mode interruption notice");
                    false
                }
            };
            // A failed notice leaves the running part for the next boot to retry.
            if delivered {
                self.fail_code_mode_call(session_id, &call);
                settled.push(call.call_id);
            }
        }
        Ok(settled)
    }

    /// `settleCodeModeShells` (2.4.5, `full_codemode` only): running commands a Code Mode script started record the
    /// execute call as `metadata.callID`. When that call will not resume (its part is no longer running, or this boot
    /// settled it), nobody waits on the command: it is stopped. A plain shell call records its own ID, which no
    /// execute part has, so it is left to shell recovery.
    async fn settle_code_mode_shells(
        &self,
        session_id: &str,
        settled: &HashSet<String>,
        protected: &HashSet<String>,
        dead: bool,
    ) -> anyhow::Result<()> {
        if !self.full_codemode_for(session_id).await || self.shell_of(session_id).await.is_none() {
            return Ok(());
        }
        let running: Vec<(String, String)> = self
            .shell
            .list()
            .into_iter()
            .filter(|info| info.metadata.get("sessionID").and_then(Value::as_str) == Some(session_id))
            // A persistent shell outlives its starting call (2.6.4, #71445); only a dead worker's cleanup stops it.
            .filter(|info| dead || info.metadata.get("persistent").and_then(Value::as_bool) != Some(true))
            .filter_map(|info| Some((info.id.clone(), info.metadata.get("callID")?.as_str()?.to_string())))
            .collect();
        if running.is_empty() {
            return Ok(());
        }
        let messages = self.app.db.session_messages(session_id)?;
        let calls: std::collections::HashMap<String, bool> = messages
            .iter()
            .filter_map(|(_, m)| match m {
                oc_schema::Message::Assistant(a) => Some(a),
                _ => None,
            })
            .flat_map(|a| {
                a.content.iter().filter_map(|part| match part {
                    AssistantContent::Tool { id, name, state, .. } if name == oc_codemode::execute_tool::NAME => {
                        Some((id.clone(), matches!(state, ToolState::Running { .. })))
                    }
                    _ => None,
                })
            })
            .collect();
        for (shell_id, call_id) in running {
            match calls.get(&call_id) {
                // No execute part: a plain shell call, or one whose part is gone.
                None => continue,
                // A script this boot resumes still waits on the commands its call started.
                Some(_) if protected.contains(&call_id) => continue,
                // A running part may still be waited on, unless this boot settled it.
                Some(true) if !settled.contains(&call_id) => continue,
                Some(_) => {
                    let _ = self.shell.stop(&shell_id, oc_schema::message::ShellStatus::Killed);
                }
            }
        }
        Ok(())
    }

    /// `deliverSubagentSafe`: replay a formatted report. A deleted parent acknowledges the row; a conflicting
    /// notification ID keeps it for the next boot; any other failure is logged and keeps it too.
    async fn deliver_subagent_safe(&self, notices: &Notices, bg_nid: &str, recovery: &JobRecovery, status: JobStatus, output: Option<String>, error: Option<String>) {
        let JobRecovery::Subagent { parent_session_id, child_session_id, outstanding, .. } = recovery else { return };
        // A report with a still-running list replays it only while `subagent_join` is off for the child (2.6.4).
        let join = outstanding.as_ref().is_some_and(|o| !o.is_empty()) && self.subagent_join_of(child_session_id).await;
        let Some(notice) = subagent_notice_with(status, output, error, Some(bg_nid.to_string()), recovery, join) else { return };
        match notices.synthetic(&self.app, notice, true).await {
            Ok(()) => self.app.jobs.complete_background_waking(bg_nid, Some(parent_session_id)),
            Err(Admission::NotFound(_)) => self.app.jobs.complete_background(bg_nid),
            Err(Admission::PromptConflict(_)) => tracing::warn!(
                notificationID = bg_nid,
                parentSessionID = parent_session_id.as_str(),
                childSessionID = child_session_id.as_str(),
                "Failed to admit recovered subagent notification due to ID conflict"
            ),
            Err(e) => {
                if self.app.sessions.get(parent_session_id).is_err() {
                    self.app.jobs.complete_background(bg_nid);
                } else {
                    tracing::warn!(
                        notificationID = bg_nid,
                        parentSessionID = parent_session_id.as_str(),
                        childSessionID = child_session_id.as_str(),
                        error = %e,
                        "Unexpected failure delivering recovered subagent notification"
                    );
                }
            }
        }
    }

    /// `recoverSubagent`: replay a finished row, terminalize a child past its budget, or count its attempt and report
    /// it as resumable (it starts only after every suspended session counted its own).
    async fn recover_subagent(&self, bg: &Background, notices: &Notices, suspended_claims: &HashSet<String>) -> Recovered {
        let JobRecovery::Subagent { parent_session_id, child_session_id, .. } = &bg.recovery else { return Recovered::None };
        let parent_of_child: Option<Option<String>> = self
            .app
            .db
            .with(|c| c.query_row("SELECT parent_id FROM session_v2 WHERE id = ?", [child_session_id], |r| r.get(0)).optional())
            .ok()
            .flatten();
        let parent_exists = self.app.sessions.get(parent_session_id).is_ok();
        if parent_of_child.flatten().as_deref() != Some(parent_session_id.as_str()) || !parent_exists {
            self.app.jobs.complete_background(&bg.notification_id);
            return Recovered::None;
        }
        if bg.status != JobStatus::Running {
            // The outbox row already holds the formatted result; replay it without touching the child.
            self.deliver_subagent_safe(notices, &bg.notification_id, &bg.recovery, bg.status, bg.output.clone(), bg.error.clone()).await;
            return Recovered::None;
        }
        if self.app.coordinator().is_active(child_session_id) {
            return Recovered::None;
        }
        // An unclaimed running row is a held child whose turn already settled and released its claim: it is
        // rehydrated as held below, but only while `subagent_join` is on for it, so flag-off restarts recover as before.
        if !suspended_claims.contains(child_session_id) && self.subagent_join_of(child_session_id).await {
            return Recovered::Held;
        }
        // An exhausted child is terminalized directly on the bus, outside the coordinator, so no report settles it.
        if !self.prepare_resume(child_session_id).await.unwrap_or(false) {
            self.deliver_subagent_safe(notices, &bg.notification_id, &bg.recovery, JobStatus::Error, None, Some(RESUME_EXHAUSTED.into()))
                .await;
            return Recovered::None;
        }
        Recovered::Resume
    }

    /// `subagentJoinFor`: `subagent_join` at the session's location (off for a session that is gone).
    async fn subagent_join_of(&self, session_id: &str) -> bool {
        match self.app.sessions.get(session_id) {
            Ok(session) => self.subagent_join_for(&session, false).await,
            Err(_) => false,
        }
    }

    /// `resumeSuspendedSessions` (called at managed server boot). Returns how many sessions it resumed.
    pub async fn resume_suspended(self: &Arc<Self>) -> anyhow::Result<usize> {
        let coordinator = self.app.coordinator();
        let active: HashSet<String> = coordinator.active().into_iter().collect();
        let all_pending: Vec<Background> = self.app.jobs.pending_background().iter().filter_map(background).collect();
        // Dead Code Mode workers (closed, or unclosed with no script left to drive them) and their descendants: their
        // jobs are dropped, the commands they left running stopped, their claims released, and orphaned workers
        // marked closed (2.4.5). No script survives a restart here, so an agent() child is dead like a worker.
        let mut dead = DeadWorkers::default();
        let mut pending = Vec::new();
        let mut dead_pending = Vec::new();
        for bg in all_pending {
            let (owner, child) = match &bg.recovery {
                JobRecovery::Subagent { parent_session_id, child_session_id, .. } => (parent_session_id.clone(), Some(child_session_id.clone())),
                other => (recovery_session(other).unwrap_or_default(), None),
            };
            let is_dead = dead.check(&self.app, &active, &owner) || child.is_some_and(|c| dead.check(&self.app, &active, &c));
            if is_dead { dead_pending.push(bg) } else { pending.push(bg) }
        }
        // Suspended sessions in a dead worker's tree: their unsettled calls are settled below like any other, but
        // they are never resumed.
        let mut dead_sessions = HashSet::new();
        for id in self.list_suspended()? {
            if !active.contains(&id) && dead.check(&self.app, &active, &id) {
                dead_sessions.insert(id);
            }
        }
        for bg in &dead_pending {
            match &bg.recovery {
                JobRecovery::Shell { shell_id, .. } if bg.status == JobStatus::Running => {
                    let _ = self.shell.stop(shell_id, oc_schema::message::ShellStatus::Killed);
                }
                JobRecovery::Subagent { child_session_id, .. } if !active.contains(child_session_id) => {
                    self.app.db.with(|c| crate::session::Sessions::release(c, child_session_id))?;
                }
                // A dead worker's script is discarded and its running call failed, with no notice to wake it (2.4.6,
                // #68401).
                JobRecovery::Codemode { session_id, .. } => {
                    crate::codemode_runs::cancel(&self.app.global.cache, &bg.id, session_id);
                    if let Some(call) = self.code_mode_call_for_run(session_id, &bg.id).filter(|call| call.running) {
                        self.fail_code_mode_call(session_id, &call);
                    }
                }
                _ => {}
            }
            self.app.jobs.complete_background(&bg.notification_id);
        }
        for session in std::mem::take(&mut dead.orphaned) {
            let mut metadata = session.metadata.clone().unwrap_or_default();
            metadata.insert(
                crate::codemode_agents::METADATA_KEY.into(),
                json!({ "childID": session.id, "structured": false, "closed": true }),
            );
            let _ = self.app.sessions.set_metadata(&session.id, metadata);
        }
        let suspended_claims: HashSet<String> = self.list_suspended()?.into_iter().collect();
        let mut children: HashSet<String> = HashSet::new();
        for b in &pending {
            let JobRecovery::Subagent { child_session_id, .. } = &b.recovery else { continue };
            if b.status != JobStatus::Running {
                continue;
            }
            // A held child (no claim, `subagent_join` on) is neither resumed nor suspended.
            if !suspended_claims.contains(child_session_id) && self.subagent_join_of(child_session_id).await {
                continue;
            }
            children.insert(child_session_id.clone());
        }
        self.release_orphaned_child_claims()?;
        // A cancel persisted before its child could release the claim (a crash in between) leaves the claim behind.
        for bg in &pending {
            if let (JobStatus::Cancelled, JobRecovery::Subagent { child_session_id, .. }, None) = (bg.status, &bg.recovery, &bg.error) {
                if !active.contains(child_session_id) && !children.contains(child_session_id) {
                    self.app.db.with(|c| crate::session::Sessions::release(c, child_session_id))?;
                }
            }
        }
        // Early notices wait for recovery's accounting, including sessions that exhaust their budget.
        let suspended: HashSet<String> =
            suspended_claims.iter().cloned().chain(children.iter().cloned()).filter(|s| !active.contains(s)).collect();
        // Parents whose delivered reports were acknowledged before a restart let them run (#63416).
        let marked: Vec<String> = self
            .app
            .db
            .with(crate::inbox::marked_wakes)?
            .into_iter()
            .filter(|id| !suspended.contains(id))
            .collect();
        let notices = Notices {
            suspended: Arc::new(Mutex::new(suspended)),
            wakes: Arc::new(Mutex::new(Some(marked))),
        };
        let result = self.sweep(&pending, &children, &dead_sessions, &notices, &suspended_claims).await;
        // Deferred wakes go out even when the sweep failed part way; later ones (a held child rechecked once it is
        // idle) go out at once.
        let wakes = notices.wakes.lock().take().unwrap_or_default();
        for id in wakes {
            self.wake_owner(&id);
        }
        result
    }

    async fn sweep(
        self: &Arc<Self>,
        pending: &[Background],
        children: &HashSet<String>,
        dead: &HashSet<String>,
        notices: &Notices,
        suspended_claims: &HashSet<String>,
    ) -> anyhow::Result<usize> {
        let coordinator = self.app.coordinator();
        let recoverable = |bg: &Background| !self.app.jobs.get(&bg.id).is_some_and(|j| j.status == JobStatus::Running);
        // Shell and tool outcomes first, then calls a killed server left unsettled, and only then recovered children,
        // whose first resume would otherwise fail their own unsettled shell calls.
        let mut reattached = HashSet::new();
        // Execute calls this boot settled, and the sessions of script jobs that did not resume, whose Code Mode
        // commands are then stopped.
        let mut settled_calls: HashSet<String> = HashSet::new();
        let mut codemode_sessions: Vec<String> = Vec::new();
        // The scripts this boot resumes, started once the shell sweeps are done (S16).
        let mut scripts: Vec<ResumedScript> = Vec::new();
        for bg in pending.iter().filter(|b| !matches!(b.recovery, JobRecovery::Subagent { .. })) {
            if !recoverable(bg) {
                continue;
            }
            match &bg.recovery {
                JobRecovery::Shell { .. } => self.recover_shell_job(bg, notices, &mut reattached).await,
                JobRecovery::Image { .. } => self.recover_image(bg).await,
                JobRecovery::Video { .. } => self.recover_video(bg).await,
                JobRecovery::Codemode { session_id, .. } => {
                    let (settled, resumed) = self.recover_codemode(bg, notices).await;
                    settled_calls.extend(settled);
                    scripts.extend(resumed);
                    if !codemode_sessions.contains(session_id) {
                        codemode_sessions.push(session_id.clone());
                    }
                }
                JobRecovery::Subagent { .. } => {}
            }
        }
        let suspended: Vec<String> = notices.suspended.lock().iter().cloned().collect();
        // A foreground execute leaves no job row, so its running call is recovered from the run it saved.
        let pending_ids: HashSet<String> = pending.iter().map(|b| b.id.clone()).collect();
        for session in &suspended {
            match self.recover_code_mode_calls(session, notices, &pending_ids, dead.contains(session), &mut scripts).await {
                Ok(calls) => settled_calls.extend(calls),
                Err(error) => tracing::warn!(sessionID = %session, error = %error, "failed to recover Code Mode calls"),
            }
        }
        for session in &suspended {
            if let Err(error) = self.settle_backgrounded_calls(session, notices, &reattached).await {
                tracing::warn!(sessionID = %session, error = %error, "failed to settle backgrounded shell calls");
            }
        }
        // The Code Mode shell sweep sees each call's final status; a session that is not suspended can still own
        // the commands of a script job that ended.
        let protected: HashSet<String> = scripts.iter().map(|script| script.call.call_id.clone()).collect();
        for session in suspended.iter().chain(codemode_sessions.iter().filter(|s| !suspended.contains(s))) {
            if let Err(error) = self.settle_code_mode_shells(session, &settled_calls, &protected, dead.contains(session)).await {
                tracing::warn!(sessionID = %session, error = %error, "failed to settle orphaned Code Mode shells");
            }
        }
        // Resumed scripts start after the shell sweeps and before subagents and direct resumes: a session's continued
        // turn then finds its execute call settled as still running. Under `subagent_join` a resumed script's waits
        // read the surviving subagent jobs, so its job starts only once those are restored and rehydrated (2.6.4,
        // #71470); its call is settled here all the same.
        // Started when dropped, so a sweep that fails part way still runs the scripts whose calls it settled.
        struct StartLater(Arc<Engine>, Vec<ResumedScript>);
        impl Drop for StartLater {
            fn drop(&mut self) {
                for script in std::mem::take(&mut self.1) {
                    self.0.start_resumed(script, true);
                }
            }
        }
        let mut join_scripts = StartLater(self.clone(), Vec::new());
        for script in scripts {
            if self.subagent_join_of(&script.session_id).await {
                self.settle_resumed_call(&script.session_id, &script.call);
                join_scripts.1.push(script);
            } else {
                self.start_resumed(script, false);
            }
        }
        let mut resumable = Vec::new();
        let mut held = Vec::new();
        for bg in pending.iter().filter(|b| matches!(b.recovery, JobRecovery::Subagent { .. })) {
            if !recoverable(bg) {
                continue;
            }
            match self.recover_subagent(bg, notices, suspended_claims).await {
                Recovered::Resume => resumable.push(bg),
                Recovered::Held => held.push(bg),
                Recovered::None => {}
            }
        }
        // A directly driven child can also settle and wake its parent. Count every claimed execution before starting
        // any of them, leaving running jobs to their subagent job.
        let resumed: HashSet<String> = coordinator.active().into_iter().collect();
        let mut direct = Vec::new();
        for id in self.list_suspended()? {
            if resumed.contains(&id) || children.contains(&id) {
                continue;
            }
            // A Code Mode child is never resumed here: nobody awaits a worker or an agent() child after a restart, nor
            // anything under a dead one.
            let marked = || {
                self.app.sessions.get(&id).is_ok_and(|session| {
                    crate::codemode_agents::session_marker(&session.id, session.metadata.as_ref()).is_some()
                        && !crate::codemode_agents::is_open_worker(&session.id)
                })
            };
            if dead.contains(&id) || marked() {
                notices.suspended.lock().remove(&id);
                self.app.db.with(|c| crate::session::Sessions::release(c, &id))?;
                continue;
            }
            if self.prepare_resume(&id).await? {
                direct.push(id);
            }
        }
        let count = direct.len() + resumable.len();
        for id in direct {
            notices.suspended.lock().remove(&id);
            let c = coordinator.clone();
            // It continues the turn the restart interrupted: queued prompts wait for that turn to end (#67880).
            tokio::spawn(async move {
                c.run_continued(&id).await;
            });
        }
        // Start children only now: their reports wake parents, whose restart budget must already be charged.
        for bg in resumable {
            crate::job::start_subagent(&self.app, bg.recovery.clone(), Some(bg.notification_id.clone()), true);
            if let JobRecovery::Subagent { child_session_id, .. } = &bg.recovery {
                notices.suspended.lock().remove(child_session_id);
            }
        }
        // Unclaimed running rows come back as held jobs with their notification IDs (2.6.4, #71464). Their turns
        // already settled: once every tool is recovered, each is woken if prompts of its own wait, reports if nothing
        // blocks it anymore, or stays held.
        for bg in &held {
            let JobRecovery::Subagent { child_session_id, after_seq, .. } = &bg.recovery else { continue };
            if self.app.jobs.get(&bg.id).is_some_and(|job| job.status == JobStatus::Running) {
                continue;
            }
            self.app.subagent_report.restore_held(child_session_id, *after_seq);
            crate::job::rehydrate_subagent(&self.app, bg.recovery.clone(), bg.notification_id.clone());
        }
        drop(join_scripts);
        let (suspended, deferred, app) = (notices.suspended.clone(), notices.wakes.clone(), Arc::downgrade(&self.app));
        let wake_held: crate::subagent_report::Wake = Arc::new(move |id: &str| {
            if suspended.lock().contains(id) {
                return;
            }
            if let Some(wakes) = deferred.lock().as_mut() {
                if !wakes.iter().any(|w| w == id) {
                    wakes.push(id.to_string());
                }
                return;
            }
            let Some(app) = app.upgrade() else { return };
            if app.sessions.get(id).is_ok_and(|s| s.revert.is_none())
                && let Some(c) = app.coordinator.get()
            {
                c.wake(id, crate::inbox::Scope::Input);
            }
        });
        for bg in &held {
            if let JobRecovery::Subagent { child_session_id, .. } = &bg.recovery {
                self.app.subagent_report.recheck(child_session_id.clone(), Some(wake_held.clone())).await;
            }
        }
        Ok(count)
    }

    /// `wake`: wake a session that still exists and has no staged revert.
    fn wake_owner(&self, id: &str) {
        if let Ok(s) = self.app.sessions.get(id) {
            if s.revert.is_none() {
                self.app.coordinator().wake(id, crate::inbox::Scope::Input);
            }
        }
    }

    /// `SessionStore.releaseOrphanedChildClaims`: release the claims of children whose parent was deleted.
    fn release_orphaned_child_claims(&self) -> anyhow::Result<()> {
        self.app.db.with(|c| {
            c.execute(
                "UPDATE session_v2 SET time_suspended = NULL, resume_attempts = 0 \
                 WHERE time_suspended IS NOT NULL AND parent_id NOT IN (SELECT id FROM session_v2)",
                [],
            )
        })?;
        Ok(())
    }
}

/// `isDeadWorkerTree`: whether a session is, or sits under, a closed Code Mode worker or one no live script drives.
/// Unclosed ones found that way are collected to be marked closed.
#[derive(Default)]
struct DeadWorkers {
    cache: std::collections::HashMap<String, bool>,
    orphaned: Vec<oc_schema::types::SessionInfo>,
}

impl DeadWorkers {
    fn check(&mut self, app: &crate::app::App, active: &HashSet<String>, id: &str) -> bool {
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        let mut current = Some(id.to_string());
        let mut dead = false;
        while let Some(id) = current.take() {
            if let Some(cached) = self.cache.get(&id) {
                dead = *cached;
                break;
            }
            if !seen.insert(id.clone()) {
                break;
            }
            path.push(id.clone());
            let Ok(Some(session)) = app.db.session_get(&id) else { break };
            if let Some(marker) = crate::codemode_agents::session_marker(&session.id, session.metadata.as_ref()) {
                if marker.closed == Some(true) {
                    dead = true;
                    break;
                }
                if !active.contains(&session.id) && !crate::codemode_agents::is_open_worker(&session.id) {
                    if !self.orphaned.iter().any(|s| s.id == session.id) {
                        self.orphaned.push(session);
                    }
                    dead = true;
                    break;
                }
            }
            current = session.parent_id;
        }
        for id in path {
            self.cache.insert(id, dead);
        }
        dead
    }
}

/// The session a non-subagent job belongs to.
fn recovery_session(recovery: &JobRecovery) -> Option<String> {
    serde_json::to_value(recovery).ok()?.get("sessionID")?.as_str().map(String::from)
}

/// Restart notices admitted without waking; a wake is held until every suspended session counted its restart
/// attempt (`notices.synthetic` in `resumeSuspendedSessions`), and never sent to a session the sweep resumes.
struct Notices {
    suspended: Arc<Mutex<HashSet<String>>>,
    /// Deferred wakes, `None` once recovery is done.
    wakes: Arc<Mutex<Option<Vec<String>>>>,
}

/// `recoverSubagent`'s answer.
enum Recovered {
    Resume,
    Held,
    None,
}

impl Notices {
    /// Admits a notice; with `resume`, the session is woken once recovery is done. A notice that asks for no wake
    /// stays in the inbox: a torn-down or worker session is not revived.
    async fn synthetic(&self, app: &crate::app::App, notice: SubagentNotice, resume: bool) -> Result<(), Admission> {
        let session = notice.session_id.clone();
        app.sessions.synthetic(&session, notice.id, notice.text, Some(notice.description), Some(notice.metadata), None).await?;
        if resume && !self.suspended.lock().contains(&session) {
            let mut wakes = self.wakes.lock();
            if let Some(wakes) = wakes.as_mut()
                && !wakes.contains(&session)
            {
                wakes.push(session);
            }
        }
        Ok(())
    }
}
