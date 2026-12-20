//! AI SDK provider option names on native packages (`aisdk-native.ts` `OPTIONS`, `sdkSettings` and `nativeOptions`,
//! 2.6.4, #68623 and #69839).
//!
//! v1 configs carry AI SDK option names. Each becomes a typed option of the native package's API (often the same
//! name), several typed options, or nothing for a setting only the AI SDK read. A name the table doesn't list is a
//! wire field and is sent as written.

use crate::json::Object;
use serde_json::{json, Value};

enum Mapping {
    /// The typed option of this name.
    Name(&'static str),
    /// A function giving the options it can become; dropped where the API types none of them.
    Function(fn(&Value) -> Object),
    /// A wire field mapped onto a typed option where the API has one, else sent as written.
    Wire(fn(&Value) -> Object),
    /// Read only by the AI SDK.
    Sdk,
}

fn options(key: &str) -> Option<Mapping> {
    use Mapping::*;
    Some(match key {
        // OpenAI, Azure and the OpenAI-compatible hosts
        "reasoningEffort" | "reasoningSummary" | "textVerbosity" | "parallelToolCalls" | "promptCacheKey"
        | "promptCacheRetention" | "safetyIdentifier" | "maxToolCalls" | "topLogprobs" | "previousResponseId"
        | "maxCompletionTokens" => Name(name(key)),
        // A number of top log probabilities is Responses' `topLogprobs`.
        "logprobs" => Wire(|value| if value.is_number() { single("topLogprobs", value.clone()) } else { Object::new() }),
        "logitBias" | "systemMessageMode" | "forceReasoning" => Sdk,
        // Anthropic
        "effort" | "cacheControl" | "contextManagement" => Name(name(key)),
        "disableParallelToolUse" => {
            Function(|value| value.as_bool().map(|b| single("parallelToolCalls", json!(!b))).unwrap_or_default())
        }
        "sendReasoning" | "structuredOutputMode" | "toolStreaming" => Sdk,
        // Google: Interactions spells Gemini's thinking config as a level and a summary switch.
        "thinkingConfig" => Wire(|value| {
            let mut out = single("thinkingConfig", value.clone());
            if let Some(level) = value.get("thinkingLevel").filter(|_| value.is_object()) {
                out.insert("thinkingLevel".into(), level.clone());
            }
            if let Some(include) = value.get("includeThoughts").and_then(Value::as_bool) {
                out.insert("thinkingSummaries".into(), json!(if include { "auto" } else { "none" }));
            }
            out
        }),
        "threshold" | "retrievalConfig" => Sdk,
        // Mistral
        "safePrompt" | "documentImageLimit" | "documentPageLimit" => Name(name(key)),
        // Groq: a parsed or hidden reasoning format is whether to include reasoning.
        "reasoningFormat" => Function(|value| match value.as_str() {
            Some(format @ ("parsed" | "hidden")) => single("includeReasoning", json!(format == "parsed")),
            _ => Object::new(),
        }),
        // Alibaba
        "enableThinking" | "thinkingBudget" => Name(name(key)),
        // xAI
        "searchParameters" => Sdk,
        // Applied by the model resolver: `extraBody` as the body overlay, `includeUsage: false` as `streamUsage: false`.
        "extraBody" | "includeUsage" => Sdk,
        // Configured the AI SDK provider or call.
        "name" | "strictJsonSchema" | "structuredOutputs" | "supportsStructuredOutputs" => Sdk,
        _ => return None,
    })
}

/// The table's names, so [`Mapping::Name`] can hold a `'static` one.
const NAMES: &[&str] = &[
    "reasoningEffort",
    "reasoningSummary",
    "textVerbosity",
    "parallelToolCalls",
    "promptCacheKey",
    "promptCacheRetention",
    "safetyIdentifier",
    "maxToolCalls",
    "topLogprobs",
    "previousResponseId",
    "maxCompletionTokens",
    "effort",
    "cacheControl",
    "contextManagement",
    "safePrompt",
    "documentImageLimit",
    "documentPageLimit",
    "enableThinking",
    "thinkingBudget",
];

fn name(key: &str) -> &'static str {
    NAMES.iter().copied().find(|n| *n == key).expect("listed option")
}

fn single(key: &str, value: Value) -> Object {
    let mut o = Object::new();
    o.insert(key.into(), value);
    o
}

/// `AISDKNative.sdkSettings`: AI SDK settings no native package reads, for every model type.
pub const SDK_SETTINGS: &[&str] = &[
    "logitBias",
    "systemMessageMode",
    "forceReasoning",
    "sendReasoning",
    "structuredOutputMode",
    "toolStreaming",
    "threshold",
    "retrievalConfig",
    "searchParameters",
    "extraBody",
    "includeUsage",
    "name",
    "strictJsonSchema",
    "structuredOutputs",
    "supportsStructuredOutputs",
];

/// The typed options one entry becomes on an API typing `typed`.
fn typed_options(key: &str, value: &Value, typed: &[&str]) -> Vec<(String, Value)> {
    let mapped = match options(key) {
        None | Some(Mapping::Sdk) => return vec![],
        Some(Mapping::Name(option)) => single(option, value.clone()),
        Some(Mapping::Function(f)) | Some(Mapping::Wire(f)) => f(value),
    };
    mapped.into_iter().filter(|(name, _)| typed.contains(&name.as_str())).collect()
}

/// `AISDKNative.nativeOptions(native, typed)`: a native language model's provider options with AI SDK option names
/// mapped onto the typed options of its API (`typed`, the protocol's native keys).
pub fn native_options(native: &Object, typed: &[&str]) -> Object {
    let direct = |key: &str| matches!(options(key), Some(Mapping::Name(_)));
    // A key the table doesn't list, and a wire field the API has no typed option for, are sent as written.
    let as_written = native.iter().filter(|(key, value)| match options(key) {
        None => true,
        Some(Mapping::Wire(_)) => typed_options(key, value, typed).is_empty(),
        _ => false,
    });
    let mut out = Object::new();
    // A name spelled as its typed option wins over one another name maps to.
    let entries = native
        .iter()
        .filter(|(key, _)| !direct(key))
        .flat_map(|(key, value)| typed_options(key, value, typed))
        .chain(native.iter().filter(|(key, _)| direct(key)).flat_map(|(key, value)| typed_options(key, value, typed)))
        .chain(as_written.map(|(k, v)| (k.clone(), v.clone())));
    for (key, value) in entries {
        out.insert(key, value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(v: Value) -> Object {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn maps_ai_sdk_names_onto_typed_options() {
        let chat = crate::protocols::native_keys::chat(&[]);
        let mapped = native_options(
            &object(json!({
                "reasoningEffort": "high",
                "logitBias": {"1": 2},
                "logprobs": 3,
                "disableParallelToolUse": true,
                "future": 1,
                "store": true,
                "reasoningFormat": "parsed",
            })),
            &chat,
        );
        assert_eq!(
            Value::Object(mapped),
            json!({"parallelToolCalls": false, "reasoningEffort": "high", "topLogprobs": 3, "future": 1, "store": true})
        );
    }

    #[test]
    fn a_wire_field_without_a_typed_option_is_sent_as_written() {
        let mapped = native_options(&object(json!({"logprobs": true})), &crate::protocols::native_keys::chat(&[]));
        assert_eq!(Value::Object(mapped), json!({"logprobs": true}));
        let mapped = native_options(
            &object(json!({"thinkingConfig": {"thinkingLevel": "high", "includeThoughts": true}})),
            crate::protocols::native_keys::GOOGLE_INTERACTIONS,
        );
        assert_eq!(Value::Object(mapped), json!({"thinkingLevel": "high", "thinkingSummaries": "auto"}));
    }

    #[test]
    fn a_name_spelled_as_its_typed_option_wins() {
        let mapped = native_options(
            &object(json!({"parallelToolCalls": true, "disableParallelToolUse": true})),
            &crate::protocols::native_keys::chat(&[]),
        );
        assert_eq!(Value::Object(mapped), json!({"parallelToolCalls": true}));
    }
}
