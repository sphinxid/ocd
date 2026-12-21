//! Plugin hooks around model requests (`core/src/session/model-request.ts` `prepare`):
//! `session.context` / `session.compaction` / `session.generate` / `session.title` shape the
//! request, `session.model.request` may change the base URL and headers, and
//! `session.http.request` / `session.http.response` wrap the HTTP exchange.

use std::collections::HashMap;
use std::sync::Arc;

use oc_ai::LLMRequest;
use oc_ai::route::transport::{HttpHook, WireRequest, WireResponse};
use oc_ai::types::{GenerationOptions, SystemPart, ToolDefinition, ToolEntry};
use oc_plugin::HookError;
use oc_schema::types::ModelRef;
use serde_json::{Map, Value, json};

use crate::plugins::Plugins;

/// `GenerationOptions` field names (`GENERATION_KEYS`).
const GENERATION_KEYS: [&str; 8] = ["maxTokens", "temperature", "topP", "topK", "frequencyPenalty", "presencePenalty", "seed", "stop"];

/// What a request flow is (`SessionRequestKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Primary,
    Compaction,
    Generate,
    Title,
}

impl Kind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Kind::Primary => "primary",
            Kind::Compaction => "compaction",
            Kind::Generate => "generate",
            Kind::Title => "title",
        }
    }

    fn hook(self) -> &'static str {
        match self {
            Kind::Primary => "session.context",
            Kind::Compaction => "session.compaction",
            Kind::Generate => "session.generate",
            Kind::Title => "session.title",
        }
    }
}

/// Result of [`shape`].
#[derive(Default)]
pub struct Shaped {
    /// Advertised tool name → registered tool name, after hooks renamed or removed tools; `None`
    /// when no hook ran (every advertised name is its own).
    pub tools: Option<HashMap<String, String>>,
    /// `result` set by a title hook: the model call is skipped.
    pub result: Option<String>,
    /// `result` set by a compaction hook (`SessionCompactionResult`): the model call is skipped.
    pub compaction: Option<CompactionResult>,
    /// The `session.http.*` middleware (`StreamOptions.http`), when a plugin registered either hook.
    pub http: Option<Arc<dyn HttpHook>>,
}

/// `SessionCompactionResult`: a summary a compaction hook supplied instead of the model. `native.messages`, when set,
/// is a provider replacement window that replays instead of `summary`; `tokens` is billed as the compaction's.
#[derive(Debug, Clone, Default)]
pub struct CompactionResult {
    pub summary: String,
    pub native: Option<Map<String, Value>>,
    pub metadata: Option<Map<String, Value>>,
    pub tokens: Option<oc_schema::TokenUsage>,
}

impl CompactionResult {
    fn decode(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        Some(Self {
            summary: object.get("summary")?.as_str()?.to_string(),
            native: object.get("native").and_then(Value::as_object).cloned(),
            metadata: object.get("metadata").and_then(Value::as_object).cloned(),
            tokens: object.get("tokens").cloned().and_then(|t| serde_json::from_value(t).ok()),
        })
    }
}

impl std::fmt::Debug for Shaped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shaped").field("tools", &self.tools).field("result", &self.result).field("http", &self.http.is_some()).finish()
    }
}

/// `Model.Ref` as upstream passes it to hooks (`{id, providerID, variant?}`).
fn model_json(model: &ModelRef) -> Value {
    serde_json::to_value(model).unwrap_or(Value::Null)
}

/// Runs the flow's shaping hook on `req` (system, messages, options and, except for titles, the
/// tool definitions) and then `session.model.request`.
pub async fn shape(
    plugins: &Arc<Plugins>,
    key: &str,
    kind: Kind,
    session_id: &str,
    agent: &str,
    model: &ModelRef,
    req: &mut LLMRequest,
    preset: Option<String>,
    agent_system: Option<&str>,
) -> Result<Shaped, HookError> {
    let mut shaped = Shaped::default();
    let hook = kind.hook();
    omit_openai_output_limit(plugins, key, kind, model, req);
    // The Persistent reminders plugin's `context` / `compaction` / `generate` hooks (2.6.4): its hidden reminders go
    // out as system text, whichever model the session now runs.
    if kind != Kind::Title && plugins.builtin_enabled(key, crate::openai_persistent::PLUGIN_ID) {
        crate::openai_persistent::as_developer(&mut req.messages);
    }
    // The Claude Agent plugin's `context` / `generate` / `compaction` hooks (a provider plugin).
    if claude_agent_applies(plugins, key, &model.provider_id) {
        let entries = plugins.entries(key).unwrap_or_default();
        let output = crate::claude_agent::hooks::configured_output(&entries, &model.provider_id, &model.id);
        crate::claude_agent::hooks::shape(kind, agent_system, output, req);
    }
    default_text_verbosity(plugins, key, model, req);
    // The Copilot plugin's `compaction` hook: the request after a compaction routes Auto again.
    if kind == Kind::Compaction && model.provider_id == oc_ai::catalog::copilot::PROVIDER_ID && plugins.copilot_enabled(key) {
        plugins.copilot.compacted(key, session_id);
    }
    // The cross-session tools' `context` / `compaction` / `generate` hooks: the origin notice.
    if kind != Kind::Title && plugins.builtin_enabled(key, crate::cross_session::PLUGIN_ID) {
        crate::cross_session::notice(&mut req.messages);
    }
    // The warming plugin's `context` / `compaction` / `generate` hooks (the last `pre` plugin).
    if kind != Kind::Title && plugins.builtin_enabled(key, crate::warming::PLUGIN_ID) {
        warming_hook(plugins, key, kind, session_id, model, &req.messages);
    }
    if plugins.has_hook(key, hook, Some(&model.provider_id)) {
        let mut event = Map::new();
        event.insert("sessionID".into(), json!(session_id));
        event.insert("model".into(), model_json(model));
        if kind != Kind::Title {
            event.insert("agent".into(), json!(agent));
        }
        event.insert("system".into(), serde_json::to_value(&req.system).unwrap_or(json!([])));
        event.insert("messages".into(), serde_json::to_value(&req.messages).unwrap_or(json!([])));
        let mut options = Map::new();
        if matches!(kind, Kind::Primary | Kind::Compaction)
            && let Some(max) = req.generation.as_ref().and_then(|g| g.max_tokens)
        {
            options.insert("maxTokens".into(), json!(max));
        }
        // Options an earlier built-in hook set (`textVerbosity`).
        for (k, v) in req.provider_options.iter().flatten() {
            options.insert(k.clone(), v.clone());
        }
        event.insert("options".into(), Value::Object(options));
        // A result an internal hook already set (the Copilot utility title).
        if let Some(result) = &preset {
            event.insert("result".into(), json!(result));
        }
        let originals: Vec<ToolDefinition> = req
            .tools
            .iter()
            .filter_map(|t| match t {
                ToolEntry::Tool(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        if kind != Kind::Title {
            let tools: Map<String, Value> = originals
                .iter()
                .map(|d| (d.name.clone(), json!({ "description": d.description, "input": Value::Object(d.input_schema.clone()) })))
                .collect();
            event.insert("tools".into(), Value::Object(tools));
        }
        let out = plugins.trigger(key, hook, Value::Object(event)).await?;
        if let Some(system) = out.get("system").cloned().and_then(|v| serde_json::from_value::<Vec<SystemPart>>(v).ok()) {
            req.system = system;
        }
        // Hooks see provider metadata as `providerMetadata` (`SessionHookMessage.toHook`, 2.4.6); a hook that set
        // `native` replaces it (`fromHook`).
        if let Some(messages) = out.get("messages").cloned().map(crate::hook_message::from_hook).and_then(|v| serde_json::from_value(v).ok()) {
            req.messages = messages;
        }
        let options = out.get("options").and_then(Value::as_object).cloned().unwrap_or_default();
        let generation: Map<String, Value> = options.iter().filter(|(k, _)| GENERATION_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        let provider: Map<String, Value> = options.iter().filter(|(k, _)| !GENERATION_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        req.generation = if generation.is_empty() { None } else { serde_json::from_value::<GenerationOptions>(Value::Object(generation)).ok() };
        req.provider_options = if provider.is_empty() { None } else { Some(provider) };
        if kind != Kind::Title {
            // Match by identity first (an unchanged definition moved to a new key), then by key;
            // entries matching neither were invented by a hook and are dropped.
            let mut renames = HashMap::new();
            let mut tools = Vec::new();
            for (name, def) in out.get("tools").and_then(Value::as_object).cloned().unwrap_or_default() {
                let description = def.get("description").and_then(Value::as_str).unwrap_or_default().to_string();
                let input = def.get("input").cloned().unwrap_or(json!({}));
                let moved = originals.iter().find(|o| {
                    o.name != name && o.description == description && Value::Object(o.input_schema.clone()) == input && !out["tools"].as_object().is_some_and(|t| t.contains_key(&o.name))
                });
                let Some(original) = moved.or_else(|| originals.iter().find(|o| o.name == name)) else { continue };
                renames.insert(name.clone(), original.name.clone());
                let mut definition = original.clone();
                definition.name = name;
                definition.description = description;
                definition.input_schema = input.as_object().cloned().unwrap_or_default();
                tools.push(ToolEntry::Tool(definition));
            }
            // Keep provider-native entries (namespaces) as they were.
            tools.extend(req.tools.iter().filter(|t| !matches!(t, ToolEntry::Tool(_))).cloned());
            req.tools = tools;
            shaped.tools = Some(renames);
        }
        match kind {
            Kind::Title => shaped.result = out.get("result").and_then(Value::as_str).map(String::from),
            Kind::Compaction => shaped.compaction = out.get("result").and_then(CompactionResult::decode),
            _ => {}
        }
    } else if kind == Kind::Title {
        shaped.result = preset;
    }
    // With full Code Mode and `execute` offered (after the hooks, under its real name), the system prompt's parallel
    // tool line becomes the Code Mode batching line (2.6.4, #69826).
    if plugins.entries(key).is_some_and(|entries| crate::runner::full_codemode(&entries)) && offers_execute(&req.tools, shaped.tools.as_ref()) {
        replace_codemode_parallel(&mut req.system);
    }
    // Strip the stored metadata hooks could read, so it never reaches the provider (#63590).
    crate::lower::strip_metadata(&mut req.messages);
    model_request(plugins, key, kind, session_id, agent, model, req).await?;
    shaped.http = http_hooks(plugins, key, kind, session_id, agent, model);
    Ok(shaped)
}

/// `SessionSystemPrompt.PARALLEL_TOOLS_LINE`: the system prompt's line on parallel tool calls.
pub const PARALLEL_TOOLS_LINE: &str = "- Run independent tool calls in parallel. They run at the same time, so they can't depend on each other.";

/// `SessionSystemPrompt.CODEMODE_PARALLEL_LINE`, which replaces [`PARALLEL_TOOLS_LINE`] in full Code Mode (#69826).
pub const CODEMODE_PARALLEL_LINE: &str = concat!(
    "- In Code Mode, every call is a full model turn, so don't spend one on a single read, search, or shell command. Batch everything a decision needs into one script: run independent calls concurrently with `Promise.allSettled` (one failure won't cancel the rest), and run dependent steps sequentially in the same script. Start a new call only when the next step depends on inspecting the result first:\n",
    "  ```js\n",
    "  const [first, second] = await Promise.allSettled([readOneThing(), searchAnother()])\n",
    "  ```"
);

/// Whether the request offers `execute`: a tool whose real name (before a hook's rename) is `execute`.
fn offers_execute(tools: &[ToolEntry], renames: Option<&HashMap<String, String>>) -> bool {
    tools.iter().any(|tool| match tool {
        ToolEntry::Tool(definition) => {
            renames.and_then(|renames| renames.get(&definition.name)).unwrap_or(&definition.name) == oc_codemode::execute_tool::NAME
        }
        _ => false,
    })
}

/// `replaceCodeModeParallel`: the first occurrence of [`PARALLEL_TOOLS_LINE`] in the first system part only (the
/// provider prompt, as any hook left it), not in later parts such as instructions.
pub fn replace_codemode_parallel(system: &mut [SystemPart]) {
    if let Some(first) = system.first_mut()
        && first.text.contains(PARALLEL_TOOLS_LINE)
    {
        first.text = first.text.replacen(PARALLEL_TOOLS_LINE, CODEMODE_PARALLEL_LINE, 1);
    }
}

/// `WarmingPlugin`'s hook: subagent sessions are never warmed; otherwise the request (re)schedules, stops or leaves
/// the session's warming by the request model's `settings.cache` (`model.list()`'s provider settings overlaid by the
/// model's; a model the catalog doesn't list has none) and the location's top-level `warming`.
fn warming_hook(plugins: &Arc<Plugins>, key: &str, kind: Kind, session_id: &str, model: &ModelRef, messages: &[oc_ai::types::Message]) {
    let Ok(Some(session)) = plugins.db().session_get(session_id) else { return };
    let cache = plugins.catalog(key).and_then(|catalog| {
        let info = catalog.available_models().into_iter().find(|m| m.provider_id == model.provider_id && m.id == model.id)?;
        let provider = catalog.provider(&model.provider_id).and_then(|p| p.settings.as_ref());
        let settings = oc_ai::catalog::types::merge_overlay(
            oc_ai::catalog::types::model_settings(provider).as_ref(),
            oc_ai::catalog::types::model_settings(info.settings.as_ref()).as_ref(),
        )?;
        settings.get("cache")?.as_object().cloned()
    });
    let global = plugins.entries(key).and_then(|entries| oc_config::fold::warming(&entries).cloned());
    plugins.warming.hook(crate::warming::Hook {
        key: key.to_string(),
        session_id: session_id.to_string(),
        tracked: kind != Kind::Generate,
        child: session.parent_id.is_some(),
        cache,
        global,
        model: format!("{}/{}", model.provider_id, model.id),
        text: crate::warming::last_text(messages).map(String::from),
    });
}

/// The OpenAI plugin's `session.context` / `session.compaction` hooks (openai.ts): provider `openai`
/// requests carry no output limit. The ChatGPT backend rejects one, and OpenAI counts one against
/// rate limits. Built-in plugins run before plugin hooks.
fn omit_openai_output_limit(plugins: &Arc<Plugins>, key: &str, kind: Kind, model: &ModelRef, req: &mut LLMRequest) {
    if !matches!(kind, Kind::Primary | Kind::Compaction)
        || model.provider_id != oc_ai::catalog::openai::PROVIDER_ID
        || !plugins.builtin_enabled(key, oc_ai::catalog::openai::OPENAI_PLUGIN_ID)
    {
        return;
    }
    if let Some(generation) = req.generation.as_mut() {
        generation.max_tokens = None;
        if generation.is_empty() {
            req.generation = None;
        }
    }
}

/// The verbosity plugin's `session.context` / `session.compaction` / `session.generate` /
/// `session.title` hook (verbosity.ts): known OpenAI Responses models default to
/// `textVerbosity: "low"`.
fn default_text_verbosity(plugins: &Arc<Plugins>, key: &str, model: &ModelRef, req: &mut LLMRequest) {
    if req.provider_options.as_ref().is_some_and(|o| o.get("textVerbosity").is_some_and(|v| !v.is_null()))
        || !plugins.builtin_enabled(key, crate::verbosity::PLUGIN_ID)
    {
        return;
    }
    let Some(catalog) = plugins.catalog(key) else { return };
    let Some(info) = catalog.model(&model.provider_id, &model.id) else { return };
    if crate::verbosity::defaults_to_low(info, model.variant.as_deref()) {
        req.provider_options.get_or_insert_default().insert("textVerbosity".into(), json!("low"));
    }
}

/// The OpenAI and ChatGPT plugins' `session.model.request` hooks for the location's sign-in.
fn openai_model_request(plugins: &Arc<Plugins>, key: &str, session_id: &str, model: &ModelRef, req: &mut LLMRequest) {
    use oc_ai::catalog::openai::{self, SignIn};
    if model.provider_id != openai::PROVIDER_ID {
        return;
    }
    let sign_in = plugins.openai.get(key);
    let chatgpt = matches!(sign_in, SignIn::TokenSharing { .. }) && plugins.builtin_enabled(key, openai::CHATGPT_PLUGIN_ID);
    let codex = matches!(sign_in, SignIn::Codex { .. }) && plugins.builtin_enabled(key, openai::OPENAI_PLUGIN_ID);
    if !chatgpt && !codex {
        return;
    }
    let mut http = req.http.clone().unwrap_or_default();
    let mut headers = http.headers.clone().unwrap_or_default();
    // `SessionAffinity.get(session)`: the request was assembled with it as `x-session-affinity`.
    let affinity = headers.get("x-session-affinity").cloned().unwrap_or_else(|| session_id.to_string());
    if chatgpt {
        openai::token_sharing_model_request(&mut headers, session_id, &affinity);
    }
    if codex {
        let base_url = req.model.route.endpoint.base_url.clone();
        if let Some(next) = openai::codex_model_request(base_url.as_deref(), &mut headers, &affinity)
            && Some(&next) != base_url.as_ref()
        {
            let mut route = (*req.model.route).clone();
            route.endpoint.base_url = Some(next);
            req.model.route = Arc::new(route);
        }
    }
    http.headers = Some(headers);
    req.http = Some(http);
}

/// Whether the built-in Claude Agent plugin's hooks run for the provider.
fn claude_agent_applies(plugins: &Arc<Plugins>, key: &str, provider_id: &str) -> bool {
    provider_id == crate::claude_agent::PROVIDER_ID && plugins.builtin_enabled(key, crate::claude_agent::PLUGIN_ID)
}

/// Whether a `session.retry` hook runs for the model: a plugin registered one, or the ChatGPT or
/// Claude Agent plugin's built-in hook applies.
pub fn has_retry_hook(plugins: &Arc<Plugins>, key: &str, provider_id: &str) -> bool {
    plugins.has_hook(key, "session.retry", Some(provider_id))
        || chatgpt_retry_applies(plugins, key, provider_id)
        || claude_agent_applies(plugins, key, provider_id)
        || plugins.google_ai_plan_hooks(key, provider_id)
}

fn chatgpt_retry_applies(plugins: &Arc<Plugins>, key: &str, provider_id: &str) -> bool {
    use oc_ai::catalog::openai;
    provider_id == openai::PROVIDER_ID
        && matches!(plugins.openai.get(key), openai::SignIn::TokenSharing { .. })
        && plugins.builtin_enabled(key, openai::CHATGPT_PLUGIN_ID)
}

/// `session.http.request` / `session.http.response` around every HTTP request of the call
/// (`model-request.ts` `hasHttpHooks` → `options.http`). `None` when no plugin registered either.
pub fn http_hooks(plugins: &Arc<Plugins>, key: &str, kind: Kind, session_id: &str, agent: &str, model: &ModelRef) -> Option<Arc<dyn HttpHook>> {
    let request = plugins.has_hook(key, "session.http.request", Some(&model.provider_id));
    let response = plugins.has_hook(key, "session.http.response", Some(&model.provider_id));
    // The built-in Copilot plugin registers `http.request` for its provider, the Azure plugin for `azure`.
    let copilot = (model.provider_id == oc_ai::catalog::copilot::PROVIDER_ID && plugins.copilot_enabled(key))
        .then(|| crate::copilot::user_agent(plugins.version()));
    let azure = plugins.azure_hooks(key, &model.provider_id).then(|| crate::copilot::user_agent(plugins.version()));
    // The Google AI plan plugin's `http.request` and `http.response` for its provider.
    let google_ai_plan = plugins.google_ai_plan_hooks(key, &model.provider_id).then(|| plugins.version().to_string());
    // The OpenCode Console plugin's `http.response` for its providers while signed in (2.6.4: a Go-active refusal).
    let console = plugins.console_hooks(key, &model.provider_id);
    // The Kong AI Gateway plugin's `http.request` and `http.response` for its provider (2.6.4).
    let kong = model.provider_id == crate::kong::PROVIDER_ID && plugins.builtin_enabled(key, crate::kong::PLUGIN_ID);
    // The Portkey plugin's `http.request` and the Bifrost plugin's `http.request` and `http.response`, while each runs
    // with its flag on (2.6.4).
    let portkey = model.provider_id == crate::portkey::PROVIDER_ID
        && plugins.builtin_enabled(key, crate::portkey::PLUGIN_ID)
        && crate::portkey::running(&plugins.portkey, key);
    let bifrost = model.provider_id == crate::bifrost::PROVIDER_ID
        && plugins.builtin_enabled(key, crate::bifrost::PLUGIN_ID)
        && crate::bifrost::running(&plugins.bifrost, key);
    if !request && !response && copilot.is_none() && azure.is_none() && google_ai_plan.is_none() && !console && !kong && !portkey && !bifrost {
        return None;
    }
    let mut scope = Map::new();
    scope.insert("sessionID".into(), json!(session_id));
    scope.insert("agent".into(), json!(agent));
    scope.insert("model".into(), model_json(model));
    scope.insert("kind".into(), json!(kind.as_str()));
    Some(Arc::new(PluginHttp {
        plugins: plugins.clone(),
        key: key.to_string(),
        scope,
        request,
        response,
        copilot,
        azure,
        google_ai_plan,
        console,
        kong,
        portkey,
        bifrost,
    }))
}

struct PluginHttp {
    plugins: Arc<Plugins>,
    key: String,
    scope: Map<String, Value>,
    request: bool,
    response: bool,
    /// The Copilot hook's user agent, when the built-in hook applies.
    copilot: Option<String>,
    /// The Azure Entra hook's user agent, when the built-in hook applies.
    azure: Option<String>,
    /// The server version, when the Google AI plan hooks apply.
    google_ai_plan: Option<String>,
    /// The OpenCode Console hook applies.
    console: bool,
    /// The Kong AI Gateway hooks apply.
    kong: bool,
    /// The Portkey hook applies.
    portkey: bool,
    /// The Bifrost hooks apply.
    bifrost: bool,
}

fn headers_json(headers: &indexmap::IndexMap<String, String>) -> Value {
    Value::Object(headers.iter().map(|(k, v)| (k.clone(), json!(v))).collect())
}

fn headers_of(value: Option<&Value>) -> indexmap::IndexMap<String, String> {
    value
        .and_then(Value::as_object)
        .map(|o| o.iter().filter_map(|(k, v)| Some((k.to_ascii_lowercase(), v.as_str()?.to_string()))).collect())
        .unwrap_or_default()
}

fn request_json(request: &WireRequest) -> Value {
    json!({ "url": request.url, "method": request.method, "headers": headers_json(&request.headers), "body": request.body })
}

#[async_trait::async_trait]
impl HttpHook for PluginHttp {
    async fn request(&self, request: WireRequest) -> Result<WireRequest, String> {
        self.request_or_answer(request).await.map(|(request, _)| request)
    }

    async fn request_or_answer(&self, mut request: WireRequest) -> Result<(WireRequest, Option<WireResponse>), String> {
        if let Some(user_agent) = &self.copilot {
            crate::copilot::http_request(&mut request, user_agent);
        }
        if let Some(user_agent) = &self.azure
            && let Some(authorization) = self.plugins.azure.bearer(&self.key, &request.url).await?
        {
            crate::azure::apply(&mut request.headers, &authorization, user_agent);
        }
        if let Some(version) = &self.google_ai_plan {
            oc_ai::credentials::flows::google_ai_plan::rewrite_request(&mut request, version);
        }
        if self.kong {
            crate::kong::http_request(&self.plugins.kong, &self.key, &mut request).await;
        }
        if self.portkey {
            crate::portkey::http_request(&mut request);
        }
        if self.bifrost {
            crate::bifrost::http_request(&self.plugins.bifrost, &self.key, &mut request).await;
        }
        if !self.request {
            return Ok((request, None));
        }
        let mut event = self.scope.clone();
        event.insert("request".into(), request_json(&request));
        let out = self.plugins.trigger(&self.key, "session.http.request", Value::Object(event)).await.map_err(|e| e.to_string())?;
        // `response` (2.4.5, #67635): a hook may answer the request itself, and then nothing is sent.
        let answer = out.get("response").and_then(Value::as_object).map(|response| WireResponse {
            status: response.get("status").and_then(Value::as_u64).map(|s| s as u16).unwrap_or(200),
            status_text: response.get("statusText").and_then(Value::as_str).map(String::from).unwrap_or_default(),
            headers: headers_of(response.get("headers")),
            body: response.get("body").and_then(Value::as_str).map(String::from),
        });
        let Some(next) = out.get("request").and_then(Value::as_object) else { return Ok((request, answer)) };
        let request = WireRequest {
            url: next.get("url").and_then(Value::as_str).map(String::from).unwrap_or(request.url),
            method: next.get("method").and_then(Value::as_str).map(String::from).unwrap_or(request.method),
            headers: headers_of(next.get("headers")),
            body: next.get("body").and_then(Value::as_str).map(String::from),
        };
        Ok((request, answer))
    }

    async fn response(&self, request: &WireRequest, response: WireResponse) -> Result<WireResponse, String> {
        let response = match self.google_ai_plan.is_some().then(|| oc_ai::credentials::flows::google_ai_plan::rewrite_response(&response)) {
            Some(Some(rewritten)) => rewritten,
            _ => response,
        };
        // Refresh now even when the poll cached a config moments ago: this refusal can arrive before the purchase's
        // config did. The response itself is left as it is.
        if self.console && go_active_refusal_of(&response) {
            self.plugins.go_refusal(&self.key).await;
        }
        let response = match self.kong.then(|| crate::kong::http_response(&response)).flatten() {
            Some(rewritten) => rewritten,
            None => response,
        };
        let response = match self.bifrost.then(|| crate::bifrost::http_response(&response)).flatten() {
            Some(rewritten) => rewritten,
            None => response,
        };
        if !self.response {
            return Ok(response);
        }
        let mut event = self.scope.clone();
        event.insert("request".into(), request_json(request));
        event.insert(
            "response".into(),
            json!({
                "status": response.status,
                "statusText": response.status_text,
                "headers": headers_json(&response.headers),
                "body": response.body,
            }),
        );
        let out = self.plugins.trigger(&self.key, "session.http.response", Value::Object(event)).await.map_err(|e| e.to_string())?;
        let Some(next) = out.get("response").and_then(Value::as_object) else { return Ok(response) };
        Ok(WireResponse {
            status: next.get("status").and_then(Value::as_u64).map(|s| s as u16).unwrap_or(response.status),
            status_text: next.get("statusText").and_then(Value::as_str).map(String::from).unwrap_or(response.status_text),
            headers: headers_of(next.get("headers")),
            body: next.get("body").and_then(Value::as_str).map(String::from),
        })
    }

    fn wants_response(&self) -> bool {
        self.response
    }

    fn wants_response_for(&self, status: u16) -> bool {
        self.response
            || (self.google_ai_plan.is_some() && oc_ai::credentials::flows::google_ai_plan::rewrites(status))
            || (self.console && status == 429)
            || (self.kong && crate::kong::rewrites(status))
            || (self.bifrost && crate::bifrost::rewrites(status))
    }
}

/// A free-limit refusal that names OpenCode Go.
fn go_active_refusal_of(response: &WireResponse) -> bool {
    crate::console_config::go_active_refusal(response.status, response.body.as_deref())
}

const WS_HOOKS: [&str; 3] = ["session.experimental.ws.handshake", "session.experimental.ws.send", "session.experimental.ws.receive"];

/// `experimental.ws.handshake` / `experimental.ws.send` / `experimental.ws.receive` around the
/// session's Responses WebSocket (the `SessionModelTransport` interceptor of `model-request.ts`).
/// `None` when no plugin registered any of them.
pub fn ws_hooks(
    plugins: &Arc<Plugins>,
    key: &str,
    kind: Kind,
    session_id: &str,
    agent: &str,
    model: &ModelRef,
) -> Option<Arc<dyn crate::model_transport::Interceptor>> {
    let has = WS_HOOKS.map(|name| plugins.has_hook(key, name, Some(&model.provider_id)));
    // The built-in Azure plugin registers `experimental.ws.handshake` for its provider.
    let azure = plugins.azure_hooks(key, &model.provider_id).then(|| crate::copilot::user_agent(plugins.version()));
    if !has.iter().any(|h| *h) && azure.is_none() {
        return None;
    }
    let mut scope = Map::new();
    scope.insert("sessionID".into(), json!(session_id));
    scope.insert("agent".into(), json!(agent));
    scope.insert("model".into(), model_json(model));
    scope.insert("kind".into(), json!(kind.as_str()));
    Some(Arc::new(PluginWs { plugins: plugins.clone(), key: key.to_string(), scope, has, azure }))
}

struct PluginWs {
    plugins: Arc<Plugins>,
    key: String,
    scope: Map<String, Value>,
    has: [bool; 3],
    /// The Azure Entra hook's user agent, when the built-in hook applies.
    azure: Option<String>,
}

impl PluginWs {
    async fn frame(&self, index: usize, frame: String) -> Result<String, String> {
        if !self.has[index] {
            return Ok(frame);
        }
        let mut event = self.scope.clone();
        event.insert("frame".into(), json!(frame));
        let out = self.plugins.trigger(&self.key, WS_HOOKS[index], Value::Object(event)).await.map_err(|e| e.to_string())?;
        Ok(out.get("frame").and_then(Value::as_str).map(String::from).unwrap_or(frame))
    }
}

#[async_trait::async_trait]
impl crate::model_transport::Interceptor for PluginWs {
    async fn handshake(&self, url: String, mut headers: oc_ai::route::Headers) -> Result<(String, oc_ai::route::Headers), String> {
        if let Some(user_agent) = &self.azure
            && let Some(authorization) = self.plugins.azure.bearer(&self.key, &url).await?
        {
            crate::azure::apply(&mut headers, &authorization, user_agent);
        }
        if !self.has[0] {
            return Ok((url, headers));
        }
        let mut event = self.scope.clone();
        event.insert("url".into(), json!(url));
        event.insert("headers".into(), headers_json(&headers));
        let out = self.plugins.trigger(&self.key, WS_HOOKS[0], Value::Object(event)).await.map_err(|e| e.to_string())?;
        let url = out.get("url").and_then(Value::as_str).map(String::from).unwrap_or(url);
        Ok((url, headers_of(out.get("headers"))))
    }

    async fn send(&self, frame: String) -> Result<String, String> {
        self.frame(1, frame).await
    }

    async fn receive(&self, frame: String) -> Result<String, String> {
        self.frame(2, frame).await
    }
}

/// `hooks.trigger("session", "experimental.model.resolve", {sessionID, agent, kind, model})`: runs whenever a
/// session resolves the model for a request. The built-in Copilot plugin's hook routes Copilot Auto; plugin hooks
/// run after it. Returns the model the request uses.
pub async fn resolve_model(plugins: &Arc<Plugins>, key: &str, session_id: &str, agent: &str, kind: Kind, model: &ModelRef) -> Result<ModelRef, HookError> {
    let mut model = model.clone();
    if model.provider_id == oc_ai::catalog::copilot::PROVIDER_ID && plugins.copilot_enabled(key) {
        let prompt = || last_prompt(plugins, session_id);
        // A tier the account lacks, or Auto with nothing to route to, fails the request (upstream: a defect).
        if let Some(routed) = plugins.copilot.resolve(key, session_id, kind, &model, prompt).await.map_err(HookError::Failed)? {
            model = routed;
        }
    }
    if !plugins.has_hook(key, "session.experimental.model.resolve", Some(&model.provider_id)) {
        return Ok(model);
    }
    let mut reference = Map::new();
    reference.insert("providerID".into(), json!(model.provider_id));
    reference.insert("id".into(), json!(model.id));
    if let Some(variant) = &model.variant {
        reference.insert("variant".into(), json!(variant));
    }
    let event = json!({ "sessionID": session_id, "agent": agent, "kind": kind.as_str(), "model": Value::Object(reference) });
    let out = plugins.trigger(key, "session.experimental.model.resolve", event).await?;
    Ok(out.get("model").cloned().and_then(|m| serde_json::from_value::<ModelRef>(m).ok()).unwrap_or(model))
}

/// The session context's last user message (`ctx.session.context`): its text and whether a file is an image.
fn last_prompt(plugins: &Arc<Plugins>, session_id: &str) -> (String, bool) {
    let entries = crate::history::entries(plugins.db(), session_id, crate::history::Boundary::Latest).unwrap_or_default();
    entries
        .iter()
        .rev()
        .find_map(|(_, message)| match message {
            oc_schema::message::Message::User { text, files, .. } => {
                Some((text.clone(), files.iter().flatten().any(|f| f.mime.starts_with("image/"))))
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// `session.model.request`: the hook may change the base URL and the headers.
pub async fn model_request(
    plugins: &Arc<Plugins>,
    key: &str,
    kind: Kind,
    session_id: &str,
    agent: &str,
    model: &ModelRef,
    req: &mut LLMRequest,
) -> Result<(), HookError> {
    if model.provider_id == oc_ai::catalog::copilot::PROVIDER_ID && plugins.copilot_enabled(key) {
        let mut http = req.http.clone().unwrap_or_default();
        let mut headers = http.headers.clone().unwrap_or_default();
        let token = plugins.copilot.session_token(key, session_id, &model.id);
        crate::copilot::model_request_headers(&mut headers, kind, session_id, token);
        http.headers = Some(headers);
        req.http = Some(http);
    }
    openai_model_request(plugins, key, session_id, model, req);
    if claude_agent_applies(plugins, key, &model.provider_id) {
        let fork = if kind == Kind::Primary { plugins.db().session_get(session_id).ok().flatten().and_then(|s| s.fork).map(|f| f.session_id) } else { None };
        crate::claude_agent::hooks::model_request(kind, fork.as_deref(), req);
    }
    if !plugins.has_hook(key, "session.model.request", Some(&model.provider_id)) {
        return Ok(());
    }
    let base_url = req.model.route.endpoint.base_url.clone();
    let headers = req.http.as_ref().and_then(|h| h.headers.clone()).unwrap_or_default();
    let mut event = json!({
        "sessionID": session_id,
        "agent": agent,
        "model": model_json(model),
        "kind": kind.as_str(),
        "headers": headers,
    });
    if let Some(url) = &base_url {
        event["baseURL"] = json!(url);
    }
    let out = plugins.trigger(key, "session.model.request", event).await?;
    let next_url = out.get("baseURL").and_then(Value::as_str).map(String::from);
    if next_url.is_some() && next_url != base_url {
        let mut route = (*req.model.route).clone();
        route.endpoint.base_url = next_url;
        req.model.route = Arc::new(route);
    }
    let headers: indexmap::IndexMap<String, String> = out
        .get("headers")
        .and_then(Value::as_object)
        .map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
        .unwrap_or_default();
    let mut http = req.http.clone().unwrap_or_default();
    http.headers = if headers.is_empty() { None } else { Some(headers) };
    req.http = Some(http);
    Ok(())
}

/// `session.retry`: may override the retry decision (`{retry: false}` stops retrying).
pub async fn retry(
    plugins: &Arc<Plugins>,
    key: &str,
    session_id: &str,
    agent: &str,
    model: &ModelRef,
    error: &oc_schema::types::SessionError,
    attempt: u32,
    decision: Value,
) -> Value {
    // The ChatGPT plugin's hook (chatgpt.ts): token-sharing failures that will not clear by
    // themselves stop retrying.
    let mut decision = decision;
    if chatgpt_retry_applies(plugins, key, &model.provider_id)
        && oc_ai::catalog::openai::token_sharing_forbids_retry(error.response.as_ref().map(|r| r.body.as_str()))
    {
        decision = json!({ "retry": false });
    }
    // The Claude Agent plugin's hook: Claude Code already retries API failures. Replaying the whole turn here also
    // retries permanent billing errors.
    if claude_agent_applies(plugins, key, &model.provider_id) {
        decision = json!({ "retry": false });
    }
    if plugins.google_ai_plan_hooks(key, &model.provider_id) {
        decision = plugins.google_ai_plan.retry(key, error.status, attempt, decision).await;
    }
    if !plugins.has_hook(key, "session.retry", Some(&model.provider_id)) {
        return decision;
    }
    let event = json!({
        "sessionID": session_id,
        "agent": agent,
        "model": model_json(model),
        "error": error,
        "attempt": attempt,
        "decision": decision,
    });
    match plugins.trigger(key, "session.retry", event).await {
        Ok(out) => out.get("decision").cloned().unwrap_or(decision),
        Err(error) => {
            tracing::error!(%error, "session.retry hook failed");
            decision
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(name: &str) -> ToolEntry {
        ToolEntry::Tool(ToolDefinition::new(name, name, json!({ "type": "object" })))
    }

    /// session-model-request-hooks.test.ts "replaces only the parallel line when full_codemode is on and execute is
    /// offered": later system parts (instructions) are untouched.
    #[test]
    fn replaces_only_the_first_parts_parallel_line() {
        let base = crate::prompt::render(crate::prompt::SYSTEM, &["execute", "subagent"]);
        assert!(base.contains(PARALLEL_TOOLS_LINE));
        let note = format!("Instructions note: {PARALLEL_TOOLS_LINE}");
        let mut system = vec![SystemPart::text(base.clone()), SystemPart::text(note.clone())];
        replace_codemode_parallel(&mut system);
        assert!(system[0].text.contains(CODEMODE_PARALLEL_LINE));
        assert!(!system[0].text.contains(PARALLEL_TOOLS_LINE));
        assert_eq!(system[0].text.replace(CODEMODE_PARALLEL_LINE, PARALLEL_TOOLS_LINE), base);
        assert_eq!(system[1].text, note);
    }

    /// "applies the replacement after <family> prompt hook rewrites system[0]": every model family's prompt, whether it
    /// replaces the default prompt or is appended to it, has the line replaced once.
    #[test]
    fn applies_after_every_model_family_prompt() {
        for model in ["gpt-5", "gpt-6.2", "gpt-astra", "claude-sonnet", "muse-1", "kimi-k2"] {
            let identity = crate::prompt::ModelIdentity { id: model, name: model, provider_id: "test", family: None };
            let base = crate::prompt::optimize(crate::prompt::render(crate::prompt::SYSTEM, &["execute"]), &identity, &["execute"]);
            let mut system = vec![SystemPart::text(base.clone())];
            replace_codemode_parallel(&mut system);
            assert!(system[0].text.contains(CODEMODE_PARALLEL_LINE), "{model}");
            assert_eq!(system[0].text.replacen(CODEMODE_PARALLEL_LINE, PARALLEL_TOOLS_LINE, 1), base, "{model}");
        }
    }

    /// "keeps the original line when execute is not offered or removed by a hook": the tool counts under its real
    /// name, so a hook's rename keeps it and a removal drops it.
    #[test]
    fn execute_counts_under_its_real_name() {
        assert!(!offers_execute(&[definition("read"), definition("shell")], None));
        assert!(offers_execute(&[definition("read"), definition("execute")], None));
        let renames: HashMap<String, String> =
            [("run_code".to_string(), "execute".to_string()), ("subagent".to_string(), "subagent".to_string())].into();
        assert!(offers_execute(&[definition("run_code"), definition("subagent")], Some(&renames)));
        let removed: HashMap<String, String> = [("subagent".to_string(), "subagent".to_string())].into();
        assert!(!offers_execute(&[definition("subagent")], Some(&removed)));
    }
}
