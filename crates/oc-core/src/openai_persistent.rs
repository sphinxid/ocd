//! Persistent mode's session side (`plugin/persistent.ts`, 2.6.7 #74258; 2.6.4 #70452 #70814 #70824). It is on
//! whenever the selected model's variant is `persistent` and either the provider is `openai` or the model's own
//! `persistent` variant turns reasoning effort off (`disabled`): the variant the catalog gives a Responses model whose
//! API declares `disabled` effort (`oc_ai::catalog::variant`), and older catalogs' `gpt-6.3-astra`
//! (`oc_ai::catalog::persistent`). Everything here belongs to one plugin, `opencode.provider.openai.persistent-reminders`
//! ([`PLUGIN_ID`]):
//!
//! - **Instruction**: a prompt, and every model or agent selection, syncs the session's `openai.persistent-mode`
//!   instruction entry: [`INSTRUCTIONS`] while Persistent mode is selected (the session's model, else its agent's),
//!   removed otherwise. Turning it on or off reaches the model as a durable, in-order instruction update.
//! - **Reminders**: before each step of a root session with the instruction, its `experimental.step` hook records a
//!   24-hour deadline and the time as hidden synthetic messages with `openai.persistent-reminder` metadata (the state
//!   after them: `{clock, budget: {deadline, renewed}}`). The deadline is renewed after 12 hours, the time is told at
//!   most once a second, and both are shown again once a compaction hides them. Turning it off tells the model once
//!   that the budget no longer applies. Its `context`, `compaction` and `generate` hooks send those messages as system
//!   (developer) text ([`as_developer`]).

use oc_ai::types::{ContentPart, Message as LlmMessage, Role};
use oc_schema::types::{Metadata, ModelRef, SessionInfo};
use oc_schema::Message;
use oc_storage::Database;
use serde_json::{json, Value};

/// The plugin with the instruction sync, the reminders and the catalog's legacy picker.
pub const PLUGIN_ID: &str = oc_ai::catalog::persistent::PLUGIN_ID;

/// The session instruction entry's key.
pub const KEY: &str = "openai.persistent-mode";
/// The session instruction entry's value.
pub const INSTRUCTIONS: &str = "<persistent_mode>
Persistent mode is active until a later update disables it. Follow the user's goals through to a verified result. Respect explicit time limits, scope, pauses and stop requests.
Before finishing, consider what you would do if the user said \"keep going\". If another in-scope step would materially improve or verify the result, do it now. Try another approach when blocked. Share progress on long tasks. Finish when the goal is met or you need the user's help; do not invent busywork.
</persistent_mode>";

/// The synthetic message metadata key a reminder carries its state under.
pub const REMINDER: &str = "openai.persistent-reminder";
/// OpenAI's turn budget for gpt-6.3-astra, minus its pointer to a clock tool opencode doesn't have.
const BUDGET: &str = "# Instructions

Be extremely persistent. Use your 24-hour time budget fully to produce the best answer you can. Keep improving and verifying your work before submitting your final answer.

Before ending your turn, ask yourself what you would do next if the user simply replied \u{201c}keep going.\u{201d} If that would meaningfully improve, complete, or verify the requested result and is within scope, do it now and reassess.

You will be given a deadline to complete your task. Make sure to be as thorough as possible within that time budget.";
const BUDGET_MS: f64 = 86_400_000.0;
const RENEWAL_MS: f64 = 43_200_000.0;
const CLOCK_MS: f64 = 1_000.0;
/// The notice once Persistent mode is off while a budget was live.
pub const OFF: &str = "The previous reasoning budget and deadline no longer apply.";
/// `sessions.messages({type: "synthetic", order: "desc", limit: 20})`'s page.
const PAGE: usize = 20;

/// `isPersistent(ref)`: the `persistent` variant, on `openai` or on a model whose variant of that name turns effort off.
/// The model is looked up in `catalog` (`Model.get`) only when the provider isn't `openai`.
pub fn is_persistent(model: Option<&ModelRef>, catalog: Option<&oc_ai::catalog::Catalog>) -> bool {
    use oc_ai::catalog::persistent::{PROVIDER_ID, VARIANT};
    let Some(model) = model.filter(|m| m.variant.as_deref() == Some(VARIANT)) else { return false };
    if model.provider_id == PROVIDER_ID {
        return true;
    }
    catalog.and_then(|c| c.model(&model.provider_id, &model.id)).is_some_and(|info| {
        info.variants.iter().any(|v| {
            v.id == VARIANT && v.settings.as_ref().and_then(|s| s.get("reasoningEffort")).and_then(Value::as_str) == Some("disabled")
        })
    })
}

/// `syncPersistent`'s write: the entry is put while `active` and removed otherwise, each only when it changes.
pub fn sync(db: &Database, session_id: &str, active: bool) -> anyhow::Result<()> {
    let present = has_entry(db, session_id)?;
    if active && !present {
        crate::instruction_entry::put(db, session_id, KEY, &Value::String(INSTRUCTIONS.into()))?;
    }
    if !active && present {
        crate::instruction_entry::remove(db, session_id, KEY)?;
    }
    Ok(())
}

fn has_entry(db: &Database, session_id: &str) -> anyhow::Result<bool> {
    Ok(crate::instruction_entry::list(db, session_id, false)?.iter().any(|(key, _, _)| key == KEY))
}

/// `PersistentReminder`: the state a reminder recorded.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Reminder {
    clock: f64,
    budget: Option<Budget>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Budget {
    deadline: f64,
    renewed: f64,
}

impl Reminder {
    /// `decodeReminder`: `{clock: number, budget?: {deadline: number, renewed: number}}`.
    fn decode(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let clock = object.get("clock")?.as_f64()?;
        let budget = match object.get("budget") {
            None => None,
            Some(budget) => {
                let budget = budget.as_object()?;
                Some(Budget { deadline: budget.get("deadline")?.as_f64()?, renewed: budget.get("renewed")?.as_f64()? })
            }
        };
        Some(Self { clock, budget })
    }

    fn encode(&self) -> Value {
        let mut out = json!({ "clock": number(self.clock) });
        if let Some(budget) = self.budget {
            out["budget"] = json!({ "deadline": number(budget.deadline), "renewed": number(budget.renewed) });
        }
        out
    }
}

/// A JavaScript number as `JSON.stringify` writes it: integers without a fraction.
fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 { json!(n as i64) } else { json!(n) }
}

/// `reminderOf(message)`.
fn reminder_of(message: &Message) -> Option<Reminder> {
    match message {
        Message::Synthetic { metadata: Some(metadata), .. } => Reminder::decode(metadata.get(REMINDER)?),
        _ => None,
    }
}

/// `lastReminder(sessionID, pages)`: the newest reminder among the session's newest `pages` pages of synthetic
/// messages (all of them with `None`).
fn last_reminder(db: &Database, session_id: &str, pages: Option<usize>) -> anyhow::Result<Option<Reminder>> {
    let mut page = 0;
    while pages.is_none_or(|pages| page < pages) {
        let rows: Vec<(String, String, String)> = db.with(|c| {
            let mut s = c.prepare(
                "SELECT id, type, data FROM session_message WHERE session_id = ? AND type = 'synthetic' ORDER BY seq DESC LIMIT ? OFFSET ?",
            )?;
            s.query_map(rusqlite::params![session_id, PAGE as i64, (page * PAGE) as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })?;
        let found = rows.iter().filter_map(|(id, kind, data)| Message::from_row(id, kind, data).ok()).find_map(|m| reminder_of(&m));
        if found.is_some() || rows.len() < PAGE {
            return Ok(found);
        }
        page += 1;
    }
    Ok(None)
}

/// `new Date(at).toISOString()` to the second, as `YYYY-MM-DD HH:MM:SS UTC`.
fn utc(at: f64) -> anyhow::Result<String> {
    let time = chrono::DateTime::from_timestamp_millis(at.trunc() as i64)
        .filter(|_| at.is_finite() && at.abs() <= 8.64e15)
        .ok_or_else(|| anyhow::anyhow!("Invalid time value"))?;
    Ok(format!("{} UTC", time.format("%Y-%m-%d %H:%M:%S")))
}

fn reminder_metadata(state: Reminder) -> Metadata {
    let mut metadata = Metadata::new();
    metadata.insert(REMINDER.into(), state.encode());
    metadata
}

/// The reminders plugin's `experimental.step` hook at `now` (epoch ms): the messages to record before the step, as
/// `(text, metadata)`. `first` is the hook's: the first step since new input started work after the session went idle.
pub fn step(db: &Database, session: &SessionInfo, first: bool, now: i64) -> anyhow::Result<Vec<(String, Metadata)>> {
    let now = now as f64;
    let active = has_entry(db, &session.id)? && session.parent_id.is_none();
    if !active {
        // Persistent steps each leave a reminder, so a live budget is among the newest synthetic messages.
        return Ok(match last_reminder(db, &session.id, Some(1))? {
            Some(last) if last.budget.is_some() => vec![(OFF.to_string(), reminder_metadata(Reminder { clock: last.clock, budget: None }))],
            _ => vec![],
        });
    }
    // The newest reminder in the window since the last compaction is the session's newest one.
    let window = crate::history::load(db, &session.id, crate::history::Boundary::Latest)?;
    let shown = window.iter().rev().find_map(reminder_of);
    let last = match shown {
        Some(shown) => Some(shown),
        None => last_reminder(db, &session.id, None)?,
    };
    // Nothing happened since the last reminders, as when a control or a move takes over the boundary: no new turn.
    let idle = window.last().is_some_and(|m| reminder_of(m).is_some());
    let budget = if first && !idle { None } else { last.and_then(|l| l.budget) };
    let renew = budget.is_none_or(|b| now - b.renewed >= RENEWAL_MS);
    let (deadline, renewed) = match budget {
        Some(b) if !renew => (b.deadline, b.renewed),
        _ => (now + BUDGET_MS, now),
    };
    // A compacted window no longer shows the budget, even while its deadline carries on.
    let full = budget.is_none() || shown.and_then(|s| s.budget).is_none();
    let tick = full || shown.is_none_or(|s| now - s.clock >= CLOCK_MS);
    let mut texts = Vec::new();
    if full {
        texts.push(format!("<developer_instructions>{BUDGET}</developer_instructions>\n\nThe task deadline is {}.", utc(deadline)?));
    } else if renew {
        texts.push(format!(
            "<developer_instructions>The task deadline is {}. This replaces the previous task deadline.</developer_instructions>",
            utc(deadline)?
        ));
    }
    if tick {
        texts.push(format!("<current_time_reminder>It is {}.</current_time_reminder>", utc(now)?));
    }
    let clock = if tick { now } else { shown.map_or(now, |s| s.clock) };
    let state = Reminder { clock, budget: Some(Budget { deadline, renewed }) };
    Ok(texts.into_iter().map(|text| (text, reminder_metadata(state))).collect())
}

/// The reminders plugin's `context` / `compaction` / `generate` hook: a request message built from a reminder goes
/// out as system text, its text parts only.
pub fn as_developer(messages: &mut [LlmMessage]) {
    let reminder = |m: &LlmMessage| m.metadata.as_ref().is_some_and(|metadata| metadata.contains_key(REMINDER));
    for message in messages.iter_mut().filter(|m| reminder(m)) {
        *message = LlmMessage {
            id: message.id.take(),
            role: Role::System,
            content: message.content.iter().filter(|part| matches!(part, ContentPart::Text(_))).cloned().collect(),
            metadata: None,
            provider_metadata: None,
            native: None,
        };
    }
}

impl crate::runner::Engine {
    /// The plugin's `prompt` hook and its `session.model.selected` / `session.agent.selected` subscription
    /// (`syncPersistent`): a session without its own model runs its agent's (the default agent when it names none), so
    /// the agent decides then. A failure is logged, never the caller's.
    pub async fn persistent_sync(&self, session_id: &str) {
        if let Err(error) = self.persistent_sync_inner(session_id).await {
            tracing::warn!(sessionID = session_id, %error, "failed to sync Persistent mode");
        }
    }

    async fn persistent_sync_inner(&self, session_id: &str) -> anyhow::Result<()> {
        if self.persistent_sync_off.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let session = self.app.sessions.get(session_id)?;
        // Which built-in plugins run is known once the location's plugins activated: until then (as on the first
        // prompt after a restart) a disabled plugin would still look enabled, and its hook would run.
        let location = self.location(&session.location.directory).await?;
        self.app.plugins.await_activation(&location.key).await;
        if !self.app.plugins.builtin_enabled(&location.key, PLUGIN_ID) {
            return Ok(());
        }
        let model = match &session.model {
            Some(model) => Some(model.clone()),
            None => {
                let agents = self.app.plugins.agents(&location, &self.app.global.home).await;
                agents.select(session.agent.as_deref()).and_then(|agent| agent.model.clone())
            }
        };
        let catalog = match model.as_ref() {
            Some(m) if m.variant.as_deref() == Some("persistent") && m.provider_id != oc_ai::catalog::persistent::PROVIDER_ID => {
                Some(self.models.catalog_at(&location.entries, Some(&location.key)).await?)
            }
            _ => None,
        };
        let active = is_persistent(model.as_ref(), catalog.as_ref());
        sync(&self.app.db, session_id, active)
    }

    /// Installs the sync: as a prompt is prepared, and after each model or agent selection (switching mid-turn
    /// applies from the next step).
    pub(crate) fn persistent_spawn(self: &std::sync::Arc<Self>) {
        let me = std::sync::Arc::downgrade(self);
        self.app.sessions.set_prompt_hook(std::sync::Arc::new(move |session_id: String| {
            let me = me.clone();
            Box::pin(async move {
                if let Some(engine) = me.upgrade() {
                    engine.persistent_sync(&session_id).await;
                }
            })
        }));
        let mut events = self.app.bus.subscribe();
        let me = std::sync::Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                if !matches!(event.kind.as_str(), "session.model.selected" | "session.agent.selected") {
                    continue;
                }
                let Some(session_id) = event.data.get("sessionID").and_then(Value::as_str) else { continue };
                let Some(engine) = me.upgrade() else { return };
                engine.persistent_sync(session_id).await;
            }
        });
    }

    /// The reminders plugin's `experimental.step` hook for the step about to run.
    pub(crate) fn persistent_step(&self, sel: &crate::runner::Selected, first: bool) -> Vec<(String, Metadata)> {
        if !self.app.plugins.builtin_enabled(&sel.location.key, PLUGIN_ID) {
            return Vec::new();
        }
        step(&self.app.db, &sel.session, first, self.idle.now()).unwrap_or_else(|error| {
            tracing::warn!(sessionID = %sel.session.id, %error, "failed to remind Persistent mode");
            Vec::new()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_times_to_the_second_in_utc() {
        assert_eq!(utc(0.0).unwrap(), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(86_400_999.0).unwrap(), "1970-01-02 00:00:00 UTC");
        assert!(utc(9e15).is_err());
    }

    #[test]
    fn decodes_reminders_like_the_schema() {
        assert_eq!(Reminder::decode(&json!({"clock": 0})), Some(Reminder { clock: 0.0, budget: None }));
        assert_eq!(
            Reminder::decode(&json!({"clock": 1, "budget": {"deadline": 3, "renewed": 2}, "extra": true})),
            Some(Reminder { clock: 1.0, budget: Some(Budget { deadline: 3.0, renewed: 2.0 }) })
        );
        assert_eq!(Reminder::decode(&json!({"clock": "0"})), None);
        assert_eq!(Reminder::decode(&json!({"clock": 0, "budget": null})), None);
        assert_eq!(Reminder::decode(&json!({"clock": 0, "budget": {"deadline": 1}})), None);
        assert_eq!(
            Reminder { clock: 1000.0, budget: Some(Budget { deadline: 86_401_000.0, renewed: 1000.0 }) }.encode().to_string(),
            r#"{"clock":1000,"budget":{"deadline":86401000,"renewed":1000}}"#
        );
    }
}
