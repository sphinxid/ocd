//! Background slow Code Mode scripts (`core/src/codemode/job.ts`, 2.3.1 #64343, behind `full_codemode`).
//!
//! A session's `execute` call runs as a `codemode` job. Started with `background: true`, still running after its
//! `timeout` (2 minutes by default, 2.4.5), or moved by a session-wide background request, it leaves the step with a
//! receipt, and its result arrives later in the session as a `<background-result>` synthetic message. Nested waits inside the script (a shell command's job) don't hold the
//! session (`Job.BlockingParent`), and the script's progress stops once it detaches.
//!
//! 2.6.4 (#69949, #70518): the receipt says the model will be notified, and the script's file results are saved when
//! the job finishes, so its output names their paths and the notice passes it on as is. With `wait` offered
//! (`codemode_wait`, opt-in only) the receipt points at it, and a result a `wait` already returned inline sends no
//! notice (`Job.deliver`).

use std::sync::Arc;

use futures::future::BoxFuture;
use oc_schema::{Metadata, ToolContent};
use oc_tools::host::{JobBlockResult, JobRecovery, JobStatus};
use oc_tools::tool::ToolErrorKind;
use oc_tools::{ToolContext, ToolError, ToolResult};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::app::App;

pub const KIND: &str = "codemode";
/// How a script job whose run was interrupted (not by its own cancel) settles.
const INTERRUPTED: &str = "Interrupted by server restart.";
pub const TITLE: &str = "Code Mode script";
/// How long a session's `execute` call waits for its script before moving it to the background, when the call names
/// no `timeout` (`BLOCK_TIMEOUT`).
pub const FOREGROUND: std::time::Duration = std::time::Duration::from_millis(oc_codemode::execute_tool::BLOCK_TIMEOUT_MS);

/// The execute call's own `timeout` (milliseconds) and `background` inputs, which only exist with `full_codemode`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    pub timeout: Option<u64>,
    pub background: bool,
}

impl Options {
    /// The options of an execute call's input; invalid values are left to the input check.
    pub fn of(input: &Value) -> Self {
        Self {
            timeout: input.get("timeout").and_then(Value::as_u64).filter(|t| *t > 0),
            background: input.get("background").and_then(Value::as_bool) == Some(true),
        }
    }
}

/// The notice ID for a run that no restart can resume: the run's own ascending ID behind `msg_`, so it sorts with the
/// session's messages and a later boot reuses it (`noticeID`).
pub fn notice_id(run_id: &str) -> String {
    let rest = run_id.strip_prefix("cmr_").or_else(|| run_id.strip_prefix("cm_")).unwrap_or(run_id);
    format!("msg_{rest}")
}

/// How long a call waited before its script moved to the background, as its receipt says it (`waited`).
fn waited(timeout: Option<u64>) -> String {
    match timeout {
        None => "2 minutes".into(),
        Some(ms) if ms % 60_000 == 0 => format!("{} minute{}", ms / 60_000, if ms == 60_000 { "" } else { "s" }),
        Some(ms) => format!("{} seconds", crate::codemode_job::seconds(ms)),
    }
}

/// `timeout / 1000` as JavaScript prints it.
fn seconds(ms: u64) -> String {
    oc_codemode::number::to_string(ms as f64 / 1000.0)
}

/// A new script's job ID (`cm_<ascending>`).
pub fn id() -> String {
    oc_schema::id::ascending("cm")
}

/// The `<background-result kind="codemode">` notice of a settled (or, after a restart, interrupted) script: `(description, text, metadata)`.
pub fn notice(id: &str, status: JobStatus, output: Option<&str>, error: Option<&str>) -> (String, String, Metadata) {
    let state = if status == JobStatus::Running { "cancelled" } else { status.as_str() };
    let body = if status == JobStatus::Running { "Interrupted by server restart." } else { output.or(error).unwrap_or(state) };
    let mut metadata = Metadata::new();
    metadata.insert("source".into(), json!("codemode"));
    metadata.insert("jobID".into(), json!(id));
    metadata.insert("state".into(), json!(state));
    // The notice's description is the short "Script" (2.4.1, #64741); the job keeps its longer title.
    ("Script".into(), oc_tools::background_result::render(&format!("kind=\"codemode\" id=\"{id}\" state=\"{state}\""), body), metadata)
}

/// What a script that moved to the background reports on its call, before its result arrives as a notice
/// (`backgrounded`): a restart's resumed job says it this way.
pub fn backgrounded(id: &str) -> String {
    format!("Script {id} is still running; its result will arrive in this session.")
}

/// The receipt a backgrounded script's call returns: started in the background, or moved there after its wait
/// (2.6.4, #70518: without `wait`, the model is told it will be notified; with `wait` offered, to call it when it has
/// nothing else to do).
pub fn receipt(id: &str, options: Options, wait: bool) -> ToolResult {
    let status = if options.background {
        format!("Script {id} started in the background.")
    } else {
        format!("Script {id} is still running after {} and moved to the background.", waited(options.timeout))
    };
    let text = if wait {
        format!("{status} Do other work meanwhile, or call `wait` when you have nothing else to do; don't poll, sleep, or run it again.")
    } else {
        format!("{status} You'll be notified when it finishes. Don't poll, sleep, or run it again.")
    };
    let mut metadata = Metadata::new();
    metadata.insert("jobID".into(), json!(id));
    ToolResult {
        content: vec![ToolContent::Text { text: text.clone() }],
        output: Some(json!({ "output": text, "toolCalls": [], "files": [] })),
        metadata: Some(metadata),
    }
}

/// The location's output limits and the data directory, for the job's text (`ToolOutput.truncate`/`save`).
#[derive(Clone)]
pub struct Output {
    pub max_lines: usize,
    pub max_bytes: usize,
    pub data: std::path::PathBuf,
}

impl Output {
    fn bound(&self, result: ToolResult) -> ToolResult {
        oc_tools::tool_output::truncate(result, self.max_lines, self.max_bytes, &self.data)
    }

    fn truncate(&self, text: String) -> String {
        let bounded = self.bound(ToolResult::text(text));
        bounded
            .content
            .iter()
            .filter_map(|part| match part {
                ToolContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|part| match part {
            ToolContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

type Exit = Result<ToolResult, ToolError>;
pub type Execute = Box<dyn FnOnce(ToolContext) -> BoxFuture<'static, Exit> + Send>;

/// `finish`: the job's outcome of the script's exit, which the call (or the notice) reads from `result_tx`.
async fn finish(exit: Exit, run_id: &str, output: &Output, result_tx: &tokio::sync::watch::Sender<Option<Exit>>) -> Result<String, String> {
    // With one text part, bounding the result gives the same text as bounding the body, so the full output is saved
    // once and the step's own truncation keeps the bounded result (2.4.5).
    let single = exit.as_ref().is_ok_and(|result| {
        result.metadata.as_ref().is_none_or(|m| !m.contains_key("truncated"))
            && result.content.iter().filter(|part| matches!(part, ToolContent::Text { .. })).count() == 1
    });
    let exit = match exit {
        Ok(result) if single => Ok(output.bound(result)),
        other => other,
    };
    let _ = result_tx.send(Some(exit.clone()));
    match exit {
        Err(error) if error.kind == ToolErrorKind::Interrupted => {
            // A handoff that saved this script leaves it to the next server, which resumes it and reports how it
            // ended; parking returns once a failed handoff released it (at once for an unsaved run). No next server
            // will report this script, so it settles as failed rather than leaving its notice to a restart.
            crate::codemode_runs::park_saved(run_id).await;
            Err(INTERRUPTED.to_string())
        }
        Err(error) => Err(output.truncate(error.model_message())),
        Ok(result) => {
            let body = if single { text_of(&result) } else { output.truncate(text_of(&result)) };
            // A result's files can't reach the model as text: each is saved and named in the output, which every
            // later reader of it (the notice) passes on as is (2.6.4, #69949).
            let paths = save_files(output, &result);
            let reported = if paths.is_empty() { body } else { format!("{body}\n{}", paths.join("\n")) };
            let failed = result.metadata.as_ref().and_then(|m| m.get("error")) == Some(&Value::Bool(true));
            if failed { Err(reported) } else { Ok(reported) }
        }
    }
}

/// `saveFiles`: the paths a result's file parts are saved to, in order.
fn save_files(output: &Output, result: &ToolResult) -> Vec<String> {
    result
        .content
        .iter()
        .filter_map(|part| match part {
            ToolContent::File { uri, mime, .. } => Some(save(output, uri, mime)),
            _ => None,
        })
        .collect()
}

/// `CodeModeJob.resume` (2.4.6): a script a handoff saved runs again in this process as a background job under its
/// run's ID (reusing `notification_id`, the row of a job that was already in the background). Its result arrives in
/// the session as a notice; a worker's is admitted for its own turn and wakes nothing. `started` settles the call as
/// moved to the background once the job runs and before any result can be delivered, so a script that ends at once
/// can't wake its session while the call still looks interrupted.
#[allow(clippy::too_many_arguments)]
pub fn resume(
    app: Arc<App>,
    id: String,
    session_id: String,
    notification_id: Option<String>,
    output: Output,
    execute: BoxFuture<'static, Exit>,
    worker: bool,
    started: impl FnOnce(),
) {
    // Nobody waits on a resumed script's result but its job: the notice reads the job's output.
    let (result_tx, _) = tokio::sync::watch::channel::<Option<Exit>>(None);
    // A resumed REPL script is a background one: a revert cancels it (`markBackground`).
    crate::codemode_repl::global().mark_background(&session_id, &id);
    let run_id = id.clone();
    let run = Box::pin(async move { finish(execute.await, &run_id, &output, &result_tx).await });
    let info = app.jobs.start_input(crate::job::StartInput {
        id: id.clone(),
        kind: KIND.into(),
        title: Some(TITLE.into()),
        metadata_session: None,
        recovery: Some(JobRecovery::Codemode { session_id: session_id.clone(), job_id: id.clone() }),
        notification_id,
        background: true,
        run,
    });
    started();
    let Some(notification_id) = info.notification_id else { return };
    let delivery = Delivery::register(&session_id);
    tokio::spawn(async move {
        let _delivery = delivery;
        struct Unmark(String);
        impl Drop for Unmark {
            fn drop(&mut self) {
                crate::codemode_repl::global().unmark_background(&self.0);
            }
        }
        let _unmark = Unmark(id.clone());
        // Reported outside any location, as upstream's boot resumes the script outside one.
        let report = report(app, id, session_id, notification_id, Reporter::Resumed { worker });
        crate::bus::without_location_async(report).await;
    });
}

/// Who reports a script's result: the call that started it (a worker's only while it is open), or a restart that
/// resumed it.
#[derive(Clone, Copy)]
enum Reporter {
    Call { worker: bool },
    Resumed { worker: bool },
}

impl Reporter {
    fn worker(self) -> bool {
        match self {
            Reporter::Call { worker } | Reporter::Resumed { worker } => worker,
        }
    }
}

/// Whether the call's progress may still reach its row: cleared once the script detaches.
#[derive(Default)]
struct Attached {
    detached: parking_lot::Mutex<bool>,
}

/// Cancels the script's job when the call is dropped while it still waits for it (`onInterrupt` → `jobs.cancel`). A
/// saved script's job belongs to the next server; only an unsaved one is cancelled with this step (2.4.6).
struct CancelOnDrop {
    app: Arc<App>,
    id: String,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed && !crate::codemode_runs::saved_run(&self.id) {
            self.app.jobs.cancel(&self.id);
        }
    }
}

/// `CodeModeJob.execute`: runs a session's `execute` call as the job `id`. `ctx.host` is the host the script's
/// tools use, whose waits name `id` as their blocking parent.
pub async fn run(app: Arc<App>, id: String, ctx: ToolContext, output: Output, options: Options, execute: Execute) -> Exit {
    let session_id = ctx.session_id.clone();
    let wait_offered = ctx.config.wait_offered;
    // A Code Mode worker's script reports nothing once the worker closes (2.4.5).
    let worker = crate::codemode_agents::is_open_worker(&session_id);
    let (result_tx, mut result_rx) = tokio::sync::watch::channel::<Option<Exit>>(None);
    let attached = Arc::new(Attached::default());
    let job_ctx = {
        let mut job_ctx = ctx.clone();
        let progress = ctx.progress.clone();
        let attached = attached.clone();
        job_ctx.progress = Arc::new(move |mut update: Metadata| {
            let detached = attached.detached.lock();
            if !*detached {
                // The background flag tells clients this script can move to the background (2.4.1).
                update.insert("background".into(), Value::Bool(true));
                progress(update);
            }
        });
        // The script belongs to its job from here: the call's interruption reaches it only by cancelling the job.
        job_ctx.cancel = CancellationToken::new();
        job_ctx.stop = oc_tools::Stop::none();
        job_ctx
    };
    let run_id = id.clone();
    // Cancelling the job drops this future, and with it `result_tx`: a blocked call never waits on a result the
    // interrupted run can no longer report (`finish` is uninterruptible upstream, 2.4.6).
    let run = Box::pin(async move {
        let cancel = job_ctx.cancel.clone();
        let _interrupt = cancel.clone().drop_guard();
        let exit = execute(job_ctx).await;
        finish(exit, &run_id, &output, &result_tx).await
    });
    let mut started = Metadata::new();
    started.insert("background".into(), Value::Bool(true));
    ctx.progress(started);
    app.jobs.start_input(crate::job::StartInput {
        id: id.clone(),
        kind: KIND.into(),
        title: Some(TITLE.into()),
        metadata_session: None,
        recovery: Some(JobRecovery::Codemode { session_id: session_id.clone(), job_id: id.clone() }),
        notification_id: None,
        background: false,
        run,
    });
    let mut cancel_job = CancelOnDrop { app: app.clone(), id: id.clone(), armed: true };
    // A background script doesn't wait; any other waits up to its `timeout`, 2 minutes by default.
    let wait = options.timeout.map(std::time::Duration::from_millis).unwrap_or(FOREGROUND);
    let blocked = if options.background {
        None
    } else {
        tokio::select! {
            blocked = tokio::time::timeout(wait, app.jobs.block(&id, &session_id)) => blocked.ok().flatten(),
            _ = ctx.cancel.cancelled() => {
                // Dropping the guard cancels the job.
                return Err(ToolError::interrupted());
            }
        }
    };
    if let Some(JobBlockResult::Finished(info)) = &blocked {
        cancel_job.armed = false;
        // A cancelled job's run ends interrupted, so its result would be work this stop cancelled (2.4.6).
        if info.status == JobStatus::Cancelled {
            return Err(ToolError::interrupted());
        }
        // A job cancelled before its script settled has no result: the call ends interrupted.
        let settled = result_rx.wait_for(Option::is_some).await.ok().and_then(|exit| exit.clone());
        return settled.unwrap_or_else(|| Err(ToolError::interrupted()));
    }
    let job = app.jobs.background(&id);
    cancel_job.armed = false;
    let Some(notification_id) = job.and_then(|job| job.notification_id) else { return Err(ToolError::interrupted()) };
    // A REPL script in the background is cancelled by a revert (`markBackground`, 2.4.6).
    let repl = crate::codemode_repl::global();
    if repl.knows(&session_id) {
        repl.mark_background(&session_id, &id);
    }
    // The last progress update is out before the tool row becomes terminal.
    *attached.detached.lock() = true;
    let delivery = Delivery::register(&session_id);
    let job = id.clone();
    tokio::spawn(async move {
        let _delivery = delivery;
        struct Unmark(String);
        impl Drop for Unmark {
            fn drop(&mut self) {
                crate::codemode_repl::global().unmark_background(&self.0);
            }
        }
        let _unmark = Unmark(job.clone());
        report(app, job, session_id, notification_id, Reporter::Call { worker }).await;
    });
    Ok(receipt(&id, options, wait_offered))
}

/// The deliveries a session's settled scripts are writing, so a wait sees a notice without polling the job table
/// (`deliveries`, 2.4.6 #68401). Each entry's sender is dropped when its delivery ends.
type Deliveries = std::collections::HashMap<String, std::collections::HashMap<u64, tokio::sync::watch::Receiver<()>>>;
static DELIVERIES: std::sync::LazyLock<parking_lot::Mutex<Deliveries>> = std::sync::LazyLock::new(Default::default);
static DELIVERY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One script's delivery to `session_id`, registered until it is dropped.
pub struct Delivery {
    session_id: String,
    key: u64,
    _done: tokio::sync::watch::Sender<()>,
}

impl Delivery {
    /// Registered before the delivery runs, so a wait that starts meanwhile sees it.
    pub fn register(session_id: &str) -> Delivery {
        let key = DELIVERY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (done, rx) = tokio::sync::watch::channel(());
        DELIVERIES.lock().entry(session_id.to_string()).or_default().insert(key, rx);
        Delivery { session_id: session_id.to_string(), key, _done: done }
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        let mut deliveries = DELIVERIES.lock();
        if let Some(active) = deliveries.get_mut(&self.session_id) {
            active.remove(&self.key);
            if active.is_empty() {
                deliveries.remove(&self.session_id);
            }
        }
        // `_done` drops after this, which ends every wait on it.
    }
}

/// `CodeModeJob.waitBackground`: waits for the session's script notices being delivered now to be admitted, and says
/// whether there were any. A job settles before its delivery runs, so the outbox row alone cannot tell an `agent()`
/// wait that the script's result reached the child.
pub async fn wait_background(session_id: &str) -> bool {
    let active: Vec<tokio::sync::watch::Receiver<()>> =
        DELIVERIES.lock().get(session_id).map(|active| active.values().cloned().collect()).unwrap_or_default();
    if active.is_empty() {
        return false;
    }
    futures::future::join_all(active.into_iter().map(|mut rx| async move {
        // Nothing is ever sent: this returns once the delivery drops its sender.
        while rx.changed().await.is_ok() {}
    }))
    .await;
    true
}

/// Admits the script's result in its session once its job settles, and acknowledges the job's row.
async fn report(
    app: Arc<App>,
    id: String,
    session_id: String,
    notification_id: String,
    reporter: Reporter,
) {
    let worker = reporter.worker();
    let Some(info) = app.jobs.wait(&id).await else { return };
    // Session removal or worker teardown cancels the job and removes its outbox row. A quiet cancel leaves no info; a
    // caller's cancel is reported like any other outcome, while a teardown cancel stays silent so it does not wake the
    // session it interrupted (2.4.6, #68387).
    if info.status == JobStatus::Cancelled && !app.jobs.is_cancelled(&id) {
        return;
    }
    // A resumed worker's script reports unless its worker was closed.
    let closed = match reporter {
        Reporter::Call { worker } => worker && !crate::codemode_agents::is_open_worker(&session_id),
        Reporter::Resumed { worker } => {
            worker && app.sessions.get(&session_id).is_ok_and(|session| crate::codemode_agents::is_closed_worker(&session.id, session.metadata.as_ref()))
        }
    };
    // Teardown or `wait` already returning this result inline skips the notice (2.6.4).
    if crate::codemode_agents::is_stopping(&session_id) || closed || !app.jobs.deliver(&id).await {
        app.jobs.complete_background(&notification_id);
        return;
    }
    // The job's output already names the script's saved file results (2.6.4, #69949).
    let message = notice(&id, info.status, info.output.as_deref(), info.error.as_deref());
    // A worker's notice is admitted for its own turn to take; it doesn't wake the worker.
    deliver(&app, &session_id, &notification_id, message, !worker).await;
}

/// `output.save` of a file result: a data URI's bytes under the tool-output directory, any other URI as is.
fn save(output: &Output, uri: &str, mime: &str) -> String {
    let prefix = format!("data:{mime};base64,");
    let Some(data) = uri.strip_prefix(&prefix) else { return uri.to_string() };
    let extension = oc_tools::mime::extension(mime).map(|e| format!(".{e}")).unwrap_or_default();
    use base64::Engine as _;
    let saved = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()
        .and_then(|bytes| oc_tools::tool_output::save(&output.data, &bytes, &extension).ok());
    match saved {
        Some(path) => path.to_string_lossy().into_owned(),
        None => format!("Could not save {mime} attachment."),
    }
}

/// Admits the notice (from the call's own context, so at the session's location) and, with `wake`, wakes the session.
async fn deliver(
    app: &Arc<App>,
    session_id: &str,
    notification_id: &str,
    (description, text, metadata): (String, String, Metadata),
    wake: bool,
) {
    let admitted =
        app.sessions.synthetic(session_id, Some(notification_id.to_string()), text, Some(description), Some(metadata), None).await;
    match admitted {
        Ok(admitted) => {
            if wake
                && app.sessions.should_wake_synthetic(session_id, &admitted)
                && let Some(c) = app.coordinator.get()
            {
                c.wake(session_id, crate::inbox::Scope::Input);
            }
        }
        Err(crate::session::SessionError::NotFound(_)) => {}
        Err(error) => {
            tracing::warn!(sessionID = session_id, error = %error, "failed to report a Code Mode script");
            return;
        }
    }
    app.jobs.complete_background(notification_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices() {
        let (description, text, metadata) = notice("cm_1", JobStatus::Completed, Some("result: done"), None);
        assert_eq!(description, "Script");
        assert_eq!(text, "<background-result kind=\"codemode\" id=\"cm_1\" state=\"completed\">\nresult: done\n</background-result>");
        assert_eq!(serde_json::to_value(metadata).unwrap(), json!({ "source": "codemode", "jobID": "cm_1", "state": "completed" }));
        // A failed script reports its error; one still running at a restart was interrupted by it.
        assert_eq!(notice("cm_2", JobStatus::Error, None, Some("boom")).1, "<background-result kind=\"codemode\" id=\"cm_2\" state=\"error\">\nboom\n</background-result>");
        assert_eq!(
            notice("cm_3", JobStatus::Running, Some("partial"), None).1,
            "<background-result kind=\"codemode\" id=\"cm_3\" state=\"cancelled\">\nInterrupted by server restart.\n</background-result>"
        );
        assert_eq!(notice("cm_4", JobStatus::Cancelled, None, None).1, "<background-result kind=\"codemode\" id=\"cm_4\" state=\"cancelled\">\ncancelled\n</background-result>");
        let moved = "Script cm_5 is still running after 2 minutes and moved to the background. You'll be notified when it finishes. Don't poll, sleep, or run it again.";
        let receipt = receipt("cm_5", Options::default(), false);
        assert_eq!(receipt.output, Some(json!({ "output": moved, "toolCalls": [], "files": [] })));
        assert_eq!(receipt.content, vec![ToolContent::Text { text: moved.into() }]);
        assert_eq!(serde_json::to_value(receipt.metadata).unwrap(), json!({ "jobID": "cm_5" }));
        assert!(id().starts_with("cm_"));
        assert_eq!(backgrounded("cm_6"), "Script cm_6 is still running; its result will arrive in this session.");
    }

    /// codemode-execute-options.test.ts: the receipts of a script started in the background and of one that outlived
    /// its wait, which names the wait as given.
    #[test]
    fn receipts_name_the_wait() {
        let text = |options| match receipt("cm_1", options, false).content.remove(0) {
            ToolContent::Text { text } => text,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            text(Options { timeout: None, background: true }),
            "Script cm_1 started in the background. You'll be notified when it finishes. Don't poll, sleep, or run it again."
        );
        let after = |timeout| text(Options { timeout: Some(timeout), background: false });
        assert!(after(60_000).contains("still running after 1 minute and moved"));
        assert!(after(180_000).contains("still running after 3 minutes and moved"));
        assert!(after(50).contains("still running after 0.05 seconds and moved"));
        assert!(after(1_500).contains("still running after 1.5 seconds and moved"));
        assert_eq!(Options::of(&json!({ "code": "1", "timeout": 50, "background": false })), Options { timeout: Some(50), background: false });
        assert_eq!(Options::of(&json!({ "code": "1", "background": true })), Options { timeout: None, background: true });
    }

    /// job.ts (2.6.4, `codemode_wait`): with `wait` offered, the receipt says to call it when nothing else is left.
    #[test]
    fn receipts_point_at_wait() {
        let text = |options| match receipt("cm_1", options, true).content.remove(0) {
            ToolContent::Text { text } => text,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            text(Options { timeout: None, background: true }),
            "Script cm_1 started in the background. Do other work meanwhile, or call `wait` when you have nothing else to do; don't poll, sleep, or run it again."
        );
        assert_eq!(
            text(Options::default()),
            "Script cm_1 is still running after 2 minutes and moved to the background. Do other work meanwhile, or call `wait` when you have nothing else to do; don't poll, sleep, or run it again."
        );
    }

    /// 2.6.4 (#69949): a finished script's job output names its saved file results after its text, and a failed
    /// result's too; a file that isn't a data URI is named by its URI.
    #[tokio::test]
    async fn finish_saves_file_results_into_the_output() {
        let data = tempfile::tempdir().unwrap();
        let output = Output { max_lines: 2000, max_bytes: 51_200, data: data.path().to_path_buf() };
        let result = |error: bool| ToolResult {
            content: vec![
                ToolContent::Text { text: "made a chart".into() },
                ToolContent::File { uri: "data:image/png;base64,iVBORw0K".into(), mime: "image/png".into(), name: None },
                ToolContent::File { uri: "https://example.test/a.pdf".into(), mime: "application/pdf".into(), name: None },
            ],
            output: None,
            metadata: error.then(meta_error),
        };
        let (tx, _rx) = tokio::sync::watch::channel::<Option<Exit>>(None);
        let finished = finish(Ok(result(false)), "cm_files", &output, &tx).await.unwrap();
        let lines: Vec<&str> = finished.lines().collect();
        assert_eq!(lines.len(), 3, "{finished}");
        assert_eq!(lines[0], "made a chart");
        assert!(lines[1].ends_with(".png") && std::path::Path::new(lines[1]).starts_with(data.path()), "{finished}");
        assert_eq!(std::fs::read(lines[1]).unwrap(), [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a]);
        assert_eq!(lines[2], "https://example.test/a.pdf");
        // The notice passes the output on as is.
        let text = notice("cm_files", JobStatus::Completed, Some(&finished), None).1;
        assert_eq!(text, format!("<background-result kind=\"codemode\" id=\"cm_files\" state=\"completed\">\n{finished}\n</background-result>"));
        let failed = finish(Ok(result(true)), "cm_files", &output, &tx).await.unwrap_err();
        assert!(failed.starts_with("made a chart\n") && failed.ends_with("\nhttps://example.test/a.pdf"), "{failed}");
        // Without files the output is the text alone.
        assert_eq!(finish(Ok(ToolResult::text("plain")), "cm_files", &output, &tx).await.unwrap(), "plain");
    }

    fn meta_error() -> Metadata {
        let mut metadata = Metadata::new();
        metadata.insert("error".into(), Value::Bool(true));
        metadata
    }

    #[test]
    fn notice_ids() {
        assert_eq!(notice_id("cm_0123abc"), "msg_0123abc");
        assert_eq!(notice_id("cmr_0123abc"), "msg_0123abc");
    }
}
