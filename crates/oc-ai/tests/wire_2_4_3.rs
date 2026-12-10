//! Ports of the protocol tests opencode 2.4.3 added (packages/ai/test): Z.AI finish reasons (#66643, #66646),
//! Google Interactions annotation deltas (#67146) and Muse commentary replayed after a tool call (#65774).

use oc_ai::protocols::google_interactions as gi;
use oc_ai::protocols::openai_chat as oc;
use oc_ai::route::auth;
use oc_ai::testing::{compile_body, decode, decode_ok};
use oc_ai::*;
use serde_json::{json, Value};

fn settings(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().cloned().unwrap()
}

fn package(name: &str, id: &str, extra: Value) -> LanguageModel {
    let mut s = settings(json!({"apiKey": "test-key"}));
    s.extend(settings(extra));
    oc_ai::providers::language_model(&format!("@opencode/ai/providers/{name}"), id, &s).unwrap()
}

fn messages(value: Value) -> Vec<Message> {
    serde_json::from_value(value).expect("messages")
}

fn finish(events: &[LLMEvent]) -> (FinishReason, Option<String>) {
    match events.last().unwrap() {
        LLMEvent::Finish { reason, .. } => (reason.normalized, reason.raw.clone()),
        other => panic!("not a finish: {other:?}"),
    }
}

fn chat_finish(reason: &str) -> (FinishReason, Option<String>) {
    let model = oc::compatible_route().provider("zai").base_url(Some("https://zai.test/v1".into())).auth(auth::none()).model("glm-5").unwrap();
    let req = LLMRequest::new(model);
    let body = format!("data: {}\n\n", json!({"choices": [{"delta": {}, "finish_reason": reason}]}));
    finish(&decode_ok(&req, body.as_bytes()))
}

/// "maps Z.AI's sensitive finish to a content-filter finish"
#[test]
fn maps_zai_sensitive_finish_to_content_filter() {
    assert_eq!(chat_finish("sensitive"), (FinishReason::ContentFilter, Some("sensitive".into())));
}

/// "maps Z.AI's model_context_window_exceeded finish to a length finish"
#[test]
fn maps_zai_model_context_window_exceeded_finish_to_length() {
    assert_eq!(
        chat_finish("model_context_window_exceeded"),
        (FinishReason::Length, Some("model_context_window_exceeded".into()))
    );
}

fn interactions_request() -> LLMRequest {
    let model = gi::route().base_url(Some("https://interactions.test/v1beta".into())).auth(auth::none()).model("gemini-3.8-flash").unwrap();
    LLMRequest::new(model).prompt("Hi")
}

fn sse(values: &[Value]) -> String {
    values.iter().map(|v| format!("data: {v}\n\n")).collect()
}

/// "ignores text_annotation_delta on model_output while rejecting unknown delta modalities"
#[test]
fn ignores_text_annotation_delta_on_model_output() {
    let req = interactions_request();
    let body = sse(&[
        json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output", "content": []}}),
        json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "Hello "}}),
        json!({"event_type": "step.delta", "index": 0, "delta": {
            "type": "text_annotation_delta",
            "annotations": [{"type": "url_citation", "url": "https://example.com", "title": "Example", "start_index": 0, "end_index": 5}]
        }}),
        json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "world."}}),
        json!({"event_type": "step.stop", "index": 0}),
        json!({"event_type": "interaction.completed", "interaction": {"id": "int_ann", "status": "completed"}}),
    ]);
    let events = decode_ok(&req, body.as_bytes());
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LLMEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Hello world.");
    assert_eq!(finish(&events), (FinishReason::Stop, Some("completed".into())));

    let body = sse(&[
        json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output", "content": []}}),
        json!({"event_type": "step.delta", "index": 0, "delta": {"type": "image", "mime_type": "image/png", "data": "AA=="}}),
    ]);
    let error = decode(&req, body.as_bytes()).into_iter().find_map(Result::err).expect("an error");
    assert!(matches!(error.kind, ErrorKind::InvalidProviderOutput { .. }), "{error:?}");
    assert_eq!(error.message, "Unsupported Interactions delta: image");
}

/// "Responses replay of commentary after a tool call in the same turn": Muse models (provider `meta`, or an id
/// starting `muse-` after an optional `<org>/`) lose the commentary phase on text after a call.
#[tokio::test]
async fn muse_commentary_after_a_tool_call_drops_its_phase() {
    let compatible = |id: &str| package("openai-compatible-responses", id, json!({"baseURL": "https://responses.example.test/v1"}));
    for (model, keeps_phase) in [
        (package("meta/responses", "muse-ember-1.0", json!({})), false),
        (package("openai", "muse-ember-1.0", json!({})), false),
        (compatible("meta/muse-spark-1.3"), false),
        (package("openai", "gpt-6.1", json!({})), true),
        (compatible("example-model"), true),
    ] {
        let key = model.route.provider_metadata_key.clone().unwrap_or_else(|| "openresponses".into());
        let label = format!("{} {}", model.route.id, model.id);
        let call = |id: &str, input: Value| json!({"type": "tool-call", "id": id, "name": "execute", "input": input, "providerMetadata": {key.as_str(): {"itemId": format!("fc_{id}")}}});
        let commentary = |id: &str, text: &str| json!({"type": "text", "text": text, "providerMetadata": {key.as_str(): {"itemId": id, "phase": "commentary"}}});
        let mut req = LLMRequest::new(model);
        req.messages = messages(json!([
            {"role": "user", "content": [{"type": "text", "text": "Check the fillet"}]},
            {"role": "assistant", "content": [
                commentary("msg_before", "Reading the schematic."),
                call("call_a", json!({})),
                commentary("msg_after", "Checking the fillet."),
                call("call_b", json!({"code": "1"}))
            ]},
            {"role": "tool", "content": [
                {"type": "tool-result", "id": "call_a", "name": "execute", "result": {"type": "error", "value": "Bad input"}},
                {"type": "tool-result", "id": "call_b", "name": "execute", "result": {"type": "text", "value": "1"}}
            ]}
        ]));
        let body = compile_body(&req).await.unwrap();
        let input = body["input"].as_array().unwrap();
        let mut after = json!({
            "type": "message", "id": "msg_after", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": "Checking the fillet."}]
        });
        if keeps_phase {
            after["phase"] = json!("commentary");
        }
        assert_eq!(
            &input[1..],
            &[
                json!({
                    "type": "message", "id": "msg_before", "role": "assistant", "status": "completed", "phase": "commentary",
                    "content": [{"type": "output_text", "text": "Reading the schematic."}]
                }),
                json!({"type": "function_call", "id": "fc_call_a", "call_id": "call_a", "name": "execute", "arguments": "{}", "status": "completed"}),
                after,
                json!({"type": "function_call", "id": "fc_call_b", "call_id": "call_b", "name": "execute", "arguments": "{\"code\":\"1\"}", "status": "completed"}),
                json!({"type": "function_call_output", "call_id": "call_a", "output": "Bad input"}),
                json!({"type": "function_call_output", "call_id": "call_b", "output": "1"}),
            ][..],
            "{label}"
        );
    }
}

// ---- Effort and system updates (#66648, #66721, #66717) ----

fn with_updates(model: LanguageModel, updates: Option<bool>) -> LanguageModel {
    match updates {
        None => model,
        Some(v) => model.with_compatibility(Compatibility { supports_effort_updates: Some(v), ..Default::default() }),
    }
}

fn effort_conversation() -> Vec<Message> {
    vec![Message::user_text("Before."), Message::effort(Some("low".into()), Some("high".into())), Message::user_text("After.")]
}

fn configuration_updates(body: &Value) -> Vec<Value> {
    body["input"].as_array().unwrap().iter().filter(|i| i["type"] == "configuration_update").cloned().collect()
}

/// effort-updates.test.ts "Open Responses effort updates": markers become `configuration_update` items and
/// `reasoning.effort` is frozen only for models that opt in; otherwise they are stripped.
#[tokio::test]
async fn open_responses_effort_updates_only_for_opted_in_models() {
    let compatible = |updates: Option<bool>| {
        let model = oc_ai::protocols::open_responses::compatible_route()
            .provider("github-copilot")
            .base_url(Some("https://api.githubcopilot.test".into()))
            .auth(auth::none())
            .model("gpt-6.2-sol")
            .unwrap();
        with_updates(model, updates)
    };
    let mut req = LLMRequest::new(compatible(Some(true))).provider_option("reasoningEffort", json!("low"));
    req.messages = effort_conversation();
    let body = compile_body(&req).await.unwrap();
    assert_eq!(body["reasoning"], json!({"effort": "high"}));
    assert_eq!(
        body["input"],
        json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Before."}]},
            {"type": "configuration_update", "reasoning": {"effort": "low"}},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "After."}]}
        ])
    );

    let mut req = LLMRequest::new(compatible(None)).provider_option("reasoningEffort", json!("low"));
    req.messages = effort_conversation();
    let body = compile_body(&req).await.unwrap();
    assert!(configuration_updates(&body).is_empty());
    assert_eq!(body["reasoning"], json!({"effort": "low"}));
}

/// "Routes built on the Anthropic Messages and Open Responses formats": each sends effort updates only for models
/// that opt in.
#[tokio::test]
async fn routes_on_shared_protocols_send_effort_updates_only_for_models_that_opt_in() {
    let base = json!({"baseURL": "https://api.example.test/v1"});
    let routes = [
        ("alibaba/messages", "alibaba-messages"),
        ("alibaba/responses", "alibaba-responses"),
        ("meta/messages", "meta-messages"),
        ("meta/responses", "meta-responses"),
        ("openrouter/responses", "openrouter-responses"),
        ("xai", "xai-responses"),
        ("zai-coding-plan/messages", "zai-coding-messages"),
        ("zai-coding-plan/responses", "zai-coding-responses"),
    ];
    for (name, route_id) in routes {
        let messages = route_id.ends_with("-messages");
        let send = |updates: Option<bool>| {
            let model = with_updates(package(name, "test-model", base.clone()), updates);
            assert_eq!(model.route.id, route_id);
            let mut req = LLMRequest::new(model).provider_option(if messages { "effort" } else { "reasoningEffort" }, json!("low"));
            req.messages = effort_conversation();
            req.cache = Some(CachePolicy::none());
            async move {
                let body = compile_body(&req).await.unwrap();
                if messages {
                    body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "system")
                } else {
                    !configuration_updates(&body).is_empty()
                }
            }
        };
        assert!(send(Some(true)).await, "{route_id} with updates");
        assert!(!send(None).await, "{route_id} without updates");
    }
}

/// Anthropic Messages takes `supportsSystemUpdates` (models.dev `system_updates`) over its model-ID detection.
#[tokio::test]
async fn anthropic_system_updates_follow_the_compatibility_flag() {
    let send = |id: &str, system: Option<bool>| {
        let mut model = package("anthropic", id, json!({"baseURL": "https://api.anthropic.test/v1"}));
        if let Some(v) = system {
            model = model.with_compatibility(Compatibility { supports_system_updates: Some(v), ..Default::default() });
        }
        let mut req = LLMRequest::new(model);
        req.messages = messages(json!([
            {"role": "user", "content": [{"type": "text", "text": "Hi"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "Hello"}]},
            {"role": "user", "content": [{"type": "text", "text": "Next"}]},
            {"role": "system", "content": [{"type": "text", "text": "Mode changed."}]}
        ]));
        req.cache = Some(CachePolicy::none());
        async move {
            let body = compile_body(&req).await.unwrap();
            body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "system")
        }
    };
    assert!(send("claude-opus-5", None).await);
    assert!(!send("claude-opus-5", Some(false)).await);
    assert!(!send("claude-sonnet-4-5", None).await);
    assert!(send("claude-sonnet-4-5", Some(true)).await);
}
