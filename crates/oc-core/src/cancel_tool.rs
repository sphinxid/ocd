//! `opencode.tool.cancel` (`tool/plugin/cancel.ts`, 2.4.5, #68207): with `full_codemode` on, the model cancels its
//! own background work by ID. A job is cancelled quietly, so no `<background-result>` follows; a subagent (a child
//! session of the caller) is stopped with everything it owns. Another session's work, and an automation's run, read
//! as missing.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use serde_json::{json, Value};

use oc_tools::host::JobStatus;
use oc_tools::tool::{DefinitionContext, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult};

use crate::app::App;

pub const PLUGIN_ID: &str = "opencode.tool.cancel";
pub const NAME: &str = "cancel";

const DESCRIPTION: &str = "Cancel background work by the id from its <background-result> tag or the call that started it. A cancelled job sends no <background-result>; this call's result is the last word on it.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Cancelled,
    Finished,
    Missing,
}

fn line(outcome: Outcome, id: &str) -> String {
    match outcome {
        Outcome::Cancelled => format!("Cancelled {id}."),
        Outcome::Finished => format!("{id} had already finished."),
        Outcome::Missing => format!("No running background work with id {id}."),
    }
}

pub struct CancelTool {
    app: Weak<App>,
}

impl CancelTool {
    pub fn new(app: &Arc<App>) -> Arc<dyn Tool> {
        Arc::new(CancelTool { app: Arc::downgrade(app) })
    }
}

/// The caller's own running job: cancelled quietly, unless it finished or started reporting first, so its
/// `<background-result>` still follows.
fn cancel_job(app: &App, id: &str) -> Outcome {
    if app.jobs.cancel_quiet(id) { Outcome::Cancelled } else { Outcome::Finished }
}

/// Whether the caller's inbox holds a subagent report from `child`, delivered after this call.
fn reported(app: &App, caller: &str, child: &str) -> bool {
    crate::inbox::list(&app.bus, caller)
        .unwrap_or_default()
        .iter()
        .any(|item| item.kind == "synthetic" && item.payload["metadata"]["childID"].as_str() == Some(child))
}

/// A subagent is a child session of the caller. Its job entry goes once it reports while its own work still runs, so
/// it's found by session too. Stopping it stops its jobs and subagents, waits until they're idle, and keeps every
/// report in the tree from reaching the caller.
async fn stop_subagent(app: &App, caller: &str, id: &str, join: bool) -> Outcome {
    let Ok(child) = app.sessions.get(id) else { return Outcome::Missing };
    if child.parent_id.as_deref() != Some(caller) {
        return Outcome::Missing;
    }
    // An agent() worker belongs to its script, and an automation's run to its automation.
    if crate::automation::is_run_session(&child.id)
        || crate::codemode_agents::session_marker(&child.id, child.metadata.as_ref()).is_some()
    {
        return Outcome::Missing;
    }
    let active: Vec<String> = app.coordinator.get().map(|c| c.active()).unwrap_or_default();
    // With `subagent_join` a held child is busy while its job runs or prompts wait in its subtree (2.6.4).
    let busy = active.contains(&child.id)
        || (join && app.jobs.get(&child.id).is_some_and(|job| job.status == JobStatus::Running))
        || (join && !crate::subagent_report::pending_inbox(app, &child.id).is_empty())
        || !crate::job::outstanding(app, &child.id, &active).is_empty();
    // Idle: either its report is still on the way, or nothing is coming, as when it was already cancelled.
    if !busy {
        return if reported(app, caller, &child.id) { Outcome::Finished } else { Outcome::Missing };
    }
    crate::codemode_agents::stop_tree(app, &child.id).await;
    if reported(app, caller, &child.id) { Outcome::Finished } else { Outcome::Cancelled }
}

#[async_trait]
impl Tool for CancelTool {
    fn name(&self) -> &str {
        NAME
    }

    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let mut definition = ToolDefinition::new(
            NAME,
            DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Ids of the background work to cancel.",
                    },
                },
                "required": ["ids"],
                "additionalProperties": false,
            }),
        );
        definition.output_schema = Some(json!({ "type": "string" }));
        definition
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let Some(app) = self.app.upgrade() else { return Err(ToolError::new("Background work is not available")) };
        let ids: Vec<String> = input["ids"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
        let mut seen = HashSet::new();
        let mut lines = Vec::new();
        for id in ids.into_iter().filter(|id| seen.insert(id.clone())) {
            // Read per ID: an earlier ID's stop can take a while, and work finishes meanwhile.
            let job = app
                .jobs
                .background_jobs()
                .into_iter()
                .find(|job| job.id == id && job.session_id() == ctx.session_id && job.status == JobStatus::Running);
            let outcome = match job {
                Some(job) if job.kind() != "subagent" => cancel_job(&app, &id),
                _ => stop_subagent(&app, &ctx.session_id, &id, ctx.config.subagent_join).await,
            };
            lines.push(line(outcome, &id));
        }
        let text = lines.join("\n");
        Ok(ToolResult { content: vec![oc_schema::ToolContent::Text { text: text.clone() }], output: Some(Value::String(text)), metadata: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        assert_eq!(line(Outcome::Cancelled, "cm_1"), "Cancelled cm_1.");
        assert_eq!(line(Outcome::Finished, "cm_1"), "cm_1 had already finished.");
        assert_eq!(line(Outcome::Missing, "cm_1"), "No running background work with id cm_1.");
    }
}
