//! Tool registry, request snapshots and execution (`core/src/tool.ts`, `core/src/tool/runtime.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use oc_schema::{PermissionRule, ToolContent};
use serde_json::Value;

use crate::tool::{DefinitionContext, Namespace, Tool, ToolContext, ToolDefinition, ToolError, ToolResult, effective_name, normalized_name};
use crate::validate;

/// `Tool.RegistrationError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationError {
    pub name: String,
    pub message: String,
}

impl std::fmt::Display for RegistrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RegistrationError {}

fn segment_ok(segment: &str) -> bool {
    !segment.is_empty() && segment.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn namespace_error(name: &str) -> Option<RegistrationError> {
    if name.split('.').all(segment_ok) {
        return None;
    }
    Some(RegistrationError { name: name.to_string(), message: format!("Invalid tool namespace: {}", crate::util::js::quote(name)) })
}

/// Validate a registration (`registrationError`).
pub fn registration_error(tool: &dyn Tool) -> Option<RegistrationError> {
    let options = tool.options();
    if let Some(namespace) = &options.namespace {
        if let Some(error) = namespace_error(namespace) {
            return Some(error);
        }
    }
    let name = normalized_name(tool.name());
    if !segment_ok(&name) {
        return Some(RegistrationError { message: format!("Invalid tool name: {name}"), name });
    }
    let id = effective_name(tool.name(), options.namespace.as_deref());
    if !options.codemode && id == "execute" {
        return Some(RegistrationError { name: id, message: "Tool name \"execute\" is reserved for CodeMode".into() });
    }
    let definition = tool.definition(&DefinitionContext::default());
    if !definition.input_schema.is_object() && !definition.input_schema.is_boolean() {
        return Some(RegistrationError {
            message: format!("Invalid tool definition {id}: Expected JsonSchema object"),
            name: id,
        });
    }
    None
}

/// Whether a whole tool is hidden: `PermissionPolicy.isActionDenied` (2.4.3), so narrow denies after a blanket deny
/// keep it hidden.
pub fn wholly_disabled(action: &str, rules: &[PermissionRule]) -> bool {
    crate::policy::is_action_denied(action, rules)
}

/// Location-scoped registry. Last valid registration for an effective name wins and keeps
/// the first registration's position (JS `Map.set` semantics).
#[derive(Default, Clone)]
pub struct Registry {
    tools: Vec<(String, Arc<dyn Tool>)>,
    namespaces: Vec<Namespace>,
    errors: Vec<RegistrationError>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// `editor.add`. Invalid registrations are logged (`Skipping invalid tool registration`) and skipped.
    pub fn add(&mut self, tool: Arc<dyn Tool>) -> Result<(), RegistrationError> {
        if let Some(error) = registration_error(tool.as_ref()) {
            tracing::error!(name = tool.name(), namespace = ?tool.options().namespace, error = %error.message, "Skipping invalid tool registration");
            self.errors.push(error.clone());
            return Err(error);
        }
        let id = effective_name(tool.name(), tool.options().namespace.as_deref());
        match self.tools.iter_mut().find(|(name, _)| *name == id) {
            Some(slot) => slot.1 = tool,
            None => self.tools.push((id, tool)),
        }
        Ok(())
    }

    /// [`Registry::add`] at `index` (clamped): a plugin whose tools register between built-ins. An
    /// existing tool of the same name is replaced in place.
    pub fn insert(&mut self, index: usize, tool: Arc<dyn Tool>) -> Result<(), RegistrationError> {
        if let Some(error) = registration_error(tool.as_ref()) {
            tracing::error!(name = tool.name(), namespace = ?tool.options().namespace, error = %error.message, "Skipping invalid tool registration");
            self.errors.push(error.clone());
            return Err(error);
        }
        let id = effective_name(tool.name(), tool.options().namespace.as_deref());
        match self.tools.iter_mut().find(|(name, _)| *name == id) {
            Some(slot) => slot.1 = tool,
            None => self.tools.insert(index.min(self.tools.len()), (id, tool)),
        }
        Ok(())
    }

    /// `editor.namespace`.
    pub fn namespace(&mut self, namespace: Namespace) -> Result<(), RegistrationError> {
        if let Some(error) = namespace_error(&namespace.name) {
            tracing::error!(name = %namespace.name, error = %error.message, "Skipping invalid namespace registration");
            self.errors.push(error.clone());
            return Err(error);
        }
        match self.namespaces.iter_mut().find(|n| n.name == namespace.name) {
            Some(slot) => *slot = namespace,
            None => self.namespaces.push(namespace),
        }
        Ok(())
    }

    /// [`Registry::namespace`] at `index` (clamped): a plugin whose namespace registers before others'. An existing
    /// namespace of the same name is replaced in place.
    pub fn insert_namespace(&mut self, index: usize, namespace: Namespace) -> Result<(), RegistrationError> {
        if self.namespaces.iter().any(|n| n.name == namespace.name) {
            return self.namespace(namespace);
        }
        if let Some(error) = namespace_error(&namespace.name) {
            tracing::error!(name = %namespace.name, error = %error.message, "Skipping invalid namespace registration");
            self.errors.push(error.clone());
            return Err(error);
        }
        let index = index.min(self.namespaces.len());
        self.namespaces.insert(index, namespace);
        Ok(())
    }

    pub fn remove(&mut self, id: &str) {
        self.tools.retain(|(name, _)| name != id);
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn Tool>> {
        self.tools.iter().find(|(name, _)| name == id).map(|(_, t)| t.clone())
    }

    /// Registered tools in registration order, keyed by effective name.
    pub fn list(&self) -> Vec<(String, Arc<dyn Tool>)> {
        self.tools.clone()
    }

    pub fn namespaces(&self) -> &[Namespace] {
        &self.namespaces
    }

    pub fn errors(&self) -> &[RegistrationError] {
        &self.errors
    }

    /// `Tool.snapshot(permissions)`.
    pub fn snapshot(&self, rules: &[PermissionRule]) -> Snapshot {
        let active: Vec<(String, Arc<dyn Tool>)> = self
            .tools
            .iter()
            .filter(|(name, tool)| {
                let action = tool.options().permission.unwrap_or_else(|| name.clone());
                !wholly_disabled(&action, rules)
            })
            .cloned()
            .collect();
        let execute_enabled = !wholly_disabled("execute", rules);
        // Without Code Mode its tools would be unreachable, so expose them as direct tools instead.
        let mut direct: Vec<(String, Arc<dyn Tool>)> = if execute_enabled {
            active.iter().filter(|(_, t)| !t.options().codemode).cloned().collect()
        } else {
            active.clone()
        };
        // Plain code-unit comparison (`<`/`>`).
        direct.sort_by(|a, b| {
            let a16: Vec<u16> = a.0.encode_utf16().collect();
            let b16: Vec<u16> = b.0.encode_utf16().collect();
            a16.cmp(&b16)
        });
        let codemode: Vec<(String, Arc<dyn Tool>)> = active.iter().filter(|(_, t)| t.options().codemode).cloned().collect();
        Snapshot {
            direct,
            codemode,
            namespaces: self.namespaces.clone(),
            execute_enabled,
            registered: self.tools.clone(),
            full: false,
            agents: false,
            repl: false,
            wait: false,
            subagent: false,
            offered: None,
        }
    }
}

/// Plugin `tool.execute.before/after` hooks (owned by core).
#[async_trait]
pub trait ExecuteHooks: Send + Sync {
    /// May rewrite the tool name and input, or reject the call with a `Tool.Error`.
    async fn before(&self, _tool: &mut String, _input: &mut Value, _ctx: &ToolContext) -> Result<(), ToolError> {
        Ok(())
    }
    /// May rewrite the result or error.
    async fn after(&self, _tool: &str, _input: &Value, _result: &mut Result<ToolResult, ToolError>, _ctx: &ToolContext) {}
}

pub struct NoHooks;

impl ExecuteHooks for NoHooks {}

/// Definitions and executors captured for one model request.
#[derive(Clone)]
pub struct Snapshot {
    /// Direct tools sorted by effective name.
    pub direct: Vec<(String, Arc<dyn Tool>)>,
    /// CodeMode tools in registration order (catalog inventory).
    pub codemode: Vec<(String, Arc<dyn Tool>)>,
    pub namespaces: Vec<Namespace>,
    /// `execute` is not wholly disabled (and there is a CodeMode tool to advertise).
    pub execute_enabled: bool,
    /// Every registered tool, permissions aside (`Tool.list()`), in registration order.
    pub registered: Vec<(String, Arc<dyn Tool>)>,
    /// Full Code Mode applies (`mode.full`: the `full_codemode` flag, and `execute` available): `execute` gets its
    /// `timeout` and `background` inputs and the full description (2.4.5).
    pub full: bool,
    /// Code Mode agents apply (`mode.agents`: the `codemode_agents` flag, and the built-in plugin that runs them):
    /// programs get `agent()`, `agent.start()` and `llm()` (2.4.5).
    pub agents: bool,
    /// The Code Mode REPL applies (`mode.repl`: the opt-in `codemode_repl` flag with full Code Mode, 2.4.6): `execute`
    /// calls run as cells of the session's persistent interpreter, and its description says so.
    pub repl: bool,
    /// `waitOffered` (2.6.4, `codemode_wait`, opt-in only): the top-level `wait` tool is offered, and the full
    /// description's background line points at it.
    pub wait: bool,
    /// `mode.subagent`: the REPL's session is a subagent's, whose idle interpreter is evicted sooner.
    pub subagent: bool,
    /// `DirectOffers` (2.6.4, #69434): the direct tools the model's request advertised (after the session hooks), which
    /// a Code Mode program may also call by registry ID or dotted path. `None`: every direct tool.
    pub offered: Option<Arc<HashSet<String>>>,
}

impl Snapshot {
    /// Definitions for the request: direct tools (sorted), after session hooks remove/describe
    /// them, then the CodeMode `execute` definition (supplied by core/codemode) last.
    pub fn definitions(&self, ctx: &DefinitionContext, execute: Option<ToolDefinition>) -> Vec<ToolDefinition> {
        let mut out: Vec<ToolDefinition> = self
            .direct
            .iter()
            .filter(|(_, tool)| tool.advertised(ctx))
            .map(|(name, tool)| {
                let mut definition = tool.definition(ctx);
                definition.name = name.clone();
                definition
            })
            .collect();
        if self.execute_enabled {
            if let Some(execute) = execute {
                out.push(execute);
            }
        }
        out
    }

    /// Registered (pre-hook) definitions.
    pub fn registered_definitions(&self) -> Vec<ToolDefinition> {
        self.definitions(&DefinitionContext::default(), None)
    }

    /// CodeMode tool definitions (for the catalog).
    pub fn codemode_definitions(&self) -> Vec<(ToolDefinition, crate::tool::ToolOptions)> {
        self.codemode
            .iter()
            .map(|(name, tool)| {
                let mut definition = tool.codemode_definition().unwrap_or_else(|| tool.definition(&DefinitionContext::default()));
                definition.name = name.clone();
                (definition, tool.options())
            })
            .collect()
    }

    pub fn direct_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.direct.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone())
    }

    pub fn codemode_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.codemode.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone())
    }

    /// Tool names models carry over from other harnesses (`plugin/tool-input-repair.ts` `aliases`), used only when
    /// no registered tool has the called name: the registered tool the call runs as.
    pub fn alias(&self, name: &str) -> Option<&'static str> {
        const ALIASES: &[(&str, &str)] = &[("bash", "shell"), ("Bash", "shell")];
        if name == "execute" || self.registered.iter().any(|(n, _)| n == name) {
            return None;
        }
        let (_, target) = ALIASES.iter().find(|(from, _)| *from == name)?;
        self.registered.iter().any(|(n, _)| n == target).then_some(*target)
    }

    /// The `opencode.tool.input.repair` hook (`plugin/tool-input-repair.ts`): `input` repaired
    /// against the registered input schema of the tool named `name`. The outer CodeMode `execute`
    /// tool is not registered, so its input (and an unknown tool's) is left alone.
    pub fn repair_input(&self, name: &str, input: &mut Value) {
        self.repair_input_for(name, input, false)
    }

    /// [`Snapshot::repair_input`] for a call inside Code Mode when `codemode` is set: against the tool's Code Mode
    /// input schema where it has one (`definition(tool, event.codemode)`, 2.5.1 #69414).
    pub fn repair_input_for(&self, name: &str, input: &mut Value, codemode: bool) {
        self.repair_input_with(name, input, codemode, &DefinitionContext::default())
    }

    /// [`Snapshot::repair_input_for`] against the direct definition as `definitions` shapes it: with 2.6.4's
    /// `subagent_join` on, the shell's registered input takes `persistent`, which repair must keep.
    pub fn repair_input_with(&self, name: &str, input: &mut Value, codemode: bool, definitions: &DefinitionContext) {
        if name == "execute" {
            return;
        }
        let Some((_, tool)) = self.registered.iter().find(|(n, _)| n == name) else { return };
        let direct = || tool.definition(definitions);
        let schema = if codemode { tool.codemode_definition().unwrap_or_else(direct) } else { direct() }.input_schema;
        if name == "shell" {
            crate::repair::rename_cwd(input);
        }
        *input = crate::repair::repair_input(input, &schema);
    }

    /// `Snapshot.execute` for a direct tool call. `advertised` = names that survived the
    /// session hooks for this request. The CodeMode `execute` tool is handled by core.
    pub async fn execute(
        &self,
        name: &str,
        input: Value,
        ctx: ToolContext,
        advertised: Option<&HashSet<String>>,
        hooks: &dyn ExecuteHooks,
    ) -> Result<ToolResult, ToolError> {
        let mut tool_name = name.to_string();
        let mut input = input;
        if let Some(tool) = self.direct_tool(&tool_name) {
            input = tool.prepare_input(input);
        }
        hooks.before(&mut tool_name, &mut input, &ctx).await?;
        if let Some(advertised) = advertised {
            if !advertised.contains(&tool_name) && self.direct_tool(&tool_name).is_some() {
                return Err(ToolError::new(format!("Tool is not available for this request: {tool_name}")));
            }
        }
        let Some(tool) = self.direct_tool(&tool_name) else {
            return Err(ToolError::new(format!(
                "No tool named \"{tool_name}\" is currently available. Please use a tool from the available tool list."
            )));
        };
        execute_tool(tool.as_ref(), &tool_name, input, ctx, hooks).await
    }
}

/// Validate, execute, apply `execute.after`, normalize content and images.
pub async fn execute_tool(tool: &dyn Tool, name: &str, input: Value, ctx: ToolContext, hooks: &dyn ExecuteHooks) -> Result<ToolResult, ToolError> {
    let limits = ctx.config.image;
    let hook_ctx = ctx.clone();
    let mut result = run(tool, name, input.clone(), ctx).await;
    hooks.after(name, &input, &mut result, &hook_ctx).await;
    let mut result = result?;
    result.content = crate::image::normalize_content(normalize_content(result.content, result.output.as_ref()), &limits);
    Ok(result)
}

/// `runtime.execute`: decode input, run, normalize content (no hooks, no image normalization).
pub async fn run(tool: &dyn Tool, name: &str, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
    let issues = tool.validate(&input);
    if !issues.is_empty() {
        // A Code Mode call's error names the input expected, which a direct call's definition already shows.
        let signature = ctx.codemode.then(|| {
            let schema = tool.codemode_definition().unwrap_or_else(|| tool.definition(&DefinitionContext::default())).input_schema;
            oc_codemode::tool_schema::json_schema_to_typescript(&schema, false)
        });
        return Err(ToolError::new(validate::format_input_issues_with(name, &issues, &input, signature.as_deref())));
    }
    let cancel = ctx.cancel.clone();
    let result = tokio::select! {
        result = tool.execute(input, ctx) => result,
        _ = cancel.cancelled() => Err(ToolError::interrupted()),
    }
    .map_err(settle_error)?;
    Ok(ToolResult { content: normalize_content(result.content, result.output.as_ref()), ..result })
}

/// `settleError` (2.4.5, #67098): built-ins attach their permission failure (a policy block or the user's correction)
/// to a curated leaf failure. The failure takes that settlement's text, so the leaf's generic message cannot replace
/// the policy reason or the user's feedback; its metadata stays. Declines and interrupts are not failures and pass.
pub fn settle_error(error: ToolError) -> ToolError {
    fn settlement(error: &ToolError) -> Option<&str> {
        match error.cause.as_ref()? {
            crate::tool::ErrorCause::PermissionRejected(message) => Some(message),
            crate::tool::ErrorCause::Tool(inner) => settlement(inner),
            crate::tool::ErrorCause::Error(_) => None,
        }
    }
    if error.is_defect() {
        return error;
    }
    let Some(message) = settlement(&error).map(str::to_string) else { return error };
    if error.message == message {
        return error;
    }
    let metadata = error.metadata;
    ToolError { metadata, ..ToolError::with_cause(message.clone(), crate::tool::ErrorCause::PermissionRejected(message)) }
}

/// `normalizeContent`: empty content becomes the stringified output.
pub fn normalize_content(content: Vec<ToolContent>, output: Option<&Value>) -> Vec<ToolContent> {
    if !content.is_empty() {
        return content;
    }
    let text = match output {
        Some(Value::String(s)) => s.clone(),
        Some(value) => serde_json::to_string(value).unwrap_or_default(),
        None => String::new(),
    };
    vec![ToolContent::Text { text }]
}

/// Effective names of the definitions advertised to a request.
pub fn advertised_names(definitions: &[ToolDefinition]) -> HashSet<String> {
    definitions.iter().map(|d| d.name.clone()).collect()
}

/// Convenience map of effective name → tool.
pub fn by_name(tools: &[(String, Arc<dyn Tool>)]) -> HashMap<String, Arc<dyn Tool>> {
    tools.iter().cloned().collect()
}

#[cfg(test)]
mod settle_tests {
    use super::settle_error;
    use crate::tool::{ErrorCause, ToolError};

    /// tool-execute.test.ts "permission settlements keep their reason through tool error wrappers" (2.4.5, #67098).
    #[test]
    fn permission_settlements_keep_their_reason_through_tool_error_wrappers() {
        for reason in ["Blocked by Acme's policy", "Use the docs site instead"] {
            let settlement = ToolError::with_cause(reason, ErrorCause::PermissionRejected(reason.into()));
            let mut metadata = oc_schema::Metadata::new();
            metadata.insert("kept".into(), serde_json::json!(true));
            let wrapped = settlement.clone().wrap("Unable to load skill private").with_metadata(metadata.clone());
            for failure in [settlement.clone(), wrapped] {
                let had = failure.metadata.clone();
                let settled = settle_error(failure);
                assert_eq!(settled.message, reason);
                assert_eq!(settled.cause, Some(ErrorCause::PermissionRejected(reason.into())));
                assert_eq!(settled.metadata, had);
            }
        }
        // Other failures and declines are left alone.
        let plain = ToolError::caused_by("Unable to load skill private", "missing");
        assert_eq!(settle_error(plain.clone()), plain);
        let declined = ToolError::declined();
        assert_eq!(settle_error(declined.clone()).kind, declined.kind);
    }
}
