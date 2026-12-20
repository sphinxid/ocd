//! `opencode.tool.cross-session` (`tool/plugin/cross-session.ts`, on for local sessions since 2.6.4, #71503): Code
//! Mode programs get `tools.opencode.session.create(...)`, which starts an independent session in an existing
//! directory, and `tools.opencode.session.prompt({sessionID, text, queue?})`, which sends another session a prompt.
//! Each prompt names the session it came from (`metadata.sessionOrigin`), and the `context`, `compaction` and
//! `generate` hooks put a notice saying so before it. A session at the subagent depth limit reaches no other session.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use oc_ai::types::{Message as LlmMessage, Role};
use oc_schema::event::Delivery;
use oc_schema::types::{LocationRef, SessionInfo};
use oc_tools::tool::{DefinitionContext, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult};

use crate::app::App;

pub const PLUGIN_ID: &str = "opencode.tool.cross-session";
pub const NAMESPACE: &str = "opencode.session";
/// Message metadata key naming the session a prompt was sent from.
pub const ORIGIN_KEY: &str = "sessionOrigin";

const CREATE_DESCRIPTION: &str = "Create independent sessions in existing directories only when explicitly requested by the user. Use the built-in subagent tool for ordinary delegation; subagents return results through their normal final response, not session prompting tools.";
const PROMPT_DESCRIPTION: &str = "Send a user-requested instruction to another independent session, immediately or queued. Use only when the user asks for cross-session communication or it is necessary within an explicitly requested cross-session workflow.";

/// Whether `tool` is one of this plugin's.
pub fn is_cross_session_tool(tool: &dyn Tool) -> bool {
    matches!(tool.name(), "create" | "prompt") && tool.options().namespace.as_deref() == Some(NAMESPACE)
}

/// The plugin's tools.
pub fn tools(app: &Arc<App>) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(CreateTool { app: Arc::downgrade(app) }), Arc::new(PromptTool { app: Arc::downgrade(app) })]
}

/// The `context` / `compaction` / `generate` hook: a prompt from another session reads like one from the user, so
/// say where it came from and that it needs no reply.
pub fn notice(messages: &mut Vec<LlmMessage>) {
    if !messages.iter().any(|m| origin(m).is_some()) {
        return;
    }
    *messages = std::mem::take(messages)
        .into_iter()
        .flat_map(|message| match origin(&message) {
            Some(session) => vec![
                LlmMessage::user_text(format!("[From session {session} — respond normally here, do not reply back unless asked]")),
                message,
            ],
            None => vec![message],
        })
        .collect();
}

fn origin(message: &LlmMessage) -> Option<String> {
    if message.role != Role::User {
        return None;
    }
    let session = message.metadata.as_ref()?.get(ORIGIN_KEY)?.as_object()?.get("sessionID")?.as_str()?;
    // `Session.ID`: the schema's prefix check.
    session.starts_with("ses").then(|| session.to_string())
}

fn metadata(from: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(ORIGIN_KEY.into(), json!({ "sessionID": from }));
    m
}

fn text_result(text: String, output: Value) -> ToolResult {
    ToolResult { content: vec![oc_schema::ToolContent::Text { text }], output: Some(output), metadata: None }
}

/// `toolFailure(leaf)`: a failure the tool raised itself keeps its message; anything else becomes the leaf's
/// failure with the error as its cause.
fn leaf(message: &str, error: impl std::fmt::Display) -> ToolError {
    ToolError::caused_by(message, error.to_string())
}

/// `caller(sessionID)`: the calling session, unless it is at the subagent depth limit.
fn caller(app: &App, ctx: &ToolContext, unable: &str) -> Result<SessionInfo, ToolError> {
    let session = app.sessions.get(&ctx.session_id).map_err(|e| leaf(unable, e))?;
    let limit = ctx.config.subagent_depth.unwrap_or(2);
    let mut current = session.clone();
    let mut reached = true;
    for _ in 0..limit {
        let Some(parent) = current.parent_id.clone() else {
            reached = false;
            break;
        };
        match app.db.session_get(&parent).ok().flatten() {
            Some(next) => current = next,
            None => {
                reached = false;
                break;
            }
        }
    }
    if reached {
        return Err(ToolError::new(format!(
            "Subagent depth limit reached ({limit}), so this session can't reach other sessions. Put the result in your final response instead."
        )));
    }
    Ok(session)
}

fn non_empty(input: &Value, key: &str) -> Result<Option<String>, ToolError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(ToolError::new(format!("Invalid {key}"))),
    }
}

struct CreateTool {
    app: Weak<App>,
}

#[async_trait]
impl Tool for CreateTool {
    fn name(&self) -> &str {
        "create"
    }

    fn options(&self) -> ToolOptions {
        ToolOptions { pinned: true, ..ToolOptions::codemode(NAMESPACE) }
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let text = json!({ "type": "string", "minLength": 1 });
        let mut definition = ToolDefinition::new(
            "opencode_session_create",
            CREATE_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "title": text,
                    "directory": { "type": "string", "minLength": 1, "description": "Existing directory for the new session, relative to this session's directory or absolute. Supports ~." },
                    "agent": text,
                    "model": { "type": "string", "minLength": 1, "description": "Model reference: \"providerID/modelID\" or \"providerID/modelID#variant\". Defaults to this session's." },
                    "prompt": text,
                },
                "additionalProperties": false,
            }),
        );
        definition.output_schema = Some(json!({
            "type": "object",
            "properties": { "sessionID": { "type": "string", "pattern": "^ses" }, "directory": { "type": "string" } },
            "required": ["sessionID", "directory"],
            "additionalProperties": false,
        }));
        definition
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        const UNABLE: &str = "Unable to create session";
        let Some(app) = self.app.upgrade() else { return Err(ToolError::new(UNABLE)) };
        let from = caller(&app, &ctx, UNABLE)?;
        let directory = non_empty(&input, "directory")?;
        let directory = oc_tools::file_access::resolve_path(
            std::path::Path::new(&from.location.directory),
            directory.as_deref().map(str::trim).unwrap_or("."),
            &app.global.home,
        );
        if !directory.is_dir() {
            return Err(ToolError::new(format!("Directory does not exist: {}", directory.display())));
        }
        let wanted = non_empty(&input, "agent")?;
        let agent = app.agents.read().select(wanted.as_deref()).cloned();
        let Some(agent) = agent.filter(|a| !a.hidden && a.mode != crate::agent::Mode::Subagent) else {
            return Err(ToolError::new(format!("Agent {} can't run a session.", wanted.as_deref().unwrap_or("default"))));
        };
        let model = match non_empty(&input, "model")? {
            None => from.model.clone(),
            Some(reference) => Some(oc_tools::tools::subagent::SubagentTool.resolve_model(&ctx, &reference).await?),
        };
        let session = app
            .sessions
            .create(crate::session::CreateInput {
                location: Some(LocationRef { directory: directory.display().to_string(), workspace_id: None }),
                agent: Some(agent.id.clone()),
                title: non_empty(&input, "title")?,
                model,
                // A session with restricted permissions can't create an unrestricted one.
                permissions: from.permissions.clone(),
                ..Default::default()
            })
            .await
            .map_err(|e| leaf(UNABLE, e))?;
        let prompt = non_empty(&input, "prompt")?;
        if let Some(text) = &prompt {
            let input = crate::session::PromptInput { text: text.clone(), metadata: Some(metadata(&from.id)), ..Default::default() };
            app.sessions.prompt(&session.id, input).await.map_err(|e| leaf(UNABLE, e))?;
            if let Some(c) = app.coordinator.get() {
                c.wake(&session.id, crate::inbox::Scope::Input);
            }
        }
        let directory = session.location.directory.clone();
        let text = format!(
            "Created session {} in {directory}.{}",
            session.id,
            if prompt.is_some() { " Initial prompt delivered." } else { "" }
        );
        Ok(text_result(text, json!({ "sessionID": session.id, "directory": directory })))
    }
}

struct PromptTool {
    app: Weak<App>,
}

#[async_trait]
impl Tool for PromptTool {
    fn name(&self) -> &str {
        "prompt"
    }

    fn options(&self) -> ToolOptions {
        ToolOptions::codemode(NAMESPACE)
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let mut definition = ToolDefinition::new(
            "opencode_session_prompt",
            PROMPT_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "sessionID": { "type": "string", "pattern": "^ses" },
                    "text": { "type": "string", "minLength": 1 },
                    "queue": { "type": "boolean", "description": "Wait until the session's current work is done." },
                },
                "required": ["sessionID", "text"],
                "additionalProperties": false,
            }),
        );
        definition.output_schema = Some(json!({
            "type": "object",
            "properties": { "delivered": { "type": "boolean" } },
            "required": ["delivered"],
            "additionalProperties": false,
        }));
        definition
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let target = input["sessionID"].as_str().unwrap_or_default().to_string();
        let unable = format!("Unable to prompt session {target}");
        let Some(app) = self.app.upgrade() else { return Err(ToolError::new(unable)) };
        let from = caller(&app, &ctx, &unable)?;
        // `Session.NotFoundError` carries no message, so the failure reads as the leaf's.
        let target = app.sessions.get(&target).map_err(|e| {
            let message = if matches!(e, crate::session::SessionError::NotFound(_)) { String::new() } else { e.to_string() };
            leaf(&unable, message)
        })?;
        let queue = input.get("queue").and_then(Value::as_bool).unwrap_or(false);
        let prompt = crate::session::PromptInput {
            text: input["text"].as_str().unwrap_or_default().to_string(),
            delivery: Some(if queue { Delivery::Queue } else { Delivery::Steer }),
            metadata: Some(metadata(&from.id)),
            ..Default::default()
        };
        app.sessions.prompt(&target.id, prompt).await.map_err(|e| leaf(&unable, e))?;
        if let Some(c) = app.coordinator.get() {
            c.wake(&target.id, crate::inbox::Scope::Input);
        }
        Ok(text_result(format!("Prompt delivered to session {}.", target.id), json!({ "delivered": true })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tool-cross-session.test.ts "puts the origin notice before a prompt from another session".
    #[test]
    fn puts_the_origin_notice_before_a_prompt_from_another_session() {
        let mut from = LlmMessage::user_text("hi");
        from.metadata = Some(serde_json::from_value(json!({ ORIGIN_KEY: { "sessionID": "ses_caller" } })).unwrap());
        let mut messages = vec![LlmMessage::user_text("first"), from.clone()];
        notice(&mut messages);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0], LlmMessage::user_text("first"));
        assert_eq!(messages[1], LlmMessage::user_text("[From session ses_caller — respond normally here, do not reply back unless asked]"));
        assert_eq!(messages[2], from);
        // A message without the key, or a malformed one, is left alone.
        let mut odd = LlmMessage::user_text("hi");
        odd.metadata = Some(serde_json::from_value(json!({ ORIGIN_KEY: { "sessionID": 1 } })).unwrap());
        let mut messages = vec![odd.clone()];
        notice(&mut messages);
        assert_eq!(messages, vec![odd]);
    }
}
