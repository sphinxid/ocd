//! `opencode.tool.wait` (`tool/plugin/wait.ts`, 2.6.4, #69949 #70517 #70665): with `codemode_wait` on (opt-in only,
//! offered with `full_codemode` and without `subagent_join`), the model blocks on its own background work. A wait
//! returns results already queued in the session's inbox at once (cancelling their notices); otherwise it holds the
//! session's Code Mode, shell, image and video jobs (`Job.collect`) until one ends, a steering user message or an
//! automation arrives, or about 4.5 minutes pass, and returns the finished results inline, so their notices are
//! skipped (`Job.deliver`). A subagent is waited on but never claimed: its own notice carries its report.

use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use oc_schema::event::Delivery;
use oc_tools::host::JobStatus;
use oc_tools::tool::{DefinitionContext, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult};

use crate::app::App;
use crate::inbox::InboxRow;
use crate::job::ListedJob;

pub const PLUGIN_ID: &str = "opencode.tool.wait";
pub const NAME: &str = "wait";

/// `MAX_WAIT_MS`: the longest wait, just under the 5-minute prompt-cache TTL.
pub const MAX_WAIT: Duration = Duration::from_millis(270_000);

const INLINE_MAX_CHARS: usize = 8_000;
const INLINE_MAX_LINES: usize = 150;

pub const DESCRIPTION: &str = "Pause until a background job you started finishes. Call it only when you have no other work. It returns as soon as a job finishes, with that job's result, when a user message or automation arrives, or right away if nothing is running. After about 4.5 minutes it returns with the jobs still running and how long each has run; call it again to keep waiting. A result returned here isn't sent again as a <background-result>.";

const NOTHING_RUNNING: &str = "No background jobs are currently running.";

/// Job kinds whose notice is skipped once a wait returns the result inline (`INLINE_KINDS`).
const INLINE_KINDS: [&str; 4] = ["codemode", "shell", "image", "video"];

/// `formatElapsed`: whole seconds, then minutes and seconds.
pub fn format_elapsed(ms: i64) -> String {
    let sec = ((ms.max(0) as f64) / 1_000.0).round() as i64;
    if sec < 60 {
        return format!("{sec}s");
    }
    let (min, rem) = (sec / 60, sec % 60);
    if rem == 0 { format!("{min}m") } else { format!("{min}m {rem}s") }
}

/// `replace(/\s+/g, " ").trim().slice(0, 60)`.
fn squeeze(text: &str) -> String {
    js_slice(&text.split_whitespace().collect::<Vec<_>>().join(" "), 0, 60)
}

/// `jobLabel`: how the running list names a job.
fn job_label(item: &ListedJob) -> String {
    use oc_tools::host::JobRecovery;
    match &item.recovery {
        JobRecovery::Codemode { .. } => "Code Mode script".into(),
        JobRecovery::Shell { command, .. } => format!("shell: {}", squeeze(command)),
        JobRecovery::Subagent { agent, description, .. } => format!("subagent ({agent}): {}", squeeze(description)),
        JobRecovery::Image { path, .. } => format!("image: {path}"),
        JobRecovery::Video { path, .. } => format!("video: {path}"),
    }
}

/// Why a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Woke {
    Job,
    UserMessage,
    Automation,
    Timeout,
}

/// `interrupt`: a steering user message, or a steering automation prompt, among inbox items.
fn interrupt<'a>(items: impl IntoIterator<Item = (&'a str, &'a Value, Delivery)>) -> Option<Woke> {
    for (kind, payload, delivery) in items {
        if delivery != Delivery::Steer {
            continue;
        }
        if kind == "user" {
            return Some(Woke::UserMessage);
        }
        if kind == "synthetic" && payload["metadata"]["source"].as_str() == Some("automation") {
            return Some(Woke::Automation);
        }
    }
    None
}

fn interrupt_rows(rows: &[InboxRow]) -> Option<Woke> {
    interrupt(rows.iter().map(|row| (row.kind.as_str(), &row.payload, row.delivery)))
}

/// `extractBackgroundBody`: the body of a `<background-result>` notice, or the text as is.
pub fn extract_background_body(text: &str) -> String {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("<background-result") else { return text.to_string() };
    // `\b`: the tag name ends here.
    if rest.chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
        return text.to_string();
    }
    let Some(close) = rest.find('>') else { return text.to_string() };
    let Some(body) = rest[close + 1..].strip_suffix("</background-result>") else { return text.to_string() };
    let body = body.strip_prefix('\n').unwrap_or(body);
    body.strip_suffix('\n').unwrap_or(body).to_string()
}

/// JavaScript's `length`.
fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// JavaScript's `slice(start, end)`, in UTF-16 code units.
fn js_slice(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = end.min(units.len());
    if start >= end {
        return String::new();
    }
    String::from_utf16_lossy(&units[start..end])
}

/// `/full output saved to ([^\s\]\)]+)/i`: the path an output already names.
fn existing_path(text: &str) -> Option<String> {
    const NEEDLE: &str = "full output saved to ";
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    while let Some(at) = lower[from..].find(NEEDLE) {
        let start = from + at + NEEDLE.len();
        let path: String = text[start..].chars().take_while(|c| !c.is_whitespace() && *c != ']' && *c != ')').collect();
        if !path.is_empty() {
            return Some(path);
        }
        from = start;
    }
    None
}

/// `capInlineOutput`: a result over 150 lines or 8,000 characters keeps a preview and names where the whole of it is
/// saved. A shell result keeps its exit notice after the preview (`outputLength`: where the command's own text ends),
/// unless the notice alone is over either limit.
pub fn cap_inline_output(data: &std::path::Path, text: &str, output_length: Option<usize>) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let length = js_len(text);
    if lines.len() <= INLINE_MAX_LINES && length <= INLINE_MAX_CHARS {
        return text.to_string();
    }
    let tail = match output_length {
        Some(at) if js_slice(text, at, at + 2) == "\n\n" => js_slice(text, at, length),
        _ => String::new(),
    };
    let extra = tail.matches('\n').count();
    let keep = js_len(&tail) <= INLINE_MAX_CHARS && extra < INLINE_MAX_LINES;
    let notice = if keep { tail } else { String::new() };
    let shown = INLINE_MAX_LINES - if keep { extra } else { 0 };
    let preview = lines[..shown.min(lines.len())].join("\n");
    let preview = js_slice(&preview, 0, INLINE_MAX_CHARS - js_len(&notice));
    let saved = existing_path(text)
        .or_else(|| oc_tools::tool_output::save(data, text.as_bytes(), ".txt").ok().map(|path| path.to_string_lossy().into_owned()));
    let suffix = match saved {
        Some(path) => format!("\n\n[output truncated to preview; full output saved to {path}]"),
        None => "\n\n[output truncated to preview]".to_string(),
    };
    format!("{preview}{suffix}{notice}")
}

/// A finished job a wait reports (`FinishedEntry`).
#[derive(Debug, Clone)]
struct Finished {
    id: String,
    status: String,
    duration_ms: Option<i64>,
    body: Option<String>,
    output_length: Option<usize>,
}

/// `shellOutputLength`: a shell notice's or job's `outputLength`.
fn shell_output_length(kind: Option<&str>, metadata: &serde_json::Map<String, Value>) -> Option<usize> {
    if kind != Some("shell") {
        return None;
    }
    metadata.get("outputLength").and_then(Value::as_u64).map(|n| n as usize)
}

fn render(data: &std::path::Path, woke: Woke, cap: Duration, finished: &[Finished], unclaimed: &[Finished], running: &[ListedJob], now: u64) -> String {
    let mut sections = Vec::new();
    match woke {
        Woke::UserMessage => sections.push("Wait ended early because a user message arrived.".to_string()),
        Woke::Automation => sections.push("Wait ended early because an automation arrived.".to_string()),
        Woke::Timeout if finished.is_empty() && unclaimed.is_empty() => {
            sections.push(format!("Wait timed out after {} with no jobs finished.", format_elapsed(cap.as_millis() as i64)))
        }
        _ => {}
    }
    let took = |entry: &Finished| entry.duration_ms.map(|ms| format!(", took {}", format_elapsed(ms))).unwrap_or_default();
    for entry in finished {
        let body = match entry.body.as_deref().filter(|body| !body.trim().is_empty()) {
            Some(body) => cap_inline_output(data, body, entry.output_length),
            None => "(no output)".to_string(),
        };
        sections.push(format!("Job {} ({}{}):\n{body}", entry.id, entry.status, took(entry)));
    }
    for entry in unclaimed {
        sections.push(format!("Job {} ({}{}): its result arrives as a <background-result> message.", entry.id, entry.status, took(entry)));
    }
    if !running.is_empty() {
        let lines: Vec<String> = running
            .iter()
            .map(|item| format!("- {} ({}, running for {})", item.id, job_label(item), format_elapsed(now as i64 - item.started as i64)))
            .collect();
        sections.push(format!("Still running:\n{}", lines.join("\n")));
    }
    if sections.is_empty() {
        return NOTHING_RUNNING.to_string();
    }
    sections.join("\n\n")
}

/// The session's background jobs (`listSessionJobs`).
fn session_jobs(app: &App, session_id: &str) -> Vec<ListedJob> {
    app.jobs.background_jobs().into_iter().filter(|item| item.session_id() == session_id).collect()
}

fn respond(app: &App, session_id: &str, woke: Woke, cap: Duration, finished: &[Finished], unclaimed: &[Finished]) -> String {
    let running: Vec<ListedJob> = session_jobs(app, session_id).into_iter().filter(|item| item.status == JobStatus::Running).collect();
    render(&app.global.data, woke, cap, finished, unclaimed, &running, oc_schema::id::now_ms())
}

/// Waits for the next steering user message or automation in the session (`arrived`), from events received since
/// `events` subscribed. A delivery change carries no payload, so the session's inbox is read again for it.
async fn arrived(app: &App, session_id: &str, events: &mut tokio::sync::broadcast::Receiver<crate::bus::Event>) -> Woke {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            // Missed events: the inbox says whether a steer is pending.
            Err(RecvError::Lagged(_)) => {
                if let Some(reason) = crate::inbox::list(&app.bus, session_id).ok().and_then(|rows| interrupt_rows(&rows)) {
                    return reason;
                }
                continue;
            }
            Err(RecvError::Closed) => return std::future::pending().await,
        };
        if event.data["sessionID"].as_str() != Some(session_id) {
            continue;
        }
        let reason = match event.kind.as_str() {
            "session.inbox.enqueued" => {
                let item = &event.data["item"];
                let delivery = if item["delivery"].as_str() == Some("steer") { Delivery::Steer } else { Delivery::Queue };
                interrupt([(item["type"].as_str().unwrap_or_default(), &item["payload"], delivery)])
            }
            "session.inbox.delivery.changed" if event.data["delivery"].as_str() == Some("steer") => {
                crate::inbox::list(&app.bus, session_id).ok().and_then(|rows| interrupt_rows(&rows))
            }
            _ => None,
        };
        if let Some(reason) = reason {
            return reason;
        }
    }
}

/// The `wait` tool's work for `session_id`: waits at most `cap`, and runs `on_holding` once it holds the jobs it
/// watches, before it blocks on them (the test hooks `MaxWaitMs` and `OnHolding`).
pub async fn wait_with(app: &Arc<App>, session_id: &str, cap: Duration, on_holding: impl Future<Output = ()>) -> String {
    // Subscribed before the inbox is read, so a steer can't arrive in the gap.
    let mut events = app.bus.subscribe();
    let inbox = crate::inbox::list(&app.bus, session_id).unwrap_or_default();
    // Queued prompts stay parked until idle, so waking for one would interrupt every later wait.
    if let Some(reason) = interrupt_rows(&inbox) {
        return respond(app, session_id, reason, cap, &[], &[]);
    }

    // Results already queued for this session are returned here, and their queued copies cancelled, so the same
    // result does not arrive a second time as a <background-result> message.
    let mut pending = std::collections::HashSet::new();
    let mut finished = Vec::new();
    for item in inbox.iter().filter(|item| item.kind == "synthetic") {
        let empty = serde_json::Map::new();
        let metadata = item.payload["metadata"].as_object().unwrap_or(&empty);
        // A background result names the job or child session it reports, whatever wrote it. Other synthetic messages,
        // such as a user's shell command failing to start, name neither and are left in the inbox.
        let Some(job) = metadata.get("jobID").and_then(Value::as_str).or_else(|| metadata.get("childID").and_then(Value::as_str)) else {
            continue;
        };
        pending.insert(job.to_string());
        if app.cancel_inbox(session_id, &item.id).await.is_ok() {
            finished.push(Finished {
                id: job.to_string(),
                status: metadata.get("state").and_then(Value::as_str).unwrap_or("completed").to_string(),
                duration_ms: None,
                body: Some(extract_background_body(item.payload["text"].as_str().unwrap_or_default())),
                output_length: shell_output_length(metadata.get("source").and_then(Value::as_str), metadata),
            });
        }
    }
    if !finished.is_empty() {
        return respond(app, session_id, Woke::Job, cap, &finished, &[]);
    }

    let watch: Vec<ListedJob> = session_jobs(app, session_id).into_iter().filter(|item| !pending.contains(&item.id)).collect();
    // Only a kind whose own notice goes through `Job.deliver` can have its result claimed here.
    let claimable: Vec<String> = watch.iter().filter(|item| INLINE_KINDS.contains(&item.kind())).map(|item| item.id.clone()).collect();
    let running: Vec<String> = watch.iter().filter(|item| item.status == JobStatus::Running).map(|item| item.id.clone()).collect();
    if running.is_empty() {
        return NOTHING_RUNNING.to_string();
    }

    let mut woke = Woke::Job;
    let until = async {
        // The hold is registered by the time this runs inside `collect`, before any job can deliver.
        on_holding.await;
        if cap.is_zero() {
            woke = Woke::Timeout;
            return;
        }
        let jobs = futures::future::select_all(running.iter().map(|id| Box::pin(app.jobs.wait(id))));
        woke = tokio::select! {
            _ = jobs => Woke::Job,
            reason = arrived(app, session_id, &mut events) => reason,
            _ = tokio::time::sleep(cap) => Woke::Timeout,
        };
    };
    for collected in app.jobs.collect(&claimable, until).await {
        let info = collected.info;
        finished.push(Finished {
            id: info.id.clone(),
            status: info.status.as_str().to_string(),
            duration_ms: info.completed_at.map(|done| (done as i64 - info.started_at as i64).max(0)),
            body: Some(info.output.or(info.error).unwrap_or_default()),
            output_length: shell_output_length(Some(info.kind.as_str()), &collected.metadata),
        });
    }

    // A subagent's own notice carries its report, so it is never claimed, only waited on.
    let mut unclaimed = Vec::new();
    for id in running.iter().filter(|id| !claimable.contains(id)) {
        let info = app.jobs.get(id);
        if info.as_ref().is_some_and(|info| info.status == JobStatus::Running) {
            continue;
        }
        unclaimed.push(Finished {
            id: id.clone(),
            status: info.as_ref().map(|info| info.status.as_str()).unwrap_or("completed").to_string(),
            duration_ms: info.and_then(|info| info.completed_at.map(|done| (done as i64 - info.started_at as i64).max(0))),
            body: None,
            output_length: None,
        });
    }
    respond(app, session_id, woke, cap, &finished, &unclaimed)
}

pub struct WaitTool {
    app: Weak<App>,
}

impl WaitTool {
    pub fn new(app: &Arc<App>) -> Arc<dyn Tool> {
        Arc::new(WaitTool { app: Arc::downgrade(app) })
    }
}

#[async_trait]
impl Tool for WaitTool {
    fn name(&self) -> &str {
        NAME
    }

    /// `codemode: false`: a top-level tool only.
    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let mut definition = ToolDefinition::new(NAME, DESCRIPTION, json!({ "type": "object", "properties": {}, "additionalProperties": false }));
        definition.output_schema = Some(json!({ "type": "string" }));
        definition
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let Some(app) = self.app.upgrade() else { return Err(ToolError::new("Background work is not available")) };
        let text = wait_with(&app, &ctx.session_id, MAX_WAIT, async {}).await;
        Ok(ToolResult { content: vec![oc_schema::ToolContent::Text { text: text.clone() }], output: Some(Value::String(text)), metadata: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed() {
        assert_eq!(format_elapsed(-5), "0s");
        assert_eq!(format_elapsed(40), "0s");
        assert_eq!(format_elapsed(500), "1s");
        assert_eq!(format_elapsed(59_400), "59s");
        assert_eq!(format_elapsed(60_000), "1m");
        assert_eq!(format_elapsed(270_000), "4m 30s");
        assert_eq!(format_elapsed(3_600_000), "60m");
    }

    #[test]
    fn background_bodies() {
        assert_eq!(extract_background_body("<background-result kind=\"codemode\" id=\"cm_1\" state=\"completed\">\nBODY\n</background-result>"), "BODY");
        assert_eq!(extract_background_body("  <background-result kind=\"x\">\na\n\nb\n</background-result>\n"), "a\n\nb");
        assert_eq!(extract_background_body("<background-result>body</background-result>"), "body");
        assert_eq!(extract_background_body("IMAGE_BODY"), "IMAGE_BODY");
        assert_eq!(extract_background_body("<background-results>x</background-result>"), "<background-results>x</background-result>");
    }

    #[test]
    fn existing_paths() {
        assert_eq!(existing_path("[Full Output Saved To /a/b.log]\nmore").as_deref(), Some("/a/b.log"));
        assert_eq!(existing_path("full output saved to ]x full output saved to /c)").as_deref(), Some("/c"));
        assert_eq!(existing_path("nothing here"), None);
    }

    #[test]
    fn caps_by_lines_and_characters() {
        let data = tempfile::tempdir().unwrap();
        assert_eq!(cap_inline_output(data.path(), "short", None), "short");
        let body: String = (1..=200).map(|i| format!("line-{i}: {}", "x".repeat(60))).collect::<Vec<_>>().join("\n");
        let capped = cap_inline_output(data.path(), &body, None);
        assert!(capped.starts_with("line-1:"), "{capped}");
        let (preview, suffix) = capped.split_once("\n\n[output truncated to preview; full output saved to ").unwrap();
        assert!(preview.split('\n').count() <= INLINE_MAX_LINES && js_len(preview) <= INLINE_MAX_CHARS);
        let path = suffix.strip_suffix(']').unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), body);
        // An output that names its saved file keeps that path.
        let named = format!("[full output saved to /project/build.log]\n{}", "line\n".repeat(160));
        assert!(cap_inline_output(data.path(), &named, None).ends_with("[output truncated to preview; full output saved to /project/build.log]"));
    }
}
