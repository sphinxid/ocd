//! The lists a checkpoint stores when it lands under the `compaction_jobs` flag (2.4.3 #65136, #66254):
//! `SessionCompactionSubagents.collect` and `SessionCompactionBackground.collect`. `lower.rs` renders them.

use serde_json::{json, Value};

use crate::app::App;
use oc_tools::host::JobRecovery;

/// `SessionCompactionSubagents.MAX_IDLE`: most recently updated idle direct children kept alongside the running ones.
pub const MAX_IDLE: usize = 10;
/// `SessionCompactionSubagents.MAX`: children one checkpoint lists at most, running ones first.
pub const MAX_SUBAGENTS: usize = 20;
const MAX_TITLE_CHARS: usize = 120;
/// `SessionCompactionBackground.MAX`: the most running jobs one checkpoint lists.
pub const MAX_BACKGROUND: usize = 20;
/// `SessionCompactionBackground.MAX_COMMAND_CHARS`: a shell command is cut to this many characters.
pub const MAX_COMMAND_CHARS: usize = 200;

/// `SubagentCompletion.clean`: one line, runs of whitespace collapsed.
pub fn clean(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `SubagentCompletion.truncate`: at most `max` characters, ending with an ellipsis when cut.
pub fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// `CodeModeAgents.sessionMarker(id, metadata) !== undefined`: a Code Mode `agent()` child.
fn codemode_child(id: &str, metadata: Option<&serde_json::Map<String, Value>>) -> bool {
    let Some(entry) = metadata.and_then(|m| m.get("codemodeAgent")).and_then(Value::as_object) else { return false };
    entry.get("childID").and_then(Value::as_str) == Some(id) && entry.get("structured").is_some_and(Value::is_boolean)
}

/// The direct child of `root` that `from` is or descends from, or `None` when `from` is `root` itself.
fn direct_child(app: &App, from: &str, root: &str) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    let mut current = from.to_string();
    while current != root && seen.insert(current.clone()) {
        let parent = app.db.session_get(&current).ok().flatten().and_then(|s| s.parent_id);
        match parent {
            Some(p) if p == root => return Some(current),
            Some(p) => current = p,
            None => return None,
        }
    }
    None
}

/// `SessionCompactionSubagents.collect`: the session's direct non-archived subagents, running children first, then
/// up to [`MAX_IDLE`] most recently updated idle ones, [`MAX_SUBAGENTS`] in all.
pub fn subagents(app: &App, session_id: &str) -> Vec<Value> {
    let ids: Vec<String> = app
        .db
        .with(|c| {
            let mut s = c.prepare(
                "SELECT id FROM session_v2 WHERE parent_id = ? AND time_archived IS NULL ORDER BY time_updated DESC, id DESC",
            )?;
            s.query_map([session_id], |r| r.get(0))?.collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        return vec![];
    }
    // A child that went idle with its own shell or subagent still running has not finished its work.
    let outstanding = crate::job::outstanding(app, session_id, &[]);
    let working: std::collections::HashSet<String> = outstanding
        .iter()
        .filter_map(|item| {
            let from = if item["kind"] == "subagent" { item["childSessionID"].as_str() } else { item["sessionID"].as_str() };
            direct_child(app, from?, session_id)
        })
        .collect();
    // An automation run's child or a Code Mode agent() child reports to no one, so it is listed only while the parent
    // continues it as a subagent.
    let delegated: std::collections::HashSet<&str> =
        outstanding.iter().filter(|i| i["kind"] == "subagent").filter_map(|i| i["childSessionID"].as_str()).collect();
    let mut running = Vec::new();
    let mut idle = Vec::new();
    for id in ids {
        let Some(child) = app.db.session_get(&id).ok().flatten() else { continue };
        let ordinary = !crate::automation::is_run_session(&child.id) && !codemode_child(&child.id, child.metadata.as_ref());
        if !ordinary && !delegated.contains(child.id.as_str()) {
            continue;
        }
        let title = child.title.as_deref().map(|t| truncate(&clean(t), MAX_TITLE_CHARS)).unwrap_or_default();
        let busy = child.time.busy.is_some_and(|b| child.time.idle.is_none_or(|i| b > i));
        let status = if working.contains(&child.id) || busy { "running" } else { "idle" };
        let mut entry = serde_json::Map::new();
        entry.insert("id".into(), Value::String(child.id.clone()));
        if let Some(agent) = &child.agent {
            entry.insert("agent".into(), Value::String(agent.clone()));
        }
        if !title.is_empty() {
            entry.insert("title".into(), Value::String(title));
        }
        entry.insert("status".into(), Value::String(status.into()));
        if status == "running" { running.push(Value::Object(entry)) } else { idle.push(Value::Object(entry)) }
    }
    idle.truncate(MAX_IDLE);
    running.extend(idle);
    running.truncate(MAX_SUBAGENTS);
    running
}

/// `SessionCompactionBackground.collect`: the session's own running background jobs. Subagents are listed by
/// [`subagents`], and work running in a subagent belongs to that subagent.
pub fn background(app: &App, session_id: &str) -> Vec<Value> {
    app.jobs
        .running_background()
        .into_iter()
        .filter_map(|recovery| match recovery {
            JobRecovery::Subagent { .. } => None,
            JobRecovery::Shell { session_id: s, shell_id, command, .. } if s == session_id => Some(json!({
                "kind": "shell",
                "sessionID": s,
                "shellID": shell_id,
                "command": truncate(&clean(&command), MAX_COMMAND_CHARS),
            })),
            JobRecovery::Video { session_id: s, path, .. } if s == session_id => {
                Some(json!({ "kind": "video", "sessionID": s, "path": path }))
            }
            JobRecovery::Image { session_id: s, path, model } if s == session_id => {
                Some(json!({ "kind": "image", "sessionID": s, "path": path, "model": model }))
            }
            JobRecovery::Codemode { session_id: s, job_id } if s == session_id => {
                Some(json!({ "kind": "codemode", "sessionID": s, "jobID": job_id }))
            }
            _ => None,
        })
        .take(MAX_BACKGROUND)
        .collect()
}

/// The lists to store with a landing checkpoint: those that are not empty, or `None` when neither is.
pub fn collect(app: &App, session_id: &str) -> Option<serde_json::Map<String, Value>> {
    let mut lists = serde_json::Map::new();
    let subagents = subagents(app, session_id);
    if !subagents.is_empty() {
        lists.insert("subagents".into(), Value::Array(subagents));
    }
    let background = background(app, session_id);
    if !background.is_empty() {
        lists.insert("background".into(), Value::Array(background));
    }
    (!lists.is_empty()).then_some(lists)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_counts_characters() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcd", 3), "ab…");
        assert_eq!(truncate("ééé😀", 3), "éé…");
        assert_eq!(clean("  a \n\t b  "), "a b");
    }

    #[test]
    fn codemode_marker_needs_matching_child_and_structured() {
        let m = |v: Value| v.as_object().cloned();
        assert!(codemode_child("ses_a", m(json!({"codemodeAgent": {"childID": "ses_a", "structured": false}})).as_ref()));
        assert!(!codemode_child("ses_a", m(json!({"codemodeAgent": {"childID": "ses_b", "structured": false}})).as_ref()));
        assert!(!codemode_child("ses_a", m(json!({"codemodeAgent": {"childID": "ses_a"}})).as_ref()));
        assert!(!codemode_child("ses_a", None));
    }
}
