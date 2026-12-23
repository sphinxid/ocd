//! `shell` (`core/src/tool/plugin/shell.ts`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use futures::FutureExt;
use oc_machine::driver::MachineError;
use oc_schema::ToolContent;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::environment::Place;
use crate::file_access::{self, Kind};
use crate::host::{JobBlockResult, JobRecovery, JobStart, JobStatus, ShellInvocation, SyntheticMessage};
use crate::shell::result::{self as shell_result, Output};
use crate::shell::daemon::{Placement, ToolCall};
use crate::shell::service::{RemoteStartError, ShellService};
use crate::shell::{parse, select};
use crate::tool::{DefinitionContext, ErrorCause, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult, decode, meta};

pub const DEFAULT_TIMEOUT_MS: u64 = 2 * 60 * 1_000;
/// The longest a direct call waits in the foreground before its command moves to the background (2.6.4, #70287).
pub const MAX_TIMEOUT_MS: u64 = 10 * 60 * 1_000;
/// A Code Mode command's default timeout with `codemode_shell_timeout`, which stops it: there it never moves to the
/// background (`CODEMODE_TIMEOUT_MS`, 2.6.4 #69797).
pub const CODEMODE_TIMEOUT_MS: u64 = 10 * 60 * 1_000;
/// The longest timeout a Code Mode command takes with `codemode_shell_timeout` (`CODEMODE_MAX_TIMEOUT_MS`).
pub const CODEMODE_MAX_TIMEOUT_MS: u64 = 2 * 60 * 60 * 1_000;
/// How long a call the user interrupted waits for its stopped command to exit before settling with the output so
/// far (`INTERRUPT_WAIT`).
pub const INTERRUPT_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
/// How long a stopped command's job may take to settle from its exit before the call releases it.
const JOB_SETTLE_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// `ShellPersistent.wording.marker` (2.6.4, #71445): the `persistent` input's description, with `subagent_join` on.
pub const PERSISTENT_MARKER: &str = "Set persistent: true only when someone will use the process after you finish your task; a process started only to help you complete the task is not persistent.";
/// `ShellPersistent.wording.cleanup`: the description's line about stopping what nobody needs.
pub const PERSISTENT_CLEANUP: &str = "Before your final message, stop any background process you started that nobody needs after you finish.";
/// What a persistent shell asked for by an automation's code fails with.
pub const PERSISTENT_IN_AUTOMATION: &str = "Persistent shells cannot be started inside automations.";

/// `backgroundInstruction(true)` (2.6.4, `codemode_wait`): what a backgrounded command's result says once `wait` is
/// offered.
pub const WAIT_BACKGROUND_INSTRUCTION: &str = "You will be notified when the command finishes, with its output. Keep working on anything that doesn't depend on it, and call `wait` when you have nothing else to do. Don't poll, sleep, or re-read its output while waiting.";

/// `backgroundParameter(true)`: the `background` input's description once `wait` is offered.
pub const WAIT_BACKGROUND_PARAMETER: &str = "Run the command in the background and return immediately (useful for dev servers and long-running builds). You do not need to use '&' at the end of the command when using this parameter. You will be notified when it completes; call `wait` if you need the result before continuing. Don't poll for completion.";

/// `backgroundInstruction(wait)`: what a backgrounded command's result tells the model.
pub fn background_instruction(wait: bool) -> &'static str {
    if wait { WAIT_BACKGROUND_INSTRUCTION } else { BACKGROUND_INSTRUCTION }
}

pub const BACKGROUND_INSTRUCTION: &str = "You will be notified automatically when the command finishes. The notification will include the command's output. Unless the user explicitly asks otherwise, DO NOT poll for completion, even if you need the final result to continue. Repeatedly sleeping and reading or searching the output file is polling, not useful work. You may read the current output if it lets you do useful work now, but do not repeatedly check it while waiting for the command to finish. Keep working on anything that does not depend on the result. If you have nothing else to do, end your response; you will be resumed automatically when the command finishes.";

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    }
}

/// Tool description; `shell` is `ShellSelect.name(compatShell)` after the session hook.
pub fn description(shell: Option<&str>) -> String {
    description_for(shell, false)
}

/// [`description`] for the direct tool or, with `code_mode`, for `tools.shell` (`full_codemode`), which has no
/// timeout or background parameter (2.4.5).
pub fn description_for(shell: Option<&str>, code_mode: bool) -> String {
    description_with(shell, code_mode, false)
}

/// [`description_for`], where `code_mode_timeout` (`codemode_shell_timeout`) says a Code Mode command's timeout
/// stops it (2.6.4, #69797).
pub fn description_with(shell: Option<&str>, code_mode: bool, code_mode_timeout: bool) -> String {
    description_full(shell, code_mode, code_mode_timeout, false)
}

/// [`description_with`], where `persistent` (`subagent_join`, 2.6.4 #71445) adds the cleanup line.
pub fn description_full(shell: Option<&str>, code_mode: bool, code_mode_timeout: bool, persistent: bool) -> String {
    let mut parts = vec!["Execute a shell command and return its output.".to_string()];
    if let Some(shell) = shell {
        parts.push(format!("Commands run on {} using {shell}.", os_name()));
    }
    parts.extend(
        [
            "Quote file paths containing spaces or special characters.",
            "Prefer dedicated tools over shell commands when possible.",
            "When output is large, the full result is saved to a file and a truncated preview is returned.",
            "Rely on automatic truncation unless filtering the output is more useful.",
        ]
        .map(String::from),
    );
    // Code Mode has no background parameter, and no timeout without `codemode_shell_timeout`.
    if code_mode {
        parts.push(if code_mode_timeout {
            "A command still running after its timeout is stopped and the call throws.".into()
        } else {
            "Commands run until they exit.".into()
        });
    } else {
        parts.push("Commands still running after their timeout move to the background.".into());
        parts.push("Background commands return immediately, and you will be notified when they complete.".into());
    }
    if persistent {
        parts.push(PERSISTENT_CLEANUP.into());
    }
    parts.push("The current session ID is available in the OPENCODE_SESSION_ID environment variable.".into());
    parts.join(" ")
}

/// The input and output schemas of `tools.shell` (`CodeModeInput`, 2.4.5): no `timeout` or `background`. `shell` is
/// the compatible shell's name.
pub fn code_mode_definition(shell: Option<&str>) -> ToolDefinition {
    code_mode_definition_for(shell, false)
}

/// [`code_mode_definition`], or with `timeout` (`codemode_shell_timeout`, 2.6.4 #69797) `CodeModeTimeoutInput`, whose
/// `timeout` stops the command, and `CodeModeOutput`, without `shellID` or `pid`: a Code Mode command is never moved
/// to the background, so its result is always final.
pub fn code_mode_definition_for(shell: Option<&str>, timeout: bool) -> ToolDefinition {
    code_mode_definition_join(shell, timeout, false)
}

/// [`code_mode_definition_for`] with `join` (`subagent_join`, 2.6.4 #71445): the input takes `persistent`, the
/// description says to stop what nobody needs, and the output keeps `shellID` (a persistent command returns at once,
/// still running).
pub fn code_mode_definition_join(shell: Option<&str>, timeout: bool, join: bool) -> ToolDefinition {
    let mut definition = super::definition("shell", description_full(shell, true, timeout, join), include_str!("../../schemas/shell.json"));
    if let Some(properties) = definition.input_schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.shift_remove("background");
        properties.shift_remove("timeout");
        if timeout {
            properties.insert(
                "timeout".into(),
                json!({
                    "type": "integer",
                    "minimum": 0,
                    "description": format!("Stops the command and throws after this many milliseconds (default {CODEMODE_TIMEOUT_MS}, max {CODEMODE_MAX_TIMEOUT_MS}).")
                }),
            );
        }
        if join {
            properties.insert("persistent".into(), persistent_property());
        }
    }
    if timeout && !join && let Some(output) = definition.output_schema.as_mut() {
        if let Some(properties) = output.get_mut("properties").and_then(Value::as_object_mut) {
            properties.shift_remove("shellID");
            properties.shift_remove("pid");
            properties.insert("fullOutputPath".into(), json!({ "type": "string", "description": "File with the full output, when output was truncated" }));
            properties.insert(
                "output".into(),
                json!({ "type": "string", "description": "Combined stdout and stderr as one string; there are no separate stdout or stderr fields." }),
            );
        }
    }
    definition
}

/// `ShellPersistent.inputFields`: the marker as a model-facing input.
fn persistent_property() -> Value {
    json!({ "type": "boolean", "description": PERSISTENT_MARKER })
}

/// The direct tool's definition; with `join` (`subagent_join`) its input takes `persistent` and its description says
/// to stop what nobody needs.
pub fn direct_definition(shell: Option<&str>, join: bool) -> ToolDefinition {
    direct_definition_for(shell, join, false)
}

/// [`direct_definition`], where `wait` (`waitOffered`, 2.6.4 `codemode_wait`) points the `background` input at the
/// `wait` tool (`backgroundParameter`).
pub fn direct_definition_for(shell: Option<&str>, join: bool, wait: bool) -> ToolDefinition {
    let mut definition = super::definition("shell", description_full(shell, false, false, join), include_str!("../../schemas/shell.json"));
    if let Some(properties) = definition.input_schema.get_mut("properties").and_then(Value::as_object_mut) {
        if join {
            properties.insert("persistent".into(), persistent_property());
        }
        if wait && let Some(background) = properties.get_mut("background").and_then(Value::as_object_mut) {
            background.insert("description".into(), json!(WAIT_BACKGROUND_PARAMETER));
        }
    }
    definition
}

/// A finished command's result as its call or job reports it (`Output`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ShellOutput {
    pub base: Output,
    shell_id: Option<String>,
    running: bool,
    /// Seconds from the command's start to its end (or to now, for a command still running).
    wall_time_seconds: f64,
    /// The output file, when the output was cut or the command runs on in the background.
    full_output_path: Option<String>,
    pid: Option<u32>,
}

fn result_messages(output: &ShellOutput, timeout: Option<u64>) -> Vec<String> {
    result_messages_with(output, timeout, false)
}

/// `resultMessages(output, wait, timeout)`: a command still running says how it will be reported, `wait` pointing at
/// the `wait` tool.
fn result_messages_with(output: &ShellOutput, timeout: Option<u64>, wait: bool) -> Vec<String> {
    let notice = if output.running { Some(background_instruction(wait).to_string()) } else { shell_result::notice(&output.base, timeout) };
    // A command that printed nothing reads as `noOutput` (2.4.5, #68162).
    let mut out = vec![if output.base.output.is_empty() { shell_result::no_output(output.base.exit).to_string() } else { output.base.output.clone() }];
    if let Some(n) = notice {
        out.push(n);
    }
    out
}

/// `wallTimeSeconds`: elapsed seconds, never negative.
fn wall_time_seconds(started: u64, end: u64) -> f64 {
    end.saturating_sub(started) as f64 / 1_000.0
}

/// The structured output (`StructuredOutput`), in its schema's key order: small fields before the large output
/// (2.4.1).
fn structured(output: &ShellOutput) -> Value {
    let mut value = serde_json::Map::new();
    if let Some(id) = &output.shell_id {
        value.insert("shellID".into(), json!(id));
    }
    value.insert("exitCode".into(), output.base.exit.map_or(Value::Null, |exit| json!(exit)));
    if let Some(signal) = &output.base.signal {
        value.insert("signal".into(), json!(signal));
    }
    // Why the command ended without an exit code, when that is known (2.4.1).
    if let Some(killed) = &output.base.killed {
        value.insert("killed".into(), json!(killed));
    }
    // Whether the output was cut, on every result since 2.6.4 (#69788).
    value.insert("truncated".into(), json!(output.base.truncated));
    if let Some(path) = &output.full_output_path {
        value.insert("fullOutputPath".into(), json!(path));
    }
    if let Some(pid) = output.pid {
        value.insert("pid".into(), json!(pid));
    }
    // A JS number: whole seconds have no fraction.
    let seconds = output.wall_time_seconds;
    value.insert("wallTimeSeconds".into(), if seconds.fract() == 0.0 { json!(seconds as i64) } else { json!(seconds) });
    value.insert("output".into(), json!(output.base.output));
    Value::Object(value)
}

/// `timedOut`: the error a Code Mode or automation call fails with once its timeout stopped the command (2.6.4,
/// #69797). Only `codemode_shell_timeout` caps the timeout (`capped`), so only then does the message name the maximum.
fn timed_out_error(command: &str, timeout: u64, output: &ShellOutput, capped: bool) -> ToolError {
    let line = command.trim().split('\n').next().unwrap_or_default();
    // `line.slice(0, 80)` counts UTF-16 units; a cut never splits a character here.
    let units: usize = line.chars().map(char::len_utf16).sum();
    let shown = if units > 80 {
        let mut taken = 0;
        let cut: String = line.chars().take_while(|c| {
            taken += c.len_utf16();
            taken <= 80
        }).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    };
    let seconds = timeout as f64 / 1_000.0;
    let seconds = if seconds.fract() == 0.0 { format!("{}", seconds as u64) } else { format!("{seconds}") };
    let mut parts = vec![if !capped {
        format!("`{shown}` was stopped at its {seconds}-second timeout. If it needs longer, pass a larger timeout.")
    } else if timeout >= CODEMODE_MAX_TIMEOUT_MS {
        format!("`{shown}` was stopped at its {seconds}-second timeout, the maximum.")
    } else {
        format!("`{shown}` was stopped at its {seconds}-second timeout. If it needs longer, pass a larger timeout (max {CODEMODE_MAX_TIMEOUT_MS}).")
    }];
    let printed = &output.base.output;
    parts.push(if printed.is_empty() {
        "It printed nothing.".to_string()
    } else {
        format!("Output so far:\n{}", printed.strip_suffix('\n').unwrap_or(printed))
    });
    if let Some(path) = &output.full_output_path {
        parts.push(format!("Full output: {path}"));
    }
    ToolError::new(parts.join("\n\n"))
}

fn tool_result(output: ShellOutput, timeout: Option<u64>) -> ToolResult {
    tool_result_with(output, timeout, false)
}

/// `toolResult(output, wait, timeout)`.
fn tool_result_with(output: ShellOutput, timeout: Option<u64>, wait: bool) -> ToolResult {
    let mut metadata = meta(vec![("status", json!(if output.running { "running" } else { "completed" }))]);
    for (k, v) in shell_result::metadata(&output.base) {
        metadata.insert(k, v);
    }
    if let Some(id) = &output.shell_id {
        metadata.insert("shellID".into(), json!(id));
    }
    if let Some(pid) = output.pid {
        metadata.insert("pid".into(), json!(pid));
    }
    ToolResult {
        content: result_messages_with(&output, timeout, wait).into_iter().map(|text| ToolContent::Text { text }).collect(),
        output: Some(structured(&output)),
        metadata: Some(metadata),
    }
}

/// `backgroundText`: what a call whose command moved to the background returns; `timeout` (ms) when its foreground
/// timeout moved it there.
fn background_text(info: &oc_schema::message::ShellInfo, timeout: Option<u64>) -> String {
    let mut lines = vec![format!("Command moved to the background (shell ID: {}).", info.id)];
    if let Some(pid) = info.pid {
        lines.push(format!("PID: {pid}"));
    }
    lines.push(format!("Output is streaming to: {}", info.file));
    if let Some(timeout) = timeout {
        lines.push(String::new());
        lines.push(format!(
            "The command did not finish within its timeout of {} seconds and was moved to the background. Do not start another copy while it is running.",
            crate::util::js::number(timeout as f64 / 1_000.0)
        ));
    }
    lines.join("\n")
}

fn background_result(info: &oc_schema::message::ShellInfo, now: u64, timeout: Option<u64>) -> ShellOutput {
    ShellOutput {
        base: Output { output: background_text(info, timeout), truncated: false, ..Default::default() },
        shell_id: Some(info.id.clone()),
        running: true,
        wall_time_seconds: wall_time_seconds(info.time.started, now),
        full_output_path: Some(info.file.clone()),
        pid: info.pid,
    }
}

/// Stops the command when the job's run is dropped before it settled: cancelling the job (or interrupting the call
/// that waits for it) stops the command but keeps it, output file included (`onInterrupt` → `shell.stop`, 2.3.0).
///
/// The call holds one too, with its job once started: upstream's call is uninterruptible from spawning the command
/// to blocking on its job, and an interrupt while it blocks cancels the job (`onInterrupt` → `jobs.cancel`). Here an
/// interrupted call is dropped wherever it waits, so the stop and the cancel come from the drop; without them the
/// job would keep waiting for the command, which would run on.
struct StopOnDrop {
    service: Arc<ShellService>,
    id: String,
    armed: bool,
    job: Option<(Arc<dyn crate::host::ToolHost>, String)>,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        // A server handing its daemon over leaves the command (and its job) running for the next server, which takes
        // the call over and moves the command to the background.
        if !self.armed || self.service.handoff_prepared() {
            return;
        }
        let _ = self.service.stop(&self.id, oc_schema::message::ShellStatus::Killed);
        if let (Some((host, job)), Ok(runtime)) = (self.job.take(), tokio::runtime::Handle::try_current()) {
            runtime.spawn(async move {
                let _ = host.job_cancel(&job).await;
            });
        }
    }
}

#[derive(Deserialize)]
struct Input {
    command: String,
    workdir: Option<String>,
    timeout: Option<u64>,
    background: Option<bool>,
    /// Read only with `subagent_join` on; otherwise the key is ignored, as an unknown one is.
    persistent: Option<bool>,
}

/// Appends `dirname(rg)` to the `PATH` variable, whatever its case, with the platform's delimiter.
pub fn append_path(env: &mut HashMap<String, String>, rg: &std::path::Path) {
    let key = env.keys().find(|name| name.eq_ignore_ascii_case("PATH")).cloned().unwrap_or_else(|| "PATH".into());
    let dir = rg.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let delimiter = if cfg!(windows) { ";" } else { ":" };
    let joined = [env.get(&key).cloned().unwrap_or_default(), dir].into_iter().filter(|v| !v.is_empty()).collect::<Vec<_>>().join(delimiter);
    env.insert(key, joined);
}

pub struct ShellTool {
    service: Arc<ShellService>,
    ripgrep: Option<Arc<crate::ripgrep::Ripgrep>>,
}

impl ShellTool {
    pub fn new(service: Arc<ShellService>) -> Self {
        Self { service, ripgrep: None }
    }

    /// The rg the grep and glob tools use; when one is already there its folder ends the command's `PATH`.
    pub fn with_ripgrep(mut self, ripgrep: Arc<crate::ripgrep::Ripgrep>) -> Self {
        self.ripgrep = Some(ripgrep);
        self
    }

    /// Compatible shell for this context (`ShellSelect.resolve({priority:"compat"})`).
    pub fn compatible_shell(ctx: &ToolContext) -> String {
        select::resolve(select::Priority::Compat, ctx.config.shell.as_deref(), Some(&ctx.global.bin))
    }

    /// Stops the command of a call the user asked to stop, and fails the call with the output so far. The command
    /// stays observable, output file included (`cancelled`, 2.3.0).
    async fn cancelled(&self, ctx: &ToolContext, info: &oc_schema::message::ShellInfo, job_id: &str) -> ToolError {
        let _ = self.service.stop(&info.id, oc_schema::message::ShellStatus::Killed);
        // The stop escalates to SIGKILL on its own; the session does not wait for that to settle the call.
        let redactor = ctx.host.secret_redactor();
        let result = self
            .service
            .result_with(info, Some(INTERRUPT_WAIT), ctx.config.max_lines(), ctx.config.max_bytes(), redactor.as_deref())
            .await;
        // The stopped job settles from the same exit (`completed`, as upstream's job fiber sees the exit first); this
        // only releases it. A command still running is cancelled with its job.
        if result.info.status != oc_schema::message::ShellStatus::Running {
            let _ = tokio::time::timeout(JOB_SETTLE_WAIT, ctx.host.job_wait(job_id)).await;
        }
        let _ = ctx.host.job_cancel(job_id).await;
        let stopped = shell_result::interrupted(&result);
        // The notice ends the message; renderers show what precedes it as the output, like a finished call's.
        ToolError::new(stopped.message).with_metadata(meta(vec![
            ("interrupted", json!(true)),
            ("truncated", json!(result.capture.as_ref().is_some_and(|c| c.truncated))),
            ("shellID", json!(info.id)),
            ("notice", json!(stopped.notice)),
        ]))
    }

    async fn prepare(&self, invocation: &mut ShellInvocation, ctx: &ToolContext, leaf: &str) -> Result<u64, ToolError> {
        let target = file_access::resolve(ctx, &invocation.cwd, Some(Kind::Directory));
        invocation.cwd = target.absolute.to_string_lossy().into_owned();
        let timeout = invocation.timeout;
        let parsed = match parse::scan(&invocation.command, &invocation.shell, &invocation.cwd, &ctx.global.home) {
            Ok(parsed) => parsed,
            Err(opaque) => {
                unanalyzable(ctx, &invocation.command, &opaque, leaf).await?;
                return working_directory(&target.absolute).map(|()| timeout).map_err(|message| ToolError::with_cause(leaf, ErrorCause::Error(message)));
            }
        };
        let directories: Vec<_> = parsed
            .directories
            .iter()
            .map(|dir| {
                let absolute = file_access::resolve_path(&target.absolute, dir, &ctx.global.home);
                file_access::resolve(ctx, &absolute.to_string_lossy(), Some(Kind::Directory))
            })
            .collect();
        let mut targets = vec![&target];
        targets.extend(directories.iter());
        file_access::authorize_external(ctx, &targets, None).await.map_err(super::perm(leaf))?;
        if !parsed.commands.is_empty() {
            super::assert(
                ctx,
                "shell",
                parsed.commands.iter().map(|c| c.resource.clone()).collect(),
                Some(parsed.commands.iter().map(|c| c.save.clone()).collect()),
                None,
            )
            .await
            .map_err(super::perm(leaf))?;
        }
        working_directory(&target.absolute).map_err(|message| ToolError::with_cause(leaf, ErrorCause::Error(message)))?;
        Ok(timeout)
    }
}

impl ShellTool {
    /// [`ShellTool::prepare`] with `machines` on: the command runs in the environment of its resolved working
    /// directory, possibly a paired machine, whose paths follow that machine's own rules and home.
    async fn prepare_at(
        &self,
        invocation: &mut ShellInvocation,
        ctx: &ToolContext,
        leaf: &str,
        requested: (&str, &file_access::Target),
        working: &Place,
    ) -> Result<u64, ToolError> {
        // Resolved before the hooks ran; only a hook that moved the working directory needs it resolved again. It
        // always resolves from a base, so a moved path is a plain path on the machine the command was asked for.
        let target = if invocation.cwd == requested.0 {
            requested.1.clone()
        } else {
            let base = if requested.1.environment() == working.environment { working.clone() } else { place_of(requested.1) };
            file_access::resolve_at(ctx, &invocation.cwd, Some(Kind::Directory), Some(&base))
                .await
                .map_err(|failed| failed.into_tool_error(leaf))?
        };
        invocation.cwd = target.path();
        let timeout = invocation.timeout;
        let scanned = match &target.machine {
            None => parse::scan(&invocation.command, &invocation.shell, &invocation.cwd, &ctx.global.home),
            Some(_) => parse::scan_remote(&invocation.command, &invocation.shell, &invocation.cwd),
        };
        let parsed = match scanned {
            Ok(parsed) => parsed,
            Err(opaque) => {
                unanalyzable(ctx, &invocation.command, &opaque, leaf).await?;
                return working_directory_upfront(&target).await.map(|()| timeout).map_err(|e| workdir_error(leaf, e));
            }
        };
        // Directory arguments are relative to the command's working directory on the same machine.
        let base = place_of(&target);
        let mut directories = Vec::new();
        for dir in &parsed.directories {
            let resolved = file_access::resolve_at(ctx, dir, Some(Kind::Directory), Some(&base))
                .await
                .map_err(|failed| failed.into_tool_error(leaf))?;
            directories.push(resolved);
        }
        let mut targets = vec![&target];
        targets.extend(directories.iter());
        file_access::authorize_external(ctx, &targets, None).await.map_err(super::perm(leaf))?;
        if !parsed.commands.is_empty() {
            super::assert(
                ctx,
                "shell",
                parsed.commands.iter().map(|c| c.resource.clone()).collect(),
                Some(parsed.commands.iter().map(|c| c.save.clone()).collect()),
                None,
            )
            .await
            .map_err(super::perm(leaf))?;
        }
        working_directory_upfront(&target).await.map_err(|e| workdir_error(leaf, e))?;
        Ok(timeout)
    }
}

/// A target as a place, the base its sibling paths resolve from.
fn place_of(target: &file_access::Target) -> Place {
    Place { absolute: target.path(), environment: target.environment().to_string() }
}

/// [`working_directory`] before the command starts, in this server's environment only (2.5.1, #69227): a paired
/// machine's worker checks the directory as it starts the command, so the round trip for a stat is saved there, and
/// the directory is asked of the machine only once a start failed ([`machine_working_directory`]).
async fn working_directory_upfront(target: &file_access::Target) -> Result<(), crate::environment::Failed> {
    match &target.machine {
        None => working_directory(&target.absolute).map_err(|message| crate::environment::Failed { message, machine: false }),
        Some(_) => Ok(()),
    }
}

/// What is wrong with a working directory on machine `id` that is not a directory (`None`: nothing is there).
fn machine_working_directory(id: &str, abs: &str, kind: Option<oc_machine::wire::FileType>) -> String {
    match kind {
        None => format!("Working directory does not exist on {id}: {abs}"),
        Some(_) => format!("Working directory is not a directory: {abs}"),
    }
}

/// A working directory that can't be used: a machine's failure says why, anything else is the call's cause.
fn workdir_error(leaf: &str, failed: crate::environment::Failed) -> ToolError {
    if failed.machine {
        return failed.into_tool_error(leaf);
    }
    ToolError::with_cause(leaf, ErrorCause::Error(failed.message))
}

/// A command that failed on a machine: the tool's message says why, and the cause keeps the reason.
fn on_machine(leaf: &str, reason: String) -> ToolError {
    ToolError::with_cause(crate::environment::with_reason(leaf, &reason), ErrorCause::Error(reason))
}

/// Approval can outlive the directory, so validate it immediately before spawning.
fn working_directory(path: &std::path::Path) -> Result<(), String> {
    let abs = path.to_string_lossy();
    match std::fs::metadata(path) {
        Err(_) => Err(format!("Working directory does not exist: {abs}")),
        Ok(m) if !m.is_dir() => Err(format!("Working directory is not a directory: {abs}")),
        Ok(_) => Ok(()),
    }
}

/// `ShellPermissions.UnverifiableError`'s message.
pub fn unverifiable_message(reason: &str) -> String {
    format!(
        "Portable shell scanner cannot analyze command: {reason}. A shell deny rule is configured and the command cannot be checked against it; rewrite it without eval or other dynamic execution."
    )
}

/// A command the scanner can't analyze (2.4.1, #65269). With any shell deny rule it fails, since its subcommands
/// can't be checked against the rule. Otherwise it may reach any directory, so only rules allowing every directory
/// settle `external_directory`, and the whole command is asked as one `shell` resource; neither approval is saved as
/// a pattern.
async fn unanalyzable(ctx: &ToolContext, command: &str, opaque: &parse::OpaqueError, leaf: &str) -> Result<(), ToolError> {
    let rules = ctx.host.permission_rules(&ctx.session_id, &ctx.agent).await;
    // 2.4.3 `PermissionPolicy.hasDeny`: a deny a later blanket rule overrides doesn't count.
    if crate::policy::has_deny("shell", &rules) {
        return Err(ToolError::with_cause(leaf, ErrorCause::Error(unverifiable_message(&opaque.reason))));
    }
    super::assert(ctx, "external_directory", vec!["*".into()], None, None).await.map_err(super::perm(leaf))?;
    super::assert(ctx, "shell", vec![command.to_string()], None, Some(meta(vec![("reason", json!(opaque.reason))])))
        .await
        .map_err(super::perm(leaf))
}

/// The session location's secret redactor, read when asked.
fn redaction(ctx: &ToolContext) -> Redaction {
    let host = ctx.host.clone();
    Arc::new(move || host.secret_redactor())
}

/// A shell command's job run and the structured result it settles with (`startJob`).
pub struct ShellJob {
    pub run: futures::future::BoxFuture<'static, Result<String, String>>,
    pub settled: tokio::sync::watch::Receiver<Option<ShellOutput>>,
}

/// `startJob`'s run: waits for the command's result and renders it. Dropping the run before it settles (its job
/// cancelled or its registry closing) stops the command, keeping it and its output file, unless the server is
/// handing its daemon over. `timeout` is the call's final timeout, for the timed-out notice.
/// Where a shell job gets the secret redactor its result is scrubbed with, when the command ends.
pub type Redaction = Arc<dyn Fn() -> Option<Arc<crate::redact::Redactor>> + Send + Sync>;

pub fn job(
    service: Arc<ShellService>,
    started: oc_schema::message::ShellInfo,
    max_lines: usize,
    max_bytes: usize,
    timeout: Option<Arc<AtomicU64>>,
    redaction: Option<Redaction>,
) -> ShellJob {
    let (settled_tx, settled) = tokio::sync::watch::channel::<Option<ShellOutput>>(None);
    let guard = StopOnDrop { service: service.clone(), id: started.id.clone(), armed: true, job: None };
    let run = async move {
        // The whole guard moves into the run, so dropping the run drops it.
        let mut guard = guard;
        // Waits for the exit first, so the redactor covers secrets set while the command ran.
        let _ = service.wait(&started.id).await;
        let redactor = redaction.and_then(|redaction| redaction());
        let result = service.result_with(&started, None, max_lines, max_bytes, redactor.as_deref()).await;
        guard.armed = false;
        if result.capture.is_none() {
            return Err("Command failed".to_string());
        }
        let completed = result.info.time.completed.unwrap_or_else(crate::util::now_ms);
        let truncated = result.capture.as_ref().is_some_and(|c| c.truncated);
        let output = ShellOutput {
            base: shell_result::output(&result),
            wall_time_seconds: wall_time_seconds(result.info.time.started, completed),
            full_output_path: truncated.then(|| result.info.file.clone()),
            ..Default::default()
        };
        let text = result_messages(&output, timeout.map(|t| t.load(Ordering::SeqCst))).join("\n\n");
        let _ = settled_tx.send(Some(output));
        Ok(text)
    };
    ShellJob { run: Box::pin(run), settled }
}

/// `Object.assign(metadata, ShellResult.backgroundMetadata(output))` (2.6.4, #70665): once the command settles, its
/// job records where the command's own text ends in its result (`outputLength`), before the job ends, so a `wait`
/// that claims the result keeps the exit notice after its preview.
pub fn annotate_on_settle(
    run: futures::future::BoxFuture<'static, Result<String, String>>,
    settled: tokio::sync::watch::Receiver<Option<ShellOutput>>,
    annotate: impl FnOnce(oc_schema::Metadata) -> futures::future::BoxFuture<'static, ()> + Send + 'static,
) -> futures::future::BoxFuture<'static, Result<String, String>> {
    Box::pin(async move {
        let ran = run.await;
        let output = settled.borrow().clone();
        if let Some(output) = output {
            annotate(shell_result::background_metadata(&output.base)).await;
        }
        ran
    })
}

/// `backgroundToolResult`: the tool result of a call whose command moved to the background, narrowed to what a
/// backgrounded command reports so it can be published as is: its content and metadata.
pub fn background_tool_result(info: &oc_schema::message::ShellInfo) -> (Vec<ToolContent>, oc_schema::Metadata) {
    background_tool_result_with(info, false)
}

/// [`background_tool_result`], where `wait` (`waitOffered`) points the instruction at the `wait` tool.
pub fn background_tool_result_with(info: &oc_schema::message::ShellInfo, wait: bool) -> (Vec<ToolContent>, oc_schema::Metadata) {
    let mut metadata = meta(vec![("shellID", json!(info.id)), ("status", json!("running")), ("truncated", json!(false))]);
    if let Some(pid) = info.pid {
        metadata.insert("pid".into(), json!(pid));
    }
    let content = [background_text(info, None), background_instruction(wait).to_string()].into_iter().map(|text| ToolContent::Text { text }).collect();
    (content, metadata)
}

/// The notice a background command's settled job leaves its session (`notify`): the job's rendered output when it
/// completed, its error, or `Cancelled`.
pub fn job_notice(shell_id: &str, job: &crate::host::JobInfo, command: &str, settled: Option<&ShellOutput>) -> shell_result::Notification {
    let text = match (settled, job.status) {
        (Some(_), _) => job.output.clone().unwrap_or_default(),
        (None, JobStatus::Error) => job.error.clone().unwrap_or_else(|| "Command failed".into()),
        _ => "Cancelled".into(),
    };
    shell_result::notification(shell_id, Some(&job.id), command, job.status.as_str(), &text, settled.map(|o| &o.base))
}

fn spawn_notifier(ctx: &ToolContext, job_id: String, shell_id: String, command: String, settled: tokio::sync::watch::Receiver<Option<ShellOutput>>) {
    let host = ctx.host.clone();
    let session_id = ctx.session_id.clone();
    let worker = host.open_worker(&session_id);
    tokio::spawn(async move {
        let Ok(Some(info)) = host.job_wait(&job_id).await else { return };
        if info.status == JobStatus::Running {
            return;
        }
        // A Code Mode worker being torn down or closed gets no notice; its row is acknowledged (2.4.5). Nor does a
        // command whose result a `wait` already returned inline (2.6.4).
        if host.notices_dropped(&session_id, worker).await || !host.job_deliver(&job_id).await {
            if let Some(id) = &info.notification_id {
                let _ = host.job_complete_background(id).await;
            }
            return;
        }
        let output = if info.status == JobStatus::Completed {
            let mut rx = settled;
            loop {
                if let Some(out) = rx.borrow().clone() {
                    break Some(out);
                }
                if rx.changed().await.is_err() {
                    break None;
                }
            }
        } else {
            None
        };
        let note = job_notice(&shell_id, &info, &command, output.as_ref());
        let _ = host
            .session_synthetic(SyntheticMessage {
                id: info.notification_id.clone(),
                session_id,
                description: command.clone(),
                text: note.text,
                metadata: note.metadata,
                unlocated: true,
            })
            .await;
        if let Some(id) = &info.notification_id {
            let _ = host.job_complete_background(id).await;
        }
    });
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }

    fn definition(&self, ctx: &DefinitionContext) -> ToolDefinition {
        let shell = ctx.shell.as_deref().map(select::name);
        direct_definition_for(shell.as_deref(), ctx.subagent_join, ctx.wait_offered)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let input: Input = decode(input)?;
        // Listens for the user's stop for the whole call, starting before the command does, so a stop always reaches
        // this tool instead of interrupting it, even while the command starts.
        let listener = ctx.stop.listen();
        let stopped = || {
            let listener = listener.as_ref();
            async move {
                match listener {
                    Some(listener) => listener.stopped().await,
                    None => std::future::pending().await,
                }
            }
        };
        let leaf = format!("Unable to execute command: {}", input.command);
        // `subagent_join` (2.6.4, #71445): a persistent command outlives its call, so it always runs in the background
        // and without a timeout; an automation's code has nobody to keep one for.
        let join = ctx.config.subagent_join;
        if join && input.persistent == Some(true) && ctx.host.automation() {
            return Err(ToolError::new(PERSISTENT_IN_AUTOMATION));
        }
        let persistent = join && input.persistent == Some(true);
        let background = input.background == Some(true) || persistent;
        // A background command's timeout stops it, and so does a Code Mode command's: only the script's own timeout
        // moves the script, with the command, to the background. Without `codemode_shell_timeout` a Code Mode command
        // runs until it exits, or until an automation's time limit stops the program (2.4.5, 2.6.4 #69797).
        let stops = background || ctx.codemode;
        let code_mode_timeout = ctx.codemode && ctx.config.codemode_shell_timeout;
        // A foreground or Code Mode timeout of 0 falls back to the default, so it can't block until the command exits.
        // A direct one is capped at ten minutes (2.6.4, #70287), a Code Mode one at two hours.
        let timeout = if code_mode_timeout {
            input.timeout.filter(|t| *t > 0).unwrap_or(CODEMODE_TIMEOUT_MS).min(CODEMODE_MAX_TIMEOUT_MS)
        } else if stops {
            input.timeout.unwrap_or(0)
        } else {
            input.timeout.filter(|t| *t > 0).unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS)
        };
        // An automation's code has nobody to hear how a backgrounded command ends. There a timeout stops the command
        // and fails the call, and the command gets no job (2.4.3, #65626).
        let automation = ctx.host.automation();
        let timeout_backgrounds = !stops && !automation;
        // With `machines` on, the command runs in the environment of its resolved working directory: the session's
        // cwd by default, which may be on a paired machine (2.4.5).
        let environments = ctx.host.environments();
        let placed = match &environments {
            None => None,
            Some(envs) => {
                let working = envs.cwd.clone().unwrap_or_else(|| Place::local(ctx.directory.to_string_lossy()));
                let cwd = input.workdir.clone().unwrap_or_else(|| working.absolute.clone());
                let base = input.workdir.is_none().then_some(&working);
                let target = tokio::select! {
                    biased;
                    _ = stopped() => return Err(ToolError::new("Command interrupted by the user before it started.")),
                    target = file_access::resolve_at(&ctx, &cwd, Some(Kind::Directory), base) => {
                        target.map_err(|failed| failed.into_tool_error(leaf.clone()))?
                    }
                };
                Some((cwd, target, working))
            }
        };
        let machine = placed.as_ref().and_then(|(_, target, _)| target.machine.clone());
        let shell = match &machine {
            Some(machine) => machine.shell(),
            None => Self::compatible_shell(&ctx),
        };
        let base_env: HashMap<String, String> = if ctx.workspace_id.is_some() || machine.is_some() {
            HashMap::new()
        } else {
            match ctx.host.session_environment(&ctx.session_id).await {
                Some(env) => env,
                None => std::env::vars().collect(),
            }
        };
        let mut invocation = ShellInvocation {
            command: input.command.clone(),
            cwd: match &placed {
                Some((cwd, _, _)) => cwd.clone(),
                None => input.workdir.clone().unwrap_or_else(|| ctx.directory.to_string_lossy().into_owned()),
            },
            timeout,
            shell,
            env: base_env,
        };
        crate::shell::non_interactive(&mut invocation.env);
        ctx.host.shell_create_before(&mut invocation).await.map_err(|m| ToolError::with_cause(leaf.clone(), ErrorCause::Error(m)))?;
        invocation.env.insert("AGENT".into(), "1".into());
        invocation.env.insert("OPENCODE".into(), "1".into());
        if invocation.env.get("AI_AGENT").is_none_or(|v| v.is_empty()) {
            invocation.env.insert("AI_AGENT".into(), "opencode".into());
        }
        invocation.env.insert("OPENCODE_SESSION_ID".into(), ctx.session_id.clone());
        // The rg the grep and glob tools use, if already there (the shell never downloads it), appended so an rg
        // already on the user's PATH still wins (2.4.5, #67392). Only in the server's own environment.
        if let Some(rg) = self.ripgrep.as_ref().filter(|_| ctx.workspace_id.is_none() && machine.is_none()).and_then(|r| r.installed()) {
            append_path(&mut invocation.env, &rg);
        }
        // Asking for permission can take a while; a stop then ends the call before any command starts.
        let final_timeout = tokio::select! {
            biased;
            _ = stopped() => return Err(ToolError::new("Command interrupted by the user before it started.")),
            prepared = async {
                match &placed {
                    None => self.prepare(&mut invocation, &ctx, &leaf).await,
                    Some((cwd, target, working)) => self.prepare_at(&mut invocation, &ctx, &leaf, (cwd, target), working).await,
                }
            } => prepared?,
        };
        // A persistent shell has no timeout, and a direct foreground timeout moves the command to the background
        // instead of stopping it. Set after the hooks, so one that changed the timeout can't arm a timer.
        let final_timeout = if persistent { 0 } else { final_timeout };
        if timeout_backgrounds || persistent {
            invocation.timeout = 0;
        }

        let placement = Placement {
            project_id: ctx.project_id.clone(),
            directory: ctx.directory.to_string_lossy().into_owned(),
            workspace_id: ctx.workspace_id.clone(),
            tool_call: Some(ToolCall {
                session_id: ctx.session_id.clone(),
                assistant_message_id: ctx.message_id.clone(),
                call_id: ctx.call_id.clone(),
            }),
            waited: timeout_backgrounds,
        };
        // The call in the transcript that started the command, so clients can tell whose it is (2.4.3, #66402), and
        // (2.4.5, #67039) whether it started in the background.
        let mut fields = vec![
            ("sessionID", json!(ctx.session_id)),
            ("callID", json!(ctx.parent_call_id.as_deref().unwrap_or(&ctx.call_id))),
        ];
        if background {
            fields.push(("background", json!(true)));
        }
        if persistent {
            fields.push(("persistent", json!(true)));
        }
        let metadata = meta(fields);
        let working_local = placed.as_ref().is_none_or(|(_, _, working)| working.is_local());
        let local = |m: String| ToolError::with_cause(leaf.clone(), ErrorCause::Error(m));
        let created = match &machine {
            // On a paired machine, its worker writes the output file there. A start the machine refused may be the
            // working directory's fault: only then is the directory asked of the machine, to say what is wrong with
            // it. An offline machine, or one whose answer was lost, is asked nothing more (2.5.1, #69227).
            // A start that failed on the machine says why (see `with_reason`); this server's own failure does not.
            Some(machine) => match self.service.start_remote(&invocation, metadata, &ctx.project_id, machine).await {
                Ok(info) => Ok(info),
                Err(RemoteStartError::Machine(error @ (MachineError::NotSent { .. } | MachineError::Unknown { .. }))) => {
                    Err(on_machine(&leaf, error.to_string()))
                }
                Err(RemoteStartError::Local(message)) => Err(ToolError::with_cause(leaf.clone(), ErrorCause::Error(message))),
                Err(RemoteStartError::Machine(error)) => {
                    let kind = tokio::select! {
                        biased;
                        _ = stopped() => return Err(ToolError::new("Command interrupted by the user before it started.")),
                        kind = machine.type_following(&invocation.cwd) => kind,
                    };
                    // A directory, or a stat that failed too, leaves the start's own error.
                    match kind {
                        Ok(kind) if kind != Some(oc_machine::wire::FileType::Directory) => {
                            return Err(on_machine(&leaf, machine_working_directory(&machine.id, &invocation.cwd, kind)));
                        }
                        _ => Err(on_machine(&leaf, error.to_string())),
                    }
                }
            },
            // A local command while the session's cwd is on a machine: its output path says it is this server's.
            None if !working_local => self.service.spawn_prefixed(&invocation, metadata, &ctx.project_id, crate::environment::LOCAL).await.map_err(local),
            None => self.service.create(&invocation, metadata, &placement).await.map_err(local),
        };
        let info = created?;
        ctx.progress(meta(vec![("shellID", json!(info.id))]));
        // 2.4.6 (#68371): only `execute` saves durable data on its running part, so a direct call saves nothing here.
        // Settled or not, the call ends here unless it is dropped (interrupted) first.
        let mut interrupted = StopOnDrop { service: self.service.clone(), id: info.id.clone(), armed: true, job: None };
        let mode = Mode { background, timeout_backgrounds, automation, persistent };
        let ended = self.started(info, mode, final_timeout, leaf, listener.as_ref(), &mut interrupted, ctx).await;
        interrupted.armed = false;
        ended
    }
}

/// How a started command's call waits.
#[derive(Clone, Copy)]
struct Mode {
    background: bool,
    /// Its timeout moves it to the background (a direct foreground command), rather than stopping it.
    timeout_backgrounds: bool,
    /// Started by an automation's code: no job, and the call waits until the command exits.
    automation: bool,
    /// Marked persistent (`subagent_join`): its job and recovery carry the marker.
    persistent: bool,
}

impl ShellTool {
    /// The call once its command started: starts its job, then moves it to the background or waits for it.
    #[allow(clippy::too_many_arguments)]
    async fn started(
        &self,
        info: oc_schema::message::ShellInfo,
        mode: Mode,
        final_timeout: u64,
        leaf: String,
        listener: Option<&crate::tool::StopListener>,
        interrupted: &mut StopOnDrop,
        ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let stopped = || async move {
            match listener {
                Some(listener) => listener.stopped().await,
                None => std::future::pending().await,
            }
        };
        // `finalTimeout`: the limit the invocation ended up with, cleared once the command moves to the background,
        // so the notices say how long it waited.
        let final_timeout = Arc::new(AtomicU64::new(final_timeout));
        let ShellJob { run, settled: settled_rx } =
            job(self.service.clone(), info.clone(), ctx.config.max_lines(), ctx.config.max_bytes(), Some(final_timeout.clone()), Some(redaction(&ctx)));
        if mode.automation {
            // The command runs until it exits (or its timeout stops it); an interrupt drops the run, which stops it.
            let ran = tokio::select! {
                ran = run => ran,
                _ = ctx.cancel.cancelled() => return Err(ToolError::interrupted()),
            };
            let output = settled_rx.borrow().clone();
            let timeout = Some(final_timeout.load(Ordering::SeqCst));
            return match (ran, output) {
                (Ok(_), Some(output)) if output.base.timeout == Some(true) => Err(timed_out_error(
                    &info.command,
                    timeout.unwrap_or_default(),
                    &output,
                    ctx.codemode && ctx.config.codemode_shell_timeout,
                )),
                (Ok(_), Some(output)) => Ok(tool_result(output, timeout)),
                (Err(m), _) => Err(ToolError::with_cause(leaf, ErrorCause::Error(m))),
                (Ok(_), None) => Err(ToolError::with_cause(leaf, ErrorCause::Error("Command failed".into()))),
            };
        }
        let job = ctx
            .host
            .job_start(JobStart {
                id: info.id.clone(),
                kind: "shell".into(),
                title: Some(info.command.clone()),
                metadata: {
                    let mut fields = vec![("sessionID", json!(ctx.session_id)), ("shellID", json!(info.id))];
                    if mode.persistent {
                        fields.push(("persistent", json!(true)));
                    }
                    meta(fields)
                },
                recovery: Some(JobRecovery::Shell {
                    session_id: ctx.session_id.clone(),
                    shell_id: info.id.clone(),
                    command: info.command.clone(),
                    persistent: mode.persistent.then_some(true),
                }),
                run: annotate_on_settle(run, settled_rx.clone(), {
                    let (host, id) = (ctx.host.clone(), info.id.clone());
                    move |metadata| Box::pin(async move { host.job_annotate(&id, metadata).await })
                }),
            })
            .await
            .map_err(|m| ToolError::with_cause(leaf.clone(), ErrorCause::Error(m)))?;
        interrupted.job = Some((ctx.host.clone(), job.id.clone()));
        // Stopped while the command was starting: stop it now.
        if listener.is_some_and(|l| l.stopped().now_or_never().is_some()) {
            return Err(self.cancelled(&ctx, &info, &job.id).await);
        }

        if mode.background {
            let _ = ctx.host.job_background(&job.id).await;
            spawn_notifier(&ctx, job.id.clone(), info.id.clone(), info.command.clone(), settled_rx);
            return Ok(tool_result_with(background_result(&info, crate::util::now_ms(), None), None, ctx.config.wait_offered));
        }

        // Past its timeout, a direct foreground command moves to the background (#63699). Any other timeout stops the
        // command, which the shell service does.
        let limit = final_timeout.load(Ordering::SeqCst);
        let deadline = (mode.timeout_backgrounds && limit > 0).then(|| tokio::time::Instant::now() + std::time::Duration::from_millis(limit));
        let expired = || async move {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        // A user's stop arrives through `stop`; an interrupt (a server shutdown) cancels the job, which stops the
        // command and keeps it, output file included.
        let blocked = tokio::select! {
            result = ctx.host.job_block(&job.id, &ctx.session_id) => result,
            _ = expired() => match ctx.host.job_background(&job.id).await {
                Ok(Some(_)) => return Ok(self.timed_out(&ctx, &job.id, &info, limit, &final_timeout, settled_rx)),
                _ => Ok(None),
            },
            _ = stopped() => return Err(self.cancelled(&ctx, &info, &job.id).await),
            _ = ctx.cancel.cancelled() => return Err(self.interrupted(&ctx, &job.id, &info).await),
        };
        match blocked {
            Ok(Some(JobBlockResult::Backgrounded(_))) => {
                let _ = self.service.timeout(&info.id, 0);
                final_timeout.store(0, Ordering::SeqCst);
                spawn_notifier(&ctx, job.id.clone(), info.id.clone(), info.command.clone(), settled_rx);
                return Ok(tool_result_with(background_result(&info, crate::util::now_ms(), None), None, ctx.config.wait_offered));
            }
            Ok(Some(JobBlockResult::Finished(job_info))) if job_info.status == JobStatus::Error => {
                return Err(ToolError::with_cause(leaf, ErrorCause::Error(job_info.error.unwrap_or_else(|| "Command failed".into()))));
            }
            Ok(Some(JobBlockResult::Finished(job_info))) if job_info.status == JobStatus::Cancelled => {
                return Err(ToolError::with_cause(leaf, ErrorCause::Error("Command cancelled".into())));
            }
            _ => {}
        }
        let mut rx = settled_rx;
        let output = loop {
            if let Some(out) = rx.borrow().clone() {
                break out;
            }
            tokio::select! {
                changed = rx.changed() => {
                    if changed.is_err() {
                        return Err(ToolError::with_cause(leaf, ErrorCause::Error("Command failed".into())));
                    }
                }
                // A host without a job registry returns from `job_block` at once; the stop and the timeout still
                // reach the call.
                _ = stopped() => return Err(self.cancelled(&ctx, &info, &job.id).await),
                _ = expired(), if deadline.is_some_and(|d| d > tokio::time::Instant::now()) => {
                    if let Ok(Some(_)) = ctx.host.job_background(&job.id).await {
                        return Ok(self.timed_out(&ctx, &job.id, &info, limit, &final_timeout, rx));
                    }
                }
                _ = ctx.cancel.cancelled() => return Err(self.interrupted(&ctx, &job.id, &info).await),
            }
        };
        let timeout = final_timeout.load(Ordering::SeqCst);
        // A Code Mode command its timeout stopped fails the call; the script may catch it.
        if ctx.codemode && output.base.timeout == Some(true) {
            return Err(timed_out_error(&info.command, timeout, &output, ctx.config.codemode_shell_timeout));
        }
        Ok(tool_result(output, Some(timeout)))
    }

    /// An interrupt (other than the user's stop) cancels the job, which stops the command, unless the server is
    /// handing its daemon over: then the command and its job keep running for the next server.
    async fn interrupted(&self, ctx: &ToolContext, job_id: &str, info: &oc_schema::message::ShellInfo) -> ToolError {
        if !self.service.handoff_prepared() {
            let _ = ctx.host.job_cancel(job_id).await;
            let _ = self.service.stop(&info.id, oc_schema::message::ShellStatus::Killed);
        }
        ToolError::interrupted()
    }

    /// The call of a foreground command its timeout moved to the background: the command runs on without a limit
    /// and the session hears when it ends.
    fn timed_out(
        &self,
        ctx: &ToolContext,
        job_id: &str,
        info: &oc_schema::message::ShellInfo,
        limit: u64,
        final_timeout: &AtomicU64,
        settled: tokio::sync::watch::Receiver<Option<ShellOutput>>,
    ) -> ToolResult {
        let _ = self.service.timeout(&info.id, 0);
        final_timeout.store(0, Ordering::SeqCst);
        spawn_notifier(ctx, job_id.to_string(), info.id.clone(), info.command.clone(), settled);
        tool_result_with(background_result(info, crate::util::now_ms(), Some(limit)), None, ctx.config.wait_offered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions() {
        assert!(!description(None).contains("Commands run on"));
        // 2.3.1 (#63699, #63718).
        assert_eq!(
            description(None),
            "Execute a shell command and return its output. Quote file paths containing spaces or special characters. Prefer dedicated tools over shell commands when possible. When output is large, the full result is saved to a file and a truncated preview is returned. Rely on automatic truncation unless filtering the output is more useful. Commands still running after their timeout move to the background. Background commands return immediately, and you will be notified when they complete. The current session ID is available in the OPENCODE_SESSION_ID environment variable."
        );
        assert!(description(Some("bash")).contains(&format!("Commands run on {} using bash. Quote", os_name())));
    }

    /// tool-shell.test.ts (2.6.4, #71445): with `subagent_join` both shell surfaces take `persistent`, described by the
    /// marker, and say to stop what nobody needs; without it neither changes.
    #[test]
    fn persistent_definitions() {
        let direct = direct_definition(Some("bash"), true);
        assert!(direct.description.contains(PERSISTENT_CLEANUP));
        assert!(direct.description.ends_with(&format!("{PERSISTENT_CLEANUP} The current session ID is available in the OPENCODE_SESSION_ID environment variable.")));
        assert_eq!(direct.input_schema["properties"]["persistent"], json!({ "type": "boolean", "description": PERSISTENT_MARKER }));
        assert!(direct.input_schema["properties"].get("background").is_some());
        let off = direct_definition(Some("bash"), false);
        assert_eq!(off.description, description(Some("bash")));
        assert!(off.input_schema["properties"].get("persistent").is_none());

        let code_mode = code_mode_definition_join(None, false, true);
        assert!(code_mode.description.contains(PERSISTENT_CLEANUP));
        assert_eq!(code_mode.input_schema["properties"]["persistent"]["description"], json!(PERSISTENT_MARKER));
        assert!(code_mode.input_schema["properties"].get("background").is_none());
        let plain = code_mode_definition_for(None, false);
        assert!(!plain.description.contains(PERSISTENT_CLEANUP));
        assert!(plain.input_schema["properties"].get("persistent").is_none());
        // With `codemode_shell_timeout` too, the output keeps `shellID`: a persistent command returns still running.
        let timed = code_mode_definition_join(None, true, true);
        assert!(timed.output_schema.as_ref().unwrap()["properties"].get("shellID").is_some());
        assert!(code_mode_definition_for(None, true).output_schema.as_ref().unwrap()["properties"].get("shellID").is_none());
    }

    /// shell.ts (2.6.4, `codemode_wait`): with `wait` offered, the `background` input and a backgrounded command's
    /// result point at it; without it neither changes (`backgroundInstruction(false)`).
    #[test]
    fn wait_wording() {
        let waited = direct_definition_for(Some("bash"), false, true);
        assert_eq!(waited.input_schema["properties"]["background"]["description"], json!(WAIT_BACKGROUND_PARAMETER));
        assert_eq!(waited.description, direct_definition(Some("bash"), false).description);
        let plain = direct_definition_for(Some("bash"), false, false);
        assert_eq!(
            plain.input_schema["properties"]["background"]["description"],
            json!("Run the command in the background and return immediately (useful for dev servers and long-running builds). You do not need to use '&' at the end of the command when using this parameter. You will be notified when it completes. DO NOT poll for completion.")
        );
        assert_eq!(background_instruction(false), BACKGROUND_INSTRUCTION);
        let result = tool_result_with(background_result(&info(Some(4242)), 3_500, None), None, true);
        assert_eq!(result.content[1], ToolContent::Text { text: WAIT_BACKGROUND_INSTRUCTION.into() });
        let (content, _) = background_tool_result_with(&info(None), true);
        assert_eq!(content[1], ToolContent::Text { text: WAIT_BACKGROUND_INSTRUCTION.into() });
        let (content, _) = background_tool_result(&info(None));
        assert_eq!(content[1], ToolContent::Text { text: BACKGROUND_INSTRUCTION.into() });
    }

    /// tool-shell.test.ts (2.6.4, #69797): the `timedOut` text, with the maximum named only where
    /// `codemode_shell_timeout` caps the timeout, and the first line of a long command cut at 80 characters.
    #[test]
    fn timed_out_texts() {
        let output = |text: &str, path: Option<&str>| ShellOutput {
            base: Output { output: text.into(), ..Default::default() },
            full_output_path: path.map(String::from),
            ..Default::default()
        };
        let message = |command: &str, timeout: u64, out: &ShellOutput, capped: bool| timed_out_error(command, timeout, out, capped).message;
        assert_eq!(
            message("sleep 5", 50, &output("", None), false),
            "`sleep 5` was stopped at its 0.05-second timeout. If it needs longer, pass a larger timeout.\n\nIt printed nothing."
        );
        assert_eq!(
            message("sleep 5", 200, &output("partial\n", None), true),
            "`sleep 5` was stopped at its 0.2-second timeout. If it needs longer, pass a larger timeout (max 7200000).\n\nOutput so far:\npartial"
        );
        assert_eq!(
            message("  sleep 9000\necho never", CODEMODE_MAX_TIMEOUT_MS, &output("x", Some("/out/sh_1.log")), true),
            "`sleep 9000` was stopped at its 7200-second timeout, the maximum.\n\nOutput so far:\nx\n\nFull output: /out/sh_1.log"
        );
        let long = "x".repeat(100);
        assert!(message(&long, 1_000, &output("", None), true).starts_with(&format!("`{}…` was stopped at its 1-second timeout.", "x".repeat(80))));
    }

    fn info(pid: Option<u32>) -> oc_schema::message::ShellInfo {
        oc_schema::message::ShellInfo {
            id: "sh_1".into(),
            status: oc_schema::message::ShellStatus::Running,
            command: "sleep 1".into(),
            cwd: "/d".into(),
            shell: "/bin/bash".into(),
            file: "/d/sh_1.out".into(),
            pid,
            exit: None,
            signal: None,
            metadata: Default::default(),
            time: oc_schema::message::ShellTime { started: 1_000, completed: None },
        }
    }

    /// tool-shell.test.ts (2.3.0): a backgrounded command reports its PID, output file and elapsed time.
    #[test]
    fn background_content() {
        let result = tool_result(background_result(&info(Some(4242)), 3_500, None), None);
        assert_eq!(
            result.content,
            vec![
                ToolContent::Text { text: "Command moved to the background (shell ID: sh_1).\nPID: 4242\nOutput is streaming to: /d/sh_1.out".into() },
                ToolContent::Text { text: BACKGROUND_INSTRUCTION.into() },
            ]
        );
        assert_eq!(serde_json::to_string(&result.metadata).unwrap(), r#"{"status":"running","truncated":false,"shellID":"sh_1","pid":4242}"#);
        assert_eq!(
            serde_json::to_string(&result.output).unwrap(),
            r#"{"shellID":"sh_1","exitCode":null,"truncated":false,"fullOutputPath":"/d/sh_1.out","pid":4242,"wallTimeSeconds":2.5,"output":"Command moved to the background (shell ID: sh_1).\nPID: 4242\nOutput is streaming to: /d/sh_1.out"}"#
        );
        let without = tool_result(background_result(&info(None), 500, None), None);
        assert_eq!(
            without.content[0],
            ToolContent::Text { text: "Command moved to the background (shell ID: sh_1).\nOutput is streaming to: /d/sh_1.out".into() }
        );
        assert_eq!(without.output.unwrap()["wallTimeSeconds"], json!(0));
        // tool-shell.test.ts (2.3.1, #63699): a foreground timeout says how long the command had.
        let timed_out = tool_result(background_result(&info(Some(7)), 1_010, Some(10)), None);
        assert_eq!(
            timed_out.content[0],
            ToolContent::Text {
                text: "Command moved to the background (shell ID: sh_1).\nPID: 7\nOutput is streaming to: /d/sh_1.out\n\nThe command did not finish within its timeout of 0.01 seconds and was moved to the background. Do not start another copy while it is running.".into()
            }
        );
        assert!(background_text(&info(None), Some(120_000)).ends_with("timeout of 120 seconds and was moved to the background. Do not start another copy while it is running."));
    }

    #[test]
    fn completed_content() {
        let output = ShellOutput { base: Output { output: "x".into(), exit: Some(1), ..Default::default() }, wall_time_seconds: 2.0, ..Default::default() };
        let result = tool_result(output, Some(120_000));
        assert_eq!(result.content, vec![ToolContent::Text { text: "x".into() }, ToolContent::Text { text: "Exit code: 1".into() }]);
        assert_eq!(serde_json::to_string(&result.metadata).unwrap(), r#"{"status":"completed","truncated":false,"exit":1}"#);
        assert_eq!(serde_json::to_string(&result.output).unwrap(), r#"{"exitCode":1,"truncated":false,"wallTimeSeconds":2,"output":"x"}"#);
    }

    /// A signalled command has no exit code; a cut output names its file.
    #[test]
    fn signalled_and_truncated_output() {
        let output = ShellOutput {
            base: Output { output: "y".into(), truncated: true, signal: Some("SIGTERM".into()), ..Default::default() },
            wall_time_seconds: 0.25,
            full_output_path: Some("/d/sh_1.out".into()),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&tool_result(output, None).output).unwrap(),
            r#"{"exitCode":null,"signal":"SIGTERM","truncated":true,"fullOutputPath":"/d/sh_1.out","wallTimeSeconds":0.25,"output":"y"}"#
        );
    }

    /// 2.4.1 (#65365): the structured result says why a command has no exit code; a finished one says nothing.
    #[test]
    fn killed_output() {
        let output = ShellOutput {
            base: Output { output: "partial".into(), killed: Some(crate::shell::daemon::LOST.into()), ..Default::default() },
            wall_time_seconds: 1.0,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&tool_result(output, None).output).unwrap(),
            r#"{"exitCode":null,"killed":"Command was killed: the process daemon stopped","truncated":false,"wallTimeSeconds":1,"output":"partial"}"#
        );
        let finished = ShellOutput { base: Output { output: "local".into(), exit: Some(0), ..Default::default() }, ..Default::default() };
        assert!(tool_result(finished, None).output.unwrap().get("killed").is_none());
    }
}
