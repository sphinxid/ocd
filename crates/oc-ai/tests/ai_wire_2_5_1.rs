//! opencode 2.5.1 (packages/ai) on the wire: sampling options a model rejects are dropped (#69016), Workers AI gets
//! `""` content on a replayed tool-call-only message (#69017), structured refusals finish as `content-filter`
//! (#69281), Copilot's 408 `user_request_timeout` is a payload-too-large failure (#69149), a string `provider`
//! setting names only the compatible hosts and is never a provider option (#69248), and the OpenAI decisions entry
//! point (#69211).

mod common;

use common::*;
use oc_ai::error::{classify_provider_failure, FailureClassification, ProviderFailure};
use oc_ai::protocols::{openai_chat as oc, openai_responses as oai};
use oc_ai::route::auth;
use oc_ai::testing::{compile_body, decode_ok};
use oc_ai::*;
use serde_json::{json, Value};

fn package(name: &str, id: &str, settings: Value) -> LanguageModel {
    oc_ai::providers::language_model(&format!("@opencode/ai/providers/{name}"), id, settings.as_object().unwrap()).unwrap()
}

fn finish_of(events: &[LLMEvent]) -> (FinishReason, Option<String>) {
    let Some(LLMEvent::Finish { reason, .. }) = events.last() else { panic!("{events:?}") };
    (reason.normalized, reason.raw.clone())
}

// compile.test.ts: "drops sampling options the model marks unsupported"
#[tokio::test]
async fn drops_sampling_options_the_model_marks_unsupported() {
    let mut model = oc::route().auth(auth::none()).model("gpt-5.5").unwrap().with_defaults(ModelDefaults {
        generation: Some(GenerationOptions { temperature: Some(0.5), ..Default::default() }),
        ..Default::default()
    });
    model.sampling = oc_ai::route::SamplingCapabilities { temperature: Some(false), top_p: Some(false), top_k: None };
    let req = LLMRequest::new(model).prompt("Say hello.").generation(GenerationOptions {
        top_p: Some(0.9),
        top_k: Some(4.0),
        max_tokens: Some(30.0),
        ..Default::default()
    });
    let body = compile_body(&req).await.unwrap();
    assert!(body.get("temperature").is_none(), "{body}");
    assert!(body.get("top_p").is_none(), "{body}");
    assert_eq!(body["max_completion_tokens"], json!(30));
    // A knob the model doesn't reject (or doesn't say) stays.
    let mut model = oc::route().auth(auth::none()).model("gpt-5.5").unwrap();
    model.sampling.temperature = Some(true);
    let req = LLMRequest::new(model).prompt("x").generation(GenerationOptions { temperature: Some(0.2), top_p: Some(0.9), ..Default::default() });
    let body = compile_body(&req).await.unwrap();
    assert_eq!((body["temperature"].clone(), body["top_p"].clone()), (json!(0.2), json!(0.9)));
}

// model-resolver.test.ts: "gives the AI model the catalog's temperature support" (the native half; the AI SDK half is
// in `aisdk.rs`'s language model).
#[test]
fn the_catalog_temperature_support_reaches_the_model() {
    let model = package("openai/chat", "o3", json!({"apiKey": "k"}));
    assert_eq!(model.sampling.temperature, None);
    assert_eq!(model.clone().with_temperature(Some(false)).sampling.temperature, Some(false));
    assert_eq!(model.clone().with_temperature(None).sampling.temperature, None);
}

// cloudflare.test.ts: "replays tool-call-only assistant messages with empty content"
#[tokio::test]
async fn replays_tool_call_only_assistant_messages_with_empty_content() {
    let content = |model: LanguageModel| async move {
        let call: ToolCallPart = serde_json::from_value(json!({"id": "call_1", "name": "weather", "input": {}})).unwrap();
        let req = LLMRequest::new(model)
            .prompt("Weather?")
            .message(Message::assistant(vec![ContentPart::ToolCall(call)]))
            .message(tool_result("call_1", "weather", json!("sunny")));
        compile_body(&req).await.unwrap()["messages"][1]["content"].clone()
    };
    let workers = package("cloudflare-workers-ai", "@cf/qwen/qwen3.8-27b", json!({"accountId": "test-account", "apiKey": "test-token"}));
    assert_eq!(content(workers).await, json!(""));
    let gateway = |id: &str| package("cloudflare-ai-gateway", id, json!({"accountId": "test-account", "gatewayId": "test-gateway", "apiKey": "test-token"}));
    assert_eq!(content(gateway("xai/grok-4.6")).await, Value::Null);
    // The gateway's entry point strips `workers-ai/` before the model is made, so its Workers AI check never sees the
    // prefix (as in 2.5.1, whose test calls the provider directly).
    assert_eq!(content(gateway("workers-ai/@cf/openai/gpt-oss-120b")).await, Value::Null);
    // Other chat hosts keep `null`.
    assert_eq!(content(package("openai/chat", "gpt-x", json!({"apiKey": "k"}))).await, Value::Null);
}

// openai-chat.test.ts: "keeps a streamed refusal as assistant text and finishes it as content-filter"
#[tokio::test]
async fn keeps_a_streamed_chat_refusal_as_text_and_finishes_it_as_content_filter() {
    let model = oc::route().auth(auth::none()).model("gpt-x").unwrap();
    let req = LLMRequest::new(model.clone());
    let body = [
        json!({"choices": [{"delta": {"role": "assistant", "refusal": "I can't"}}]}),
        json!({"choices": [{"delta": {"refusal": " help with that."}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    ]
    .iter()
    .map(|c| format!("data: {c}\n\n"))
    .collect::<String>()
        + "data: [DONE]\n\n";
    let events = decode_ok(&req, body.as_bytes());
    assert_eq!(text_of(&events), "I can't help with that.");
    // A structured refusal is not a complete answer, whatever finish_reason says.
    assert_eq!(finish_of(&events), (FinishReason::ContentFilter, Some("refusal".into())));
    let response = LLMResponse::from_events(events).unwrap();
    let replay = compile_body(&LLMRequest::new(model).message(response.message)).await.unwrap();
    assert_eq!(replay["messages"], json!([{"role": "assistant", "content": "I can't help with that."}]));
    // Plain text that happens to refuse finishes with `stop`, and an empty refusal field marks nothing.
    let plain = "data: {\"choices\":[{\"delta\":{\"content\":\"I can't help with that.\",\"refusal\":\"\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    assert_eq!(finish_of(&decode_ok(&req, plain.as_bytes())), (FinishReason::Stop, Some("stop".into())));
    // A refusal cut at the output limit keeps its own reason.
    let cut = "data: {\"choices\":[{\"delta\":{\"refusal\":\"I can't\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
    assert_eq!(finish_of(&decode_ok(&req, cut.as_bytes())), (FinishReason::Length, Some("length".into())));
}

fn responses_stream(events: &[Value]) -> String {
    events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect()
}

// openai-responses.test.ts: "keeps standard refusal content as assistant text and finishes it as content-filter"
#[tokio::test]
async fn keeps_a_responses_refusal_as_text_and_finishes_it_as_content_filter() {
    let model = oai::route().base_url(Some("https://api.openai.test/v1/".into())).auth(auth::none()).model("gpt-x").unwrap();
    let req = LLMRequest::new(model.clone());
    let part = |kind: &str, extra: Value| {
        let mut e = json!({"type": kind, "item_id": "msg_refusal", "output_index": 0, "content_index": 0});
        e.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        e
    };
    let body = responses_stream(&[
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_refusal", "content": []}}),
        part("response.content_part.added", json!({"part": {"type": "refusal", "refusal": ""}})),
        part("response.refusal.delta", json!({"delta": "I can't"})),
        part("response.refusal.delta", json!({"delta": " help with that."})),
        part("response.refusal.done", json!({"refusal": "I can't help with that."})),
        part("response.content_part.done", json!({"part": {"type": "refusal", "refusal": "I can't help with that."}})),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {
            "type": "message", "id": "msg_refusal", "phase": "final_answer",
            "content": [{"type": "refusal", "refusal": "I can't help with that."}]}}),
        json!({"type": "response.completed", "response": {"id": "resp_1"}}),
    ]);
    let events = decode_ok(&req, body.as_bytes());
    assert_eq!(text_of(&events), "I can't help with that.");
    assert_eq!(finish_of(&events), (FinishReason::ContentFilter, Some("refusal".into())));
    let response = LLMResponse::from_events(events).unwrap();
    let replay = compile_body(&LLMRequest::new(model).message(response.message)).await.unwrap();
    assert_eq!(
        replay["input"],
        json!([{"type": "message", "id": "msg_refusal", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "I can't help with that."}], "phase": "final_answer"}])
    );
}

// openai-compatible-responses.test.ts: "preserves standard refusal content as ordinary assistant text": a refusal part
// that only arrives in the finished item still finishes as content-filter; a refusal for another item, or an empty
// one, does not.
#[tokio::test]
async fn a_refusal_part_in_the_finished_item_finishes_as_content_filter() {
    let model = oai::route().base_url(Some("https://api.openai.test/v1/".into())).auth(auth::none()).model("gpt-x").unwrap();
    let req = LLMRequest::new(model);
    let done = |refusal: &str| {
        responses_stream(&[
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_refusal", "content": []}}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "message", "id": "msg_refusal", "content": [{"type": "refusal", "refusal": refusal}]}}),
            json!({"type": "response.completed", "response": {"id": "resp_1"}}),
        ])
    };
    let events = decode_ok(&req, done("I can't help with that.").as_bytes());
    assert_eq!(text_of(&events), "I can't help with that.");
    assert_eq!(finish_of(&events).0, FinishReason::ContentFilter);
    assert_eq!(finish_of(&decode_ok(&req, done("").as_bytes())).0, FinishReason::Stop);
    // `response.refusal.delta` for an item that isn't the active message doesn't mark the response.
    let other = responses_stream(&[
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_1", "content": []}}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "Hi"}),
        json!({"type": "response.refusal.delta", "item_id": "msg_other", "output_index": 1, "content_index": 0, "delta": "No"}),
        json!({"type": "response.completed", "response": {"id": "resp_1"}}),
    ]);
    assert_eq!(finish_of(&decode_ok(&req, other.as_bytes())).0, FinishReason::Stop);
}

// provider-error.test.ts: "classifies Copilot's 408 user_request_timeout as payload-too-large but keeps plain 408s
// retryable"
#[test]
fn classifies_copilots_408_as_payload_too_large_but_keeps_plain_408s_retryable() {
    let message = "Timed out reading request body. Try again, or use a smaller request size.";
    let failure = |message: &str, body: Option<Value>| {
        classify_provider_failure(ProviderFailure {
            message: message.into(),
            status: Some(408),
            raw_body: body.map(|b| b.to_string()),
            ..Default::default()
        })
    };
    for error in [
        failure(message, Some(json!({"error": {"message": message, "code": "user_request_timeout"}}))),
        failure("Request Timeout", Some(json!({"error": {"message": "Request Timeout", "code": "user_request_timeout"}}))),
        failure(message, None),
    ] {
        assert_eq!(error.tag(), "InvalidRequest", "{}", error.message);
        assert_eq!(error.classification(), Some(FailureClassification::PayloadTooLarge), "{}", error.message);
    }
    let plain = failure("Request Timeout", None);
    assert_eq!(plain.tag(), "ProviderInternal");
    assert!(plain.is_retryable());
}

// provider.test.ts (#69248): a string `provider` names only the compatible hosts and is never a provider option; any
// other value, such as OpenRouter's routing object, is an option like any other key.
#[tokio::test]
async fn a_string_provider_setting_names_only_compatible_hosts() {
    let options = |model: &LanguageModel| model.route.defaults.provider_options.clone().unwrap_or_default();
    let named = package("openai/chat", "m", json!({"apiKey": "k", "provider": "console-local"}));
    assert_eq!(named.provider, "openai");
    assert!(!options(&named).contains_key("provider"), "{:?}", options(&named));
    let routed = package("openrouter", "m", json!({"apiKey": "k", "provider": {"order": ["fast"]}}));
    assert_eq!(options(&routed).get("provider"), Some(&json!({"order": ["fast"]})));
    let body = compile_body(&LLMRequest::new(routed).prompt("x")).await.unwrap();
    assert_eq!(body["provider"], json!({"order": ["fast"]}));
    // The compatible hosts take the string as their ID and metadata key, and keep an object as an option.
    let generic = package("openai-compatible", "m", json!({"baseURL": "https://host.test/v1", "provider": "console-local"}));
    assert_eq!(generic.provider, "console-local");
    assert_eq!(generic.route.provider_metadata_key.as_deref(), Some("console-local"));
    assert!(!options(&generic).contains_key("provider"));
    let object = package("openai-compatible", "m", json!({"baseURL": "https://host.test/v1", "provider": {"order": ["a"]}}));
    assert_eq!(object.provider, "openai-compatible");
    assert_eq!(options(&object).get("provider"), Some(&json!({"order": ["a"]})));
    let anthropic = package("anthropic-compatible", "m", json!({"baseURL": "https://host.test/v1", "apiKey": "k", "provider": "console-anthropic"}));
    assert_eq!(anthropic.provider, "console-anthropic");
    // Media entry points too: an image model of a host that isn't compatible keeps its own provider.
    let settings = json!({"apiKey": "k", "provider": "console-local"});
    let image = oc_ai::providers::media::image_model("@opencode/ai/providers/openai/images", "gpt-image-2", settings.as_object().unwrap()).unwrap().unwrap();
    assert_eq!(image.provider, "openai");
    assert!(image.provider_options.as_ref().is_none_or(|o| !o.contains_key("provider")));
    let settings = json!({"baseURL": "https://host.test/v1", "provider": "console-local"});
    let image = oc_ai::providers::media::image_model("@opencode/ai/providers/openai-compatible/images", "m", settings.as_object().unwrap()).unwrap().unwrap();
    assert_eq!(image.provider, "console-local");
}

// #69211: `openai/decisions` loads OpenAI's `/decisions` with the provider's headers and query.
#[test]
fn openai_decisions_entry_point() {
    let settings = json!({"apiKey": "k", "organization": "org-1", "queryParams": {"v": "2"}, "promptCacheKey": "p"});
    let model = oc_ai::providers::media::decision_model("@opencode/ai/providers/openai/decisions", "gpt-6-luna", settings.as_object().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!((model.provider.as_str(), model.route.id.as_str()), ("openai", "openai-decisions"));
    assert_eq!(model.route.endpoint.base_url.as_deref(), Some("https://api.openai.com/v1"));
    assert_eq!(model.route.endpoint.query.get("v").map(String::as_str), Some("2"));
    assert_eq!(model.route.headers.as_ref().and_then(|h| h.get("OpenAI-Organization")).map(String::as_str), Some("org-1"));
    assert_eq!(model.provider_options, json!({"promptCacheKey": "p"}).as_object().cloned());
    for package in [
        "@opencode/ai/providers/openai/decisions",
        "@opencode/ai/providers/openai/speech",
        "@opencode/ai/providers/openai/transcriptions",
        "@opencode/ai/providers/deepgram/transcriptions",
        "@opencode/ai/providers/google/speech",
        "@opencode/ai/providers/google/transcriptions",
        "@opencode/ai/providers/google-vertex/speech",
        "@opencode/ai/providers/google-vertex/transcriptions",
        "@opencode/ai/providers/openai-compatible/speech",
        "@opencode/ai/providers/openai-compatible/transcriptions",
        "@opencode/ai/providers/opencode/transcriptions",
    ] {
        assert!(oc_ai::catalog::types::CATALOG_PACKAGES.contains(&package), "{package}");
    }
    assert_eq!(oc_ai::catalog::types::CATALOG_PACKAGES.len(), 132);
}
