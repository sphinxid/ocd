//! Provider metadata under its two names (`core/src/session/hook-message.ts`, `history.ts` `NativeWindow`, 2.4.6
//! #68531). `@opencode/ai` now calls a message's and a part's provider metadata `native`; hooks still see it as
//! `providerMetadata`, the name plugins have always used, and native compaction windows stored before the rename keep
//! it under that name. ocd's model messages carry it as `providerMetadata`, so a value given as `native` moves there,
//! and wins when both are given.

use serde_json::{Map, Value};

/// `SessionHookMessage.fromHook` over a hook's `messages`: a message or part that sets `native` replaces its
/// `providerMetadata` with it.
pub fn from_hook(messages: Value) -> Value {
    upgrade(messages)
}

/// The messages of a stored native window (`native.messages`) in ocd's shape, whichever name each value used.
pub fn upgrade(messages: Value) -> Value {
    match messages {
        Value::Array(items) => Value::Array(items.into_iter().map(upgrade_message).collect()),
        other => other,
    }
}

fn upgrade_message(message: Value) -> Value {
    let Value::Object(mut message) = message else { return message };
    if !message.get("content").is_some_and(Value::is_array) {
        return Value::Object(message);
    }
    rename(&mut message);
    if let Some(Value::Array(parts)) = message.get_mut("content") {
        for part in parts.iter_mut() {
            let Value::Object(part) = part else { continue };
            rename(part);
            if part.get("type").and_then(Value::as_str) == Some("media")
                && let Some(Value::Object(media)) = part.get_mut("media")
            {
                rename(media);
            }
        }
    }
    Value::Object(message)
}

/// The current name (`native`) wins when a value carries both.
fn rename(value: &mut Map<String, Value>) {
    if let Some(native) = value.remove("native") {
        value.insert("providerMetadata".into(), native);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_moves_to_provider_metadata_and_wins() {
        let messages = json!([
            {"role": "assistant", "native": {"openai": {"a": 1}}, "content": [
                {"type": "text", "text": "x", "native": {"openai": {"id": "new"}}, "providerMetadata": {"openai": {"id": "old"}}},
                {"type": "reasoning", "text": "r", "providerMetadata": {"anthropic": {"signature": "s"}}},
                {"type": "media", "media": {"source": {"type": "url", "url": "https://x"}, "native": {"g": {}}}, "native": {"g": {"p": 1}}},
            ]},
            "not a message",
            {"role": "user"},
        ]);
        assert_eq!(
            upgrade(messages),
            json!([
                {"role": "assistant", "providerMetadata": {"openai": {"a": 1}}, "content": [
                    {"type": "text", "text": "x", "providerMetadata": {"openai": {"id": "new"}}},
                    {"type": "reasoning", "text": "r", "providerMetadata": {"anthropic": {"signature": "s"}}},
                    {"type": "media", "media": {"source": {"type": "url", "url": "https://x"}, "providerMetadata": {"g": {}}}, "providerMetadata": {"g": {"p": 1}}},
                ]},
                "not a message",
                {"role": "user"},
            ])
        );
    }

    /// A window 2.4.6 wrote (`native`) and one 2.4.5 wrote (`providerMetadata`) decode to the same messages.
    #[test]
    fn windows_under_either_name_decode_alike() {
        let new = json!([{"role": "assistant", "content": [{"type": "text", "text": "w", "native": {"openai": {"itemId": "m1"}}}]}]);
        let old = json!([{"role": "assistant", "content": [{"type": "text", "text": "w", "providerMetadata": {"openai": {"itemId": "m1"}}}]}]);
        let new: Vec<oc_ai::types::Message> = serde_json::from_value(upgrade(new)).unwrap();
        let old: Vec<oc_ai::types::Message> = serde_json::from_value(upgrade(old)).unwrap();
        assert_eq!(new, old);
        assert_eq!(new[0].content[0].provider_metadata().unwrap()["openai"]["itemId"], "m1");
    }
}
