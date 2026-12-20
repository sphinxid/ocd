//! opencode 2.6.4 (packages/ai) media on the wire: audio input on OpenAI Responses (#70188), on Chat Completions,
//! Mistral and Meta Responses with Alibaba's data URLs (#70699), Muse tool-result audio moved to a user message
//! (#70234) and images in Cohere tool results (#70718).

mod common;

use oc_ai::testing::compile_body;
use oc_ai::*;
use serde_json::{json, Value};

fn package(name: &str, id: &str, settings: Value) -> LanguageModel {
    oc_ai::providers::language_model(&format!("@opencode/ai/providers/{name}"), id, settings.as_object().unwrap()).unwrap()
}

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}

fn base64_media(data: &str, mime: &str) -> Value {
    json!({"type": "media", "media": {"source": {"type": "base64", "data": data, "mediaType": mime}}})
}

fn file(uri: &str, mime: &str) -> Value {
    json!({"type": "file", "uri": uri, "mime": mime})
}

fn tool(id: &str, name: &str, value: Vec<Value>) -> Message {
    message(json!({"role": "tool", "content": [{"type": "tool-result", "id": id, "name": name, "result": {"type": "content", "value": value}}]}))
}

fn call(id: &str, name: &str) -> Value {
    json!({"type": "tool-call", "id": id, "name": name, "input": {}})
}

async fn error(req: &LLMRequest) -> AIError {
    compile_body(req).await.expect_err("the request should be refused")
}

// openai-responses.test.ts: "lowers inline audio as input_audio"
#[tokio::test]
async fn responses_lowers_inline_audio_as_input_audio() {
    let model = package("openai", "gpt-5", json!({"apiKey": "test"}));
    let mut pcm = base64_media("AAECAw==", "audio/pcm");
    pcm["media"]["info"] = json!({"sampleRate": 16000});
    let req = LLMRequest::new(model)
        .message(message(json!({"role": "user", "content": [base64_media("UklGRg==", "audio/wav"), pcm]})))
        .message(message(json!({"role": "assistant", "content": [call("call_1", "record")]})))
        .message(tool("call_1", "record", vec![file("data:audio/mpeg;base64,AAECAw==", "audio/mpeg")]));
    let body = compile_body(&req).await.unwrap();
    assert_eq!(
        body["input"],
        json!([
            {"type": "message", "role": "user", "content": [
                {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="},
                {"type": "input_audio", "audio_url": "data:audio/pcm;base64,AAECAw==", "format": {"type": "audio/pcm", "sample_rate": 16000}},
            ]},
            {"type": "function_call", "call_id": "call_1", "name": "record", "arguments": "{}", "status": "completed"},
            {"type": "function_call_output", "call_id": "call_1", "output": [{"type": "input_audio", "audio_url": "data:audio/mpeg;base64,AAECAw=="}]},
        ])
    );
    // Other files still go as `input_file`.
    let req = LLMRequest::new(package("openai", "gpt-5", json!({"apiKey": "test"})))
        .message(message(json!({"role": "assistant", "content": [call("call_1", "fetch")]})))
        .message(tool("call_1", "fetch", vec![file("data:application/zip;base64,AAECAw==", "application/zip")]));
    let body = compile_body(&req).await.unwrap();
    assert_eq!(body["input"][1]["output"], json!([{"type": "input_file", "filename": "file", "file_data": "data:application/zip;base64,AAECAw=="}]));
}

// openai-chat.test.ts: "sends inline user and tool audio as raw base64 with Chat format names"
#[tokio::test]
async fn chat_sends_inline_user_and_tool_audio_as_raw_base64_with_format_names() {
    let model = package("openai/chat", "gpt-4o-audio-preview", json!({"apiKey": "test"}));
    let bytes = json!({"type": "media", "media": {"source": {"type": "bytes", "data": "UklGRg==", "mediaType": "audio/x-wav"}}});
    let req = LLMRequest::new(model)
        .message(message(json!({"role": "user", "content": [bytes]})))
        .message(message(json!({"role": "assistant", "content": [call("call_audio", "read")]})))
        .message(tool("call_audio", "read", vec![json!({"type": "text", "text": "clip.mp3"}), file("data:audio/mpeg;base64,SUQz", "audio/mpeg")]));
    let body = compile_body(&req).await.unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages[0], json!({"role": "user", "content": [{"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}]}));
    assert_eq!(
        messages[messages.len() - 2..],
        [
            json!({"role": "tool", "tool_call_id": "call_audio", "content": "clip.mp3"}),
            json!({"role": "user", "content": [{"type": "input_audio", "input_audio": {"data": "SUQz", "format": "mp3"}}]}),
        ]
    );
}

// openai-chat.test.ts: "rejects unsupported documents" and "requires inline data for PDF and audio files"
#[tokio::test]
async fn chat_rejects_unsupported_documents_and_needs_inline_pdf_and_audio() {
    let model = || package("openai/chat", "gpt-4o-audio-preview", json!({"apiKey": "test"}));
    let req = LLMRequest::new(model()).message(message(json!({"role": "user", "content": [base64_media("AAECAw==", "application/zip")]})));
    assert!(error(&req).await.message.contains("OpenAI Chat does not support media type application/zip"));
    for mime in ["application/pdf", "audio/wav"] {
        let part = json!({"type": "media", "media": {"source": {"type": "url", "url": "https://example.com/file", "mediaType": mime}}});
        let req = LLMRequest::new(model()).message(message(json!({"role": "user", "content": [part]})));
        let message = error(&req).await.message;
        assert!(message.contains("OpenAI Chat requires inline media"), "{mime}: {message}");
    }
}

// alibaba.test.ts: "Alibaba Chat takes input_audio data URLs"
#[tokio::test]
async fn alibaba_chat_takes_input_audio_data_urls() {
    let model = package("alibaba", "qwen-omni-turbo", json!({"region": "ap-southeast-1", "apiKey": "fixture"}));
    let req = LLMRequest::new(model).message(message(json!({"role": "user", "content": [base64_media("UklGRg==", "audio/wav")]})));
    let body = compile_body(&req).await.unwrap();
    assert_eq!(
        body["messages"][0]["content"],
        json!([{"type": "input_audio", "input_audio": {"data": "data:audio/wav;base64,UklGRg==", "format": "wav"}}])
    );
}

// mistral-chat.test.ts: "lowers media URLs and documents" with 2.6.4's audio parts
#[tokio::test]
async fn mistral_sends_inline_audio_as_base64() {
    let model = package("mistral", "mistral-small-latest", json!({"apiKey": "test"}));
    let url = json!({"type": "media", "media": {"source": {"type": "url", "url": "https://assets.example.test/input.png", "mediaType": "image/png"}}});
    let req = LLMRequest::new(model).message(message(json!({"role": "user", "content": [url, base64_media("UklGRg==", "audio/wav")]}))).message(tool(
        "Ab12Cd34E",
        "inspect",
        vec![
            json!({"type": "text", "text": "Result"}),
            file("https://assets.example.test/output.jpg", "image/jpeg"),
            file("cGRm", "application/pdf"),
            file("data:audio/mpeg;base64,SUQz", "audio/mpeg"),
        ],
    ));
    let body = compile_body(&req).await.unwrap();
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": [
                {"type": "image_url", "image_url": "https://assets.example.test/input.png"},
                {"type": "input_audio", "input_audio": "UklGRg=="},
            ]},
            {"role": "tool", "tool_call_id": "Ab12Cd34E", "name": "inspect", "content": [
                {"type": "text", "text": "Result"},
                {"type": "image_url", "image_url": "https://assets.example.test/output.jpg"},
                {"type": "document_url", "document_url": "data:application/pdf;base64,cGRm"},
                {"type": "input_audio", "input_audio": "SUQz"},
            ]},
        ])
    );
}

fn muse_messages() -> Vec<Message> {
    vec![
        message(json!({"role": "assistant", "content": [call("call_mixed", "read"), call("call_audio", "read")]})),
        tool(
            "call_mixed",
            "read",
            vec![
                json!({"type": "text", "text": "clip.wav"}),
                file("data:audio/wav;base64,UklGRg==", "audio/wav"),
                file("data:image/png;base64,AAECAw==", "image/png"),
            ],
        ),
        tool("call_audio", "read", vec![file("data:audio/mpeg;base64,SUQz", "audio/mpeg")]),
    ]
}

async fn input(model: LanguageModel, messages: Vec<Message>) -> Vec<Value> {
    let mut req = LLMRequest::new(model);
    for m in messages {
        req = req.message(m);
    }
    compile_body(&req).await.unwrap()["input"].as_array().unwrap().clone()
}

// openai-responses.test.ts: "moves tool-result audio, not images, to a user message for Meta's Muse models"
#[tokio::test]
async fn moves_tool_result_audio_not_images_to_a_user_message_for_muse_models() {
    let calls = [
        json!({"type": "function_call", "call_id": "call_mixed", "name": "read", "arguments": "{}", "status": "completed"}),
        json!({"type": "function_call", "call_id": "call_audio", "name": "read", "arguments": "{}", "status": "completed"}),
    ];
    let mut zen = package("openai", "muse-wonder-1.0", json!({"apiKey": "test", "baseURL": "https://opencode.ai/inference/openai/v1"}));
    zen.provider = "opencode".into();
    let got = input(zen, muse_messages()).await;
    assert_eq!(
        got,
        [
            calls[0].clone(),
            calls[1].clone(),
            json!({"type": "function_call_output", "call_id": "call_mixed", "output": [
                {"type": "input_text", "text": "clip.wav"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAECAw==", "detail": "auto"},
            ]}),
            json!({"type": "function_call_output", "call_id": "call_audio", "output": "Audio attached in the following user message."}),
            json!({"type": "message", "role": "user", "content": [
                {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="},
                {"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQz"},
            ]}),
        ],
        "a gateway's Muse model gets the Meta workaround"
    );

    let got = input(package("meta/responses", "muse-spark-1.3", json!({"apiKey": "test"})), muse_messages()).await;
    assert_eq!(
        got.last().unwrap()["content"],
        json!([
            {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="},
            {"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQz"},
        ]),
        "Meta's own API moves native audio parts"
    );

    let got = input(package("openrouter/responses", "meta/muse-spark-1.3", json!({"apiKey": "test"})), muse_messages()).await;
    let last = got.last().unwrap();
    assert_eq!(last["role"], json!("user"), "a gateway on the generic Responses route moves it too");
    assert_eq!(last["content"][0]["type"], json!("input_file"));
    assert_eq!(last["content"][0]["file_data"], json!("data:audio/wav;base64,UklGRg=="));
    assert_eq!(last["content"][1]["file_data"], json!("data:audio/mpeg;base64,SUQz"));

    let got = input(package("openai", "gpt-5", json!({"apiKey": "test"})), muse_messages()).await;
    assert_eq!(
        got.last().unwrap(),
        &json!({"type": "function_call_output", "call_id": "call_audio", "output": [{"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQz"}]}),
        "other models keep audio in the tool output"
    );
}

// cohere.test.ts: "Cohere keeps images and text in their original tool results"
#[tokio::test]
async fn cohere_keeps_images_and_text_in_their_original_tool_results() {
    let model = || package("cohere", "command-a-plus-05-2026", json!({"apiKey": "test"}));
    let url = "https://example.com/second.jpg";
    let req = LLMRequest::new(model())
        .message(tool(
            "first",
            "read",
            vec![json!({"type": "text", "text": "Before"}), file("data:image/png;base64,AQID", "image/png"), json!({"type": "text", "text": "After"})],
        ))
        .message(tool("second", "read", vec![file(url, "image/jpeg")]));
    let body = compile_body(&req).await.unwrap();
    assert_eq!(
        body["messages"],
        json!([
            {"role": "tool", "tool_call_id": "first", "content": [
                {"type": "text", "text": "Before"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AQID"}},
                {"type": "text", "text": "After"},
            ]},
            {"role": "tool", "tool_call_id": "second", "content": [{"type": "image_url", "image_url": {"url": url}}]},
        ])
    );

    // cohere.test.ts: "Cohere rejects unsupported media instead of silently dropping it"
    let req = LLMRequest::new(model()).message(message(json!({"role": "user", "content": [base64_media("JVBERi0=", "application/pdf")]})));
    assert_eq!(error(&req).await.tag(), "InvalidRequest");
    let req = LLMRequest::new(model()).message(tool("audio", "read", vec![file("data:audio/wav;base64,Zm9v", "audio/wav")]));
    let failure = error(&req).await;
    assert_eq!(failure.tag(), "InvalidRequest");
    assert!(failure.message.contains("audio/wav"), "{}", failure.message);
}
