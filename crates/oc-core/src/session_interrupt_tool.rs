//! `opencode.tool.session-interrupt` (`tool/plugin/session-interrupt.ts`, 2.4.1+): Code Mode programs get
//! `tools.opencode.session.interrupt({sessionID})` (only with `full_codemode` before 2.4.6, #68976), which interrupts another session and stops its
//! background commands and subagents too. A session can't interrupt itself or a session above it.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use serde_json::{json, Value};

use oc_tools::tool::{DefinitionContext, ErrorCause, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult};

use crate::app::App;

pub const PLUGIN_ID: &str = "opencode.tool.session-interrupt";
pub const NAMESPACE: &str = "opencode.session";
pub const NAME: &str = "interrupt";

const DESCRIPTION: &str = "Interrupt a session, and stop its background commands and subagents too.";

pub struct SessionInterruptTool {
    app: Weak<App>,
}

impl SessionInterruptTool {
    pub fn new(app: &Arc<App>) -> Arc<dyn Tool> {
        Arc::new(SessionInterruptTool { app: Arc::downgrade(app) })
    }
}

/// Whether `tool` is this plugin's (by namespace and name).
pub fn is_interrupt_tool(tool: &dyn Tool) -> bool {
    tool.name() == NAME && tool.options().namespace.as_deref() == Some(NAMESPACE)
}

fn children(app: &App, session: &str) -> Vec<String> {
    app.db
        .with(|c| {
            let mut s = c.prepare("SELECT id FROM session_v2 WHERE parent_id = ? ORDER BY time_created, id LIMIT 1000")?;
            let r = s.query_map([session], |r| r.get(0))?.collect();
            r
        })
        .unwrap_or_default()
}

/// Cancelled jobs send no completion notice, so nothing wakes these sessions again. They're cancelled before the
/// interrupt, so none finishes in between, and after it, for any the last step started.
fn stop<'a>(app: &'a App, session: &'a str) -> futures::future::BoxFuture<'a, ()> {
    Box::pin(async move {
        app.jobs.cancel_session(session);
        app.stop_execution(session, crate::coordinator::Reason::User).await;
        app.jobs.cancel_session(session);
        for child in children(app, session) {
            stop(app, &child).await;
        }
    })
}

#[async_trait]
impl Tool for SessionInterruptTool {
    fn name(&self) -> &str {
        NAME
    }

    fn options(&self) -> ToolOptions {
        ToolOptions::codemode(NAMESPACE)
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let mut definition = ToolDefinition::new(
            "opencode_session_interrupt",
            DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "sessionID": { "type": "string", "pattern": "^ses", "description": "The session to interrupt." },
                },
                "required": ["sessionID"],
                "additionalProperties": false,
            }),
        );
        definition.output_schema = Some(json!({ "type": "string" }));
        definition
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let target = input["sessionID"].as_str().unwrap_or_default().to_string();
        let leaf = format!("Unable to interrupt session {target}");
        let Some(app) = self.app.upgrade() else { return Err(ToolError::new(leaf)) };
        // `Session.NotFoundError` carries no message, so the failure reads as the leaf's.
        let failed = |e: crate::session::SessionError| {
            let message = if matches!(e, crate::session::SessionError::NotFound(_)) { String::new() } else { e.to_string() };
            ToolError::with_cause(leaf.clone(), ErrorCause::Error(message))
        };
        app.sessions.get(&target).map_err(failed)?;
        // Interrupting the caller or a session above it would stop this call and the caller's own work.
        let mut current = Some(ctx.session_id.clone());
        while let Some(id) = current {
            if id == target {
                return Err(ToolError::new("A session can't interrupt itself or a session above it"));
            }
            current = app.sessions.get(&id).map_err(failed)?.parent_id;
        }
        stop(&app, &target).await;
        let text = format!("Interrupted session {target}.");
        Ok(ToolResult { content: vec![oc_schema::ToolContent::Text { text: text.clone() }], output: Some(Value::String(text)), metadata: None })
    }
}
