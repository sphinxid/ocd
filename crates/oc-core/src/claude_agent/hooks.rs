//! The plugin's session hooks for provider `claude-agent` (`session.ts`, `instructions.ts`), applied
//! natively before external plugin hooks (upstream registers them as internal hooks, scoped to the
//! provider, ahead of the identity and tool-guidance hooks):
//!
//! - `model.request`: the request kind header, and for a forked session's primary request its source.
//! - `context` / `compaction`: no `maxTokens` unless config sets the model's `limit.output` (Claude picks its own
//!   budget; 2.6.4 #71162), and for `context` failed tool results flagged in
//!   `providerMetadata["claude-agent"]` (`toolError`, `toolAborted`) before the AI SDK lowering
//!   flattens them to text.
//! - `context` / `generate` / `compaction`: the agent's role and the rendered instructions (minus the
//!   date and environment, which Claude Code writes itself) as provider options.
//! - `retry`: never; Claude Code already retries API failures.

use oc_ai::LLMRequest;
use oc_ai::types::{ContentPart, ToolResultValue};
use serde_json::{Value, json};

use super::bridge::{AGENT_OPTION, FORK_HEADER, INSTRUCTIONS_OPTION, KIND_HEADER};
use crate::plugin_request::Kind;

/// Claude Code writes its own date and environment, so OpenCode's would repeat them.
const SUPPLIED_BY_CLAUDE: [&str; 2] = ["core/date", "core/environment"];

/// The `{experimental: {instructions: [{key, text}]}}` system-part metadata.
fn decode_instructions(metadata: Option<&serde_json::Map<String, Value>>) -> Option<Vec<(String, String)>> {
    let items = metadata?.get("experimental")?.as_object()?.get("instructions")?.as_array()?;
    items
        .iter()
        .map(|item| {
            let key = item.get("key")?.as_str()?.to_string();
            let text = item.get("text")?.as_str()?.to_string();
            Some((key, text))
        })
        .collect()
}

/// `instructions(system)`: the first part is OpenCode's own prompt, which Claude Code's prompt replaces.
pub fn instructions(system: &[oc_ai::types::SystemPart]) -> String {
    let mut texts: Vec<String> = vec![];
    for part in system.iter().skip(1) {
        match decode_instructions(part.metadata.as_ref()) {
            Some(sources) => texts.extend(sources.into_iter().filter(|(k, _)| !SUPPLIED_BY_CLAUDE.contains(&k.as_str())).map(|(_, t)| t)),
            None => {
                // ocd lays out the identity and tool-guidance parts before plugin hooks run; upstream adds them
                // after this hook, so they are not part of the instructions.
                if part.text.starts_with("# Your Model\n") || crate::prompt::is_session_move_guidance(&part.text) {
                    continue;
                }
                texts.push(part.text.clone());
            }
        }
    }
    texts.join("\n\n")
}

/// The output limit config sets for the model (`providers.<provider>.models.<model>.limit.output`), the last document
/// that sets one winning; 0 when none does.
pub fn configured_output(entries: &[oc_config::schema::Entry], provider: &str, model: &str) -> i64 {
    let mut output = 0;
    for entry in entries {
        let oc_config::schema::Entry::Document { info, .. } = entry else { continue };
        let configured = info
            .providers
            .as_ref()
            .and_then(|p| p.get(provider))
            .and_then(|p| p.models.as_ref())
            .and_then(|m| m.get(model))
            .and_then(|m| m.limit.as_ref())
            .and_then(|l| l.output);
        output = configured.unwrap_or(output);
    }
    output
}

/// The `context`, `generate` and `compaction` hooks. `configured_output` is the model's configured output limit
/// ([`configured_output`]).
pub fn shape(kind: Kind, agent_system: Option<&str>, configured_output: i64, req: &mut LLMRequest) {
    if kind == Kind::Title {
        return;
    }
    // Let Claude choose its normal output budget, for chat and compaction alike. The fallback and an explicit limit can
    // both be 32k, so the fitted budget stays only for a configured limit (2.6.4 #71162).
    if matches!(kind, Kind::Primary | Kind::Compaction)
        && configured_output <= 0
        && let Some(generation) = req.generation.as_mut()
    {
        generation.max_tokens = None;
        if generation.is_empty() {
            req.generation = None;
        }
    }
    if kind == Kind::Primary {
        // Preserve tool error status before the AI SDK bridge flattens error results to plain text.
        for message in req.messages.iter_mut() {
            for part in message.content.iter_mut() {
                let ContentPart::ToolResult(result) = part else { continue };
                let ToolResultValue::Error(value) = &result.result else { continue };
                let aborted = value.get("error").and_then(|e| e.get("type")).and_then(Value::as_str) == Some("aborted");
                let mut metadata = result.provider_metadata.clone().unwrap_or_default();
                let mut flags = metadata.get(super::PROVIDER_ID).and_then(Value::as_object).cloned().unwrap_or_default();
                flags.insert("toolError".into(), json!(true));
                flags.insert("toolAborted".into(), json!(aborted));
                metadata.insert(super::PROVIDER_ID.into(), Value::Object(flags));
                result.provider_metadata = Some(metadata);
            }
        }
    }
    // Read the role from the resolved agent, not by guessing which prompt text is a built-in.
    let options = req.provider_options.get_or_insert_default();
    options.insert(AGENT_OPTION.into(), json!(agent_system.unwrap_or_default()));
    options.insert(INSTRUCTIONS_OPTION.into(), json!(instructions(&req.system)));
}

/// The `model.request` hook: the request kind and, for a forked session's primary request, its source.
pub fn model_request(kind: Kind, fork_source: Option<&str>, req: &mut LLMRequest) {
    let mut http = req.http.clone().unwrap_or_default();
    let mut headers = http.headers.clone().unwrap_or_default();
    headers.insert(KIND_HEADER.into(), kind.as_str().into());
    if kind == Kind::Primary
        && let Some(source) = fork_source
    {
        headers.insert(FORK_HEADER.into(), source.into());
    }
    http.headers = Some(headers);
    req.http = Some(http);
}

#[cfg(test)]
mod tests {
    use super::*;
    use oc_ai::types::SystemPart;

    #[test]
    fn instructions_skip_claude_supplied_sources() {
        let mut keyed = SystemPart::text("AGENTS\n\nDATE");
        keyed.metadata = Some(
            json!({ "experimental": { "instructions": [{ "key": "file/AGENTS.md", "text": "AGENTS" }, { "key": "core/date", "text": "DATE" }, { "key": "core/environment", "text": "ENV" }] } })
                .as_object()
                .cloned()
                .unwrap(),
        );
        let system = vec![
            SystemPart::text("You are OpenCode"),
            SystemPart::text("# Your Model\n- Name: Opus"),
            keyed,
            SystemPart::text(crate::prompt::SESSION_MOVE_GUIDANCE),
            SystemPart::text("Plugin note"),
        ];
        assert_eq!(instructions(&system), "AGENTS\n\nPlugin note");
    }

    fn request(max_tokens: f64) -> LLMRequest {
        let settings = json!({"baseURL": "http://127.0.0.1:1/v1", "apiKey": "k"});
        let lm = oc_ai::providers::language_model("openai-compatible", "m1", settings.as_object().unwrap()).unwrap();
        let mut req = LLMRequest::new(lm);
        req.generation = Some(oc_ai::types::GenerationOptions { max_tokens: Some(max_tokens), ..Default::default() });
        req
    }

    /// plugin.test.ts (2.6.4, #71162): without a configured output limit, chat and compaction both let the agent CLI
    /// pick its budget; a configured one is kept for both, even when it matches the 32k fallback.
    #[test]
    fn keeps_max_tokens_only_for_a_configured_output_limit() {
        for kind in [Kind::Primary, Kind::Compaction] {
            let mut req = request(32_000.0);
            shape(kind, None, 0, &mut req);
            assert!(req.generation.is_none(), "{kind:?}");
            let mut req = request(32_000.0);
            shape(kind, None, 32_000, &mut req);
            assert_eq!(req.generation.and_then(|g| g.max_tokens), Some(32_000.0), "{kind:?}");
        }
        let mut req = request(1_000.0);
        shape(Kind::Generate, None, 0, &mut req);
        assert_eq!(req.generation.and_then(|g| g.max_tokens), Some(1_000.0));
    }

    #[test]
    fn reads_the_configured_output_limit_last_document_first() {
        use oc_config::decode::Decode;
        let document = |value: Value| oc_config::schema::Entry::Document {
            path: None,
            info: oc_config::schema::Info::decode(&value).unwrap(),
            integration: None,
            wellknown: None,
        };
        let limited = document(json!({"providers": {"claude-agent": {"models": {"haiku": {"limit": {"output": 32000}}}}}}));
        let other = document(json!({"providers": {"claude-agent": {"models": {"opus": {"limit": {"output": 8000}}}}}}));
        assert_eq!(configured_output(&[limited.clone(), other.clone()], "claude-agent", "haiku"), 32_000);
        assert_eq!(configured_output(&[limited.clone(), other], "claude-agent", "opus"), 8_000);
        assert_eq!(configured_output(&[limited], "claude-agent", "sonnet"), 0);
        assert_eq!(configured_output(&[], "claude-agent", "haiku"), 0);
    }
}
