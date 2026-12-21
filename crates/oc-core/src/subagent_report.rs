//! Subagent reports per busy period (`core/session/execution/subagent-report.ts`, 2.3.0; 2.6.4's `subagent_join`).
//!
//! When a child session's busy period settles, its report to the parent is written to the `job` table (the
//! "outbox") inside the terminal event's commit, together with the claim release. After the commit the report is
//! admitted into the parent's inbox as a steering `<subagent>` notice, the row is acknowledged, and the parent is
//! woken. A child started by the `subagent` tool reports through its backgrounded job's notification ID; a child
//! driven directly (a session created with a `parentID` and prompted over HTTP) reports with a fresh one, but only
//! when the period produced an assistant message, failed or was stopped.
//!
//! With `subagent_join` on (2.6.4, #71464, #71864; opt-in in a release) a succeeded turn whose child still owns work
//! (background jobs other than persistent shells, pending prompts in its subtree, or active descendants) is *held*:
//! its job keeps running across idle turns and no report is sent until that work joins. The report then carries the
//! final assistant text of every turn since the task's prompt, and never a still-running list.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension};

use oc_schema::Message;
use oc_schema::event::{Delivery, SessionEvent};
use oc_tools::host::{JobRecovery, JobStatus};

use crate::app::App;
use crate::job::{Jobs, SubagentOutboxReport, SubagentReportState, NO_TEXT};

/// The opt-in flag (`subagent_join`, off in a release unless named or `all`).
pub const FLAG: &str = "subagent_join";

/// How a busy period ended (`SessionExecution.terminal`), without the shutdown interruption that reports nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Succeeded,
    Failed(String),
    /// A user (or other non-shutdown) interruption.
    Interrupted,
}

/// `shouldHoldOutcome`: the single branch point for failed-turn holding. Only a succeeded turn holds its report; a
/// failed or cancelled one reports at once.
pub fn should_hold(outcome: &Outcome) -> bool {
    *outcome == Outcome::Succeeded
}

/// A busy period's boundary: the `session.execution.started` sequence and the job generation bound to it, and
/// `subagent_join` as the drain saw it at the session's location.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Period {
    pub started_seq: i64,
    pub bound_generation: Option<u64>,
    pub subagent_join: Option<bool>,
}

/// A held report: the cursor its turns are read after, the generation it was bound to and the turn's outcome.
#[derive(Debug, Clone)]
struct Held {
    started_seq: Option<i64>,
    bound_generation: Option<u64>,
    outcome: Outcome,
}

/// A wake to use instead of the coordinator's (restart recovery defers its wakes).
pub type Wake = Arc<dyn Fn(&str) + Send + Sync>;

enum PostCommit {
    None,
    Cleanup(String),
    Deliver(SubagentOutboxReport),
}

/// What a held report settles as.
#[derive(Clone, Copy, PartialEq)]
enum HeldEnd {
    Held,
    Cancelled,
}

#[derive(Default)]
pub struct SubagentReport {
    periods: Mutex<HashMap<String, Period>>,
    held: Mutex<HashMap<String, Held>>,
    finishing: Mutex<HashSet<String>>,
    pending_rechecks: Mutex<HashSet<String>>,
    /// Bumped by every `recheckAll`, so a hold decided across a concurrent quiet cancel is decided again.
    settled_version: AtomicU64,
    app: OnceLock<Weak<App>>,
    engine: OnceLock<Weak<crate::runner::Engine>>,
}

/// The session columns a settlement reads inside its commit.
struct Row {
    parent_id: Option<String>,
    agent: Option<String>,
    title: Option<String>,
}

fn session_row(c: &Connection, id: &str) -> rusqlite::Result<Option<Row>> {
    c.query_row("SELECT parent_id, agent, title FROM session_v2 WHERE id = ?", [id], |r| {
        Ok(Row { parent_id: r.get(0)?, agent: r.get(1)?, title: r.get(2)? })
    })
    .optional()
}

/// `hasInactiveWorkerAncestor` on the commit's connection: the session, or a session above it, is a Code Mode worker
/// that is closed or being torn down, so nothing it settles reports or wakes anyone.
fn inactive_worker_ancestor(c: &Connection, id: &str) -> rusqlite::Result<bool> {
    let mut seen = std::collections::HashSet::new();
    let mut current = Some(id.to_string());
    while let Some(id) = current.filter(|id| seen.insert(id.clone())) {
        if crate::codemode_agents::is_stopping(&id) {
            return Ok(true);
        }
        let row = c
            .query_row(&format!("SELECT {} FROM session_v2 WHERE id = ?", oc_storage::session::SESSION_COLUMNS), [&id], oc_storage::session::session_from_row)
            .optional()?;
        let Some(session) = row else { return Ok(false) };
        if crate::codemode_agents::is_closed_worker(&session.id, session.metadata.as_ref()) {
            return Ok(true);
        }
        current = session.parent_id;
    }
    Ok(false)
}

/// `SessionStore.lastAssistantAfter`: the newest completed, error-free assistant message above the sequence bound,
/// read newest first in pages of 20.
pub fn last_assistant_after(c: &Connection, session: &str, after_seq: Option<i64>) -> anyhow::Result<Option<Message>> {
    let mut cursor: Option<i64> = None;
    loop {
        let mut rows: Vec<(i64, String, String, String)> = {
            let mut s = c.prepare(
                "SELECT seq, id, type, data FROM session_message WHERE session_id = ?1 AND type = 'assistant' \
                 AND (?2 IS NULL OR seq > ?2) AND (?3 IS NULL OR seq < ?3) ORDER BY seq DESC LIMIT 20",
            )?;
            let r = s.query_map(rusqlite::params![session, after_seq, cursor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            r.collect::<rusqlite::Result<_>>()?
        };
        oc_storage::stored::restore(c, &mut rows)?;
        for (_, id, kind, data) in &rows {
            let message = Message::from_row(id, kind, data).map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Message::Assistant(a) = &message {
                if a.time.completed.is_some() && a.error.is_none() {
                    return Ok(Some(message));
                }
            }
        }
        if rows.len() < 20 {
            return Ok(None);
        }
        cursor = rows.last().map(|r| r.0);
    }
}

/// `SessionStore.turnFinalAssistantsAfter` (2.6.4, #71464): the final completed, error-free assistant message of each
/// turn (idle-delimited) above the sequence bound, oldest first; a turn's tool-calling narration is skipped.
pub fn turn_final_assistants_after(c: &Connection, session: &str, after_seq: Option<i64>) -> anyhow::Result<Vec<Message>> {
    let mut rows: Vec<(i64, String, String, String)> = {
        let mut s = c.prepare(
            "SELECT seq, id, type, data FROM session_message WHERE session_id = ?1 AND type IN ('assistant', 'idle') \
             AND (?2 IS NULL OR seq > ?2) ORDER BY seq ASC",
        )?;
        let r = s.query_map(rusqlite::params![session, after_seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        r.collect::<rusqlite::Result<_>>()?
    };
    oc_storage::stored::restore(c, &mut rows)?;
    let complete = |m: &Option<Message>| matches!(m, Some(Message::Assistant(a)) if a.time.completed.is_some() && a.error.is_none());
    let mut finals = Vec::new();
    let mut last: Option<Message> = None;
    for (_, id, kind, data) in &rows {
        let message = Message::from_row(id, kind, data).map_err(|e| anyhow::anyhow!("{e}"))?;
        match message {
            Message::Assistant(_) => last = Some(message),
            Message::Idle { .. } => {
                if complete(&last) {
                    finals.extend(last.take());
                }
                last = None;
            }
            _ => {}
        }
    }
    if complete(&last) {
        finals.extend(last);
    }
    Ok(finals)
}

/// `resolveBody`: what a settled period reports, or nothing for an empty wake or control-only period without a job
/// that promised a result. With `join` the report is the final text of every turn after the cursor.
fn resolve_body(c: &Connection, session: &str, outcome: &Outcome, cursor: Option<i64>, background: bool, join: bool) -> Option<(JobStatus, String)> {
    match outcome {
        Outcome::Failed(message) => return Some((JobStatus::Error, message.clone())),
        Outcome::Interrupted => return Some((JobStatus::Cancelled, "Subagent cancelled".to_string())),
        Outcome::Succeeded => {}
    }
    // A corrupt message row must not abort the release or skip the outbox row.
    if join {
        return match turn_final_assistants_after(c, session, cursor) {
            Err(e) => Some((JobStatus::Error, e.to_string())),
            Ok(finals) if !finals.is_empty() => Some((JobStatus::Completed, crate::job::subagent_texts(&finals))),
            Ok(_) if background => Some((JobStatus::Completed, NO_TEXT.to_string())),
            Ok(_) => None,
        };
    }
    match last_assistant_after(c, session, cursor) {
        Err(e) => Some((JobStatus::Error, e.to_string())),
        Ok(Some(message)) => Some((JobStatus::Completed, crate::job::subagent_text(Some(&message)))),
        // An empty wake or control-only period has no result to report unless a job promised one.
        Ok(None) if background => Some((JobStatus::Completed, NO_TEXT.to_string())),
        Ok(None) => None,
    }
}

/// `SessionBackground.BlockingItem`: unfinished work a held report waits for.
#[derive(Debug, Clone, PartialEq)]
pub enum BlockingItem {
    Job { id: String, recovery: JobRecovery },
    Inbox { session_id: String, kind: String, delivery: Delivery },
    Active { session_id: String },
}

/// Whether sessions descend from (or are) an ancestor, with parents read once each.
struct Ancestry<'a> {
    app: &'a App,
    parents: HashMap<String, Option<String>>,
}

impl Ancestry<'_> {
    fn descends(&mut self, from: &str, ancestor: &str) -> bool {
        let mut seen = HashSet::new();
        let mut current = Some(from.to_string());
        while let Some(id) = current {
            if id == ancestor {
                return true;
            }
            if !seen.insert(id.clone()) {
                return false;
            }
            current = self
                .parents
                .entry(id.clone())
                .or_insert_with(|| self.app.db.session_get(&id).ok().flatten().and_then(|s| s.parent_id))
                .clone();
        }
        false
    }
}

/// The session and its descendants, breadth first.
fn subtree(app: &App, session: &str) -> Vec<String> {
    let mut queue = std::collections::VecDeque::from([session.to_string()]);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    while let Some(current) = queue.pop_front() {
        if !seen.insert(current.clone()) {
            continue;
        }
        out.push(current.clone());
        let children: Vec<String> = app
            .db
            .with(|c| {
                let mut s = c.prepare("SELECT id FROM session_v2 WHERE parent_id = ? ORDER BY time_created, id")?;
                s.query_map([&current], |r| r.get(0))?.collect()
            })
            .unwrap_or_default();
        queue.extend(children.into_iter().filter(|child| !seen.contains(child)));
    }
    out
}

/// `SessionBackground.pendingInbox`: the pending promotable prompts of a session's subtree, oldest first.
pub fn pending_inbox(app: &App, session: &str) -> Vec<crate::inbox::Promotable> {
    let sessions = subtree(app, session);
    app.db.with(|c| crate::inbox::list_promotable(c, &sessions)).unwrap_or_default()
}

/// `SessionBackground.blocking`: the unfinished non-persistent work a session or its descendants own, in order:
/// unacknowledged background jobs, pending promotable prompts, then active descendants that are not stopping.
/// Persistent shells are skipped at every level; the active set is read after the inbox, so a concurrent settle and
/// promotion can't be missed.
pub fn blocking(app: &App, session: &str) -> Vec<BlockingItem> {
    let mut ancestry = Ancestry { app, parents: HashMap::new() };
    let mut items: Vec<BlockingItem> = app
        .jobs
        .unacknowledged_background()
        .into_iter()
        .filter(|(_, recovery)| !recovery.is_persistent())
        .filter(|(_, recovery)| {
            let owner = match recovery {
                JobRecovery::Subagent { parent_session_id, .. } => parent_session_id.as_str(),
                JobRecovery::Shell { session_id, .. }
                | JobRecovery::Image { session_id, .. }
                | JobRecovery::Video { session_id, .. }
                | JobRecovery::Codemode { session_id, .. } => session_id.as_str(),
            };
            ancestry.descends(owner, session)
        })
        .map(|(id, recovery)| BlockingItem::Job { id, recovery })
        .collect();
    items.extend(
        pending_inbox(app, session)
            .into_iter()
            .map(|p| BlockingItem::Inbox { session_id: p.session_id, kind: p.kind, delivery: p.delivery }),
    );
    let active = app.coordinator.get().map(|c| c.active_non_stopping()).unwrap_or_default();
    for id in active {
        if id == session || crate::codemode_agents::is_stopping(&id) {
            continue;
        }
        if app.jobs.get(&id).is_some_and(|job| job.status == JobStatus::Cancelled) {
            continue;
        }
        if !ancestry.descends(&id, session) {
            continue;
        }
        items.push(BlockingItem::Active { session_id: id });
    }
    items
}

/// A prepared settlement: [`Settlement::commit`] runs inside the terminal event's commit, then
/// [`Settlement::deliver`] after it.
pub struct Settlement {
    session_id: String,
    outcome: Outcome,
    period: Option<Period>,
    /// Where the report's turns start: the period's start, or a held report's saved cursor.
    cursor: Option<i64>,
    job: SubagentReportState,
    /// The period settles a claimed (or held) background job: its terminal publication is retried.
    background: bool,
    /// Whether anything beyond the claim release can happen.
    reports: bool,
    /// Reports under `subagent_join`: the turns' final texts, no still-running list.
    join: bool,
    running: Vec<serde_json::Value>,
    post: Mutex<PostCommit>,
}

impl SubagentReport {
    /// Wires the report to its app and engine: held reports read the flag, recheck and deliver on their own.
    pub fn bind(&self, app: &Arc<App>) {
        let _ = self.app.set(Arc::downgrade(app));
    }

    pub fn bind_engine(&self, engine: &Arc<crate::runner::Engine>) {
        let _ = self.engine.set(Arc::downgrade(engine));
    }

    fn app(&self) -> Option<Arc<App>> {
        self.app.get().and_then(Weak::upgrade)
    }

    pub fn started(&self, session: &str, period: Period) {
        self.periods.lock().insert(session.to_string(), period);
    }

    /// `setJoin`: the drain's reading of `subagent_join` at the session's location.
    pub fn set_join(&self, session: &str, join: bool) {
        if let Some(period) = self.periods.lock().get_mut(session) {
            period.subagent_join = Some(join);
        }
    }

    pub fn clear(&self, session: &str) {
        self.periods.lock().remove(session);
        self.held.lock().remove(session);
    }

    /// Whether a session's report is held.
    pub fn is_held(&self, session: &str) -> bool {
        self.held.lock().contains_key(session)
    }

    /// `subagentJoinEnabledFor`: `subagent_join` at the session's location; `require_live` only reads a location
    /// already loaded, so a stuck one can't hold settlement up.
    pub async fn join_enabled(&self, session: &oc_schema::types::SessionInfo, require_live: bool) -> bool {
        let Some(engine) = self.engine.get().and_then(Weak::upgrade) else { return false };
        engine.subagent_join_for(session, require_live).await
    }

    /// `prepare`: claim the job generation of this busy period and snapshot the child's outstanding work, or, with
    /// `subagent_join`, hold a succeeded turn's report while the child still owns work.
    pub async fn prepare(&self, app: &Arc<App>, session: &str, outcome: Outcome) -> Settlement {
        let period = self.periods.lock().remove(session);
        let prior = self.held.lock().get(session).cloned();
        let observed = if prior.is_none() { period.and_then(|p| p.subagent_join) } else { None };
        // With the flag seen off during the drain, the job is marked settling before the session is read, exactly
        // as without the flag.
        let flag_off = observed == Some(false);
        let early = flag_off.then(|| app.jobs.prepare_subagent_report(session, period.and_then(|p| p.bound_generation)));
        let initial = app.db.session_get(session).ok().flatten();
        let parent = initial.as_ref().and_then(|s| s.parent_id.clone());
        let marked = initial.as_ref().is_some_and(|s| crate::codemode_agents::session_marker(&s.id, s.metadata.as_ref()).is_some());
        let live_job = !flag_off && app.jobs.get(session).is_some_and(|j| j.status == JobStatus::Running);
        let eligible = parent.is_some() && !crate::automation::is_run_session(session) && (!marked || live_job);
        // The flag is read through the session's location; a root, a child that doesn't report, and a failed turn
        // whose location isn't loaded skip it.
        let join = match (&prior, observed, &initial) {
            (Some(_), _, Some(info)) => self.join_enabled(info, false).await,
            (Some(_), _, None) => false,
            (None, Some(observed), _) => observed,
            (None, None, Some(info)) if eligible => match &outcome {
                Outcome::Succeeded => self.join_enabled(info, false).await,
                Outcome::Failed(_) => self.join_enabled(info, true).await,
                Outcome::Interrupted => false,
            },
            _ => false,
        };
        let saved = if join && prior.is_none() { app.jobs.subagent_after_seq(session) } else { None };
        if join && should_hold(&outcome) && eligible {
            let started_seq = match &prior {
                Some(h) => h.started_seq,
                None => saved.or(period.map(|p| p.started_seq)),
            };
            let bound_generation = period.and_then(|p| p.bound_generation).or(prior.as_ref().and_then(|h| h.bound_generation));
            let mut provisioned = false;
            let mut held_now = false;
            loop {
                let version = self.settled_version.load(Ordering::SeqCst);
                if blocking(app, session).is_empty() {
                    self.held.lock().remove(session);
                    break;
                }
                if version != self.settled_version.load(Ordering::SeqCst) {
                    continue;
                }
                let (Some(parent), Some(info)) = (&parent, &initial) else { break };
                self.held.lock().insert(session.to_string(), Held { started_seq, bound_generation, outcome: outcome.clone() });
                if !provisioned {
                    if live_job {
                        app.jobs.hold(session, started_seq);
                    } else {
                        let recovery = JobRecovery::Subagent {
                            parent_session_id: parent.clone(),
                            child_session_id: session.to_string(),
                            agent: info.agent.clone().unwrap_or_else(|| "subagent".into()),
                            description: info.title.clone().unwrap_or_else(|| "Subagent".into()),
                            outstanding: None,
                            after_seq: started_seq,
                        };
                        crate::job::start_held(app, recovery);
                    }
                    provisioned = true;
                }
                if version == self.settled_version.load(Ordering::SeqCst) {
                    held_now = true;
                    break;
                }
            }
            if held_now {
                return Settlement {
                    session_id: session.to_string(),
                    outcome,
                    period,
                    cursor: started_seq,
                    job: SubagentReportState::None,
                    background: live_job,
                    reports: false,
                    join,
                    running: vec![],
                    post: Mutex::new(PostCommit::None),
                };
            }
        }
        let cursor = match &prior {
            Some(h) => h.started_seq,
            None => saved.or(period.map(|p| p.started_seq)),
        };
        let bound_generation = period.and_then(|p| p.bound_generation).or(prior.as_ref().and_then(|h| h.bound_generation));
        if prior.is_some() {
            self.held.lock().remove(session);
        }
        let job = early.unwrap_or_else(|| app.jobs.prepare_subagent_report(session, bound_generation));
        // An automation run's child or a Code Mode agent() child finishes quietly; only a follow-up the parent sent
        // through a Job reports back.
        let reports = (parent.is_some() && !crate::automation::is_run_session(session) && !marked) || job != SubagentReportState::None;
        // Under `subagent_join` a report lists nothing: no outstanding list is built or stored.
        let running = match (&parent, app.coordinator.get()) {
            (Some(_), _) if join => vec![],
            (Some(_), Some(c)) => crate::job::outstanding(app, session, &c.draining()),
            (Some(_), None) => crate::job::outstanding(app, session, &[]),
            _ => vec![],
        };
        Settlement {
            session_id: session.to_string(),
            outcome,
            period,
            cursor,
            background: matches!(job, SubagentReportState::Background { .. }),
            job,
            reports,
            join,
            running,
            post: Mutex::new(PostCommit::None),
        }
    }

    /// `restoreHeld`: after a restart, an unclaimed running subagent row is a held report again.
    pub fn restore_held(&self, session: &str, after_seq: Option<i64>) {
        self.held
            .lock()
            .entry(session.to_string())
            .or_insert(Held { started_seq: after_seq, bound_generation: None, outcome: Outcome::Succeeded });
    }

    /// `recheck`: a held report whose blocking work is gone settles now. An active session is rechecked once it is
    /// idle. With `wake` (restart recovery), a held session with prompts of its own pending is woken instead.
    pub fn recheck(self: &Arc<Self>, session: String, wake: Option<Wake>) -> futures::future::BoxFuture<'static, ()> {
        let this = self.clone();
        Box::pin(async move {
            let Some(app) = this.app() else { return };
            let Some(record) = this.held.lock().get(&session).cloned() else { return };
            if crate::codemode_agents::is_stopping(&session) {
                return;
            }
            if let Some(coordinator) = app.coordinator.get().filter(|c| c.is_active(&session)) {
                if !this.pending_rechecks.lock().insert(session.clone()) {
                    return;
                }
                let coordinator = coordinator.clone();
                let me = this.clone();
                tokio::spawn(async move {
                    coordinator.await_idle(&session).await;
                    me.pending_rechecks.lock().remove(&session);
                    me.recheck(session, wake).await;
                });
                return;
            }
            if let Some(wake) = &wake
                && pending_inbox(&app, &session).iter().any(|item| item.session_id == session)
            {
                wake(&session);
                return;
            }
            if !blocking(&app, &session).is_empty() {
                return;
            }
            this.settle_held(&app, &session, record, HeldEnd::Held, false, wake).await;
        })
    }

    /// `recheckAll`: every held report checks its blocking work again (after a quiet or teardown cancel, or a
    /// cancelled inbox row, which send no notice that would wake anyone).
    pub async fn recheck_all(self: &Arc<Self>) {
        self.settled_version.fetch_add(1, Ordering::SeqCst);
        let held: Vec<String> = self.held.lock().keys().cloned().collect();
        for session in held {
            self.recheck(session, None).await;
        }
    }

    /// `cancelIdle`: a cancelled idle held subagent drops its hold, stops its tree (`stop`) and, for a caller's
    /// cancel, reports `Subagent cancelled`.
    pub async fn cancel_idle(self: &Arc<Self>, session: &str, stop: bool, report: bool) {
        let Some(app) = self.app() else { return };
        // The hold goes before the tree stops, so no settlement listener reports success meanwhile.
        let Some(record) = self.held.lock().remove(session) else { return };
        if !report {
            if stop {
                crate::codemode_agents::stop_tree(&app, session).await;
            }
            return;
        }
        self.settle_held(&app, session, record, HeldEnd::Cancelled, stop, None).await;
    }

    /// `settleHeldReport`: writes a held report's outbox row and delivers it, or drops it when it is owed to nobody.
    async fn settle_held(&self, app: &Arc<App>, session: &str, record: Held, end: HeldEnd, stop: bool, wake: Option<Wake>) {
        if !self.finishing.lock().insert(session.to_string()) {
            if stop {
                crate::codemode_agents::stop_tree(app, session).await;
            }
            return;
        }
        struct Finishing<'a>(&'a Mutex<HashSet<String>>, String);
        impl Drop for Finishing<'_> {
            fn drop(&mut self) {
                self.0.lock().remove(&self.1);
            }
        }
        let _finishing = Finishing(&self.finishing, session.to_string());
        let job = app.jobs.prepare_subagent_report(session, record.bound_generation);
        if stop {
            crate::codemode_agents::stop_tree(app, session).await;
        }
        let child = app.db.session_get(session).ok().flatten();
        let parent = child.as_ref().and_then(|c| c.parent_id.as_deref()).and_then(|p| app.db.session_get(p).ok().flatten());
        let owed = match (&child, &parent) {
            (Some(_), Some(parent)) => {
                !(end == HeldEnd::Cancelled && job == SubagentReportState::None)
                    && !crate::codemode_agents::is_stopping(session)
                    && !crate::codemode_agents::inactive_worker_ancestor(app, &parent.id)
            }
            _ => false,
        };
        let (Some(child), Some(parent), true) = (child, parent, owed) else {
            self.held.lock().remove(session);
            if let SubagentReportState::Background { notification_id, .. } = &job {
                if let Err(e) = app.db.with(|c| Jobs::delete_background_row(c, notification_id)) {
                    tracing::error!(error = %e, notificationID = %notification_id, "failed to delete a held report's row");
                }
                app.jobs.complete_background(notification_id);
            }
            return;
        };
        let background = matches!(job, SubagentReportState::Background { .. });
        let resolved = match end {
            HeldEnd::Cancelled => Some((JobStatus::Cancelled, "Subagent cancelled".to_string())),
            HeldEnd::Held => app
                .db
                .with(|c| Ok(resolve_body(c, session, &record.outcome, record.started_seq, background, true)))
                .unwrap_or_else(|e| Some((JobStatus::Error, e.to_string()))),
        };
        let Some((status, body)) = resolved else {
            self.held.lock().remove(session);
            if let SubagentReportState::Background { notification_id, .. } = &job {
                app.jobs.complete_background(notification_id);
            }
            return;
        };
        let (notification_id, mut recovery, started_at) = match &job {
            SubagentReportState::Background { notification_id, recovery, started_at } => {
                (notification_id.clone(), recovery.clone(), Some(*started_at))
            }
            SubagentReportState::None => (
                oc_schema::id::message(),
                JobRecovery::Subagent {
                    parent_session_id: parent.id.clone(),
                    child_session_id: child.id.clone(),
                    agent: child.agent.clone().unwrap_or_else(|| "subagent".into()),
                    description: child.title.clone().unwrap_or_else(|| "Subagent".into()),
                    outstanding: None,
                    after_seq: None,
                },
                None,
            ),
        };
        if let JobRecovery::Subagent { outstanding, .. } = &mut recovery {
            *outstanding = Some(vec![]);
        }
        let completed = status == JobStatus::Completed;
        let report = SubagentOutboxReport {
            notification_id,
            recovery,
            status,
            output: completed.then(|| body.clone()),
            error: (!completed).then_some(body),
            started_at,
        };
        if let Err(e) = app.db.with(|c| Jobs::record_subagent_report(c, &report)) {
            tracing::error!(sessionID = session, error = %e, "failed to record a held subagent report");
        }
        self.held.lock().remove(session);
        let delivered = crate::bus::without_location_async(deliver_report(app, report, true, wake)).await;
        if let Err(e) = delivered {
            tracing::error!(sessionID = session, error = %e, "Held subagent report delivery failed");
        }
    }
}

impl Settlement {
    /// `mode === "background"`: the busy period settles a claimed (or held) background job.
    pub fn background(&self) -> bool {
        self.background
    }

    /// Runs inside the terminal event's `BEGIN IMMEDIATE` commit: SQL on that connection only.
    pub fn commit(&self, c: &Connection) -> anyhow::Result<()> {
        *self.post.lock() = PostCommit::None;
        crate::session::Sessions::release_through(c, &self.session_id, self.period.map(|p| p.started_seq))?;
        if !self.reports {
            return Ok(());
        }
        let child = session_row(c, &self.session_id)?;
        let parent_id = child.as_ref().and_then(|c| c.parent_id.clone());
        let parent = match &parent_id {
            Some(p) => session_row(c, p)?,
            None => None,
        };
        // A child being torn down, or under a closed or stopping worker, reports to nobody.
        let inactive = match &parent_id {
            Some(p) if parent.is_some() => crate::codemode_agents::is_stopping(&self.session_id) || inactive_worker_ancestor(c, p)?,
            _ => false,
        };
        let (Some(child), Some(parent_id), Some(_), false) = (child, parent_id, parent, inactive) else {
            if let SubagentReportState::Background { notification_id, .. } = &self.job {
                Jobs::delete_background_row(c, notification_id)?;
                *self.post.lock() = PostCommit::Cleanup(notification_id.clone());
            }
            return Ok(());
        };
        let background = matches!(self.job, SubagentReportState::Background { .. });
        let Some((status, body)) = resolve_body(c, &self.session_id, &self.outcome, self.cursor, background, self.join) else {
            return Ok(());
        };
        // The outbox keeps the raw body and a snapshot of the work still running; delivery formats it (#64026).
        let (notification_id, mut recovery, started_at) = match &self.job {
            SubagentReportState::Background { notification_id, recovery, started_at } => {
                (notification_id.clone(), recovery.clone(), Some(*started_at))
            }
            SubagentReportState::None => (
                oc_schema::id::message(),
                JobRecovery::Subagent {
                    parent_session_id: parent_id,
                    child_session_id: self.session_id.clone(),
                    agent: child.agent.unwrap_or_else(|| "subagent".into()),
                    description: child.title.unwrap_or_else(|| "Subagent".into()),
                    outstanding: None,
                    after_seq: None,
                },
                None,
            ),
        };
        if let JobRecovery::Subagent { outstanding, .. } = &mut recovery {
            *outstanding = Some(self.running.clone());
        }
        let completed = status == JobStatus::Completed;
        let report = SubagentOutboxReport {
            notification_id,
            recovery,
            status,
            output: completed.then(|| body.clone()),
            error: (!completed).then_some(body),
            started_at,
        };
        Jobs::record_subagent_report(c, &report)?;
        *self.post.lock() = PostCommit::Deliver(report);
        Ok(())
    }

    /// Post-commit delivery: acknowledge a report owed to nobody, or admit the report in the parent, acknowledge
    /// its row and wake the parent (unless it has a staged revert). A conflicting notification ID keeps the row for
    /// the next boot; a parent deleted meanwhile acknowledges it.
    pub async fn deliver(&self, app: &Arc<App>) -> anyhow::Result<()> {
        let post = std::mem::replace(&mut *self.post.lock(), PostCommit::None);
        match post {
            PostCommit::None => Ok(()),
            PostCommit::Cleanup(nid) => {
                app.jobs.complete_background(&nid);
                Ok(())
            }
            // Admitted by the global execution layer, outside any location (no envelope location).
            PostCommit::Deliver(report) => crate::bus::without_location_async(deliver_report(app, report, self.join, None)).await,
        }
    }
}

/// `publishTerminal` with its fallback: the terminal event commits with the settlement. A claimed background job
/// skips its own persistence (2.6.4, #71245), so its publication is retried once after 100 ms and, if both roll
/// back, the idle summary, claim release and outbox are saved together without the event.
pub async fn publish_terminal(app: &App, session: &str, event: SessionEvent, settlement: &Settlement) -> anyhow::Result<()> {
    let outcome = match &event {
        SessionEvent::ExecutionSucceeded { .. } => "succeeded",
        SessionEvent::ExecutionInterrupted { .. } => "interrupted",
        _ => "failed",
    };
    let publish = || app.bus.commit_with(vec![event.clone().into()], |c, _, _| settlement.commit(c)).map(|_| ());
    let Err(error) = publish() else { return Ok(()) };
    if !settlement.background() {
        return Err(error);
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let Err(error) = publish() else { return Ok(()) };
    tracing::error!(sessionID = session, %error, "Failed to publish subagent terminal event");
    let time = oc_schema::id::now_ms() as i64;
    app.db.immediate(|c| {
        oc_storage::projector::set_idle(c, session, outcome, time)?;
        settlement.commit(c)
    })
}

/// `deliverReport`: admits the report in its parent, acknowledges its row and wakes the parent (through `wake` when
/// given). A running held job is released once delivery is over, whatever became of it.
async fn deliver_report(app: &Arc<App>, report: SubagentOutboxReport, join: bool, wake: Option<Wake>) -> anyhow::Result<()> {
    let JobRecovery::Subagent { parent_session_id, child_session_id, .. } = &report.recovery else { return Ok(()) };
    if app.sessions.get(parent_session_id).is_err()
        || crate::codemode_agents::is_stopping(child_session_id)
        || crate::codemode_agents::inactive_worker_ancestor(app, parent_session_id)
    {
        app.jobs.complete_background(&report.notification_id);
        return Ok(());
    }
    struct Unhold<'a>(&'a App, &'a str);
    impl Drop for Unhold<'_> {
        fn drop(&mut self) {
            if self.0.jobs.get(self.1).is_some_and(|job| job.status == JobStatus::Running) {
                self.0.jobs.unhold(self.1);
            }
        }
    }
    let _unhold = Unhold(app, child_session_id);
    let delivered = crate::job::deliver_subagent_with(
        app,
        report.status,
        report.output.clone(),
        report.error.clone(),
        Some(report.notification_id.clone()),
        &report.recovery,
        join,
    )
    .await;
    match delivered {
        Ok(()) => {}
        Err(crate::session::SessionError::PromptConflict(_)) => {
            tracing::warn!(
                childSessionID = child_session_id.as_str(),
                parentSessionID = parent_session_id.as_str(),
                notificationID = report.notification_id.as_str(),
                "Subagent report notification ID conflicted in parent inbox"
            );
            return Ok(());
        }
        Err(e) => {
            // The parent may be deleted right after the read above.
            if app.sessions.get(parent_session_id).is_err() {
                app.jobs.complete_background(&report.notification_id);
                return Ok(());
            }
            return Err(e.into());
        }
    }
    if let Ok(parent) = app.sessions.get(parent_session_id)
        && parent.revert.is_none()
        && !crate::codemode_agents::inactive_worker_ancestor(app, parent_session_id)
    {
        match &wake {
            Some(wake) => wake(parent_session_id),
            None => {
                if let Some(c) = app.coordinator.get() {
                    c.wake(parent_session_id, crate::inbox::Scope::Input);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(c: &Connection, session: &str, id: &str, seq: i64, text: &str, completed: bool, error: bool) {
        let mut data = serde_json::json!({
            "time": {"created": seq},
            "agent": "build",
            "model": {"id": "m", "providerID": "p"},
            "content": [{"type": "text", "text": text}],
        });
        if completed {
            data["time"]["completed"] = serde_json::json!(seq + 1);
        }
        if error {
            data["error"] = serde_json::json!({"type": "unknown", "message": "failed"});
        }
        c.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?, ?, 'assistant', ?, 0, 0, ?)",
            rusqlite::params![id, session, seq, data.to_string()],
        )
        .unwrap();
    }

    fn seed(db: &oc_storage::Database, session: &str) {
        db.with(|c| {
            // Only the session row matters here, not its project.
            c.execute_batch("PRAGMA foreign_keys = OFF")?;
            c.execute(
                "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated) VALUES (?, 'global', 's', '/', '2.3.0', 0, 0)",
                [session],
            )
        })
        .unwrap();
    }

    fn text_of(message: Option<Message>) -> Option<(String, String)> {
        match message? {
            Message::Assistant(a) => Some((a.id.clone(), crate::job::subagent_text(Some(&Message::Assistant(a))))),
            _ => None,
        }
    }

    /// session-store.test.ts "lastAssistantAfter pages past more than twenty incomplete or errored assistant
    /// messages" (2.3.0).
    #[test]
    fn last_assistant_after_pages() {
        let db = oc_storage::Database::memory().unwrap();
        seed(&db, "ses_last_assistant_pages");
        db.with(|c| {
            assistant(c, "ses_last_assistant_pages", "msg_target", 5, "older answer", true, false);
            for i in 0..23 {
                assistant(c, "ses_last_assistant_pages", &format!("msg_noise_{i}"), 10 + i, &format!("noise {i}"), i % 2 == 1, i % 2 == 1);
            }
            Ok(())
        })
        .unwrap();
        let found = db.with(|c| Ok(last_assistant_after(c, "ses_last_assistant_pages", Some(0)).unwrap())).unwrap();
        assert_eq!(text_of(found), Some(("msg_target".into(), "older answer".into())));
    }

    /// "lastAssistantAfter returns undefined without a qualifying assistant after the boundary"
    #[test]
    fn last_assistant_after_boundary() {
        let db = oc_storage::Database::memory().unwrap();
        seed(&db, "ses_last_assistant_missing");
        db.with(|c| {
            assistant(c, "ses_last_assistant_missing", "msg_settled", 2, "before the boundary", true, false);
            assistant(c, "ses_last_assistant_missing", "msg_pending", 8, "still streaming", false, false);
            assistant(c, "ses_last_assistant_missing", "msg_failed", 9, "failed answer", true, true);
            Ok(())
        })
        .unwrap();
        for after in [5, 9] {
            assert!(db.with(|c| Ok(last_assistant_after(c, "ses_last_assistant_missing", Some(after)).unwrap())).unwrap().is_none());
        }
        let all = db.with(|c| Ok(last_assistant_after(c, "ses_last_assistant_missing", None).unwrap())).unwrap();
        assert_eq!(text_of(all).unwrap().0, "msg_settled");
    }
}
