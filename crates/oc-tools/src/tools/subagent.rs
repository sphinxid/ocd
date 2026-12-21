//! `subagent` (`core/src/tool/plugin/subagent.ts`). Session/job work is delegated to `ToolHost`.

use async_trait::async_trait;
use oc_schema::ModelRef;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::JobRecovery;
use crate::tool::{DefinitionContext, ErrorCause, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult, decode, meta};
use crate::util::js;

pub const DESCRIPTION: &str = "Spawns an agent in a child session to work on the specified task.\nSubagents always run in the background: the call returns immediately with a sessionID, and you receive a `<background-result kind=\"subagent\">` message each time the child goes idle, including after later work.\nKeep working on non-overlapping tasks, or briefly tell the user what you launched and end your response. Do not sleep, poll, or proactively check on the child's progress.\nNew child sessions start with fresh context, so include all relevant context and instructions when you don't pass a sessionID.\nPass the returned sessionID to continue that specific child conversation. A follow-up to a running child joins its current run.";

/// [`DESCRIPTION`] with `subagent_join` on (2.6.4, #71464): one report when the child goes idle.
pub const JOIN_DESCRIPTION: &str = "Spawns an agent in a child session to work on the specified task.\nSubagents always run in the background: the call returns immediately with a sessionID, and you receive a `<background-result kind=\"subagent\">` message when the child goes idle.\nKeep working on non-overlapping tasks, or briefly tell the user what you launched and end your response. Do not sleep, poll, or proactively check on the child's progress.\nNew child sessions start with fresh context, so include all relevant context and instructions when you don't pass a sessionID.\nPass the returned sessionID to continue that specific child conversation. A follow-up to a running child joins its current run.";

/// Description after the session hook (`Available subagents:` list, sorted by id).
pub fn description(subagents: Option<&[crate::tool::SubagentSummary]>) -> String {
    description_with(subagents, false)
}

/// The description's line about what to do meanwhile (`description(wait, ...)`).
const KEEP_WORKING: &str = "Keep working on non-overlapping tasks, or briefly tell the user what you launched and end your response. Do not sleep, poll, or proactively check on the child's progress.";
/// [`KEEP_WORKING`] once `wait` is offered (2.6.4, `codemode_wait`).
const KEEP_WORKING_WAIT: &str = "Keep working on non-overlapping tasks, or call `wait` when you have nothing else to do. Do not sleep, poll, or proactively check on the child's progress.";

/// [`description`], with `join` (`subagent_join`) saying the child reports when it goes idle.
pub fn description_with(subagents: Option<&[crate::tool::SubagentSummary]>, join: bool) -> String {
    description_for(subagents, join, false)
}

/// `description(wait, join)`: [`description_with`], where `wait` (`waitOffered`, 2.6.4 `codemode_wait`) points at the
/// `wait` tool.
pub fn description_for(subagents: Option<&[crate::tool::SubagentSummary]>, join: bool, wait: bool) -> String {
    let base = if join { JOIN_DESCRIPTION } else { DESCRIPTION };
    let base = if wait { base.replacen(KEEP_WORKING, KEEP_WORKING_WAIT, 1) } else { base.to_string() };
    let Some(list) = subagents.filter(|l| !l.is_empty()) else { return base };
    let mut sorted = list.to_vec();
    sorted.sort_by(|a, b| js::locale_compare(&a.id, &b.id));
    let mut lines = vec![base, String::new(), "Available subagents:".into()];
    for agent in sorted {
        lines.push(format!(
            "- {}: {}",
            agent.id,
            agent.description.unwrap_or_else(|| "This subagent should only be called when explicitly requested.".into())
        ));
    }
    lines.join("\n")
}

pub fn background_text(session_id: &str) -> String {
    background_text_with(session_id, false)
}

/// `backgroundResult`'s text; with `join` (`subagent_join`, 2.6.4 #71464) the child reports once, when it goes idle.
pub fn background_text_with(session_id: &str, join: bool) -> String {
    background_text_for(session_id, join, false)
}

/// `backgroundResult(sessionID, wait, join)`: [`background_text_with`], where `wait` (`waitOffered`, 2.6.4
/// `codemode_wait`) points at the `wait` tool.
pub fn background_text_for(session_id: &str, join: bool, wait: bool) -> String {
    [
        if join {
            format!("The subagent is working in the background (sessionID: {session_id}). You will receive a <background-result kind=\"subagent\"> message when it goes idle.")
        } else {
            format!("The subagent is working in the background (sessionID: {session_id}). You will receive a <background-result kind=\"subagent\"> message when it goes idle, and again after each later round of work.")
        },
        "DO NOT sleep, poll, proactively check on its progress, or duplicate this subagent's work.".into(),
        if wait {
            "Keep working on other tasks, or call `wait` when you have nothing else to do.".into()
        } else {
            "Work on non-overlapping tasks, or briefly tell the user what you launched and end your response.".into()
        },
        "To send it follow-ups or change its instructions while it runs, call subagent again with this sessionID.".into(),
    ]
    .join("\n")
}

/// `Model.Ref.parse`.
pub fn parse_model(input: &str) -> Option<ModelRef> {
    let provider_end = input.find('/').filter(|i| *i > 0)?;
    let provider = &input[..provider_end];
    let rest = &input[provider_end + 1..];
    let (id, variant) = match rest.find('#') {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    if id.is_empty() || provider.contains('#') || variant.is_some_and(|v| v.is_empty() || v.contains('#')) {
        return None;
    }
    Some(ModelRef { id: id.into(), provider_id: provider.into(), variant: variant.map(String::from) })
}

#[derive(Deserialize)]
struct Input {
    agent: String,
    description: String,
    prompt: String,
    model: Option<String>,
    #[serde(rename = "sessionID")]
    session_id: Option<String>,
}

pub struct SubagentTool;

/// Whether a session API failure is `Session.FolderNotFoundError`'s message.
pub fn is_folder_not_found(message: &str) -> bool {
    message.starts_with("Session folder ") && message.contains(" no longer exists. Move this session to an existing folder")
}

/// The model types `Model.resolveRef` names when a reference is not a chat model, in the order it lists them
/// (`models.available(["image", "video", "decision"])`).
pub const OTHER_MODEL_TYPES: [&str; 3] = ["image", "video", "decision"];

/// `Model.resolveRef`'s parse step: a "providerID/modelID" or "providerID/modelID#variant" reference.
pub fn parse_model_ref(input: &str) -> Result<ModelRef, String> {
    parse_model(input).ok_or_else(|| format!("Invalid model \"{input}\". Use \"providerID/modelID\" or \"providerID/modelID#variant\"."))
}

/// `Model.resolveRef`'s reason for a reference that is not an available chat model; `other` is the type of the
/// first other-typed model (see [`OTHER_MODEL_TYPES`]) with that id, if any.
pub fn unavailable_model(reference: &ModelRef, other: Option<&str>) -> String {
    let (provider, id) = (&reference.provider_id, &reference.id);
    match other {
        Some(kind) => {
            let article = match kind {
                "image" => "an image",
                "video" => "a video",
                _ => "a decision",
            };
            format!("Model \"{provider}/{id}\" is {article} model; subagents need a chat model. Use the models tool to find one.")
        }
        None => format!("Model \"{provider}/{id}\" is not available. Use the models tool to see what is available."),
    }
}

/// `Model.resolveRef`'s reason for a variant the model does not offer, if the reference names one.
pub fn variant_issue(reference: &ModelRef, variants: &[String]) -> Option<String> {
    let variant = reference.variant.as_ref()?;
    if variants.iter().any(|v| v == variant) {
        return None;
    }
    Some(if variants.is_empty() {
        format!("Model \"{}/{}\" has no variants. Omit the variant.", reference.provider_id, reference.id)
    } else {
        format!("Variant \"{variant}\" is not available for \"{}/{}\". Available: {}.", reference.provider_id, reference.id, variants.join(", "))
    })
}

impl SubagentTool {
    /// `resolveModelRef` (`Model.resolveRef` since 2.4.6, #68503, which automations share).
    #[allow(clippy::result_large_err)]
    pub async fn resolve_model(&self, ctx: &ToolContext, input: &str) -> Result<ModelRef, ToolError> {
        let reference = parse_model_ref(input).map_err(ToolError::new)?;
        let unable = |m: String| ToolError::with_cause("Unable to list models", ErrorCause::Error(m));
        let matches = |m: &crate::host::ModelSummary| m.provider_id == reference.provider_id && m.id == reference.id;
        let models = ctx.host.models_available().await.map_err(unable)?;
        let Some(model) = models.iter().find(|m| matches(m)) else {
            let mut other = None;
            for kind in OTHER_MODEL_TYPES {
                if ctx.host.models_list(&[kind.to_string()]).await.map_err(unable)?.iter().any(matches) {
                    other = Some(kind);
                    break;
                }
            }
            return Err(ToolError::new(unavailable_model(&reference, other)));
        };
        match variant_issue(&reference, &model.variants) {
            Some(issue) => Err(ToolError::new(issue)),
            None => Ok(reference),
        }
    }
}

#[async_trait]
impl Tool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }

    fn definition(&self, ctx: &DefinitionContext) -> ToolDefinition {
        super::definition("subagent", description_for(ctx.subagents.as_deref(), ctx.subagent_join, ctx.wait_offered), include_str!("../../schemas/subagent.json"))
    }

    /// `tool.execute.before`: strip empty `model` / `sessionID`.
    fn prepare_input(&self, input: Value) -> Value {
        let Value::Object(mut map) = input else { return input };
        if map.get("model") == Some(&json!("")) {
            map.remove("model");
        }
        if map.get("sessionID") == Some(&json!("")) {
            map.remove("sessionID");
        }
        Value::Object(map)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let input: Input = decode(input)?;
        let host = &ctx.host;
        let parent = host
            .session_get(&ctx.session_id)
            .await
            .map_err(|m| ToolError::with_cause(format!("Parent session not found: {}", ctx.session_id), ErrorCause::Error(m)))?;
        let mut current = parent.clone();
        let mut depth = 0u64;
        while let Some(parent_id) = current.parent_id.clone() {
            depth += 1;
            current = host
                .session_get(&parent_id)
                .await
                .map_err(|m| ToolError::with_cause(format!("Parent session not found: {parent_id}"), ErrorCause::Error(m)))?;
        }
        let limit = ctx.config.subagent_depth.unwrap_or(2);
        if depth >= limit {
            return Err(ToolError::new(format!(
                "Subagent depth limit reached ({limit}). Increase \"experimental.subagent_depth\" to allow nested subagents."
            )));
        }
        let agent = host
            .agent_resolve(&input.agent)
            .await
            .map_err(|m| ToolError::with_cause(format!("Unknown agent: {}", input.agent), ErrorCause::Error(m)))?
            .ok_or_else(|| ToolError::new(format!("Unknown agent: {}", input.agent)))?;
        if agent.mode == "primary" {
            return Err(ToolError::new(format!("Agent {} cannot run as a subagent", input.agent)));
        }
        super::assert(&ctx, "subagent", vec![agent.id.clone()], Some(vec![agent.id.clone()]), None)
            .await
            .map_err(super::perm(format!("Subagent denied: {}", agent.id)))?;
        let existing = match &input.session_id {
            None => None,
            Some(id) => Some(
                host.session_get(id)
                    .await
                    .map_err(|m| ToolError::with_cause(format!("Subagent session not found: {id}"), ErrorCause::Error(m)))?,
            ),
        };
        if let Some(existing) = &existing {
            if existing.parent_id.as_deref() != Some(ctx.session_id.as_str()) {
                return Err(ToolError::new(format!("Session {} is not a child of the current session", existing.id)));
            }
        }
        let override_model = match &input.model {
            Some(m) => Some(self.resolve_model(&ctx, m).await?),
            None => None,
        };
        if let Some(existing) = &existing {
            let switched = existing.agent.as_deref() != Some(agent.id.as_str());
            let model = override_model.clone().or_else(|| if switched { agent.model.clone() } else { None });
            let fail = |m: String| ToolError::with_cause(format!("Failed to switch subagent session: {}", existing.id), ErrorCause::Error(m));
            if switched {
                host.session_switch_agent(&existing.id, &agent.id).await.map_err(fail)?;
            }
            if let Some(model) = model {
                host.session_switch_model(&existing.id, model).await.map_err(fail)?;
            }
        }
        let child = match &existing {
            Some(existing) => existing.clone(),
            None => {
                // A subagent is an independent conversation; don't implicitly inherit persistent reasoning (2.6.4).
                let inherited = parent.model.clone().map(|m| {
                    if m.provider_id == "openai" && m.variant.as_deref() == Some("persistent") { ModelRef { variant: None, ..m } } else { m }
                });
                let model = override_model.clone().or_else(|| agent.model.clone()).or(inherited);
                host.session_create(&ctx.session_id, &input.description, &input.agent, model).await.map_err(|m| {
                    // `Session.FolderNotFoundError` keeps its own message (2.6.4, #70244).
                    let message = if is_folder_not_found(&m) { m.clone() } else { format!("Parent session not found: {}", ctx.session_id) };
                    ToolError::with_cause(message, ErrorCause::Error(m))
                })?
            }
        };
        // A child that is not draining yet must be admitted without waking: the job's resume owns the start, so the
        // period cannot run before its boundary is registered.
        let running = existing.is_some() && host.subagent_running(&child.id).await;
        ctx.progress(meta(vec![("sessionID", json!(child.id)), ("status", json!("running"))]));
        let text = if existing.is_none() { format!("You are a subagent spawned by another session.\n{}", input.prompt) } else { input.prompt.clone() };
        host.session_prompt(&child.id, &text, (!running).then_some(false))
            .await
            .map_err(|m| ToolError::with_cause(format!("Failed to prompt subagent: {}", child.id), ErrorCause::Error(m)))?;
        let recovery = JobRecovery::Subagent {
            parent_session_id: ctx.session_id.clone(),
            child_session_id: child.id.clone(),
            agent: agent.name.clone(),
            description: input.description.clone(),
            outstanding: None,
            after_seq: None,
        };
        host.subagent_job_start(recovery).await.map_err(|m| ToolError::with_cause(format!("Failed to prompt subagent: {}", child.id), ErrorCause::Error(m)))?;
        let output = background_text_for(&child.id, ctx.config.subagent_join, ctx.config.wait_offered);
        Ok(ToolResult::text(output.clone())
            .with_output(json!({"sessionID": child.id, "status": "running", "output": output}))
            .with_metadata(meta(vec![("sessionID", json!(child.id)), ("status", json!("running"))])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::SubagentSummary;

    /// tool-subagent.test.ts (2.6.4, #71464): "subagent_join wording simplifies idle wording while leaving flag-off
    /// unchanged".
    /// tool-subagent.test.ts / subagent.ts (2.6.4, `codemode_wait`): with `wait` offered, the launch text and the
    /// description point at it; without it neither changes.
    #[test]
    fn wait_wording() {
        let waited = background_text_for("ses_child", false, true);
        assert_eq!(
            waited,
            [
                "The subagent is working in the background (sessionID: ses_child). You will receive a <background-result kind=\"subagent\"> message when it goes idle, and again after each later round of work.",
                "DO NOT sleep, poll, proactively check on its progress, or duplicate this subagent's work.",
                "Keep working on other tasks, or call `wait` when you have nothing else to do.",
                "To send it follow-ups or change its instructions while it runs, call subagent again with this sessionID.",
            ]
            .join("\n")
        );
        assert_eq!(background_text_for("ses_child", false, false), background_text("ses_child"));
        let described = description_for(None, false, true);
        assert_eq!(
            described,
            DESCRIPTION.replace(
                "Keep working on non-overlapping tasks, or briefly tell the user what you launched and end your response.",
                "Keep working on non-overlapping tasks, or call `wait` when you have nothing else to do."
            )
        );
        assert!(described.contains("\nKeep working on non-overlapping tasks, or call `wait` when you have nothing else to do. Do not sleep, poll, or proactively check on the child's progress.\n"));
        assert_eq!(description_for(None, false, false), DESCRIPTION);
        let listed = [crate::tool::SubagentSummary { id: "explore".into(), description: Some("Explores".into()) }];
        assert!(description_for(Some(&listed), false, true).starts_with(&described));
    }

    #[test]
    fn subagent_join_wording() {
        let joined = background_text_with("ses_wording_child", true);
        assert!(joined.contains("The subagent is working in the background (sessionID: ses_wording_child). You will receive a <background-result kind=\"subagent\"> message when it goes idle."));
        assert!(!joined.contains("later round of work"));
        assert!(description_with(None, true).contains("Subagents always run in the background: the call returns immediately with a sessionID, and you receive a `<background-result kind=\"subagent\">` message when the child goes idle."));
        assert!(!description_with(None, true).contains("each time the child goes idle"));
        assert!(background_text_with("ses_wording_child", false).contains("when it goes idle, and again after each later round of work."));
        assert!(description_with(None, false).contains("each time the child goes idle, including after later work."));
    }

    #[test]
    fn model_refs() {
        assert_eq!(parse_model("openai/gpt-5#high").unwrap(), ModelRef { id: "gpt-5".into(), provider_id: "openai".into(), variant: Some("high".into()) });
        assert_eq!(parse_model("a/b/c").unwrap().id, "b/c");
        assert!(parse_model("/x").is_none());
        assert!(parse_model("nope").is_none());
        assert!(parse_model("a/b#").is_none());
        assert!(parse_model("a/#v").is_none());
    }

    #[test]
    fn hook_description() {
        let list = vec![
            SubagentSummary { id: "review".into(), description: Some("Reviews code".into()) },
            SubagentSummary { id: "explore".into(), description: None },
        ];
        assert_eq!(
            description(Some(&list)),
            format!("{DESCRIPTION}\n\nAvailable subagents:\n- explore: This subagent should only be called when explicitly requested.\n- review: Reviews code")
        );
        assert_eq!(description(Some(&[])), DESCRIPTION);
    }

    #[test]
    fn strips_empty_strings() {
        let out = SubagentTool.prepare_input(json!({"agent": "a", "model": "", "sessionID": ""}));
        assert_eq!(out, json!({"agent": "a"}));
    }
}
