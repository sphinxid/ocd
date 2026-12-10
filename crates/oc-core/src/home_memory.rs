//! The `opencode.home-memory` built-in plugin (`core/src/plugin/home-memory.ts`, 2.4.6; `home_memory` flag): a
//! personal workspace shared by every project (`<data>/files/{memory,memory/projects,docs,scripts}` and
//! `<config>/skills`), offered as the `files` local reference, and a daily maintenance run that reads the recent
//! top-level sessions across projects and has a fresh session (archived, in the home directory, tagged with
//! [`MAINTENANCE_METADATA_KEY`] so later runs never read it) tidy the workspace.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use oc_config::fold::ReferenceSource;
use oc_schema::message::AssistantContent;
use oc_schema::types::LocationRef;
use oc_schema::Message;
use serde_json::{json, Value};

use crate::app::App;
use crate::location::Location;

pub const PLUGIN_ID: &str = "opencode.home-memory";
/// The reference the workspace is offered as.
pub const REFERENCE: &str = "files";

const STATE: &str = "state/global";
const DAY: i64 = 24 * 60 * 60 * 1000;
const HOUR: Duration = Duration::from_secs(60 * 60);
const MESSAGE_LIMIT: usize = 4_000;
const MESSAGE_HEAD_LIMIT: usize = 1_500;
const MESSAGE_TAIL_LIMIT: usize = 2_500;
const SESSION_LIMIT: usize = 40_000;
const TOTAL_LIMIT: usize = 200_000;
/// The metadata key that marks a maintenance session (`true`), so transcripts leave it out.
pub const MAINTENANCE_METADATA_KEY: &str = "homeMemoryMaintenance";

/// Whether a session's metadata marks it as a maintenance session (`isMaintenanceSession`).
pub fn is_maintenance_session(metadata: Option<&serde_json::Map<String, Value>>) -> bool {
    metadata.and_then(|m| m.get(MAINTENANCE_METADATA_KEY)) == Some(&Value::Bool(true))
}

/// Whether the plugin runs at `location`: `home_memory` on, the plugin not removed by config.
pub fn active(app: &App, location: &Location) -> bool {
    app.plugins.builtin_enabled(&location.key, PLUGIN_ID) && oc_config::flag::enabled(&location.entries, "home_memory")
}

/// `<data>/files`
pub fn directory(global: &oc_util::Global) -> PathBuf {
    global.data.join("files")
}

/// `<config>/skills`
pub fn skills(global: &oc_util::Global) -> PathBuf {
    global.config.join("skills")
}

fn join(base: &Path, parts: &[&str]) -> String {
    let mut path = base.to_path_buf();
    for part in parts {
        path.push(part);
    }
    path.display().to_string()
}

/// The `files` reference's description.
pub fn description(directory: &Path, skills: &Path) -> String {
    [
        "Your personal workspace for helping this user across all projects and sessions. It persists between conversations and nothing in it is loaded automatically, so look here before asking the user something they may have told you before, and before redoing work.".to_string(),
        format!(
            "- {}: what you know about the user and want to remember: preferences, people, accounts, decisions, corrections they gave you. Notes that only apply to one project go in a folder per project, {}, named after the project. Rules every contributor should follow belong in the project's own AGENTS.md instead.",
            join(directory, &["memory"]),
            join(directory, &["memory", "projects", "<name>"])
        ),
        format!("- {}: documents you write or manage for the user.", join(directory, &["docs"])),
        format!("- {}: reusable scripts you build for recurring tasks.", join(directory, &["scripts"])),
        format!(
            "- {}: skills you write for the user's recurring workflows, one per {} in the standard SKILL.md format. They load automatically as available skills across sessions.",
            skills.display(),
            join(skills, &["<name>", "SKILL.md"])
        ),
        "Read, write, reorganize and delete anything in it whenever it helps. Keep files small and well named so grep finds them. Don't use it for throwaway scratch work.".to_string(),
    ]
    .join("\n")
}

/// The prompt of the daily maintenance session.
pub fn maintenance(directory: &Path, skills: &Path, transcripts: &str) -> String {
    let directory = directory.display();
    let skills = skills.display();
    format!(
        "Daily maintenance of your personal workspace. Nobody is watching; don't ask questions.

Your personal workspace is {directory}, with memory/ (including memory/projects/<name>/ for notes that only apply to one project), docs/ and scripts/ folders, plus the skills you wrote for the user in {skills}, one per <name>/SKILL.md, which load automatically. Below are the conversations the user had since the last run (user and assistant text only, long messages cut).

1. Pick up anything worth remembering that isn't saved yet: preferences, facts about the user and the people and things in their life, decisions, corrections, recurring tasks. Put details that only apply to one project in memory/projects/<name>/, a folder named after the project; each conversation's directory tells you which project it came from. Skip one-off details and anything already saved.
2. Update what changed and delete what's stale or wrong.
3. Reorganize: merge duplicates, split files that grew too big, rename unclear files, keep the layout easy to grep.
4. Keep skills accurate and working: fix steps, paths and commands that changed, and turn recurring workflows into skills.

Work only inside {directory} and {skills}. Finish with a short summary of what you added, changed and removed.

<conversations>
{transcripts}
</conversations>"
    )
}

/// The `files` reference (a local source with its description).
pub fn reference(global: &oc_util::Global) -> crate::reference::Info {
    let directory = directory(global);
    let description = description(&directory, &skills(global));
    crate::reference::Info {
        name: REFERENCE.into(),
        source: ReferenceSource::Local { path: directory.clone(), description: Some(description.clone()), hidden: None },
        description: Some(description),
        hidden: None,
        path: directory.display().to_string(),
    }
}

/// Creates the workspace folders and the skills folder.
pub fn prepare(global: &oc_util::Global) {
    let directory = directory(global);
    for target in [directory.join("memory"), directory.join("memory").join("projects"), directory.join("docs"), directory.join("scripts"), skills(global)] {
        if let Err(cause) = std::fs::create_dir_all(&target) {
            tracing::warn!(%cause, "failed to prepare files workspace folders");
            return;
        }
    }
}

fn len16(text: &str) -> usize {
    text.encode_utf16().count()
}

fn slice16(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = end.min(units.len());
    String::from_utf16_lossy(&units[start.min(end)..end])
}

/// A message longer than [`MESSAGE_LIMIT`] keeps its first [`MESSAGE_HEAD_LIMIT`] and last [`MESSAGE_TAIL_LIMIT`]
/// characters (UTF-16 units), so both the opening and the conclusion survive.
pub fn cut(text: &str) -> String {
    let length = len16(text);
    if length <= MESSAGE_LIMIT {
        return text.to_string();
    }
    format!("{}\n[cut]\n{}", slice16(text, 0, MESSAGE_HEAD_LIMIT), slice16(text, length - MESSAGE_TAIL_LIMIT, length))
}

/// One conversation for the maintenance prompt: user and assistant text, long messages cut, the newest
/// [`SESSION_LIMIT`] characters kept. Empty when the user said nothing.
pub fn transcript(title: &str, directory: &str, messages: &[Message]) -> String {
    let lines: Vec<String> = messages
        .iter()
        .filter_map(|message| match message {
            Message::User { text, .. } => Some(format!("user: {}", cut(text))),
            Message::Assistant(a) => {
                let text: String = a
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        AssistantContent::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                (!text.is_empty()).then(|| format!("assistant: {}", cut(&text)))
            }
            _ => None,
        })
        .collect();
    if !lines.iter().any(|line| line.starts_with("user: ")) {
        return String::new();
    }
    let body = lines.join("\n");
    let length = len16(&body);
    let body = if length > SESSION_LIMIT { slice16(&body, length - SESSION_LIMIT, length) } else { body };
    format!("<conversation title=\"{}\" directory=\"{}\">\n{body}\n</conversation>", title.replace('"', "'"), directory.replace('"', "'"))
}

/// `plugin:<hex>:state/global` in the KV store (`PluginHost.storage`).
fn state_key() -> String {
    format!("{}{STATE}", oc_plugin::storage::namespace(PLUGIN_ID))
}

/// `{ session?, pending?, last }` (`State`): `session` the last maintenance session prompted, `pending` one created
/// whose prompt wasn't accepted yet, `last` the watermark.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    session: Option<String>,
    pending: Option<String>,
    last: i64,
}

impl State {
    /// The stored form, keys in the schema's order; unknown keys are dropped as upstream's decode drops them.
    fn to_value(&self) -> Value {
        let mut state = serde_json::Map::new();
        if let Some(session) = &self.session {
            state.insert("session".into(), json!(session));
        }
        if let Some(pending) = &self.pending {
            state.insert("pending".into(), json!(pending));
        }
        state.insert("last".into(), json!(self.last));
        Value::Object(state)
    }
}

/// The stored state, or `None` when it does not decode.
fn decode_state(value: Option<Value>) -> Option<State> {
    let o = value?.as_object()?.clone();
    let last = o.get("last")?.as_f64().filter(|n| n.is_finite())? as i64;
    let id = |key: &str| -> Result<Option<String>, ()> {
        match o.get(key) {
            None => Ok(None),
            Some(Value::String(s)) if s.starts_with("ses") => Ok(Some(s.clone())),
            Some(_) => Err(()),
        }
    };
    Some(State { session: id("session").ok()?, pending: id("pending").ok()?, last })
}

/// The recent top-level sessions' transcripts since `since`, the last maintenance session and every session tagged
/// as one excluded.
pub fn collect(app: &App, since: i64, exclude: Option<&str>) -> String {
    let sessions: Vec<(String, Option<String>, String, i64, Option<String>)> = app
        .db
        .with(|c| {
            let mut s = c.prepare(
                "SELECT id, title, directory, time_updated, metadata FROM session_v2 WHERE parent_id IS NULL ORDER BY time_updated DESC, id DESC LIMIT 100",
            )?;
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect()
        })
        .unwrap_or_default();
    let mut all = String::new();
    let mut length = 0;
    for (id, title, directory, updated, metadata) in sessions {
        let metadata = metadata.and_then(|m| serde_json::from_str::<serde_json::Map<String, Value>>(&m).ok());
        if Some(id.as_str()) == exclude || is_maintenance_session(metadata.as_ref()) || updated <= since {
            continue;
        }
        let Ok(messages) = crate::history::load(&app.db, &id, crate::history::Boundary::Latest) else { continue };
        let section = transcript(title.as_deref().unwrap_or(&id), &directory, &messages);
        if section.is_empty() {
            continue;
        }
        let size = len16(&section);
        if length + size > TOTAL_LIMIT {
            continue;
        }
        all.push_str(&section);
        all.push_str("\n\n");
        length += size + 2;
    }
    all.trim().to_string()
}

/// The session for this run (`prepareMaintenanceSession`): the pending one (archived again if needed) when it still
/// exists, else a new archived one in the home directory tagged with [`MAINTENANCE_METADATA_KEY`].
async fn prepare_maintenance_session(app: &App, pending: Option<&str>) -> anyhow::Result<String> {
    if let Some(id) = pending
        && let Ok(found) = app.sessions.get(id)
    {
        if found.time.archived.is_none() {
            app.sessions.archive(id)?;
        }
        return Ok(found.id);
    }
    let mut metadata = serde_json::Map::new();
    metadata.insert(MAINTENANCE_METADATA_KEY.into(), Value::Bool(true));
    let created = app
        .sessions
        .create(crate::session::CreateInput {
            title: Some("Memory maintenance".into()),
            location: Some(LocationRef { directory: app.global.home.display().to_string(), workspace_id: None }),
            metadata: Some(metadata),
            ..Default::default()
        })
        .await?;
    app.sessions.archive(&created.id)?;
    Ok(created.id)
}

/// One tick (`runMaintenance`): the first run only marks where to start; after a day, the conversations since the last
/// run go to a fresh maintenance session as a queued prompt. The session is remembered as `pending` before the prompt,
/// so a failed prompt is retried with it rather than leaving it behind, and the watermark moves (and `pending` clears)
/// only once the prompt is accepted.
pub async fn tick(app: &App, now: i64) -> anyhow::Result<()> {
    let key = state_key();
    let Some(state) = decode_state(app.db.kv_get(&key)?) else {
        return app.db.kv_set(&key, &json!({ "last": now }));
    };
    if now - state.last < DAY {
        return Ok(());
    }
    let transcripts = collect(app, state.last, state.session.as_deref());
    if transcripts.is_empty() {
        return app.db.kv_set(&key, &State { last: now, ..state }.to_value());
    }
    let session = prepare_maintenance_session(app, state.pending.as_deref()).await?;
    if state.pending.as_deref() != Some(session.as_str()) {
        app.db.kv_set(&key, &State { pending: Some(session.clone()), ..state.clone() }.to_value())?;
    }
    let text = maintenance(&directory(&app.global), &skills(&app.global), &transcripts);
    app.sessions
        .prompt(&session, crate::session::PromptInput { text, delivery: Some(oc_schema::event::Delivery::Queue), ..Default::default() })
        .await?;
    app.db.kv_set(&key, &State { session: Some(session.clone()), pending: None, last: now }.to_value())?;
    if let Some(coordinator) = app.coordinator.get() {
        coordinator.wake(&session, crate::inbox::Scope::Input);
    }
    Ok(())
}

/// The hourly tick, run while some loaded location has the plugin active.
#[derive(Default)]
pub struct HomeMemory {
    running: AtomicBool,
    /// Serializes maintenance (`lockFor(directory)`). Only the tick takes it, never a location's setup: a tick
    /// holding it prompts a session in the home location, whose loading must not wait on it.
    lock: tokio::sync::Mutex<()>,
}

impl HomeMemory {
    /// Prepares the workspace for a location where the plugin is active, and starts the hourly tick unless it runs.
    /// `active` says whether any loaded location still has it; the tick stops when none does.
    pub fn activate(app: &Arc<App>, active: impl Fn() -> bool + Send + Sync + 'static) {
        prepare(&app.global);
        if app.home_memory.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak: Weak<App> = Arc::downgrade(app);
        tokio::spawn(async move {
            loop {
                let Some(app) = weak.upgrade() else { return };
                if !active() {
                    app.home_memory.running.store(false, Ordering::SeqCst);
                    return;
                }
                {
                    let _guard = app.home_memory.lock.lock().await;
                    if let Err(cause) = tick(&app, oc_storage::db::now_ms()).await {
                        tracing::warn!(cause = %cause, "memory maintenance failed");
                    }
                }
                drop(app);
                tokio::time::sleep(HOUR).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(session: Option<&str>, pending: Option<&str>, last: i64) -> State {
        State { session: session.map(Into::into), pending: pending.map(Into::into), last }
    }

    #[test]
    fn state_decodes_like_upstream() {
        assert_eq!(decode_state(Some(json!({"last": 5}))), Some(state(None, None, 5)));
        assert_eq!(decode_state(Some(json!({"session": "ses_a", "last": 5}))), Some(state(Some("ses_a"), None, 5)));
        assert_eq!(
            decode_state(Some(json!({"session": "ses_a", "pending": "ses_b", "last": 5, "other": 1}))),
            Some(state(Some("ses_a"), Some("ses_b"), 5))
        );
        assert_eq!(decode_state(Some(json!({"session": "x", "last": 5}))), None);
        assert_eq!(decode_state(Some(json!({"pending": 3, "last": 5}))), None);
        assert_eq!(decode_state(Some(json!({}))), None);
        assert_eq!(decode_state(None), None);
        assert_eq!(state(Some("ses_a"), Some("ses_b"), 5).to_value().to_string(), r#"{"session":"ses_a","pending":"ses_b","last":5}"#);
    }

    // "preserves both the opening and conclusion when cutting long messages"
    #[test]
    fn cuts_long_messages_keeping_the_opening_and_conclusion() {
        assert_eq!(cut("short message"), "short message");
        let exact = "x".repeat(MESSAGE_LIMIT);
        assert_eq!(cut(&exact), exact);
        let long = format!("OPENING_SENTENCE_{}_FINAL_CONCLUSION", "x".repeat(5_000));
        let result = cut(&long);
        assert!(result.starts_with("OPENING_SENTENCE_"));
        assert!(result.contains("\n[cut]\n"));
        assert!(result.ends_with("_FINAL_CONCLUSION"));
        assert!(result.len() < long.len());
        assert_eq!(result, format!("{}\n[cut]\n{}", &long[..1_500], &long[long.len() - 2_500..]));
        // Counted in UTF-16 units, as upstream slices.
        let wide = "😀".repeat(2_001);
        assert_eq!(cut(&wide), format!("{}\n[cut]\n{}", "😀".repeat(750), "😀".repeat(1_250)));
    }

    // "identifies tagged maintenance sessions for exclusion from future transcripts"
    #[test]
    fn identifies_tagged_maintenance_sessions() {
        let tagged = |v: Value| is_maintenance_session(v.as_object());
        assert!(tagged(json!({ MAINTENANCE_METADATA_KEY: true })));
        assert!(!tagged(json!({ MAINTENANCE_METADATA_KEY: false })));
        assert!(!tagged(json!({ MAINTENANCE_METADATA_KEY: "true" })));
        assert!(!is_maintenance_session(None));
    }
}
