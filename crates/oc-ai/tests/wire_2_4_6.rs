//! opencode 2.4.6 (packages/ai): Responses replays send every `function_call` and `custom_tool_call` input item with
//! `status: "completed"` (#68992). The tool-loop recordings upstream re-recorded for it (copied into
//! `tests/fixtures`) are replayed here request by request: each request ocd compiles must equal the recorded body
//! byte for byte, the replayed calls with their `status` included.

mod common;

use common::*;
use oc_ai::testing::{compile_text, decode_ok, Recording};
use oc_ai::*;
use serde_json::{json, Value};

fn package(name: &str, id: &str) -> LanguageModel {
    // Only the settings a provider reads: from 2.6.4 (#69839) any other key is a provider option sent as written.
    let mut settings = json!({"apiKey": "fixture"});
    if name.starts_with("azure") {
        settings["resourceName"] = json!("fixture");
    }
    if name.starts_with("alibaba") {
        settings["region"] = json!("ap-southeast-1");
    }
    oc_ai::providers::language_model(&format!("@opencode/ai/providers/{name}"), id, settings.as_object().unwrap()).unwrap()
}

fn paris_tool(name: &str, description: &str) -> ToolDefinition {
    ToolDefinition::new(
        name,
        description,
        json!({"type": "object", "properties": {"city": {"type": "string", "enum": ["Paris"]}}, "required": ["city"], "additionalProperties": false}),
    )
}

/// The input items of a recorded request.
fn recorded_input(rec: &Recording, index: usize) -> Vec<Value> {
    rec.interactions[index].request.json_body()["input"].as_array().cloned().unwrap_or_default()
}

/// Follows a recording: each request must equal the recorded one, each recorded response is decoded and kept, tool
/// results are the outputs the next recorded request sends, and a follow-up prompt is the next request's last user
/// message; `next` adjusts the request before each later turn. Returns how many replayed calls went out. `exact`
/// also compares key order (MiniMax's first request was
/// recorded before upstream reordered body keys; its cassettes match by value).
async fn follow_with(mut req: LLMRequest, rec: &Recording, exact: bool, next_turn: impl Fn(&mut LLMRequest)) -> usize {
    let mut replayed = 0;
    for (i, interaction) in rec.interactions.iter().enumerate() {
        let body = compile_text(&req).await.expect("compile");
        if exact {
            json_eq(&body, &interaction.request.body);
        } else {
            let (actual, expected): (Value, Value) =
                (serde_json::from_str(&body).unwrap(), interaction.request.json_body());
            assert_eq!(actual, expected, "\nactual:   {body}\nexpected: {}", interaction.request.body);
        }
        replayed += interaction.request.json_body()["input"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| matches!(item["type"].as_str(), Some("function_call" | "custom_tool_call")))
            .inspect(|item| assert_eq!(item["status"], "completed", "{item}"))
            .count();
        if i + 1 == rec.interactions.len() {
            break;
        }
        let events = decode_ok(&req, &interaction.response.bytes());
        let response = LLMResponse::from_events(events).expect("terminal event");
        let calls = tool_calls(&response);
        req.messages.push(response.message.clone());
        next_turn(&mut req);
        let next = recorded_input(rec, i + 1);
        if calls.is_empty() {
            let text = next.last().and_then(|m| m["content"][0]["text"].as_str()).expect("a follow-up prompt");
            req.messages.push(Message::user_text(text));
            continue;
        }
        for (id, name, _) in calls {
            let output = next
                .iter()
                .find(|item| item["type"] == "function_call_output" && item["call_id"] == id.as_str())
                .and_then(|item| item["output"].as_str())
                .expect("the recorded tool output");
            let value = serde_json::from_str::<Value>(output).unwrap_or_else(|_| json!(output));
            req.messages.push(tool_result(&id, &name, value));
        }
    }
    replayed
}

async fn follow(req: LLMRequest, rec: &Recording) -> usize {
    follow_with(req, rec, true, |_| {}).await
}

/// golden.recorded.test.ts, OpenAI Responses gpt-5.5 "tool-loop".
#[tokio::test]
async fn openai_responses_tool_loop() {
    let rec = load("responses/openai-responses-gpt-5-5-tool-loop.json");
    let req = tool_loop_request(package("openai", "gpt-5.5"), GOLDEN_SYSTEM, 80.0, None);
    assert_eq!(follow(req, &rec).await, 1);
}

/// vercel-ai-gateway.recorded.test.ts "continues Responses GPT reasoning and tools".
#[tokio::test]
async fn vercel_gateway_responses_tool_loop() {
    let rec = load("recorded/vercel-native/continues-responses-gpt-reasoning-and-tools.json");
    let req = tool_loop_request(package("vercel-ai-gateway/responses", "openai/gpt-6-luna"), GOLDEN_SYSTEM, 2048.0, None)
        .provider_option("reasoningEffort", json!("low"));
    assert_eq!(follow(req, &rec).await, 1);
}

/// vercel-ai-gateway.recorded.test.ts "continues Responses Grok reasoning and tools".
#[tokio::test]
async fn vercel_gateway_responses_grok_tool_loop() {
    let rec = load("recorded/vercel-native/continues-responses-grok-reasoning-and-tools.json");
    let req = tool_loop_request(package("vercel-ai-gateway/responses", "spacexai/grok-4.7"), GOLDEN_SYSTEM, 2048.0, None)
        .provider_option("reasoningEffort", json!("low"));
    assert_eq!(follow(req, &rec).await, 1);
}

/// "continues a tool call" on the OpenAI-compatible Responses gateways (DigitalOcean, OpenRouter, Venice).
#[tokio::test]
async fn gateway_responses_continue_a_tool_call() {
    for (dir, name, model) in [
        ("digitalocean-responses", "digitalocean/responses", "openai-gpt-5.4-mini"),
        ("openrouter-responses", "openrouter/responses", "openai/gpt-5.4-mini"),
        ("venice-responses", "venice/responses", "openai-gpt-54-mini"),
    ] {
        let rec = load(&format!("recorded/{dir}/continues-a-tool-call.json"));
        let req = tool_loop_request(package(name, model), LOOP_SYSTEM, 256.0, None);
        assert_eq!(follow(req, &rec).await, 1, "{dir}");
    }
}

/// meta.recorded.test.ts "replays encrypted reasoning through a tool loop".
#[tokio::test]
async fn meta_responses_tool_loop() {
    let rec = load("recorded/meta-responses/replays-encrypted-reasoning-through-a-tool-loop.json");
    let mut req = LLMRequest::new(package("meta/responses", "muse-spark-1.3"))
        .prompt("Look up the current weather in Paris using lookup_weather before answering. After receiving the result, report Paris's weather in one short sentence.")
        .tool(paris_tool("lookup_weather", "Look up the current weather for a city"))
        .provider_option("reasoningEffort", json!("low"));
    req.tool_choice = Some(ToolChoice::from_str("auto"));
    req.generation = Some(GenerationOptions { max_tokens: Some(1024.0), ..Default::default() });
    assert_eq!(follow(req, &rec).await, 1);
}

/// minimax.recorded.test.ts "M3 continues a tool loop with effort minimal".
#[tokio::test]
async fn minimax_responses_tool_loop() {
    let rec = load("recorded/minimax-responses/m3-continues-a-tool-loop-with-effort-minimal.json");
    let mut req = LLMRequest::new(package("minimax/responses", "MiniMax-M3"))
        .prompt("Look up the current weather in Paris using get_weather before answering. After receiving the result, report the weather in one short sentence.")
        .tool(paris_tool("get_weather", "Get the current weather in a city"))
        .provider_option("reasoningEffort", json!("minimal"));
    req.tool_choice = Some(ToolChoice::from_str("auto"));
    req.generation = Some(GenerationOptions { max_tokens: Some(1536.0), ..Default::default() });
    // The follow-up turns tools off.
    assert_eq!(follow_with(req, &rec, false, |r| r.tool_choice = Some(ToolChoice::from_str("none"))).await, 1);
}

/// moonshot.recorded.test.ts "Kimi K3 preserves reasoning through a tool loop and follow-up" (Responses).
#[tokio::test]
async fn moonshot_responses_tool_loop_and_follow_up() {
    let rec = load("recorded/moonshot-responses/kimi-k3-preserves-reasoning-through-a-tool-loop-and-follow-up.json");
    let mut req = LLMRequest::new(package("moonshot/responses", "kimi-k3"))
        .prompt("Use get_weather to look up the current weather in Paris. After receiving the result, report the weather in one short sentence.")
        .tool(paris_tool("get_weather", "Get the current weather in a city"))
        .provider_option("reasoningEffort", json!("low"));
    req.generation = Some(GenerationOptions { max_tokens: Some(4096.0), ..Default::default() });
    assert_eq!(follow(req, &rec).await, 2);
}

/// alibaba.recorded.test.ts "Qwen 3.8 Max replays reasoning through a tool loop and follow-up" (Responses).
#[tokio::test]
async fn alibaba_responses_tool_loop_and_follow_up() {
    let rec = load("recorded/alibaba-responses/qwen-3-8-max-replays-reasoning-through-a-tool-loop-and-follow-up.json");
    let prompt = recorded_input(&rec, 0)[0]["content"][0]["text"].as_str().unwrap().to_string();
    let mut req = LLMRequest::new(package("alibaba/responses", "qwen3.8-max"))
        .prompt(&prompt)
        .tool(paris_tool("get_weather", "Get the current weather in a city"))
        .provider_option("reasoningEffort", json!("medium"))
        .provider_option("store", json!(false));
    req.generation = Some(GenerationOptions { max_tokens: Some(4096.0), ..Default::default() });
    assert_eq!(follow(req, &rec).await, 2);
}

/// azure.recorded.test.ts "Responses continues after a tool result": the history as given.
#[tokio::test]
async fn azure_responses_continues_after_a_tool_result() {
    let rec = load("recorded/azure/responses-continues-after-a-tool-result.json");
    let tool = ToolDefinition::new(
        "lookup_weather",
        "Look up the current weather for a city",
        json!({"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}),
    );
    let mut req = LLMRequest::new(package("azure/responses", "gpt-5.6-luna")).tool(tool);
    req.messages = serde_json::from_value(json!([
        {"role": "user", "content": [{"type": "text", "text": "What is the weather in Paris?"}]},
        {"role": "assistant", "content": [{"type": "tool-call", "id": "call_paris_1", "name": "lookup_weather", "input": {"city": "Paris"}}]},
        {"role": "tool", "content": [{"type": "tool-result", "id": "call_paris_1", "name": "lookup_weather", "result": {"type": "text", "value": "18C, light rain"}}]},
    ]))
    .unwrap();
    assert_eq!(follow(req, &rec).await, 1);
}
