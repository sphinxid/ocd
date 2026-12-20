//! opencode 2.6.4 (packages/ai) on the wire: GPT-5's defaults without `include` and none where the catalog marks
//! reasoning unsupported (#70203), no `tool_choice` without tools on Responses (#70156), `detail: "auto"` on Responses
//! images (#70520), raw Responses reasoning deltas (#70344), OpenAI Chat's skipped reasoning-only messages (#68985),
//! labelled hoisted media (#72418) and `systemUpdates` (#71264), OpenRouter's reasoning details on
//! `reasoning_content` models (#71261), Venice's `promptCacheKey` and `disableParallelToolUse` (#70189, #70086),
//! Mistral and Cohere's `{}` tool input (#70177), Cohere's ERROR and TIMEOUT finishes (#70172), Foundry Claude
//! caching (#70548), Bedrock's blank text and cache points (#70147, #70196), Anthropic's tool-call cache marker
//! (#70196), array-wrapped Google errors (#70259), unknown provider options sent as written (#69839) and the
//! AI SDK settings native packages take (#68623).

mod common;

use common::*;
use oc_ai::error::{classify_provider_failure, provider_error_message, ProviderFailure};
use oc_ai::testing::{compile_body, decode};
use oc_ai::*;
use serde_json::{json, Value};

fn package(name: &str, id: &str, settings: Value) -> LanguageModel {
    oc_ai::providers::language_model(&format!("@opencode/ai/providers/{name}"), id, settings.as_object().unwrap()).unwrap()
}

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}

fn cache(value: Value) -> Option<CachePolicy> {
    Some(serde_json::from_value(value).unwrap())
}

fn sse(values: &[Value]) -> Vec<u8> {
    values.iter().map(|v| format!("data: {v}\n\n")).collect::<String>().into_bytes()
}

fn events(req: &LLMRequest, frames: &[Value]) -> Vec<Result<LLMEvent, AIError>> {
    decode(req, &sse(frames))
}

fn generate(req: &LLMRequest, frames: &[Value]) -> LLMResponse {
    LLMResponse::from_events(events(req, frames).into_iter().map(|e| e.unwrap()).collect()).unwrap()
}

fn reasoning_deltas(response: &LLMResponse) -> Vec<String> {
    response
        .events
        .iter()
        .filter_map(|e| match e {
            LLMEvent::ReasoningDelta { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn lookup() -> ToolDefinition {
    ToolDefinition::new("lookup", "Lookup", json!({"type": "object"}))
}

// openai-chat.test.ts: "sends no default reasoning_effort to a bundled model whose catalog marks reasoning unsupported"
#[tokio::test]
async fn sends_no_default_reasoning_effort_where_the_catalog_marks_reasoning_unsupported() {
    let body = compile_body(&LLMRequest::new(package("openai/chat", "gpt-5-search-api", json!({"apiKey": "test"}))).prompt("Latest news?"))
        .await
        .unwrap();
    assert!(body.get("reasoning_effort").is_none(), "{body}");
    // GPT-5's defaults are the effort and summary; encrypted reasoning comes from the Responses route's stateless
    // default, not from them.
    assert_eq!(
        Value::Object(oc_ai::protocols::options::openai_default_provider_options("gpt-5", false)),
        json!({"store": false, "reasoningEffort": "medium", "reasoningSummary": "auto"})
    );
    let body = compile_body(&LLMRequest::new(package("openai", "gpt-5", json!({"apiKey": "test"}))).prompt("Hi")).await.unwrap();
    assert_eq!(body["reasoning"], json!({"effort": "medium", "summary": "auto"}));
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["store"], json!(false));
}

// empty-tool-choice.test.ts: "<protocol> omits required tool choice without tools" and "omits allowed tool choice
// without tool definitions", on OpenAI Responses, Open Responses, xAI and Meta.
#[tokio::test]
async fn responses_routes_omit_tool_choice_without_tools() {
    let models = [
        package("openai", "gpt-4.1-mini", json!({"apiKey": "test"})),
        package("openai-compatible/responses", "gpt-4.1-mini", json!({"apiKey": "test", "baseURL": "https://responses.test/v1"})),
        package("xai", "grok-4.5", json!({"apiKey": "test"})),
        package("meta/responses", "muse-1", json!({"apiKey": "test"})),
    ];
    for model in models {
        let mut req = LLMRequest::new(model.clone())
            .message(Message::user_text("Look up the value."))
            .message(message(json!({"role": "assistant", "content": [{"type": "tool-call", "id": "call_1", "name": "lookup", "input": {}}]})))
            .message(message(json!({"role": "tool", "content": [{"type": "tool-result", "id": "call_1", "name": "lookup", "result": {"type": "text", "value": "OK"}}]})));
        req.tool_choice = Some(ToolChoice::from_str("required"));
        req.cache = Some(CachePolicy::none());
        let body = compile_body(&req).await.unwrap();
        assert!(body.get("tool_choice").is_none(), "{}: {body}", model.route.id);

        for tools in [vec![], vec![lookup()]] {
            let mut req = LLMRequest::new(model.clone())
                .prompt("Look up the value.")
                .provider_option("allowedTools", json!({"mode": "required", "toolNames": ["lookup"]}));
            for tool in tools.iter().cloned() {
                req = req.tool(tool);
            }
            req.tool_choice = Some(ToolChoice::from_str("required"));
            let body = compile_body(&req).await.unwrap();
            let expected = if tools.is_empty() {
                Value::Null
            } else {
                json!({"type": "allowed_tools", "mode": "required", "tools": [{"type": "function", "name": "lookup"}]})
            };
            assert_eq!(body.get("tool_choice").cloned().unwrap_or(Value::Null), expected, "{}", model.route.id);
        }
    }
}

// image-detail.test.ts: Responses images default their detail to "auto", and keep one they set.
#[tokio::test]
async fn responses_images_default_their_detail() {
    let model = package("openai", "gpt-5", json!({"apiKey": "test"}));
    let req = LLMRequest::new(model).message(message(json!({"role": "user", "content": [
        {"type": "media", "media": {"source": {"type": "base64", "data": "AAECAw==", "mediaType": "image/png"}}},
        {"type": "media", "media": {"source": {"type": "url", "url": "https://example.com/image.png", "mediaType": "image/png"}},
         "providerMetadata": {"openai": {"imageDetail": "high"}}},
    ]})));
    let body = compile_body(&req).await.unwrap();
    let content = &body["input"][0]["content"];
    assert_eq!(content[0], json!({"type": "input_image", "image_url": "data:image/png;base64,AAECAw==", "detail": "auto"}));
    assert_eq!(content[1]["type"], json!("input_image"));
    assert!(content[1]["detail"].is_string(), "{content}");
}

fn finals_request() -> LLMRequest {
    LLMRequest::new(package(
        "openai-compatible/responses",
        "example-model",
        json!({"apiKey": "test-key", "baseURL": "https://responses.example.test/v1"}),
    ))
    .prompt("Respond.")
}

fn completed() -> Value {
    json!({"type": "response.completed", "response": {"id": "resp_1"}})
}

fn reasoning_added() -> Value {
    json!({"type": "response.output_item.added", "item": {"type": "reasoning", "id": "rs_1"}})
}

// open-responses-finals.test.ts: "streams raw reasoning deltas without repeating the final text"
#[test]
fn streams_raw_reasoning_deltas_without_repeating_the_final_text() {
    let response = generate(
        &finals_request(),
        &[
            reasoning_added(),
            json!({"type": "response.reasoning_text.delta", "item_id": "rs_1", "delta": "Think"}),
            json!({"type": "response.reasoning_text.delta", "item_id": "rs_1", "delta": "ing"}),
            json!({"type": "response.reasoning_text.done", "item_id": "rs_1", "text": "Thinking"}),
            json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_1"}}),
            completed(),
        ],
    );
    assert_eq!(reasoning_deltas(&response), ["Think", "ing"]);
    assert_eq!(response.reasoning(), "Thinking");
}

// open-responses-finals.test.ts: "saves raw reasoning with a corrected final [and a done-only second part] without
// repeating deltas"
#[test]
fn saves_raw_reasoning_with_corrected_finals_without_repeating_deltas() {
    let second = json!({"type": "response.reasoning_text.done", "item_id": "rs_1", "content_index": 1, "text": "More"});
    for (extra, deltas, text) in [(vec![], vec!["Th"], "Thinking"), (vec![second], vec!["Th", "More"], "Thinking\n\nMore")] {
        let mut frames = vec![
            reasoning_added(),
            json!({"type": "response.reasoning_text.delta", "item_id": "rs_1", "content_index": 0, "delta": "Th"}),
            json!({"type": "response.reasoning_text.done", "item_id": "rs_1", "content_index": 0, "text": "Thinking"}),
        ];
        frames.extend(extra);
        frames.push(json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_1"}}));
        frames.push(completed());
        let response = generate(&finals_request(), &frames);
        assert_eq!(reasoning_deltas(&response), deltas);
        assert_eq!(response.reasoning(), text);
    }
}

// open-responses-finals.test.ts: "keeps raw text out of saved and replayed summary fragments"
#[tokio::test]
async fn keeps_raw_text_out_of_saved_and_replayed_summary_fragments() {
    let summary = json!([{"type": "summary_text", "text": "First"}, {"type": "summary_text", "text": "Second"}]);
    let req = finals_request();
    let response = generate(
        &req,
        &[
            reasoning_added(),
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "summary_index": 0, "delta": "First"}),
            json!({"type": "response.reasoning_text.delta", "item_id": "rs_1", "content_index": 0, "delta": "Raw"}),
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "summary_index": 1, "delta": "Second"}),
            json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_1", "summary": summary}}),
            completed(),
        ],
    );
    assert_eq!(response.reasoning(), "FirstSecond");
    let replay = compile_body(&LLMRequest::new(req.model.clone()).message(response.message.clone())).await.unwrap();
    assert_eq!(replay["input"][0]["type"], json!("reasoning"));
    assert_eq!(replay["input"][0]["id"], json!("rs_1"));
    assert_eq!(replay["input"][0]["summary"], summary);
}

// open-responses-finals.test.ts: "emits one delta for <first> followed by <last>"
#[test]
fn emits_one_delta_for_a_reasoning_event_and_its_final() {
    for (first, last) in [
        (json!({"type": "response.reasoning_text.delta", "delta": "Thinking"}), "response.reasoning_summary_text.done"),
        (json!({"type": "response.reasoning.delta", "delta": "Thinking"}), "response.reasoning_text.done"),
        (json!({"type": "response.reasoning_text.done", "text": ""}), "response.reasoning_text.done"),
    ] {
        let mut first = first;
        first["item_id"] = json!("rs_1");
        let response = generate(
            &finals_request(),
            &[
                reasoning_added(),
                first.clone(),
                json!({"type": last, "item_id": "rs_1", "text": "Thinking"}),
                json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_1"}}),
                completed(),
            ],
        );
        assert_eq!(reasoning_deltas(&response), ["Thinking"], "{first} then {last}");
        assert_eq!(response.reasoning(), "Thinking", "{first} then {last}");
    }
}

// open-responses-finals.test.ts: "prefers completed content over part finals and part finals over streamed summaries"
#[tokio::test]
async fn prefers_completed_content_over_part_finals_and_part_finals_over_streamed_summaries() {
    for text in ["Completed", "Thinking", ""] {
        let req = finals_request();
        let response = generate(
            &req,
            &[
                reasoning_added(),
                json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "delta": "Draft"}),
                json!({"type": "response.reasoning_text.delta", "item_id": "rs_1", "delta": "Th"}),
                json!({"type": "response.reasoning_text.done", "item_id": "rs_1", "text": "Thinking"}),
                json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_1", "summary": [],
                    "content": [{"type": "reasoning_text", "text": text}]}}),
                completed(),
            ],
        );
        let expected = if text.is_empty() { "Thinking" } else { text };
        assert_eq!(response.reasoning(), expected);
        let replay = compile_body(&LLMRequest::new(req.model.clone()).message(response.message.clone())).await.unwrap();
        assert_eq!(replay["input"][0]["summary"][0]["text"], json!(expected), "{replay}");
    }
}

fn chat() -> LanguageModel {
    package("openai-compatible", "deepseek-v4.1-flash", json!({"apiKey": "test", "baseURL": "https://chat.test/v1"}))
        .with_compatibility(Compatibility { reasoning_field: Some("reasoning_content".into()), ..Default::default() })
}

// openai-chat.test.ts: "omits reasoning-only and reasoning-plus-whitespace assistant messages" and "preserves normal
// assistant messages with reasoning alongside text or tool calls"
#[tokio::test]
async fn openai_chat_omits_reasoning_only_assistant_messages() {
    let req = LLMRequest::new(chat())
        .message(Message::user_text("Before."))
        .message(message(json!({"role": "assistant", "content": [{"type": "reasoning", "text": "hidden"}]})))
        .message(message(json!({"role": "assistant", "content": [{"type": "reasoning", "text": "still thinking"}, {"type": "text", "text": " \n\t "}]})))
        .message(Message::user_text("Retry."));
    let body = compile_body(&req).await.unwrap();
    assert_eq!(body["messages"], json!([{"role": "user", "content": "Before."}, {"role": "user", "content": "Retry."}]));

    let req = LLMRequest::new(chat())
        .message(Message::user_text("Start."))
        .message(message(json!({"role": "assistant", "content": [{"type": "reasoning", "text": "plan"}, {"type": "text", "text": "Hello"}]})))
        .message(message(json!({"role": "assistant", "content": [{"type": "reasoning", "text": "check tool"},
            {"type": "tool-call", "id": "call_1", "name": "lookup", "input": {"query": "status"}}]})))
        .message(tool_result("call_1", "lookup", json!({"ok": true})));
    let body = compile_body(&req).await.unwrap();
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": "Start."},
            {"role": "assistant", "content": "Hello", "reasoning_content": "plan"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": "{\"query\":\"status\"}"}}
            ], "reasoning_content": "check tool"},
            {"role": "tool", "tool_call_id": "call_1", "content": "{\"ok\":true}"},
        ])
    );
}

// openai-chat.test.ts: "labels named hoisted tool media while skipping unnamed, empty-named, and PDF attachments" (the
// audio attachment since S6 brought audio input on Chat).
#[tokio::test]
async fn openai_chat_labels_named_hoisted_tool_media() {
    let file = |uri: &str, mime: &str, name: Option<&str>| {
        let mut v = json!({"type": "file", "uri": uri, "mime": mime});
        if let Some(name) = name {
            v["name"] = json!(name);
        }
        v
    };
    let result = |id: &str, value: Vec<Value>| json!({"type": "tool-result", "id": id, "name": "read", "result": {"type": "content", "value": value}});
    let req = LLMRequest::new(package("openai/chat", "gpt-5", json!({"apiKey": "test"})))
        .message(message(json!({"role": "assistant", "content": [
            {"type": "tool-call", "id": "call_1", "name": "read", "input": {"path": "first.png"}},
            {"type": "tool-call", "id": "call_2", "name": "read", "input": {"path": "second.jpg"}},
            {"type": "tool-call", "id": "call_3", "name": "read", "input": {"path": "clip.mp3"}},
            {"type": "tool-call", "id": "call_4", "name": "read", "input": {"path": "clip.mp4"}},
            {"type": "tool-call", "id": "call_5", "name": "read", "input": {"path": "report.pdf"}},
        ]})))
        .message(message(json!({"role": "tool", "content": [
            result("call_1", vec![
                json!({"type": "text", "text": "Image read successfully: first.png [image/png]"}),
                file("data:image/png;base64,AAEC", "image/png", Some("first.png")),
                file("data:image/png;base64,AQID", "image/png", Some("")),
            ]),
            result("call_2", vec![
                json!({"type": "text", "text": "Image read successfully: second.jpg [image/jpeg]"}),
                file("data:image/jpeg;base64,/9j/", "image/jpeg", Some("second.jpg")),
                file("data:image/webp;base64,UklG", "image/webp", None),
            ]),
            result("call_3", vec![file("data:audio/mpeg;base64,SUQz", "audio/mpeg", Some("clip.mp3"))]),
            result("call_4", vec![file("https://example.com/clip.mp4", "video/mp4", Some("clip.mp4"))]),
            result("call_5", vec![file("data:application/pdf;base64,JVBERi0=", "application/pdf", Some("report.pdf"))]),
        ]})));
    let body = compile_body(&req).await.unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(
        messages.last().unwrap(),
        &json!({"role": "user", "content": [
            {"type": "text", "text": "first.png"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAEC"}},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AQID"}},
            {"type": "text", "text": "second.jpg"},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/"}},
            {"type": "image_url", "image_url": {"url": "data:image/webp;base64,UklG"}},
            {"type": "text", "text": "clip.mp3"},
            {"type": "input_audio", "input_audio": {"data": "SUQz", "format": "mp3"}},
            {"type": "text", "text": "clip.mp4"},
            {"type": "video_url", "video_url": {"url": "https://example.com/clip.mp4"}},
            {"type": "file", "file": {"filename": "report.pdf", "file_data": "data:application/pdf;base64,JVBERi0="}},
        ]})
    );
}

fn system_updates() -> LanguageModel {
    package("openai-compatible", "fixture-model", json!({"apiKey": "test", "baseURL": "https://chat.test/v1"})).with_compatibility(Compatibility { supports_system_updates: Some(true), ..Default::default() })
}

// openai-chat.test.ts: "emits standalone system messages when capabilities.systemUpdates is true to preserve
// prompt-cache prefix"
#[tokio::test]
async fn openai_chat_emits_standalone_system_updates() {
    let step1 = compile_body(&LLMRequest::new(system_updates()).message(Message::user_text("Before."))).await.unwrap();
    let step2 = compile_body(
        &LLMRequest::new(system_updates())
            .message(Message::user_text("Before."))
            .message(Message::system("New instructions."))
            .message(Message::assistant(vec![ContentPart::text("After.")])),
    )
    .await
    .unwrap();
    assert_eq!(step2["messages"][0], step1["messages"][0]);
    assert_eq!(
        step2["messages"],
        json!([
            {"role": "user", "content": "Before."},
            {"role": "system", "content": "New instructions."},
            {"role": "assistant", "content": "After."},
        ])
    );
    // Without the capability the update folds into the conversation as before.
    let folded = compile_body(
        &LLMRequest::new(package("openai-compatible", "fixture-model", json!({"apiKey": "test", "baseURL": "https://chat.test/v1"})))
            .message(Message::user_text("Before."))
            .message(Message::system("New instructions."))
            .message(Message::assistant(vec![ContentPart::text("After.")])),
    )
    .await
    .unwrap();
    assert!(folded["messages"].as_array().unwrap().iter().all(|m| m["role"] != "system"), "{folded}");
}

// openai-chat.test.ts: "defers mid-conversation system updates across pending tool calls"
#[tokio::test]
async fn openai_chat_defers_system_updates_across_pending_tool_calls() {
    let body = compile_body(
        &LLMRequest::new(system_updates())
            .message(Message::user_text("Check file"))
            .message(message(json!({"role": "assistant", "content": [{"type": "tool-call", "id": "call_1", "name": "read", "input": {"path": "a.ts"}}]})))
            .message(Message::system("Background reminder."))
            .message(message(json!({"role": "tool", "content": [{"type": "tool-result", "id": "call_1", "name": "read", "result": {"type": "text", "value": "ok"}}]}))),
    )
    .await
    .unwrap();
    let roles: Vec<&str> = body["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "system"]);
}

// openrouter.test.ts: "replays tool call details when the model declares reasoning_content"
#[tokio::test]
async fn openrouter_replays_reasoning_details_on_reasoning_content_models() {
    let model = package("openrouter", "deepseek/deepseek-v4-pro", json!({"apiKey": "test-key"}))
        .with_compatibility(Compatibility { reasoning_field: Some("reasoning_content".into()), ..Default::default() });
    let details = json!([{"type": "reasoning.text", "text": "Think", "index": 0}, {"type": "reasoning.encrypted", "data": "opaque", "index": 1}]);
    let call = json!({"id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": "{}"}});
    let first = LLMRequest::new(model.clone()).tool(lookup()).prompt("Look it up");
    let mut indexed = call.clone();
    indexed["index"] = json!(0);
    let response = generate(
        &first,
        &[
            json!({"choices": [{"delta": {"reasoning": "Think", "reasoning_details": details, "reasoning_opaque": "other"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [indexed]}, "finish_reason": "tool_calls"}]}),
        ],
    );
    let req = LLMRequest::new(model)
        .tool(lookup())
        .message(message(json!({"role": "assistant", "content": [{"type": "reasoning", "text": "Plain"}, {"type": "text", "text": "Answer"}]})))
        .message(Message::user_text("Look it up"))
        .message(response.message.clone())
        .message(message(json!({"role": "tool", "content": [{"type": "tool-result", "id": "call_1", "name": "lookup", "result": {"type": "text", "value": "Done"}}]})));
    let body = compile_body(&req).await.unwrap();
    assert_eq!(
        body["messages"],
        json!([
            {"role": "assistant", "content": "Answer"},
            {"role": "user", "content": "Look it up"},
            {"role": "assistant", "content": null, "tool_calls": [call], "reasoning": "Think", "reasoning_details": details},
            {"role": "tool", "tool_call_id": "call_1", "content": "Done"},
        ])
    );
}

fn venice() -> LanguageModel {
    package("venice", "venice-uncensored", json!({"apiKey": "test"}))
}

// venice.test.ts: "Venice sends the typed promptCacheKey option and omits it when caching is disabled"
#[tokio::test]
async fn venice_sends_the_typed_prompt_cache_key() {
    let mut req = LLMRequest::new(venice()).prompt("Hello").provider_option("promptCacheKey", json!("explicit-key"));
    req.prompt_cache_key = Some("session-123".into());
    let body = compile_body(&req).await.unwrap();
    assert!(body.get("promptCacheKey").is_none(), "{body}");
    assert_eq!(body["prompt_cache_key"], json!("explicit-key"));
    let mut req = LLMRequest::new(venice()).prompt("Hello").provider_option("promptCacheKey", json!("explicit-key"));
    req.cache = Some(CachePolicy::none());
    let body = compile_body(&req).await.unwrap();
    assert!(body.get("prompt_cache_key").is_none(), "{body}");
}

// venice.test.ts: "Venice Chat preserves toolChoice.disableParallelToolUse when native.parallelToolCalls is omitted"
#[tokio::test]
async fn venice_preserves_disable_parallel_tool_use() {
    let choice = ToolChoice { disable_parallel_tool_use: Some(true), ..ToolChoice::from_str("auto") };
    let mut req = LLMRequest::new(venice()).prompt("Hello").tool(lookup());
    req.tool_choice = Some(choice.clone());
    assert_eq!(compile_body(&req).await.unwrap()["parallel_tool_calls"], json!(false));
    let mut req = LLMRequest::new(venice()).prompt("Hello").tool(lookup()).provider_option("parallelToolCalls", json!(true));
    req.tool_choice = Some(choice);
    assert_eq!(compile_body(&req).await.unwrap()["parallel_tool_calls"], json!(true));
}

// tool-input.test.ts: "<mistral-chat|cohere-chat> serializes schema-valid undefined historical tool input as an empty
// object"
#[tokio::test]
async fn mistral_and_cohere_send_missing_tool_input_as_an_empty_object() {
    for model in [package("mistral", "fixture-model", json!({"apiKey": "test"})), package("cohere", "fixture-model", json!({"apiKey": "test"}))] {
        let req = LLMRequest::new(model.clone())
            .message(Message::user_text("Look up the value."))
            .message(message(json!({"role": "assistant", "content": [{"type": "tool-call", "id": "call12345", "name": "lookup", "input": null}]})))
            .message(message(json!({"role": "tool", "content": [{"type": "tool-result", "id": "call12345", "name": "lookup", "result": {"type": "error", "value": "Missing input"}}]})));
        let body = compile_body(&req).await.unwrap();
        let assistant = body["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap().clone();
        assert_eq!(assistant["tool_calls"][0]["function"]["arguments"], json!("{}"), "{}", model.route.id);
    }
}

// cohere.test.ts: "Cohere fails a stream that ends with finish_reason ERROR or TIMEOUT"
#[test]
fn cohere_fails_streams_that_finish_with_error_or_timeout() {
    let req = LLMRequest::new(package("cohere", "command-a-03-2025", json!({"apiKey": "test"}))).prompt("Hi");
    for (finish, tag) in [("ERROR", "UnknownProvider"), ("TIMEOUT", "ProviderInternal")] {
        let decoded = events(
            &req,
            &[
                json!({"type": "message-start"}),
                json!({"type": "content-delta", "index": 0, "delta": {"message": {"content": {"text": "Partial ans"}}}}),
                json!({"type": "message-end", "delta": {"finish_reason": finish}}),
            ],
        );
        let error = decoded.into_iter().find_map(Result::err).unwrap_or_else(|| panic!("{finish} did not fail"));
        assert_eq!(error.tag(), tag, "{finish}");
    }
}

fn markers(body: &Value) -> usize {
    body.to_string().matches("cache_control").count()
}

// azure-messages.test.ts: "applies the cache policy to the last tool, system and message"
#[tokio::test]
async fn azure_messages_applies_the_cache_policy() {
    let model = package("azure/messages", "claude-haiku-4-5", json!({"resourceName": "fixture", "apiKey": "key"}));
    let input = || {
        LLMRequest::new(model.clone())
            .tool(ToolDefinition::new("first", "first", json!({"type": "object", "properties": {}})))
            .tool(ToolDefinition::new("last", "last", json!({"type": "object", "properties": {}})))
            .system("Sys")
            .prompt("Hi")
    };
    for (policy, marker) in [(None, json!({"type": "ephemeral"})), (cache(json!({"ttl": "1h"})), json!({"type": "ephemeral", "ttl": "1h"}))] {
        let mut req = input();
        req.cache = policy;
        let body = compile_body(&req).await.unwrap();
        assert!(body["tools"][0].get("cache_control").is_none(), "{body}");
        assert_eq!(body["tools"][1]["cache_control"], marker);
        assert_eq!(body["system"][0]["cache_control"], marker);
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], marker);
    }
    let mut req = input();
    req.cache = Some(CachePolicy::none());
    assert_eq!(markers(&compile_body(&req).await.unwrap()), 0);
}

fn bedrock() -> LanguageModel {
    package("amazon-bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0", json!({"apiKey": "k", "region": "us-east-1"}))
}

fn tool_exchange(model: LanguageModel) -> LLMRequest {
    let mut req = LLMRequest::new(model)
        .tool(lookup())
        .message(Message::user_text("Question"))
        .message(message(json!({"role": "assistant", "content": [{"type": "tool-call", "id": "call_1", "name": "lookup", "input": {}}]})))
        .message(message(json!({"role": "tool", "content": [{"type": "tool-result", "id": "call_1", "name": "lookup", "result": {"type": "text", "value": "Result"}}]})));
    req.cache = cache(json!({"tools": false, "system": false, "messages": "latest-assistant"}));
    req
}

// bedrock-converse.test.ts: "drops whitespace-only text blocks across system, user, and assistant messages"
#[tokio::test]
async fn bedrock_drops_whitespace_only_text_blocks() {
    let mut req = LLMRequest::new(bedrock())
        .message(message(json!({"role": "user", "content": [
            {"type": "text", "text": "  "},
            {"type": "media", "media": {"source": {"type": "base64", "data": "AAECAw==", "mediaType": "image/png"}}},
        ]})))
        .message(message(json!({"role": "assistant", "content": [
            {"type": "text", "text": "\n\n"},
            {"type": "tool-call", "id": "call_1", "name": "lookup", "input": {}},
        ]})))
        .message(message(json!({"role": "tool", "content": [{"type": "tool-result", "id": "call_1", "name": "lookup", "result": {"type": "text", "value": "Result"}}]})))
        .tool(lookup());
    req.system = vec![SystemPart::text("   "), SystemPart::text("Follow instructions.")];
    let body = compile_body(&req).await.unwrap();
    let blank = regex::Regex::new(r#""text":"(?:\s|\\n)*""#).unwrap();
    assert!(!blank.is_match(&body.to_string()), "{body}");
    assert_eq!(body["system"], json!([{"text": "Follow instructions."}, {"cachePoint": {"type": "default"}}]));
}

// bedrock-converse.test.ts: "emits a cachePoint after media and tool-call parts"
#[tokio::test]
async fn bedrock_emits_a_cache_point_after_media_and_tool_calls() {
    let req = LLMRequest::new(bedrock()).message(message(json!({"role": "user", "content": [
        {"type": "media", "media": {"source": {"type": "base64", "data": "AAECAw==", "mediaType": "image/png"}}},
    ]})));
    let body = compile_body(&req).await.unwrap();
    let content = &body["messages"][0]["content"];
    assert_eq!(content[0]["image"]["format"], json!("png"));
    assert_eq!(content[1], json!({"cachePoint": {"type": "default"}}));
    assert_eq!(content.as_array().unwrap().len(), 2);

    let body = compile_body(&tool_exchange(bedrock())).await.unwrap();
    let assistant = &body["messages"][1];
    assert_eq!(assistant["role"], json!("assistant"));
    assert_eq!(assistant["content"][0]["toolUse"]["name"], json!("lookup"));
    assert_eq!(assistant["content"][1], json!({"cachePoint": {"type": "default"}}));
}

// anthropic-messages.test.ts: "keeps a cache marker placed on an assistant tool call"
#[tokio::test]
async fn anthropic_keeps_a_cache_marker_on_an_assistant_tool_call() {
    let model = package("anthropic", "claude-sonnet-4-5", json!({"apiKey": "test"}));
    let body = compile_body(&tool_exchange(model)).await.unwrap();
    let assistant = &body["messages"][1];
    assert_eq!(assistant["content"][0]["type"], json!("tool_use"));
    assert_eq!(assistant["content"][0]["cache_control"], json!({"type": "ephemeral"}));
}

// provider-error.test.ts: "unwraps array-wrapped Google/Vertex error envelopes for message and code" and "ignores
// blank, non-string, non-JSON, and non-singleton-error array messages"
#[test]
fn unwraps_array_wrapped_google_errors() {
    let quota_message = "Quota exceeded for aiplatform.googleapis.com/global_online_prediction_requests_per_base_model";
    let quota = json!([{"error": {"code": 429, "message": quota_message, "status": "RESOURCE_EXHAUSTED"}}]).to_string();
    assert_eq!(provider_error_message(&quota).as_deref(), Some(quota_message));
    let error = classify_provider_failure(ProviderFailure {
        message: quota_message.into(),
        status: Some(429),
        raw_body: Some(quota.clone()),
        ..Default::default()
    });
    assert_eq!((error.tag(), error.message.as_str()), ("QuotaExceeded", quota_message));

    let auth = json!([{"error": {"code": 400, "message": "API key not valid.", "status": "INVALID_ARGUMENT",
        "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "API_KEY_INVALID"}]}}])
    .to_string();
    let error = classify_provider_failure(ProviderFailure {
        message: provider_error_message(&auth).unwrap(),
        status: Some(400),
        raw_body: Some(auth),
        ..Default::default()
    });
    assert_eq!((error.tag(), error.message.as_str()), ("Authentication", "API key not valid."));

    for body in ["[]", r#"[{"message":"outer"}]"#, r#"[{"error":"plain"}]"#, r#"[{"error":{"message":"a"}},{"error":{"message":"b"}}]"#] {
        assert_eq!(provider_error_message(body), None, "{body}");
    }
}

// compile.test.ts: "sends unknown native options as written, and typed ones keep their mapping"
#[tokio::test]
async fn sends_unknown_provider_options_as_written() {
    let cases: Vec<(LanguageModel, Value)> = vec![
        (package("anthropic", "claude-sonnet-4-5", json!({"apiKey": "k"})), json!({"future": 1})),
        (bedrock(), json!({"additionalModelRequestFields": {"future": 1}})),
        (package("cohere", "command-a-03-2025", json!({"apiKey": "k"})), json!({"future": 1})),
        (package("google", "gemini-2.5-flash", json!({"apiKey": "k"})), json!({"generationConfig": {"future": 1}})),
        (package("google/interactions", "gemini-2.5-flash", json!({"apiKey": "k"})), json!({"future": 1})),
        (package("mistral", "mistral-large-latest", json!({"apiKey": "k"})), json!({"future": 1})),
        (package("openai/chat", "gpt-5", json!({"apiKey": "k"})), json!({"future": 1})),
        (package("openai-compatible/responses", "m", json!({"apiKey": "k", "baseURL": "https://example.invalid/v1"})), json!({"future": 1})),
        (package("openai", "gpt-5", json!({"apiKey": "k"})), json!({"future": 1})),
    ];
    for (model, expected) in cases {
        let id = model.route.id.clone();
        let body = compile_body(&LLMRequest::new(model).prompt("Hi").provider_option("future", json!(1))).await.unwrap();
        for (key, value) in expected.as_object().unwrap() {
            match value {
                Value::Object(inner) => {
                    for (k, v) in inner {
                        assert_eq!(&body[key][k], v, "{id}: {body}");
                    }
                }
                v => assert_eq!(&body[key], v, "{id}: {body}"),
            }
        }
    }
    // A mapped field wins a collision, and a typed option the API doesn't map is still dropped.
    let body = compile_body(
        &LLMRequest::new(package("openai/chat", "gpt-5", json!({"apiKey": "k"})))
            .prompt("Hi")
            .provider_option("reasoningEffort", json!("high"))
            .provider_option("reasoning_effort", json!("low"))
            .provider_option("reasoningSummary", json!("auto")),
    )
    .await
    .unwrap();
    assert_eq!(body["reasoning_effort"], json!("high"));
    assert!(body.get("reasoningSummary").is_none(), "{body}");
    // A setting only the AI SDK reads never reaches a package (`authToken` is a credential, not an option).
    let model = package("openai/chat", "gpt-5", json!({"apiKey": "k", "authToken": "secret"}));
    let body = compile_body(&LLMRequest::new(model).prompt("Hi")).await.unwrap();
    assert!(body.get("authToken").is_none(), "{body}");
}
