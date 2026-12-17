//! User shell commands (`!` prefix): `Session.shell` (`core/session/session.ts:179-222`,
//! `core/session/shell.ts`, `core/shell/result.ts`).

use std::sync::Arc;

use oc_schema::event::SessionEvent;
use oc_tools::host::ShellInvocation;
use oc_tools::shell::{result, select};

use crate::bus::Durable1;
use crate::runner::Engine;

/// `Session.ShellStartError` (2.4.3): a user shell command that could not start. The server answers it with
/// `503 ServiceUnavailableError{service: "shell"}` instead of a 500 defect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellStartError {
    pub session_id: String,
    pub message: String,
}

impl std::fmt::Display for ShellStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ShellStartError {}

impl Engine {
    /// Runs a user shell command to completion, recording shell started/ended and the synthetic notice.
    pub async fn session_shell(self: &Arc<Self>, session_id: &str, id: Option<String>, command: &str) -> anyhow::Result<()> {
        let session = self.app.sessions.get(session_id)?;
        let location = self.location(&session.location.directory).await?;
        // `SessionCwd.current`: with `machines` on, on this server's own Location, the command runs in the session's
        // working directory, which may be on a paired machine.
        let cwd = if session.location.workspace_id.is_none() && oc_config::flag::enabled(&location.entries, "machines") {
            self.app.db.session_cwd(session_id).ok().flatten().and_then(|place| oc_tools::environment::Place::from_json(&place))
        } else {
            None
        };
        let machine = match cwd.as_ref().filter(|cwd| !cwd.is_local()) {
            Some(cwd) => {
                let envs = oc_tools::environment::Environments { machines: self.app.machines(), cwd: None };
                Some(envs.lookup(&cwd.environment).map_err(|failed| ShellStartError { session_id: session_id.into(), message: failed.message })?)
            }
            None => None,
        };
        let shell = match &machine {
            Some(machine) => machine.shell(),
            None => select::resolve(select::Priority::Config, oc_config::fold::shell(&location.entries), Some(&self.app.global.bin)),
        };
        let mut env: std::collections::HashMap<String, String> = if session.location.workspace_id.is_some() || machine.is_some() {
            Default::default()
        } else {
            self.app.environments.lock().get(session_id).cloned().unwrap_or_else(|| std::env::vars().collect())
        };
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("OPENCODE_TERMINAL".into(), "1".into());
        let directory = cwd.as_ref().map_or_else(|| session.location.directory.clone(), |cwd| cwd.absolute.clone());
        let mut invocation = ShellInvocation { command: command.into(), cwd: directory, timeout: 0, shell, env };
        self.app.plugins.shell_before(&location.key, &mut invocation).await.map_err(|e| anyhow::anyhow!(e))?;
        let mut metadata = serde_json::Map::new();
        metadata.insert("sessionID".into(), session_id.into());
        metadata.insert("background".into(), true.into());
        let placement = oc_tools::shell::daemon::Placement {
            project_id: session.project_id.clone(),
            directory: location.directory.to_string_lossy().into_owned(),
            workspace_id: session.location.workspace_id.clone(),
            tool_call: None,
            waited: false,
        };
        let created = match &machine {
            Some(machine) => self.shell.spawn_remote(&invocation, metadata, &session.project_id, machine).await,
            None => self.shell.create(&invocation, metadata, &placement).await,
        };
        let started = match created {
            Ok(info) => info,
            Err(e) => {
                let mut meta = serde_json::Map::new();
                meta.insert("source".into(), "shell".into());
                meta.insert("state".into(), "error".into());
                self.app
                    .sessions
                    .synthetic(session_id, None, format!("User shell command failed to start:\n{command}\n\n{e}"), Some(command.into()), Some(meta), None)
                    .await?;
                return Err(ShellStartError { session_id: session_id.into(), message: e.to_string() }.into());
            }
        };
        self.app.bus.commit(vec![Durable1 {
            event: SessionEvent::ShellStarted { session_id: session_id.into(), shell: started.clone() },
            metadata: None,
            id: id.map(|m| m.replacen("msg_", "evt_", 1)),
        }])?;
        let entries = &location.entries;
        let max_lines = oc_config::fold::tool_output(entries).and_then(|t| t.max_lines).unwrap_or(2000) as usize;
        let max_bytes = oc_config::fold::tool_output(entries).and_then(|t| t.max_bytes).unwrap_or(51200) as usize;
        let _ = self.shell.wait(&started.id).await;
        let redactor = crate::env_secret::shell_redactor(&self.app.plugins, &location.key);
        let terminal = self.shell.result_with(&started, None, max_lines, max_bytes, redactor.as_deref()).await;
        let preview = self.shell.output_with(&started.id, None, Some(1024 * 1024), redactor.as_deref()).unwrap_or(oc_schema::message::ShellOutput {
            output: result::MISSING.into(),
            cursor: 0,
            size: 0,
            truncated: false,
        });
        self.app.bus.commit_one(SessionEvent::ShellEnded { session_id: session_id.into(), shell: terminal.info.clone(), output: preview })?;
        let note = result::user_notification(&terminal);
        // `resume: false`: delivered at the next drain, without waking.
        let _ = self.app.sessions.synthetic(session_id, None, note.text, None, Some(note.metadata), None).await;
        Ok(())
    }
}
