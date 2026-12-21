//! One step attempt (`core/session/runner/step.ts`): stream the provider response, publish it,
//! run local tools concurrently, then settle the step.

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::FutureExt;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use oc_ai::error::FailureClassification;
use oc_ai::{AIError, Client, ErrorKind, LLMEvent, LLMRequest};
use oc_schema::event::SessionEvent;
use oc_schema::types::{FinishReason, Metadata, ModelRef, SessionError, ToolContent};

use crate::bus::Bus;
use crate::errors::{from_ai, StepFailed};
use crate::publisher::{Input as PubInput, Publisher};
use crate::retry::{Decision, Policy};
use crate::usage::{calculate_cost, Cost};

pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
}

#[derive(Clone)]
pub enum ToolRun {
    Ok { content: Vec<ToolContent>, metadata: Option<Metadata> },
    Failed { error: SessionError, metadata: Option<Metadata> },
    /// User declined (`Permission.DeclinedError`) or question dismissed (message; a form a location shutdown
    /// closed reads the same).
    Declined { question: Option<String> },
    /// `Permission.CancelledError` (2.6.4, #71748): the location shut down or reloaded before the request was
    /// answered (its message). Not the user's stop.
    Cancelled(String),
    Interrupted,
    Defect(String),
}

pub type Progress = Arc<dyn Fn(Metadata) + Send + Sync>;

/// Stops the step's execution as the user's stop (`stopReason("user")`).
pub type StopReason = Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// `session.retry` hook: receives the error, attempt and proposed decision JSON, returns the decision.
pub type RetryHook = Arc<dyn Fn(SessionError, u32, serde_json::Value) -> futures::future::BoxFuture<'static, serde_json::Value> + Send + Sync>;

#[async_trait]
pub trait ToolRunner: Send + Sync {
    /// Runs one local call. `cancel` interrupts it (the tool drops its work); `stop` is the user's cooperative stop
    /// (`Tool.Context.cancel`), which a tool may listen for to settle its own call with what it has.
    async fn run(&self, call: ToolCall, progress: Progress, cancel: CancellationToken, stop: oc_tools::Stop) -> ToolRun;
}

#[async_trait]
pub trait Snapshotter: Send + Sync {
    async fn capture(&self) -> Option<String>;
    async fn files(&self, from: &str, to: &str) -> Option<Vec<String>>;
}

/// When a completed step's request started and the lifetime of the cache writes its response reported, which arm idle
/// compaction (2.6.4 `Outcome.Completed.cache`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheWindow {
    pub started: u64,
    pub ttl: Option<&'static str>,
}

pub enum Outcome {
    Completed { needs_continuation: bool, cache: Option<CacheWindow> },
    /// Retry the step after the decision's delay. `fresh_assistant`: output had started, so that message stays as is
    /// (history replays it cut at its last local call that ran) and the retry streams into a new one.
    Retry { error: SessionError, decision: Decision, fresh_assistant: bool },
    RecoverFull,
    Compacted,
    /// The provider rejected the request's media (a count or the body size): the learned caps shrank, so the step is
    /// sent again with older media trimmed (2.4.6, #68824).
    TrimMedia,
    /// The route rejected thinking sent back with an empty signature: retry the step requiring signatures.
    RequireSignature,
    /// The step finished with `length`.
    OutputLimit { needs_continuation: bool },
}

#[derive(Debug, thiserror::Error)]
pub enum StepError {
    #[error("interrupted")]
    Interrupted,
    #[error("{0}")]
    Failed(#[from] StepFailed),
    #[error(transparent)]
    Defect(#[from] anyhow::Error),
}

pub struct Input<'a> {
    pub bus: Bus,
    pub client: Client,
    pub session_id: String,
    pub assistant_message_id: String,
    pub agent: String,
    pub model: ModelRef,
    /// The stored credential serving the step (2.6.4), recorded on its assistant message.
    pub credential_id: Option<String>,
    pub provider_metadata_key: String,
    pub cost: Vec<Cost>,
    pub request: LLMRequest,
    /// The last step of the agent's step allowance (`lastStep`, 2.6.4): other tool calls than `ends_turn_tool` are
    /// refused, and the turn ends.
    pub last_step: bool,
    pub tools: Arc<dyn ToolRunner>,
    pub snapshots: Option<Arc<dyn Snapshotter>>,
    pub recover_continuation: bool,
    pub retry: &'a mut Policy,
    pub cancel: CancellationToken,
    pub location_closed: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Why the execution is being interrupted, once it is (`input.interruption`): `User` when someone stopped it.
    pub interruption: Option<Arc<dyn Fn() -> Option<crate::coordinator::Reason> + Send + Sync>>,
    /// `input.stopReason("user")`: the step is about to stop the execution itself (a declined call), so it settles as
    /// the user's stop rather than teardown.
    pub stop_reason: Option<StopReason>,
    /// `session.retry` plugin hook: `(error, attempt, decision)` → decision.
    pub retry_hook: Option<RetryHook>,
    /// `session.http.request` / `session.http.response` middleware.
    pub http_hook: Option<Arc<dyn oc_ai::route::transport::HttpHook>>,
    /// The session's Responses WebSocket (`StreamOptions.webSocket`) for WebSocket-transport models.
    pub web_socket: Option<Arc<dyn oc_ai::route::websocket::ChannelExecutor>>,
    /// Runner-owned overflow recovery (compaction); returns whether it succeeded.
    pub recover_overflow: Box<dyn FnOnce() -> futures::future::BoxFuture<'a, bool> + Send + 'a>,
    /// Tightens the learned media bounds after a media-limit or payload-too-large rejection before durable output;
    /// returns whether the retry will send less (`recoverMedia`).
    pub recover_media: Box<dyn FnOnce(&AIError, &LLMRequest) -> bool + Send + 'a>,
    /// Records that the route rejects empty thinking signatures, so the retry drops unsigned thinking; returns
    /// whether to retry (2.4.5, #68182).
    pub recover_signature: Box<dyn FnOnce() -> bool + Send + 'a>,
    /// Whether this server is handing its work to the next one (`handoffPrepared`, 2.4.6): with `full_codemode`, a
    /// planned Code Mode handoff is in flight (ocd doesn't model the daemon ticket here). An interrupted step then ends
    /// unsettled, as a crash would, and a call that only ended interrupted doesn't stop its siblings.
    pub handing_off: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// A tool whose successful call ends this turn without another model step (`endsTurnTool`, 2.4.5): Code Mode
    /// agents' `structured_output` in a child that must answer with a schema.
    pub ends_turn_tool: Option<String>,
}

fn aborted(m: &str) -> SessionError {
    SessionError::new("aborted", m)
}

fn is_interrupted_stream(e: &AIError) -> bool {
    e.is_interrupted_stream()
}

fn recovery_full(e: &AIError) -> bool {
    matches!(&e.kind, ErrorKind::Transport { recovery: Some(r), .. } if r == "retry-full" || r == "rotate-and-retry-full")
}

/// `sendsEmptySignature`: thinking the route streamed with an empty signature goes back the same way unless config
/// requires signatures.
fn sends_empty_signature(request: &LLMRequest, key: &str) -> bool {
    request.model.compatibility.as_ref().and_then(|c| c.require_signature).is_none()
        && request.messages.iter().any(|message| {
            message.role == oc_ai::Role::Assistant
                && message.content.iter().any(|part| match part {
                    oc_ai::ContentPart::Reasoning(r) => {
                        !r.text.trim().is_empty()
                            && r.provider_metadata
                                .as_ref()
                                .and_then(|pm| pm.get(key))
                                .and_then(|v| v.get("signature"))
                                .and_then(serde_json::Value::as_str)
                                == Some("")
                    }
                    _ => false,
                })
        })
}

fn overflow_event(e: &LLMEvent) -> bool {
    matches!(e, LLMEvent::ProviderError { classification: Some(c), .. } if c == "context-overflow")
}

/// The message of a panic payload (`panic!("...")` carries a `&str` or a `String`).
pub fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(s) => *s,
        Err(payload) => match payload.downcast::<&'static str>() {
            Ok(s) => s.to_string(),
            Err(_) => "panic".to_string(),
        },
    }
}

struct Run {
    /// The execution, until it is started (`start_tools`).
    task: Option<futures::future::BoxFuture<'static, ToolRun>>,
    handle: Option<tokio::task::JoinHandle<ToolRun>>,
    id: String,
    /// Interrupts the execution.
    cancel: CancellationToken,
    /// The call's cooperative stop (`makeCancel`).
    stop: oc_tools::Stop,
}

/// How long a user's stop waits for the tools it asked to stop before interrupting them (`COOPERATIVE_STOP`).
pub const COOPERATIVE_STOP: std::time::Duration = std::time::Duration::from_secs(5);

/// `stopTools`: a user's stop asks each tool awaiting its stop to settle its own call and interrupts every other
/// tool; any other interruption interrupts them all. Executions not started yet never run. Returns whether every
/// call was interrupted at once (nothing to wait for cooperatively).
fn stop_tools(runs: &mut [Run], user: bool) -> bool {
    let mut cooperative = false;
    for r in runs.iter_mut() {
        if r.task.take().is_some() {
            // Not started: an interrupted fiber that has not started never runs.
            r.cancel.cancel();
            continue;
        }
        if user && r.stop.trigger() {
            cooperative = true;
        } else {
            r.cancel.cancel();
        }
    }
    !cooperative
}

/// Starts the tool executions forked so far, in call order.
///
/// Upstream forks each execution with `Effect.forkScoped`, which does not run the fiber at once: Effect 4.0.1
/// schedules it as a macrotask (`forkUnsafe` → `scheduleTask` → `setImmediate`), so it starts only when the
/// provider fiber yields to the event loop: when it waits for provider bytes that have not arrived, or after the
/// stream ended, `Step.Streamed` was published and the attempt awaits the tools. Tool calls already received are
/// all published (`tool.called`) before any of them runs, and a call that settles without I/O (an unknown tool)
/// still settles after `step.streamed` when the response ends in the same read.
fn start_tools(runs: &mut [Run]) {
    for r in runs.iter_mut() {
        if let Some(task) = r.task.take() {
            // The forked fiber keeps the drain's trace.
            r.handle = Some(tokio::spawn(oc_util::trace::inherit(task)));
        }
    }
}

pub async fn attempt(input: Input<'_>) -> Result<Outcome, StepError> {
    let snapshots = input.snapshots.clone();
    let start_snapshot = {
        let s = snapshots.clone();
        async move {
            match s {
                Some(s) => s.capture().await,
                None => None,
            }
        }
        .boxed()
        .shared()
    };
    // Upstream forks the start-snapshot capture so it overlaps the provider request
    // (session/runner/step.ts `pendingStartSnapshot`); drive it now, not only when the step starts. An
    // interruption before any provider output then still records the step when the capture finished
    // (always, without snapshots): `step.started` + `step.failed` "Step interrupted".
    let _snapshot_driver = tokio::spawn(start_snapshot.clone());
    let started = oc_schema::id::now_ms();
    let publisher = Publisher::new(
        input.bus.clone(),
        PubInput {
            session_id: input.session_id.clone(),
            agent: input.agent.clone(),
            model: input.model.clone(),
            credential_id: input.credential_id.clone(),
            provider_metadata_key: input.provider_metadata_key.clone(),
            started,
            assistant_message_id: input.assistant_message_id.clone(),
            pending_snapshot: Some(start_snapshot.clone().boxed()),
        },
    );
    let mut runs: Vec<Run> = Vec::new();
    let ends_turn = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut overflow: Option<LLMEvent> = None;
    let stream_cancel = input.cancel.child_token();

    // ---- provider stream ----
    // The drain now waits for the provider: background work that waited for it to yield runs.
    crate::yields::reached(&input.session_id);
    // A publisher failure is an invariant violation in provider data (a repeated tool call ID, say): a defect, not a
    // provider error, so it is neither retried nor reported as the provider's (#68075).
    let mut stream_defect: Option<anyhow::Error> = None;
    let stream_result: Result<(), AIError> = async {
        let options = oc_ai::StreamOptions { http: input.http_hook.clone(), web_socket: input.web_socket.clone() };
        let mut stream = input.client.stream_opts(input.request.clone(), stream_cancel.clone(), options).await?;
        loop {
            // Events of a read that already arrived are handled without yielding; only a wait for more provider
            // output lets the forked tool executions start (see `start_tools`).
            let next = match stream.next().now_or_never() {
                Some(next) => next,
                None => {
                    start_tools(&mut runs);
                    stream.next().await
                }
            };
            let Some(item) = next else { break };
            let event = item?;
            if overflow.is_some() || publisher.has_provider_error() {
                continue;
            }
            if overflow_event(&event) && !publisher.record().output_started {
                overflow = Some(event);
                continue;
            }
            if let Err(defect) = publisher.publish(&event).await {
                stream_defect = Some(defect);
                return Ok(());
            }
            if let LLMEvent::ToolCall { id, name, input: args, provider_executed, .. } = &event {
                if *provider_executed == Some(true) {
                    continue;
                }
                // Interrupting the step does not interrupt its tools by itself: `stop_tools` decides, per call.
                let cancel = CancellationToken::new();
                let stop = oc_tools::Stop::new();
                let call = ToolCall { id: id.clone(), name: name.clone(), input: args.clone() };
                let p = publisher.clone();
                let call_id = id.clone();
                let progress: Progress = Arc::new(move |m| {
                    let _ = p.progress(&call_id, m);
                });
                let tools = input.tools.clone();
                let c = cancel.clone();
                let st = stop.clone();
                let refused = input.last_step && input.ends_turn_tool.as_deref() != Some(name.as_str());
                let p = publisher.clone();
                let ends_turn = (input.ends_turn_tool.as_deref() == Some(name.as_str())).then(|| ends_turn.clone());
                // Each tool publishes its terminal event as soon as it settles, concurrently with the stream.
                let task = async move {
                    let run = if refused {
                        ToolRun::Failed {
                            error: SessionError::new("tool.execution", "Tools are disabled on the last step."),
                            metadata: None,
                        }
                    } else {
                        tools.run(ToolCall { id: call.id.clone(), name: call.name.clone(), input: call.input }, progress, c, st).await
                    };
                    match run {
                        ToolRun::Ok { content, metadata } => match p.tool_execution(&call.id, &call.name, content, metadata) {
                            Ok(()) => {
                                if let Some(ends_turn) = ends_turn {
                                    ends_turn.store(true, std::sync::atomic::Ordering::SeqCst);
                                }
                                ToolRun::Ok { content: vec![], metadata: None }
                            }
                            Err(e) => ToolRun::Defect(e.to_string()),
                        },
                        ToolRun::Failed { error, metadata } => match p.fail_tool(&call.id, error, metadata) {
                            Ok(_) => ToolRun::Ok { content: vec![], metadata: None },
                            Err(e) => ToolRun::Defect(e.to_string()),
                        },
                        other => other,
                    }
                }
                .boxed();
                runs.push(Run { task: Some(task), handle: None, id: id.clone(), cancel, stop });
            }
        }
        Ok(())
    }
    .await;
    let _ = publisher.flush();
    let stream_interrupted = input.cancel.is_cancelled();
    let stream_failure = stream_result.err();

    if stream_interrupted && !publisher.has_started() && start_snapshot.peek().is_none() {
        return Err(StepError::Interrupted);
    }
    if overflow.is_none() && publisher.has_started() {
        publisher.streamed().await?;
    }
    let user_stop = || input.interruption.as_ref().and_then(|f| f()) == Some(crate::coordinator::Reason::User);
    // `handingOff`: a daemon ticket or, with `full_codemode`, a Code Mode handoff in flight.
    let handing_off = || input.handing_off.as_ref().is_some_and(|handing_off| handing_off());
    if stream_interrupted {
        stop_tools(&mut runs, user_stop());
    }
    // The attempt now awaits the tools, which lets the executions still pending start.
    start_tools(&mut runs);

    // ---- join tools ----
    // Await every call. The first call that fails (a decline, an interruption, a defect) stops its siblings rather
    // than leaving the step waiting behind one that keeps running (#68077). During a handoff a call that only ended
    // interrupted is not a failure: a call that already saved its work ends that way, and stopping its siblings would
    // take them down mid-save (2.4.6, #68168). Interrupted while waiting, the step stops
    // its tools (`stopTools`) too. Either way it still reads each exit once all have ended, so what they raised while
    // stopping (a decline, a defect) counts; a user's stop waits up to `COOPERATIVE_STOP` for the calls it asked to
    // stop before interrupting them.
    let mut interrupted_while_waiting = false;
    let results: Vec<ToolRun> = {
        let tokens: Vec<CancellationToken> = runs.iter().map(|r| r.cancel.clone()).collect();
        let interrupt_all = || tokens.iter().for_each(CancellationToken::cancel);
        let mut pending: futures::stream::FuturesUnordered<_> = runs
            .iter_mut()
            .enumerate()
            .map(|(index, r)| {
                let handle = r.handle.take();
                async move {
                    // A tool that panics is a defect of that call (upstream: a tool fiber that dies), not an
                    // interruption of the step: the call fails with the panic message and the run continues.
                    let run = match handle {
                        None => ToolRun::Interrupted,
                        Some(handle) => match handle.await {
                            Ok(run) => run,
                            Err(e) if e.is_panic() => ToolRun::Defect(panic_message(e.into_panic())),
                            Err(_) => ToolRun::Interrupted,
                        },
                    };
                    (index, run)
                }
            })
            .collect();
        let mut results: Vec<Option<ToolRun>> = (0..pending.len()).map(|_| None).collect();
        // A stop that asked tools to settle their own calls interrupts them at this deadline.
        let mut deadline: Option<tokio::time::Instant> = None;
        let mut stopping = stream_interrupted;
        if stream_interrupted && !runs.iter().all(|r| r.cancel.is_cancelled()) {
            deadline = Some(tokio::time::Instant::now() + COOPERATIVE_STOP);
        }
        while !pending.is_empty() {
            tokio::select! {
                next = pending.next() => {
                    let Some((index, run)) = next else { break };
                    let failed = match run {
                        ToolRun::Ok { .. } | ToolRun::Failed { .. } => false,
                        ToolRun::Interrupted => !handing_off(),
                        _ => true,
                    };
                    if !stopping && failed {
                        stopping = true;
                        if !stop_tools(&mut runs, user_stop()) {
                            deadline = Some(tokio::time::Instant::now() + COOPERATIVE_STOP);
                        }
                    }
                    results[index] = Some(run);
                }
                _ = input.cancel.cancelled(), if !stream_interrupted && !interrupted_while_waiting => {
                    interrupted_while_waiting = true;
                    if !stopping {
                        stopping = true;
                        if !stop_tools(&mut runs, user_stop()) {
                            deadline = Some(tokio::time::Instant::now() + COOPERATIVE_STOP);
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some() => {
                    interrupt_all();
                    deadline = None;
                }
            }
        }
        results.into_iter().map(|r| r.unwrap_or(ToolRun::Interrupted)).collect()
    };

    // `classifyInteraction`: (call, the user's stop?, message).
    let closed = (input.location_closed)();
    let mut declines: Vec<(String, bool, String)> = Vec::new();
    let mut tools_interrupted = interrupted_while_waiting;
    let mut tool_defect: Option<String> = None;
    for (r, result) in runs.drain(..).zip(results) {
        match result {
            ToolRun::Ok { .. } | ToolRun::Failed { .. } => {}
            ToolRun::Declined { question: None } => declines.push((r.id, true, "The user declined this tool call".into())),
            // Questions use the same error for a dismissal and for a form closed by shutdown.
            ToolRun::Declined { question: Some(_) } if closed => {
                declines.push((r.id, false, "Interaction cancelled because the location shut down".into()))
            }
            ToolRun::Declined { question: Some(message) } => declines.push((r.id, true, message)),
            ToolRun::Cancelled(message) => declines.push((r.id, false, message)),
            ToolRun::Interrupted => tools_interrupted = true,
            ToolRun::Defect(m) => {
                tool_defect.get_or_insert(m);
            }
        }
    }

    // A server handing its Code Mode scripts over leaves the step as a crash would: unsettled calls and no step end.
    // The next server settles them when the session resumes. Any other interrupt settles the calls here.
    if (stream_interrupted || tools_interrupted)
        && declines.is_empty()
        && !user_stop()
        && handing_off()
    {
        return Err(StepError::Interrupted);
    }

    // An interrupted stream is not a provider failure: upstream's stream exit is an interruption, not an
    // `AIError`, so the aborted request (`Request aborted`) must not be retried or reported
    // (session/runner/step.ts `llmFailure = streamFailure instanceof AIError ? ...`).
    let provider_failure = if stream_interrupted { None } else { stream_failure.clone() };

    // ---- media and overflow recovery ----
    let classification = provider_failure.as_ref().and_then(AIError::classification);
    let media_failure = matches!(classification, Some(FailureClassification::MediaLimit | FailureClassification::PayloadTooLarge));
    if !publisher.record().output_started
        && media_failure
        && let Some(failure) = &provider_failure
        && (input.recover_media)(failure, &input.request)
    {
        tracing::warn!(
            sessionID = %input.session_id,
            provider = %input.model.provider_id,
            model = %input.model.id,
            kind = classification.map_or("", |c| c.as_str()),
            message = %failure.message,
            "provider rejected request media; trimming older media and retrying"
        );
        return Ok(Outcome::TrimMedia);
    }
    let overflow_failure =
        overflow.is_some() || matches!(classification, Some(FailureClassification::ContextOverflow | FailureClassification::PayloadTooLarge));
    if !publisher.record().output_started && overflow_failure && (input.recover_overflow)().await {
        tracing::warn!(
            sessionID = %input.session_id,
            provider = %input.model.provider_id,
            model = %input.model.id,
            kind = if overflow.is_some() { "context-overflow" } else { classification.map_or("", |c| c.as_str()) },
            "provider rejected the request as too long; compacting"
        );
        return Ok(Outcome::Compacted);
    }
    if !publisher.record().output_started
        && provider_failure.as_ref().is_some_and(|f| f.classification() == Some(oc_ai::error::FailureClassification::InvalidReasoning))
        && sends_empty_signature(&input.request, &input.provider_metadata_key)
        && (input.recover_signature)()
    {
        tracing::warn!(
            sessionID = %input.session_id,
            provider = %input.model.provider_id,
            model = %input.model.id,
            "provider rejected thinking with an empty signature; requiring signatures"
        );
        return Ok(Outcome::RequireSignature);
    }
    if let Some(ev) = overflow.take() {
        publisher.publish(&ev).await?;
    }
    let recorded = publisher.record();
    // `Exit.isSuccess(stream)`: the provider stream ended, without an error or a defect.
    let stream_ok = stream_failure.is_none() && stream_defect.is_none();
    let unknown_finish = stream_ok && recorded.finish.as_ref().is_some_and(|f| f.finish == FinishReason::Unknown);
    // A `content-filter` finish goes through the retry policy and hooks as a `ContentPolicyError` (#67757); the step's
    // own failure (`provider.content-filter`) stays its error.
    let content_filtered = recorded
        .failure
        .clone()
        .filter(|_| stream_ok && recorded.finish.as_ref().is_some_and(|f| f.finish == FinishReason::ContentFilter));
    let llm_failure: Option<AIError> = provider_failure
        .clone()
        .or_else(|| {
            unknown_finish.then(|| {
                AIError::new(
                    ErrorKind::InvalidProviderOutput { classification: Some("incomplete-stream".into()), route: None },
                    "The provider response ended with an unknown finish reason.",
                )
            })
        })
        .or_else(|| content_filtered.as_ref().map(|f| AIError::new(ErrorKind::ContentPolicy, f.message.clone())));
    // A stream defect after output started settles the assistant and its tools with that defect before it leaves the
    // step (#68075).
    let llm_error = content_filtered
        .clone()
        .or_else(|| llm_failure.as_ref().filter(|_| !recorded.provider_failed).map(from_ai))
        .or_else(|| stream_defect.as_ref().filter(|_| recorded.output_started).map(crate::errors::unknown));
    if input.recover_continuation && llm_failure.as_ref().is_some_and(recovery_full) && !recorded.output_started {
        return Ok(Outcome::RecoverFull);
    }
    let retry = match (&llm_failure, &llm_error) {
        // Neither an overflow nor a rejection of the request's size or media is retried as sent.
        (Some(f), Some(_))
            if !matches!(
                f.classification(),
                Some(FailureClassification::ContextOverflow | FailureClassification::PayloadTooLarge | FailureClassification::MediaLimit)
            ) =>
        {
            let retryable = f.is_retryable() || (recorded.output_started && is_interrupted_stream(f));
            match (input.retry.decide_raw(f, retryable), &input.retry_hook, &llm_error) {
                (None, _, _) => None,
                (Some((d, ok)), None, _) => ok.then_some(d),
                (Some((d, ok)), Some(hook), Some(error)) => {
                    let proposed = if ok { serde_json::json!({ "retry": true, "delay": d.delay }) } else { serde_json::json!({ "retry": false }) };
                    let decided = hook(error.clone(), d.attempt, proposed).await;
                    if decided.get("retry").and_then(serde_json::Value::as_bool) == Some(true) {
                        let delay = decided
                            .get("delay")
                            .and_then(serde_json::Value::as_f64)
                            .filter(|v| v.is_finite() && *v >= 0.0)
                            .map(|v| v.ceil() as u64)
                            .unwrap_or(d.delay);
                        Some(Decision { attempt: d.attempt, delay })
                    } else {
                        None
                    }
                }
                (Some((d, ok)), Some(_), None) => ok.then_some(d),
            }
        }
        _ => None,
    };
    if let (Some(error), Some(decision)) = (&llm_error, retry) {
        if !recorded.output_started {
            publisher.start_assistant().await?;
            return Ok(Outcome::Retry { error: error.clone(), decision, fresh_assistant: false });
        }
    }
    if let Some(e) = &llm_error {
        publisher.fail_assistant(e.clone()).await?;
    }
    for (id, _, message) in &declines {
        publisher.fail_tool(id, aborted(message), None)?;
    }
    let interrupted = !declines.is_empty() || stream_interrupted || tools_interrupted;
    let tool_failure = if interrupted {
        Some(aborted("Tool execution interrupted"))
    } else if let Some(d) = &tool_defect {
        Some(SessionError::new("unknown", d.clone()))
    } else if recorded.provider_failed {
        Some(aborted("Tool execution interrupted"))
    } else {
        None
    };
    if let Some(f) = &tool_failure {
        publisher.fail_unsettled_tools(f, "all")?;
    }
    if interrupted {
        publisher.fail_assistant(aborted("Step interrupted")).await?;
    }
    // Parsers may leave unfinished calls without an execution event. Skip when the provider already failed the step
    // (a content filter, which also sets `llm_error`): its tools were settled above.
    if !recorded.provider_failed && (llm_error.is_some() || stream_ok) {
        let missing = SessionError::new("tool.result-missing", "Provider did not return a tool result");
        let any = publisher.fail_unsettled_tools(&missing, "hosted")?;
        if any && llm_error.is_none() && recorded.finish.is_none() {
            publisher.fail_assistant(missing).await?;
        }
        publisher.fail_incomplete_tools()?;
    }

    let record = publisher.record();
    if record.finish.is_some() || record.failure.is_some() {
        let start = start_snapshot.clone().await;
        let end = match &snapshots {
            Some(s) => s.capture().await,
            None => None,
        };
        let files = match (&start, &end, &snapshots) {
            (Some(a), Some(b), _) if a == b => Some(vec![]),
            (Some(a), Some(b), Some(s)) => s.files(a, b).await,
            _ => None,
        };
        // What an endpoint says it charged beats the catalog; a reported zero is authoritative.
        let usage = record.finish.as_ref().map(|f| (f.cost.unwrap_or_else(|| calculate_cost(&input.cost, &f.billed, f.context_tokens)), f.tokens));
        if record.failure.is_some() {
            publisher.publish_step_failure(usage.map(|u| u.0), usage.map(|u| u.1), end.clone(), files.clone()).await?;
        } else if let (Some(f), Some((cost, tokens))) = (&record.finish, usage) {
            let aid = publisher.start_assistant().await?;
            input.bus.commit_one(SessionEvent::StepEnded {
                session_id: input.session_id.clone(),
                assistant_message_id: aid,
                finish: f.finish,
                raw_finish: f.raw_finish.clone(),
                native: f.native.clone(),
                cost,
                tokens,
                snapshot: end,
                files,
            })?;
        }
    }

    if let (Some(error), Some(decision)) = (&llm_error, retry) {
        if declines.is_empty() && !tools_interrupted {
            return Ok(Outcome::Retry { error: error.clone(), decision, fresh_assistant: true });
        }
    }
    if let Some(f) = stream_failure {
        if stream_interrupted {
            return Err(StepError::Interrupted);
        }
        return Err(StepError::Defect(f.into()));
    }
    if let Some(defect) = stream_defect {
        return Err(StepError::Defect(defect));
    }
    if !declines.is_empty() {
        // A user rejection still stops the session if a sibling was cancelled by a reload: it must release the
        // claim, not resume on restart (#68079).
        if declines.iter().any(|(_, user, _)| *user) {
            if let Some(stop) = &input.stop_reason {
                stop().await;
            }
            return Err(StepError::Interrupted);
        }
        // Only a closed location hands off to a new one. Otherwise keep the claim for restart.
        if closed {
            return Ok(Outcome::Completed { needs_continuation: true, cache: None });
        }
        return Err(StepError::Interrupted);
    }
    if tools_interrupted {
        if let Some(d) = tool_defect {
            return Err(StepError::Defect(anyhow::anyhow!(d)));
        }
        // Only the step's own interruption (a stop or a shutdown while it waited) leaves it interrupted. A call that
        // ended interrupted on its own (a cancelled script job's call, a sibling the failure watch stopped) fails the
        // step with "Step interrupted" below, which releases the claim instead of resuming the turn on restart
        // (`tools.interrupted && Exit.isFailure(joined)`).
        if interrupted_while_waiting || input.cancel.is_cancelled() {
            return Err(StepError::Interrupted);
        }
    }
    if let Some(f) = record.failure {
        return Err(StepError::Failed(StepFailed(f)));
    }
    if stream_interrupted {
        return Err(StepError::Interrupted);
    }
    let ends_turn = ends_turn.load(std::sync::atomic::Ordering::SeqCst);
    let needs_continuation = !ends_turn && !input.last_step && record.needs_continuation;
    if record.finish.as_ref().is_some_and(|f| f.finish == oc_schema::types::FinishReason::Length) {
        return Ok(Outcome::OutputLimit { needs_continuation });
    }
    let cache = CacheWindow { started, ttl: record.finish.as_ref().and_then(|f| f.cache_ttl) };
    Ok(Outcome::Completed { needs_continuation, cache: Some(cache) })
}

