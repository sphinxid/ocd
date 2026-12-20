//! `AutomationLifecycle` (`core/src/automation/lifecycle.ts`, 2.6.4 #70111): an automation as explicit states with pure
//! transitions. A row is decoded once into a [`Record`] whose [`Schedule`] is a timer (`at`, `every`, `cron`) or an
//! event watch, each active, paused or done; every write goes through one of the transitions here and [`encode`], so
//! the lifecycle columns (`status`, `next_due_at`, `retry_at`, `event_position`) always match the schedule. The
//! service applies a transition to the row as it is inside one transaction (`transition`), which replaces 2.5.1's
//! `run_count` compare-and-set: a run records against the automation as it is when it ends, an edit made meanwhile
//! included (#70050, #70091).

use serde_json::{Value, json};

use super::{Row, following_slot, next_cron as cron_next};

const MINUTE: i64 = 60_000;
/// A run this far past its due time is marked late. A slot this late after its automation expired never runs.
pub const LATE_AFTER: i64 = MINUTE;

/// A timer's lifecycle. Running is not a lifecycle state: a run can still be in flight after its automation is paused.
#[derive(Debug, Clone, PartialEq)]
pub enum TimerLifecycle {
    /// `retry_at`: the loop leaves the due slot alone until then, e.g. while its location has automations turned off.
    Active { next_due: i64, retry_at: Option<i64> },
    Paused { next_due: i64 },
    Done,
}

/// A watch's lifecycle and resume point (`None` means from now, with no replay).
#[derive(Debug, Clone, PartialEq)]
pub enum WatchLifecycle {
    Active { cursor: Option<String>, retry_at: Option<i64> },
    Paused { cursor: Option<String> },
    /// The last position it committed. Not a resume point: a watch that starts again starts from now.
    Done { cursor: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    Active,
    Paused,
    Done,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Schedule {
    Timer { trigger: Value, lifecycle: TimerLifecycle },
    /// `agent`: the agent that authorized the watch, checked again before each stream and event.
    Watch { trigger: Value, agent: String, lifecycle: WatchLifecycle },
}

impl Schedule {
    pub fn trigger(&self) -> &Value {
        match self {
            Schedule::Timer { trigger, .. } | Schedule::Watch { trigger, .. } => trigger,
        }
    }

    pub fn tag(&self) -> Tag {
        match self {
            Schedule::Timer { lifecycle: TimerLifecycle::Active { .. }, .. } | Schedule::Watch { lifecycle: WatchLifecycle::Active { .. }, .. } => {
                Tag::Active
            }
            Schedule::Timer { lifecycle: TimerLifecycle::Paused { .. }, .. } | Schedule::Watch { lifecycle: WatchLifecycle::Paused { .. }, .. } => {
                Tag::Paused
            }
            _ => Tag::Done,
        }
    }

    pub fn is_watch(&self) -> bool {
        matches!(self, Schedule::Watch { .. })
    }

    /// The watch's authorizing agent.
    pub fn agent(&self) -> Option<&str> {
        match self {
            Schedule::Watch { agent, .. } => Some(agent),
            Schedule::Timer { .. } => None,
        }
    }

    /// A watch's resume point.
    pub fn cursor(&self) -> Option<&str> {
        match self {
            Schedule::Watch { lifecycle: WatchLifecycle::Active { cursor, .. } | WatchLifecycle::Paused { cursor } | WatchLifecycle::Done { cursor }, .. } => {
                cursor.as_deref()
            }
            Schedule::Timer { .. } => None,
        }
    }

    fn retry_at(&self) -> Option<i64> {
        match self {
            Schedule::Timer { lifecycle: TimerLifecycle::Active { retry_at, .. }, .. } | Schedule::Watch { lifecycle: WatchLifecycle::Active { retry_at, .. }, .. } => {
                *retry_at
            }
            _ => None,
        }
    }
}

/// `status(schedule)`
pub fn status(schedule: &Schedule) -> &'static str {
    match schedule.tag() {
        Tag::Active => "active",
        Tag::Paused => "paused",
        Tag::Done => "done",
    }
}

/// `nextDue(schedule)`: a timer's pending slot. `None` for a watch or a finished timer.
pub fn next_due(schedule: &Schedule) -> Option<i64> {
    match schedule {
        Schedule::Timer { lifecycle: TimerLifecycle::Active { next_due, .. } | TimerLifecycle::Paused { next_due }, .. } => Some(*next_due),
        _ => None,
    }
}

/// What runs have recorded.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct History {
    /// Runs recorded. Also each run's identity: `msg_<id>_<n>`, `ses_<id>_<n>`.
    pub run_count: i64,
    /// Consecutive failed code runs.
    pub failures: i64,
    pub last_run_at: Option<i64>,
    pub last_outcome: Option<String>,
    pub last_output: Option<String>,
    pub last_message_id: Option<String>,
}

/// What a run writes to [`History`]: `None` leaves a field alone, `Some(None)` clears it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Note {
    pub last_outcome: Option<Option<String>>,
    pub last_output: Option<Option<String>>,
    pub last_message_id: Option<Option<String>>,
}

impl Note {
    pub fn outcome(outcome: &str) -> Note {
        Note { last_outcome: Some(Some(outcome.into())), ..Default::default() }
    }

    pub fn with_output(mut self, output: impl Into<String>) -> Note {
        self.last_output = Some(Some(output.into()));
        self
    }
}

/// An automation as stored, decoded once when read.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub id: String,
    pub project_id: String,
    pub session_id: Option<String>,
    pub directory: String,
    pub name: String,
    pub tz: String,
    pub action: Value,
    pub timeout: Option<String>,
    pub expires_at: Option<i64>,
    /// `null` when unset.
    pub state: Value,
    pub history: History,
    pub created: i64,
    pub updated: i64,
    pub schedule: Schedule,
}

/// How a run was started.
#[derive(Debug, Clone, PartialEq)]
pub enum Claim {
    /// `now`: when the tick that found the slot due started.
    Scheduled { now: i64 },
    /// Run now: it consumes no slot.
    Manual,
    /// An event, or a position the stream moved to without one.
    Event { cursor: Option<String> },
}

/// What a run read when it started. Everything it writes later is checked against the automation as it is then.
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub claim: Claim,
    /// Runs recorded when it started: if another process recorded one since, this run's result is dropped.
    pub run_count: i64,
    /// The trigger it started under. If an edit replaced it since, the run is still recorded but leaves the new
    /// schedule alone. Compared by value rather than a stored counter, so an older build sharing the database edits
    /// it safely.
    pub trigger: Value,
    /// If an edit set new state since, the run's state is dropped.
    pub state: Value,
    /// The slot a scheduled run consumes.
    pub due: Option<i64>,
}

/// What create and edit schedule.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// `first_due` is the new trigger's first slot: `None` when an edit keeps an `at`.
    Timer { trigger: Value, first_due: Option<i64> },
    Watch { trigger: Value, agent: String },
}

impl Plan {
    pub fn trigger(&self) -> &Value {
        match self {
            Plan::Timer { trigger, .. } | Plan::Watch { trigger, .. } => trigger,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    /// The session that authorized it, if it still exists.
    pub session_id: Option<String>,
    pub name: String,
    pub tz: String,
    pub action: Value,
    pub timeout: Option<String>,
    pub expires_at: Option<i64>,
    pub plan: Plan,
}

/// An expiry as an edit gives it.
#[derive(Debug, Clone, PartialEq)]
pub enum Expires {
    /// Left out: kept.
    Keep,
    /// `false`: removed.
    Remove,
    Set(String),
}

/// An edit: the new definition, the expiry as given and new code state (`None` keeps it).
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub definition: Definition,
    /// A new or removed expiry restarts a finished timer.
    pub expires: Expires,
    pub state: Option<Value>,
}

/// What came of a run.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Outcome {
    /// When it ended: a timer's next slot is the first after it.
    pub ended: i64,
    /// When the automation last changed. Left as it was when `None`.
    pub updated: Option<i64>,
    /// When the run started, if it happened: it is counted even if the automation was paused meanwhile, which stays
    /// paused unless this was its last run.
    pub ran: Option<i64>,
    pub note: Note,
    pub failures: Option<Failures>,
    /// The code state it returned.
    pub state: Option<Value>,
    /// The code returned `done`.
    pub done: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failures {
    Reset,
    Count,
}

/// `millis(value)`: stored durations were validated on create.
pub fn millis(value: &str) -> f64 {
    super::time::duration_millis(value).unwrap_or(f64::NAN)
}

/// `following(trigger, tz, phase, now)`: the first slot strictly after `now`, or `None` for `at`. Missed slots are
/// skipped, so downtime runs once. An `every` keeps the phase of `phase`, the slot it last had.
fn following(trigger: &Value, tz: &str, phase: i64, now: i64) -> Option<i64> {
    following_slot(trigger, tz, Some(phase), now)
}

fn finished(expires_at: Option<i64>, next: Option<i64>) -> bool {
    match next {
        None => true,
        Some(next) => expires_at.is_some_and(|e| next > e),
    }
}

fn past_expiry(expires_at: Option<i64>, now: i64) -> bool {
    expires_at.is_some_and(|e| now > e)
}

const STATUSES: [&str; 3] = ["active", "paused", "done"];
const OUTCOMES: [&str; 6] = ["fired", "late", "skipped", "failed", "expired", "disabled"];
const TRIGGERS: [&str; 4] = ["at", "every", "cron", "event"];
const ACTIONS: [&str; 3] = ["prompt", "code", "shell"];

fn kind(value: &Value) -> Option<&str> {
    value.get("type").and_then(Value::as_str)
}

/// `decode(row)`: the record, or why the row holds something the model can't represent.
pub fn decode(row: &Row) -> Result<Record, String> {
    if !kind(&row.trigger).is_some_and(|k| TRIGGERS.contains(&k)) {
        return Err(format!("Expected Automation.Trigger, got {}", row.trigger));
    }
    if !kind(&row.action).is_some_and(|k| ACTIONS.contains(&k)) {
        return Err(format!("Expected Automation.Action, got {}", row.action));
    }
    if !STATUSES.contains(&row.status.as_str()) {
        return Err(format!("Expected Automation.Status, got {:?}", row.status));
    }
    if let Some(outcome) = &row.last_outcome
        && !OUTCOMES.contains(&outcome.as_str())
    {
        return Err(format!("Expected Automation.Outcome, got {outcome:?}"));
    }
    let schedule = decode_schedule(row)?;
    Ok(Record {
        id: row.id.clone(),
        project_id: row.project_id.clone(),
        session_id: row.session_id.clone(),
        directory: row.directory.clone(),
        name: row.name.clone(),
        tz: row.tz.clone(),
        action: row.action.clone(),
        timeout: row.timeout.clone(),
        expires_at: row.expires_at,
        state: row.state.clone(),
        history: History {
            run_count: row.run_count,
            failures: row.failures,
            last_run_at: row.last_run_at,
            last_outcome: row.last_outcome.clone(),
            last_output: row.last_output.clone(),
            last_message_id: row.last_message_id.clone(),
        },
        created: row.time_created,
        updated: row.time_updated,
        schedule,
    })
}

fn decode_schedule(row: &Row) -> Result<Schedule, String> {
    let trigger = row.trigger.clone();
    if kind(&trigger) == Some("event") {
        // `{agent, cursor?}`: a watch before its first open has no cursor, and the first build's position also had an
        // `id`.
        let agent = row.event_position.as_ref().and_then(|p| p.get("agent")).and_then(Value::as_str);
        let Some(agent) = agent else { return Err("An event watch has no authorizing agent".into()) };
        let cursor = match row.event_position.as_ref().and_then(|p| p.get("cursor")) {
            None | Some(Value::Null) => None,
            Some(Value::String(cursor)) => Some(cursor.clone()),
            Some(other) => return Err(format!("Expected string | null, got {other}")),
        };
        let lifecycle = match row.status.as_str() {
            "active" => WatchLifecycle::Active { cursor, retry_at: row.retry_at },
            "paused" => WatchLifecycle::Paused { cursor },
            _ => WatchLifecycle::Done { cursor },
        };
        return Ok(Schedule::Watch { trigger, agent: agent.to_string(), lifecycle });
    }
    if row.status == "done" {
        return Ok(Schedule::Timer { trigger, lifecycle: TimerLifecycle::Done });
    }
    let Some(next_due) = row.next_due_at else { return Err(format!("A timer that is {} has no due time", row.status)) };
    let lifecycle = if row.status == "active" {
        TimerLifecycle::Active { next_due, retry_at: row.retry_at }
    } else {
        TimerLifecycle::Paused { next_due }
    };
    Ok(Schedule::Timer { trigger, lifecycle })
}

/// `encode(record)`: the row's columns for a record. Only this writes the lifecycle columns, so they always match the
/// schedule.
pub fn encode(record: &Record) -> Row {
    let schedule = &record.schedule;
    Row {
        id: record.id.clone(),
        project_id: record.project_id.clone(),
        session_id: record.session_id.clone(),
        directory: record.directory.clone(),
        name: record.name.clone(),
        trigger: schedule.trigger().clone(),
        tz: record.tz.clone(),
        action: record.action.clone(),
        status: status(schedule).into(),
        next_due_at: next_due(schedule),
        expires_at: record.expires_at,
        run_count: record.history.run_count,
        failures: record.history.failures,
        last_run_at: record.history.last_run_at,
        last_message_id: record.history.last_message_id.clone(),
        last_outcome: record.history.last_outcome.clone(),
        last_output: record.history.last_output.clone(),
        timeout: record.timeout.clone(),
        retry_at: schedule.retry_at(),
        state: record.state.clone(),
        event_position: match schedule {
            Schedule::Watch { agent, .. } => Some(json!({ "agent": agent, "cursor": schedule.cursor() })),
            Schedule::Timer { .. } => None,
        },
        time_created: record.created,
        time_updated: record.updated,
    }
}

/// `create(input, now)`: a new automation: a timer due at its first slot, or a watch from now.
pub fn create(id: &str, project_id: &str, directory: &str, state: Value, definition: &Definition, now: i64) -> Record {
    Record {
        id: id.into(),
        project_id: project_id.into(),
        session_id: definition.session_id.clone(),
        directory: directory.into(),
        name: definition.name.clone(),
        tz: definition.tz.clone(),
        action: definition.action.clone(),
        timeout: definition.timeout.clone(),
        expires_at: definition.expires_at,
        state,
        history: History::default(),
        created: now,
        updated: now,
        schedule: started(&definition.plan),
    }
}

fn started(plan: &Plan) -> Schedule {
    match plan {
        Plan::Watch { trigger, agent } => {
            Schedule::Watch { trigger: trigger.clone(), agent: agent.clone(), lifecycle: WatchLifecycle::Active { cursor: None, retry_at: None } }
        }
        Plan::Timer { trigger, first_due } => Schedule::Timer {
            trigger: trigger.clone(),
            lifecycle: match first_due {
                None => TimerLifecycle::Done,
                Some(next_due) => TimerLifecycle::Active { next_due: *next_due, retry_at: None },
            },
        },
    }
}

/// `claim(record, claim)`: the run `record` starts, or `None` when it can't: it isn't active, or the slot isn't due
/// yet.
pub fn claim(record: &Record, claim: Claim) -> Option<Run> {
    let run = |due| Run { claim: claim.clone(), run_count: record.history.run_count, trigger: record.schedule.trigger().clone(), state: record.state.clone(), due };
    match &record.schedule {
        Schedule::Watch { lifecycle: WatchLifecycle::Active { .. }, .. } => matches!(claim, Claim::Event { .. }).then(|| run(None)),
        Schedule::Watch { .. } => None,
        Schedule::Timer { lifecycle: TimerLifecycle::Active { next_due, retry_at }, .. } => match &claim {
            Claim::Scheduled { now } => (*next_due <= *now && retry_at.unwrap_or(*now) <= *now).then(|| run(Some(*next_due))),
            Claim::Manual => Some(run(None)),
            Claim::Event { .. } => None,
        },
        Schedule::Timer { .. } => None,
    }
}

/// `settle(current, run, outcome)`: records `outcome` and moves the schedule past the slot or event `run` consumed.
/// Nothing is written when another process recorded a run since `run` started, when the automation is done, or when
/// it was paused and the run never happened. An edit that replaced the trigger meanwhile keeps its schedule, and the
/// run is still recorded.
pub fn settle(current: &Record, run: &Run, outcome: &Outcome) -> Option<Record> {
    let status = current.schedule.tag();
    if current.history.run_count != run.run_count || status == Tag::Done {
        return None;
    }
    if status == Tag::Paused && outcome.ran.is_none() {
        return None;
    }
    let mut history = noted(&current.history, &outcome.note, outcome.failures);
    if let Some(ran) = outcome.ran {
        history.run_count = run.run_count + 1;
        history.last_run_at = Some(ran);
    }
    let state = match &outcome.state {
        Some(state) if current.state == run.state => state.clone(),
        _ => current.state.clone(),
    };
    let schedule = if current.schedule.trigger() == &run.trigger {
        advance(current, run, outcome.ended, outcome.done, status)
    } else {
        held(&current.schedule, status)
    };
    Some(Record { state, history, updated: outcome.updated.unwrap_or(current.updated), schedule, ..current.clone() })
}

fn advance(current: &Record, run: &Run, ended: i64, done: bool, status: Tag) -> Schedule {
    match &current.schedule {
        Schedule::Watch { trigger, agent, .. } => {
            let cursor = match &run.claim {
                Claim::Event { cursor } => cursor.clone(),
                _ => current.schedule.cursor().map(String::from),
            };
            let lifecycle = if done { WatchLifecycle::Done { cursor } } else { watch_in(status, cursor) };
            Schedule::Watch { trigger: trigger.clone(), agent: agent.clone(), lifecycle }
        }
        Schedule::Timer { lifecycle: TimerLifecycle::Done, .. } => current.schedule.clone(),
        Schedule::Timer { trigger, lifecycle } => {
            if !matches!(run.claim, Claim::Scheduled { .. }) {
                return if done { Schedule::Timer { trigger: trigger.clone(), lifecycle: TimerLifecycle::Done } } else { held(&current.schedule, status) };
            }
            let phase = match lifecycle {
                TimerLifecycle::Active { next_due, .. } | TimerLifecycle::Paused { next_due } => *next_due,
                TimerLifecycle::Done => ended,
            };
            let next = following(trigger, &current.tz, phase, ended);
            let lifecycle = match next {
                Some(next) if !done && !finished(current.expires_at, Some(next)) => timer_in(status, next),
                _ => TimerLifecycle::Done,
            };
            Schedule::Timer { trigger: trigger.clone(), lifecycle }
        }
    }
}

/// `held(schedule, status)`: `schedule` with the progress it has, in `status`, and no retry time.
fn held(schedule: &Schedule, status: Tag) -> Schedule {
    match schedule {
        Schedule::Watch { trigger, agent, .. } => {
            Schedule::Watch { trigger: trigger.clone(), agent: agent.clone(), lifecycle: watch_in(status, schedule.cursor().map(String::from)) }
        }
        Schedule::Timer { lifecycle: TimerLifecycle::Done, .. } => schedule.clone(),
        Schedule::Timer { trigger, lifecycle: TimerLifecycle::Active { next_due, .. } | TimerLifecycle::Paused { next_due } } => {
            Schedule::Timer { trigger: trigger.clone(), lifecycle: timer_in(status, *next_due) }
        }
    }
}

fn timer_in(status: Tag, next_due: i64) -> TimerLifecycle {
    if status == Tag::Paused { TimerLifecycle::Paused { next_due } } else { TimerLifecycle::Active { next_due, retry_at: None } }
}

fn watch_in(status: Tag, cursor: Option<String>) -> WatchLifecycle {
    if status == Tag::Paused { WatchLifecycle::Paused { cursor } } else { WatchLifecycle::Active { cursor, retry_at: None } }
}

fn noted(history: &History, note: &Note, failures: Option<Failures>) -> History {
    let mut out = history.clone();
    if let Some(v) = &note.last_outcome {
        out.last_outcome = v.clone();
    }
    if let Some(v) = &note.last_output {
        out.last_output = v.clone();
    }
    if let Some(v) = &note.last_message_id {
        out.last_message_id = v.clone();
    }
    match failures {
        Some(Failures::Reset) => out.failures = 0,
        Some(Failures::Count) => out.failures = history.failures + 1,
        None => {}
    }
    out
}

/// `pause(current, now, failed?)`: pauses an active automation. A run that can't go on (`failed`: the run count it
/// read and the reason) pauses it with the reason, even if it was already paused, unless another run was recorded
/// since it started.
pub fn pause(current: &Record, now: i64, failed: Option<(i64, &str)>) -> Option<Record> {
    let status = current.schedule.tag();
    match failed {
        None => (status == Tag::Active).then(|| Record { updated: now, schedule: held(&current.schedule, Tag::Paused), ..current.clone() }),
        Some((run_count, reason)) => {
            if current.history.run_count != run_count || status == Tag::Done {
                return None;
            }
            Some(Record {
                history: noted(&current.history, &Note::outcome("failed").with_output(reason), None),
                updated: now,
                schedule: held(&current.schedule, Tag::Paused),
                ..current.clone()
            })
        }
    }
}

/// `resume(current, now)`: resumes a paused automation. A timer keeps a slot still to come, or an `at` that fell due
/// while paused, which runs once late. A repeating one otherwise resumes at its next slot. It is done if that comes
/// after its expiry, or it has expired.
pub fn resume(current: &Record, now: i64) -> Option<Record> {
    if current.schedule.tag() != Tag::Paused {
        return None;
    }
    let history = History { failures: 0, ..current.history.clone() };
    let schedule = match &current.schedule {
        Schedule::Watch { trigger, agent, .. } => {
            let cursor = current.schedule.cursor().map(String::from);
            let lifecycle = if past_expiry(current.expires_at, now) {
                WatchLifecycle::Done { cursor }
            } else {
                WatchLifecycle::Active { cursor, retry_at: None }
            };
            Schedule::Watch { trigger: trigger.clone(), agent: agent.clone(), lifecycle }
        }
        Schedule::Timer { trigger, .. } => {
            let due = next_due(&current.schedule).unwrap_or(now);
            let next = if due > now { due } else { following(trigger, &current.tz, due, now).unwrap_or(due) };
            let lifecycle = if finished(current.expires_at, Some(next)) || past_expiry(current.expires_at, now) {
                TimerLifecycle::Done
            } else {
                TimerLifecycle::Active { next_due: next, retry_at: None }
            };
            Schedule::Timer { trigger: trigger.clone(), lifecycle }
        }
    };
    Some(Record { history, updated: now, schedule, ..current.clone() })
}

/// `expire(current, now)`: ends an active automation past its expiry. A watch ends at its expiry. A timer ends only
/// once its slot is late: until then the slot still runs, and its run ends the automation.
pub fn expire(current: &Record, now: i64) -> Option<Record> {
    let expires_at = current.expires_at?;
    if current.schedule.tag() != Tag::Active {
        return None;
    }
    let history = noted(&current.history, &Note::outcome("expired"), None);
    let schedule = match &current.schedule {
        Schedule::Watch { trigger, agent, .. } => {
            if now < expires_at {
                return None;
            }
            Schedule::Watch { trigger: trigger.clone(), agent: agent.clone(), lifecycle: WatchLifecycle::Done { cursor: current.schedule.cursor().map(String::from) } }
        }
        Schedule::Timer { trigger, .. } => {
            let due = next_due(&current.schedule).unwrap_or(now);
            if !past_expiry(Some(expires_at), now) || now - due < LATE_AFTER {
                return None;
            }
            Schedule::Timer { trigger: trigger.clone(), lifecycle: TimerLifecycle::Done }
        }
    };
    Some(Record { history, updated: now, schedule, ..current.clone() })
}

/// `defer(current, runCount, until, note, now)`: leaves an active automation's slot due until `until` and records why.
/// A deferred watch reopens from now, so nothing that happened meanwhile runs.
pub fn defer(current: &Record, run_count: i64, until: i64, note: &Note, now: i64) -> Option<Record> {
    if current.history.run_count != run_count || current.schedule.tag() != Tag::Active {
        return None;
    }
    let schedule = match &current.schedule {
        Schedule::Watch { trigger, agent, .. } => {
            Schedule::Watch { trigger: trigger.clone(), agent: agent.clone(), lifecycle: WatchLifecycle::Active { cursor: None, retry_at: Some(until) } }
        }
        Schedule::Timer { trigger, .. } => Schedule::Timer {
            trigger: trigger.clone(),
            lifecycle: TimerLifecycle::Active { next_due: next_due(&current.schedule).unwrap_or(until), retry_at: Some(until) },
        },
    };
    Some(Record { history: noted(&current.history, note, None), updated: now, schedule, ..current.clone() })
}

/// `note(current, runCount, note, now)`: records what came of a run without touching its schedule, unless another run
/// was recorded since it started.
pub fn note(current: &Record, run_count: i64, note: &Note, now: i64) -> Option<Record> {
    (current.history.run_count == run_count).then(|| Record { history: noted(&current.history, note, None), updated: now, ..current.clone() })
}

/// `edit(current, change, now)`: applies an edit. Replacing the trigger starts the new one's schedule, and a finished
/// automation runs again. Otherwise the schedule is kept, and a new or removed expiry restarts a finished watch, from
/// now, or a finished repeating timer, at its next slot.
pub fn edit(current: &Record, change: &Change, now: i64) -> Record {
    let definition = &change.definition;
    let replaced = current.schedule.trigger() != definition.plan.trigger();
    Record {
        id: current.id.clone(),
        project_id: current.project_id.clone(),
        directory: current.directory.clone(),
        session_id: definition.session_id.clone(),
        name: definition.name.clone(),
        tz: definition.tz.clone(),
        action: definition.action.clone(),
        timeout: definition.timeout.clone(),
        expires_at: definition.expires_at,
        state: change.state.clone().unwrap_or_else(|| current.state.clone()),
        history: History { failures: 0, ..current.history.clone() },
        created: current.created,
        updated: now,
        schedule: if replaced { replace(&current.schedule, &definition.plan) } else { keep(&current.schedule, &definition.plan, &change.expires) },
    }
}

fn replace(schedule: &Schedule, plan: &Plan) -> Schedule {
    let next = started(plan);
    if schedule.tag() == Tag::Paused { held(&next, Tag::Paused) } else { next }
}

fn keep(schedule: &Schedule, plan: &Plan, expires: &Expires) -> Schedule {
    let status = schedule.tag();
    match schedule {
        Schedule::Watch { trigger, agent, .. } => {
            let agent = match plan {
                Plan::Watch { agent, .. } => agent.clone(),
                Plan::Timer { .. } => agent.clone(),
            };
            let cursor = schedule.cursor().map(String::from);
            let lifecycle = match (status, expires) {
                (Tag::Done, Expires::Keep) => WatchLifecycle::Done { cursor },
                (Tag::Done, _) => WatchLifecycle::Active { cursor: None, retry_at: None },
                _ => watch_in(status, cursor),
            };
            Schedule::Watch { trigger: trigger.clone(), agent, lifecycle }
        }
        Schedule::Timer { trigger, .. } => {
            if status != Tag::Done {
                return held(schedule, status);
            }
            if *expires == Expires::Keep || kind(trigger) == Some("at") || !matches!(plan, Plan::Timer { .. }) {
                return schedule.clone();
            }
            started(plan)
        }
    }
}

/// `expiresFirst(current, change, now)`: whether a create (`current` is `None`), or an edit that replaces the trigger
/// or sets an expiry, would expire the automation before it next runs.
pub fn expires_first(current: Option<&Record>, plan: &Plan, expires_at: Option<i64>, expires: &Expires, now: i64) -> bool {
    let Some(expires_at) = expires_at else { return false };
    let Some(current) = current else { return next_due(&started(plan)).unwrap_or(now) > expires_at };
    let replaced = current.schedule.trigger() != plan.trigger();
    if !replaced && !matches!(expires, Expires::Set(_)) {
        return false;
    }
    let next = if replaced { replace(&current.schedule, plan) } else { keep(&current.schedule, plan, expires) };
    next_due(&next).unwrap_or(now) > expires_at
}

/// `nextCron` re-exported for the service.
pub fn next_cron(cron: &super::time::Cron, now: i64) -> Option<i64> {
    cron_next(cron, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every(ms: &str) -> Value {
        json!({ "type": "every", "every": ms })
    }

    fn timer(trigger: Value, lifecycle: TimerLifecycle) -> Record {
        Record {
            id: "aut_1".into(),
            project_id: "prj".into(),
            session_id: Some("ses_1".into()),
            directory: "/".into(),
            name: "poll".into(),
            tz: "UTC".into(),
            action: json!({ "type": "prompt", "prompt": "poll", "to": { "session": "ses_1" } }),
            timeout: None,
            expires_at: None,
            state: Value::Null,
            history: History::default(),
            created: 0,
            updated: 0,
            schedule: Schedule::Timer { trigger, lifecycle },
        }
    }

    #[test]
    fn a_scheduled_run_advances_its_slot_and_counts() {
        let record = timer(every("10 minutes"), TimerLifecycle::Active { next_due: 600_000, retry_at: None });
        assert!(claim(&record, Claim::Scheduled { now: 599_999 }).is_none());
        let run = claim(&record, Claim::Scheduled { now: 600_000 }).unwrap();
        assert_eq!(run.due, Some(600_000));
        let out = settle(&record, &run, &Outcome { ended: 601_000, ran: Some(600_000), note: Note::outcome("fired"), ..Default::default() }).unwrap();
        assert_eq!(out.history.run_count, 1);
        assert_eq!(next_due(&out.schedule), Some(1_200_000));
        // Another process recorded a run since: nothing is written.
        assert!(settle(&out, &run, &Outcome::default()).is_none());
    }

    #[test]
    fn a_run_keeps_a_trigger_and_state_an_edit_replaced() {
        let record = timer(every("10 minutes"), TimerLifecycle::Active { next_due: 600_000, retry_at: None });
        let run = claim(&record, Claim::Scheduled { now: 600_000 }).unwrap();
        let mut edited = record.clone();
        edited.schedule = Schedule::Timer { trigger: every("1 hour"), lifecycle: TimerLifecycle::Active { next_due: 4_200_000, retry_at: None } };
        edited.state = json!({ "updated": true });
        let out = settle(&edited, &run, &Outcome { ended: 600_000, ran: Some(600_000), state: Some(json!(1)), ..Default::default() }).unwrap();
        assert_eq!(out.history.run_count, 1);
        assert_eq!(next_due(&out.schedule), Some(4_200_000));
        assert_eq!(out.state, json!({ "updated": true }));
    }

    #[test]
    fn a_paused_run_is_recorded_only_if_it_ran() {
        let record = timer(every("10 minutes"), TimerLifecycle::Paused { next_due: 600_000 });
        let run = Run { claim: Claim::Scheduled { now: 600_000 }, run_count: 0, trigger: every("10 minutes"), state: Value::Null, due: Some(600_000) };
        assert!(settle(&record, &run, &Outcome { ended: 600_000, ..Default::default() }).is_none());
        let out = settle(&record, &run, &Outcome { ended: 600_000, ran: Some(600_000), ..Default::default() }).unwrap();
        assert_eq!(out.schedule.tag(), Tag::Paused);
        assert_eq!(next_due(&out.schedule), Some(1_200_000));
    }

    #[test]
    fn a_new_or_removed_expiry_restarts_a_finished_repeating_timer() {
        let mut record = timer(every("10 minutes"), TimerLifecycle::Done);
        record.expires_at = Some(900_000);
        let definition = Definition {
            session_id: record.session_id.clone(),
            name: record.name.clone(),
            tz: "UTC".into(),
            action: record.action.clone(),
            timeout: None,
            expires_at: None,
            plan: Plan::Timer { trigger: every("10 minutes"), first_due: Some(1_200_000) },
        };
        let kept = edit(&record, &Change { definition: definition.clone(), expires: Expires::Keep, state: None }, 1_000_000);
        assert_eq!(kept.schedule.tag(), Tag::Done);
        let restarted = edit(&record, &Change { definition, expires: Expires::Remove, state: None }, 1_000_000);
        assert_eq!(next_due(&restarted.schedule), Some(1_200_000));
    }

    #[test]
    fn decodes_rows_older_builds_wrote() {
        let row = |trigger: Value, status: &str, position: Option<Value>, next: Option<i64>| Row {
            trigger,
            status: status.into(),
            event_position: position,
            next_due_at: next,
            ..encode(&timer(every("1 hour"), TimerLifecycle::Done))
        };
        let watch = json!({ "type": "event", "server": "ci", "event": "build.changed" });
        assert!(decode(&row(every("1 hour"), "active", None, Some(1))).is_ok());
        assert!(decode(&row(every("1 hour"), "done", None, None)).is_ok());
        assert_eq!(decode(&row(every("1 hour"), "active", None, None)).unwrap_err(), "A timer that is active has no due time");
        let paused = decode(&row(watch.clone(), "paused", Some(json!({ "agent": "build" })), None)).unwrap();
        assert_eq!(paused.schedule, Schedule::Watch { trigger: watch.clone(), agent: "build".into(), lifecycle: WatchLifecycle::Paused { cursor: None } });
        assert!(decode(&row(watch.clone(), "done", Some(json!({ "agent": "build", "cursor": null, "id": "evt" })), None)).is_ok());
        assert_eq!(decode(&row(watch, "active", None, None)).unwrap_err(), "An event watch has no authorizing agent");
    }
}
