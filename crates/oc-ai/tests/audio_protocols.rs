//! Upstream's speech and transcription unit tests (`packages/ai/test/speech.test.ts`, `transcription.test.ts`,
//! `provider/xai-speech.test.ts`) against local mock servers: what the recordings can't cover, such as requests
//! rejected before sending, failure classification and job reads.

#[path = "common/http_mock.rs"]
mod http_mock;

use futures::StreamExt;
use http_mock::{mock, Req, Resp};
use oc_ai::error::{AIError, ErrorKind};
use oc_ai::image::Polling;
use oc_ai::media::MediaAsset;
use oc_ai::speech::{self, SpeechEvent, SpeechRequest, Voice};
use oc_ai::transcription::{self, TranscriptionEvent, TranscriptionRequest};
use oc_ai::types::HttpOptions;
use oc_ai::video::VideoStatus;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

fn object(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn speech_model(package: &str, id: &str, base: &str) -> speech::SpeechModel {
    let s = object(json!({ "apiKey": "test", "baseURL": base }));
    match package.strip_prefix("library:") {
        Some(provider) => oc_ai::providers::media::library_speech_model(provider, id, &s),
        None => oc_ai::providers::media::speech_model(&format!("@opencode/ai/providers/{package}"), id, &s),
    }
    .unwrap()
    .unwrap()
}

fn transcription_model(package: &str, id: &str, base: &str) -> transcription::TranscriptionModel {
    let key = if package == "library:assemblyai" { "aai-key" } else { "test" };
    let s = object(json!({ "apiKey": key, "baseURL": base }));
    match package.strip_prefix("library:") {
        Some(provider) => oc_ai::providers::media::library_transcription_model(provider, id, &s),
        None => oc_ai::providers::media::transcription_model(&format!("@opencode/ai/providers/{package}"), id, &s),
    }
    .unwrap()
    .unwrap()
}

fn bytes(body: &str, content_type: &str) -> Resp {
    Resp { status: 200, headers: vec![("content-type".into(), content_type.into())], body: body.into() }
}

fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

/// A server that must never be reached: tests check it saw no request.
async fn unreachable() -> http_mock::Mock {
    mock(|_, _| Resp::text(500, "an unsupported request reached the network")).await
}

fn operation(error: &AIError) -> (String, Option<String>) {
    match &error.kind {
        ErrorKind::UnsupportedOperation { operation, .. } => ("Unsupported".into(), Some(operation.clone())),
        ErrorKind::InvalidRequest { .. } => ("InvalidRequest".into(), None),
        other => (format!("{other:?}"), None),
    }
}

fn pair(tag: &str, op: Option<&str>) -> (String, Option<String>) {
    (tag.into(), op.map(String::from))
}

async fn speech_events(request: SpeechRequest) -> Result<Vec<SpeechEvent>, AIError> {
    let mut stream = speech::stream(&reqwest::Client::new(), request).await?;
    let mut events = vec![];
    while let Some(event) = stream.next().await {
        events.push(event?);
    }
    Ok(events)
}

fn kinds(events: &[SpeechEvent]) -> Vec<&'static str> {
    events
        .iter()
        .map(|e| match e {
            SpeechEvent::AudioDelta(_) => "audio-delta",
            SpeechEvent::Timestamps(_) => "timestamps",
            SpeechEvent::Finish { .. } => "finish",
        })
        .collect()
}

fn info(asset: &MediaAsset) -> Value {
    serde_json::to_value(asset.info.clone().unwrap_or_default()).unwrap()
}

fn request(model: speech::SpeechModel, build: impl FnOnce(&mut SpeechRequest)) -> SpeechRequest {
    let mut request = SpeechRequest::new(model, "Hi");
    build(&mut request);
    request
}

const VOICE: &str = "JBFqnCBsd6RMkjVDRZzb";

// ---- speech --------------------------------------------------------------------------------------------------

#[tokio::test]
async fn google_wav_output_stays_wav() {
    let body = json!({ "candidates": [{ "content": { "parts": [{ "inlineData": { "mimeType": "audio/wav", "data": "UklGRi4uLi5XQVZFZm10IA==" } }] }, "finishReason": "STOP" }] });
    let server = mock(move |_, _| Resp::json(200, body.clone())).await;
    let model = speech_model("google/speech", "gemini-3.8-flash-tts", &format!("{}/v1beta", server.base));
    let response = speech::generate(&reqwest::Client::new(), SpeechRequest::new(model, "Hi")).await.unwrap();
    assert_eq!(response.audio.media_type(), "audio/wav");
    assert_eq!(info(&response.audio)["format"], "wav");
    assert!(info(&response.audio).get("encoding").is_none());
    assert_eq!(response.audio.decoded_bytes().unwrap(), b"RIFF....WAVEfmt ");
}

#[tokio::test]
async fn openai_audio_is_described_in_the_format_the_body_asked_for() {
    let server = mock(|_, _| bytes("\u{1}\u{2}", "application/octet-stream")).await;
    let model = speech_model("openai/speech", "gpt-4o-mini-tts", &format!("{}/v1", server.base));
    let client = reqwest::Client::new();
    let pcm = speech::generate(
        &client,
        request(model.clone(), |r| {
            r.format = Some("mp3".into());
            r.provider_options = Some(object(json!({ "response_format": "pcm" })));
        }),
    )
    .await
    .unwrap();
    let wav = speech::generate(
        &client,
        request(model, |r| r.http = Some(HttpOptions { body: Some(object(json!({ "response_format": "wav" }))), ..Default::default() })),
    )
    .await
    .unwrap();
    assert_eq!(pcm.audio.media_type(), "audio/pcm");
    assert_eq!(info(&pcm.audio), json!({ "format": "pcm", "encoding": "pcm_s16le", "sampleRate": 24000.0, "channels": 1.0 }));
    assert_eq!(wav.audio.media_type(), "audio/wav");
    assert_eq!(info(&wav.audio)["format"], "wav");
}

#[tokio::test]
async fn deepgram_raw_encodings_default_to_a_wav_container() {
    let server = mock(|_, _| bytes("RIFF....WAVEfmt ", "audio/wav")).await;
    let model = speech_model("library:deepgram", "aura-2-thalia-en", &server.base);
    let response =
        speech::generate(&reqwest::Client::new(), request(model, |r| r.provider_options = Some(object(json!({ "encoding": "mulaw" })))))
            .await
            .unwrap();
    assert_eq!(response.audio.media_type(), "audio/wav");
    assert_eq!(info(&response.audio)["format"], "wav");
}

#[tokio::test]
async fn headerless_deepgram_pcm_always_has_a_sample_rate() {
    let server = mock(|_, _| bytes("\u{1}\u{2}", "audio/basic")).await;
    let model = speech_model("library:deepgram", "aura-2-thalia-en", &server.base);
    let client = reqwest::Client::new();
    let requested = speech::generate(
        &client,
        request(model.clone(), |r| r.provider_options = Some(object(json!({ "encoding": "mulaw", "container": "none", "sampleRate": 16000 })))),
    )
    .await
    .unwrap();
    let defaulted =
        speech::generate(&client, request(model, |r| r.provider_options = Some(object(json!({ "encoding": "alaw", "container": "none" })))))
            .await
            .unwrap();
    assert_eq!(info(&requested.audio), json!({ "format": "pcm", "encoding": "pcm_mulaw", "sampleRate": 16000.0, "channels": 1.0 }));
    assert_eq!(info(&defaulted.audio), json!({ "format": "pcm", "encoding": "pcm_alaw", "sampleRate": 8000.0, "channels": 1.0 }));
}

#[tokio::test]
async fn gemini_3_8_unary_requests_reject_raw_pcm_before_sending() {
    let server = unreachable().await;
    for id in ["gemini-3.8-flash-tts", "gemini-3.8-flash-lite-tts"] {
        let model = speech_model("google/speech", id, &format!("{}/v1beta", server.base));
        let error = speech::generate(&reqwest::Client::new(), request(model, |r| r.format = Some("pcm".into()))).await.unwrap_err();
        assert_eq!(operation(&error).0, "Unsupported");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn what_a_provider_cannot_produce_is_rejected_before_sending() {
    let server = unreachable().await;
    let client = reqwest::Client::new();
    let openai = speech_model("openai/speech", "gpt-4o-mini-tts", &format!("{}/v1", server.base));
    let google = speech_model("google/speech", "gemini-2.5-flash-preview-tts", &format!("{}/v1beta", server.base));
    let elevenlabs = speech_model("library:elevenlabs", "eleven_flash_v2_5", &server.base);
    let cartesia = speech_model("library:cartesia", "sonic-3", &server.base);
    let deepgram = speech_model("library:deepgram", "aura-2-thalia-en", &server.base);
    let voice = || Some(Voice::Name(VOICE.into()));
    let mut errors = vec![];
    errors.push(speech::generate(&client, request(openai.clone(), |r| r.timestamps = Some(true))).await.unwrap_err());
    errors.push(speech::generate(&client, request(openai.clone(), |r| r.format = Some("ogg".into()))).await.unwrap_err());
    errors.push(speech::generate(&client, request(google.clone(), |r| r.format = Some("mp3".into()))).await.unwrap_err());
    errors.push(speech::generate(&client, request(google.clone(), |r| r.instructions = Some("Warm.".into()))).await.unwrap_err());
    errors.push(
        speech_events(request(elevenlabs, |r| {
            r.voice = voice();
            r.format = Some("wav".into());
        }))
        .await
        .unwrap_err(),
    );
    errors.push(
        speech_events(request(cartesia, |r| {
            r.voice = voice();
            r.format = Some("mp3".into());
        }))
        .await
        .unwrap_err(),
    );
    errors.push(speech::generate(&client, request(deepgram, |r| r.voice = Some(Voice::Name("thalia".into())))).await.unwrap_err());
    assert_eq!(
        errors.iter().map(operation).collect::<Vec<_>>(),
        [
            pair("Unsupported", Some("media.timestamps")),
            pair("Unsupported", Some("media.format")),
            pair("Unsupported", Some("media.format")),
            pair("Unsupported", Some("media.instructions")),
            pair("Unsupported", Some("media.format")),
            pair("Unsupported", Some("media.format")),
            pair("Unsupported", Some("media.voice")),
        ]
    );
    let routes = |e: &AIError| match &e.kind {
        ErrorKind::UnsupportedOperation { provider, route, .. } => (provider.clone(), route.clone()),
        _ => (None, None),
    };
    assert_eq!(routes(&errors[1]), (Some("openai".into()), Some("openai-speech".into())));
    assert_eq!(routes(&errors[2]), (Some("google".into()), Some("google-speech".into())));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn timestamps_false_is_not_asking_for_timestamps() {
    let gemini = json!({ "candidates": [{ "content": { "parts": [{ "inlineData": { "mimeType": "audio/L16;codec=pcm;rate=24000", "data": "AQID" } }] }, "finishReason": "STOP" }] });
    let server = mock(move |req: &Req, _| {
        if req.path.contains("gemini") {
            Resp::json(200, gemini.clone())
        } else {
            bytes("\u{1}\u{2}\u{3}", "audio/mpeg")
        }
    })
    .await;
    let client = reqwest::Client::new();
    let models = [
        speech_model("openai/speech", "gpt-4o-mini-tts", &format!("{}/v1", server.base)),
        speech_model("google/speech", "gemini-2.5-flash-preview-tts", &format!("{}/v1beta", server.base)),
        speech_model("library:deepgram", "aura-2-thalia-en", &server.base),
    ];
    for model in &models {
        let response = speech::generate(&client, request(model.clone(), |r| r.timestamps = Some(false))).await.unwrap();
        assert_eq!(response.audio.decoded_bytes().unwrap(), [1, 2, 3]);
    }
    let sent = server.requests().len();
    for model in &models {
        let error = speech::generate(&client, request(model.clone(), |r| r.timestamps = Some(true))).await.unwrap_err();
        assert_eq!(operation(&error), pair("Unsupported", Some("media.timestamps")));
    }
    assert_eq!(server.requests().len(), sent);
}

#[tokio::test]
async fn stream_failures_are_classified_with_the_payload_and_http_context() {
    let bad_frame = json!({ "type": "speech.audio.delta", "audio": "not base64!" }).to_string();
    let cartesia_error = json!({ "type": "error", "done": true, "status_code": 400, "title": "Invalid model", "message": "Nope" });
    let blocked = json!({ "promptFeedback": { "blockReason": "PROHIBITED_CONTENT" } });
    let client = reqwest::Client::new();

    let server = mock(|_, _| bytes(&sse(&[json!({ "type": "speech.audio.delta", "audio": "AQI=" })]), "text/event-stream")).await;
    let truncated = speech_events(SpeechRequest::new(speech_model("openai/speech", "gpt-4o-mini-tts", &format!("{}/v1", server.base)), "Hi")).await.unwrap_err();
    assert!(matches!(&truncated.kind, ErrorKind::InvalidProviderOutput { classification: Some(c), .. } if c == "incomplete-stream"), "{truncated:?}");
    assert_eq!(truncated.http.as_ref().map(|h| h.status), Some(200));

    let frame = bad_frame.clone();
    let server = mock(move |_, _| bytes(&format!("data: {frame}\n\n"), "text/event-stream")).await;
    let invalid = speech_events(SpeechRequest::new(speech_model("openai/speech", "gpt-4o-mini-tts", &format!("{}/v1", server.base)), "Hi")).await.unwrap_err();
    assert!(matches!(&invalid.kind, ErrorKind::InvalidProviderOutput { .. }), "{invalid:?}");
    assert_eq!(invalid.body.as_deref(), Some(bad_frame.as_str()));
    assert_eq!(invalid.http.as_ref().map(|h| h.status), Some(200));

    let event = cartesia_error.clone();
    let server = mock(move |_, _| bytes(&sse(&[event.clone()]), "text/event-stream")).await;
    let model = speech_model("library:cartesia", "sonic-3", &server.base);
    let provider = speech_events(request(model, |r| r.voice = Some(Voice::Name(VOICE.into())))).await.unwrap_err();
    assert!(matches!(&provider.kind, ErrorKind::InvalidRequest { .. }), "{provider:?}");
    assert_eq!(provider.body, Some(cartesia_error.to_string()));
    assert_eq!(provider.message, "Cartesia stream failed (Invalid model): Nope");

    let body = blocked.clone();
    let server = mock(move |_, _| Resp::json(200, body.clone())).await;
    let model = speech_model("google/speech", "gemini-2.5-flash-preview-tts", &format!("{}/v1beta", server.base));
    let policy = speech::generate(&client, SpeechRequest::new(model, "Hi")).await.unwrap_err();
    assert!(matches!(&policy.kind, ErrorKind::ContentPolicy), "{policy:?}");
    assert_eq!(policy.body, Some(blocked.to_string()));
}

#[tokio::test]
async fn unknown_openai_speech_stream_events_are_ignored() {
    let body = sse(&[
        json!({ "type": "speech.audio.delta", "audio": "AQI=" }),
        json!({ "type": "speech.audio.future", "value": 1 }),
        json!({ "type": "speech.audio.done" }),
    ]);
    let server = mock(move |_, _| bytes(&body, "text/event-stream")).await;
    let events = speech_events(SpeechRequest::new(speech_model("openai/speech", "gpt-4o-mini-tts", &format!("{}/v1", server.base)), "Hi")).await.unwrap();
    assert_eq!(kinds(&events), ["audio-delta", "finish"]);
}

/// A server that sends its body in the given pieces, pausing between them.
async fn chunked(pieces: Vec<String>, content_type: &'static str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            if http_mock::read_request(&mut socket).await.is_none() {
                continue;
            }
            let head = format!("HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\nconnection: close\r\n\r\n");
            let _ = socket.write_all(head.as_bytes()).await;
            for piece in &pieces {
                let _ = socket.write_all(piece.as_bytes()).await;
                let _ = socket.flush().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let _ = socket.shutdown().await;
        }
    });
    (base, task)
}

#[tokio::test]
async fn elevenlabs_timestamped_records_split_across_chunks() {
    use base64::Engine;
    let record = |bytes: &[u8], character: &str, start: f64| {
        json!({
            "audio_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
            "alignment": { "characters": [character], "character_start_times_seconds": [start], "character_end_times_seconds": [start + 0.1] },
        })
        .to_string()
    };
    let first = record(&[1, 2], "H", 0.0);
    let second = record(&[3], "i", 0.1);
    let (base, task) = chunked(vec![format!("{first}\n{}", &second[..10]), format!("{}\n", &second[10..])], "application/json").await;
    let model = speech_model("library:elevenlabs", "eleven_flash_v2_5", &base);
    let events = speech_events(request(model, |r| {
        r.voice = Some(Voice::Name(VOICE.into()));
        r.timestamps = Some(true);
    }))
    .await
    .unwrap();
    task.abort();
    assert_eq!(kinds(&events), ["audio-delta", "timestamps", "audio-delta", "timestamps", "finish"]);
    let items: Vec<_> = events
        .iter()
        .filter_map(|e| if let SpeechEvent::Timestamps(items) = e { Some(items.clone()) } else { None })
        .flatten()
        .map(|t| (t.text, t.start_seconds, (t.end_seconds * 10.0).round() / 10.0))
        .collect();
    assert_eq!(items, [("H".to_string(), 0.0, 0.1), ("i".to_string(), 0.1, 0.2)]);
    let Some(SpeechEvent::Finish { audio, .. }) = events.last() else { panic!() };
    assert_eq!(audio.decoded_bytes().unwrap(), [1, 2, 3]);
}

#[tokio::test]
async fn non_positive_or_non_finite_speeds_are_rejected_before_sending() {
    let server = unreachable().await;
    let model = speech_model("openai/speech", "gpt-4o-mini-tts", &format!("{}/v1", server.base));
    for speed in [0.0, -0.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let generated = speech::generate(&reqwest::Client::new(), request(model.clone(), |r| r.speed = Some(speed))).await.unwrap_err();
        let streamed = speech_events(request(model.clone(), |r| r.speed = Some(speed))).await.unwrap_err();
        assert_eq!(operation(&generated).0, "InvalidRequest");
        assert_eq!(operation(&streamed).0, "InvalidRequest");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn unusable_speech_usage_headers_are_ignored() {
    let client = reqwest::Client::new();
    for header in ["", "   ", "-5", "NaN", "Infinity"] {
        let server = mock(move |_, _| bytes("ID3\u{3}", "audio/mpeg").with("dg-char-count", header).with("character-cost", header)).await;
        let dg = speech::generate(&client, SpeechRequest::new(speech_model("library:deepgram", "aura-2-thalia-en", &server.base), "Hi")).await.unwrap();
        assert!(dg.usage.is_none(), "{header:?}");
        let el = speech::generate(
            &client,
            request(speech_model("library:elevenlabs", "eleven_flash_v2_5", &server.base), |r| r.voice = Some(Voice::Name("voice-1".into()))),
        )
        .await
        .unwrap();
        assert!(el.usage.is_none(), "{header:?}");
    }
    let server = mock(|_, _| bytes("ID3\u{3}", "audio/mpeg").with("dg-char-count", " 12 ")).await;
    let valid = speech::generate(&client, SpeechRequest::new(speech_model("library:deepgram", "aura-2-thalia-en", &server.base), "Hi")).await.unwrap();
    assert_eq!(valid.usage.unwrap().experimental.unwrap()["inputCharacters"], json!(12));
}

// ---- xAI speech ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn xai_speaks_through_tts_with_its_voice_language_and_codec() {
    let server = mock(|_, _| bytes("RIFF", "audio/wav")).await;
    let model = speech_model("xai/speech", "grok-tts", &format!("{}/v1", server.base));
    let response = speech::generate(
        &reqwest::Client::new(),
        request(model, |r| {
            r.text = "So I walked in and [pause] there it was.".into();
            r.voice = Some(Voice::Name("rex".into()));
            r.format = Some("wav".into());
            r.speed = Some(1.2);
            r.provider_options = Some(object(json!({ "text_normalization": true, "future_option": 1 })));
        }),
    )
    .await
    .unwrap();
    assert_eq!(response.audio.media_type(), "audio/wav");
    let i = info(&response.audio);
    assert_eq!((i["format"].clone(), i["sampleRate"].clone()), (json!("wav"), json!(24000.0)));
    assert_eq!(response.audio.decoded_bytes().unwrap(), b"RIFF");
    let sent = server.requests();
    assert_eq!(sent[0].path, "/v1/tts");
    assert_eq!(sent[0].header("authorization"), Some("Bearer test"));
    assert_eq!(
        sent[0].json(),
        json!({
            "text": "So I walked in and [pause] there it was.",
            "voice_id": "rex",
            "language": "auto",
            "output_format": { "codec": "wav", "sample_rate": 24000 },
            "speed": 1.2,
            "text_normalization": true,
            "future_option": 1,
        })
    );
}

#[tokio::test]
async fn xai_streams_headerless_pcm_with_the_default_voice() {
    let server = mock(|_, _| bytes("\u{0}\u{1}\u{2}\u{3}", "audio/pcm")).await;
    let model = speech_model("xai/speech", "grok-tts", &format!("{}/v1", server.base));
    let events = speech_events(request(model, |r| {
        r.text = "Hello".into();
        r.format = Some("pcm".into());
        r.language = Some("en".into());
    }))
    .await
    .unwrap();
    assert!(events.iter().any(|e| matches!(e, SpeechEvent::AudioDelta(_))));
    let Some(SpeechEvent::Finish { audio, .. }) = events.last() else { panic!() };
    let i = info(audio);
    assert_eq!((i["encoding"].clone(), i["sampleRate"].clone(), i["channels"].clone()), (json!("pcm_s16le"), json!(24000.0), json!(1.0)));
    let body = server.requests()[0].json();
    assert_eq!((body["voice_id"].clone(), body["language"].clone()), (json!("eve"), json!("en")));
    assert_eq!(body["output_format"], json!({ "codec": "pcm", "sample_rate": 24000 }));
}

#[tokio::test]
async fn xai_reads_character_timestamps_from_its_json_document() {
    let server = mock(|_, _| {
        Resp::json(
            200,
            json!({
                "audio": "AQID", "content_type": "audio/mpeg", "duration": 0.2,
                "audio_timestamps": { "graph_chars": ["H", "i"], "graph_times": [[0, 0.1], [0.1, 0.2]] },
            }),
        )
    })
    .await;
    let model = speech_model("xai/speech", "grok-tts", &format!("{}/v1", server.base));
    let response = speech::generate(&reqwest::Client::new(), request(model, |r| r.timestamps = Some(true))).await.unwrap();
    assert_eq!(response.audio.decoded_bytes().unwrap(), [1, 2, 3]);
    let items: Vec<_> = response.timestamps.unwrap().into_iter().map(|t| (t.text, t.start_seconds, t.end_seconds)).collect();
    assert_eq!(items, [("H".to_string(), 0.0, 0.1), ("i".to_string(), 0.1, 0.2)]);
    assert_eq!(server.requests()[0].json()["with_timestamps"], json!(true));
}

// ---- transcription -------------------------------------------------------------------------------------------

fn audio() -> MediaAsset {
    MediaAsset::bytes(vec![0x49, 0x44, 0x33, 4, 0, 0], Some("audio/mpeg"))
}

fn transcribe(model: transcription::TranscriptionModel, build: impl FnOnce(&mut TranscriptionRequest)) -> TranscriptionRequest {
    let mut request = TranscriptionRequest::new(model, audio());
    build(&mut request);
    request
}

/// Multipart fields in order, files left out.
fn form(req: &Req) -> Vec<(String, String)> {
    req.body
        .split("\r\n--")
        .filter_map(|part| {
            let (head, value) = part.split_once("\r\n\r\n")?;
            let name = head.split("name=\"").nth(1)?.split('"').next()?.to_string();
            (!head.contains("filename=")).then(|| (name, value.trim_end_matches("\r\n").to_string()))
        })
        .collect()
}

fn field(req: &Req, name: &str) -> Vec<String> {
    form(req).into_iter().filter(|(k, _)| k == name).map(|(_, v)| v).collect()
}

#[tokio::test]
async fn what_a_route_cannot_honor_is_rejected_before_sending() {
    let server = unreachable().await;
    let client = reqwest::Client::new();
    let openai = |id: &str| transcription_model("openai/transcriptions", id, &format!("{}/v1", server.base));
    let deepgram = transcription_model("deepgram/transcriptions", "nova-3", &server.base);
    let google = transcription_model("google/transcriptions", "gemini-3.5-transcribe", &format!("{}/v1beta", server.base));
    let assemblyai = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    let fail = |request: TranscriptionRequest| {
        let client = client.clone();
        async move { transcription::generate(&client, request).await.unwrap_err() }
    };
    let errors = vec![
        fail(transcribe(openai("gpt-4o-mini-transcribe"), |r| r.diarize = Some(true))).await,
        fail(transcribe(openai("gpt-4o-mini-transcribe"), |r| r.timestamps = Some("word".into()))).await,
        fail(transcribe(openai("gpt-4o-transcribe-diarize"), |r| r.prompt = Some("Names".into()))).await,
        fail(transcribe(deepgram.clone(), |r| r.prompt = Some("OpenCode".into()))).await,
        fail(transcribe(google, |r| r.speakers = Some(2))).await,
        transcription::start(&client, transcribe(deepgram.clone(), |_| {})).await.unwrap_err(),
        fail(transcribe(deepgram, |r| r.http = Some(HttpOptions { body: Some(object(json!({ "callback": "https://hook.test" }))), ..Default::default() })))
            .await,
        fail(transcribe(openai("gpt-transcribe"), |r| r.audio = MediaAsset::url("https://a.test/x.mp3", None))).await,
        transcription::start(&client, transcribe(assemblyai, |r| r.audio = MediaAsset::reference("openai", "file_1", Some("audio/mpeg".into()))))
            .await
            .unwrap_err(),
        fail(transcribe(openai("gpt-transcribe"), |r| r.audio = MediaAsset::bytes(vec![1, 2, 3], Some("audio/x-unknown")))).await,
        fail(transcribe(transcription_model("google/transcriptions", "gemini-3.6-flash", &format!("{}/v1beta", server.base)), |_| {})).await,
    ];
    assert_eq!(
        errors.iter().map(operation).collect::<Vec<_>>(),
        [
            pair("Unsupported", Some("media.diarize")),
            pair("Unsupported", Some("media.timestamps")),
            pair("Unsupported", Some("media.prompt")),
            pair("Unsupported", Some("media.prompt")),
            pair("Unsupported", Some("media.speakers")),
            pair("Unsupported", Some("transcription.start")),
            pair("InvalidRequest", None),
            pair("InvalidRequest", None),
            pair("InvalidRequest", None),
            pair("InvalidRequest", None),
            pair("Unsupported", Some("transcription.model")),
        ]
    );
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn openai_stream_ignores_unknown_events_and_fails_on_an_error_event() {
    let failure = r#"{"type":"error","error":{"type":"server_error","code":"server_error","message":"The server had an error"}}"#;
    let frames = |frames: &[&str]| frames.iter().map(|f| format!("data: {f}\n\n")).collect::<String>();
    let ok = frames(&[
        r#"{"type":"transcript.text.delta","delta":"Hi"}"#,
        r#"{"type":"transcript.text.future","payload":1}"#,
        r#"{"type":"transcript.text.done","text":"Hi"}"#,
        "[DONE]",
    ]);
    let failed = frames(&[r#"{"type":"transcript.text.delta","delta":"Hi"}"#, failure]);
    let server = mock(move |_, n| bytes(if n == 0 { &ok } else { &failed }, "text/event-stream")).await;
    let model = transcription_model("openai/transcriptions", "gpt-4o-mini-transcribe", &format!("{}/v1", server.base));
    let client = reqwest::Client::new();
    let events = transcription::stream(&client, transcribe(model.clone(), |_| {})).await.unwrap();
    assert!(matches!(events.as_slice(), [TranscriptionEvent::TextDelta(_), TranscriptionEvent::Finish(_)]));
    let error = transcription::stream(&client, transcribe(model, |_| {})).await.unwrap_err();
    assert_eq!(error.body.as_deref(), Some(failure));
    assert!(error.message.contains("The server had an error"));
}

#[tokio::test]
async fn whisper_streams_as_a_single_finish_from_a_plain_request() {
    let server = mock(|_, _| Resp::json(200, json!({ "text": "Hello there.", "usage": { "type": "duration", "seconds": 2 } }))).await;
    let model = transcription_model("openai/transcriptions", "whisper-1", &format!("{}/v1", server.base));
    let events = transcription::stream(&reqwest::Client::new(), transcribe(model, |_| {})).await.unwrap();
    assert!(!server.requests()[0].body.contains("name=\"stream\""));
    let [TranscriptionEvent::Finish(finish)] = events.as_slice() else { panic!("{events:?}") };
    assert_eq!(finish.text, "Hello there.");
    assert_eq!(
        serde_json::to_value(&finish.usage).unwrap(),
        json!({ "audio": { "input": { "seconds": 2 } }, "native": { "openai": { "type": "duration", "seconds": 2 } } })
    );
}

#[tokio::test]
async fn diarized_segments_stream_and_finish_with_all_segments() {
    let body = sse(&[
        json!({ "type": "transcript.text.segment", "id": "seg_0", "text": " Hello", "start": 0.25, "end": 0.7, "speaker": "A" }),
        json!({ "type": "transcript.text.segment", "id": "seg_1", "text": " there.", "start": 0.7, "end": 1.25, "speaker": "B" }),
        json!({ "type": "transcript.text.done", "text": "Hello there.", "usage": { "type": "duration", "seconds": 2 } }),
    ]);
    let server = mock(move |_, _| bytes(&body, "text/event-stream")).await;
    let model = transcription_model("openai/transcriptions", "gpt-4o-transcribe-diarize", &format!("{}/v1", server.base));
    let events = transcription::stream(&reqwest::Client::new(), transcribe(model, |r| r.diarize = Some(true))).await.unwrap();
    let sent = &server.requests()[0];
    for (name, value) in [("model", "gpt-4o-transcribe-diarize"), ("response_format", "diarized_json"), ("chunking_strategy", "auto"), ("stream", "true")] {
        assert_eq!(field(sent, name), [value], "{name}");
    }
    let segment = |text: &str, start: f64, end: f64, speaker: &str| transcription::Segment {
        text: text.into(),
        start_seconds: start,
        end_seconds: end,
        speaker: Some(speaker.into()),
    };
    let segments = vec![segment("Hello", 0.25, 0.7, "A"), segment("there.", 0.7, 1.25, "B")];
    assert_eq!(events[0], TranscriptionEvent::Segment(segments[0].clone()));
    assert_eq!(events[1], TranscriptionEvent::Segment(segments[1].clone()));
    let TranscriptionEvent::Finish(finish) = &events[2] else { panic!() };
    assert_eq!(finish.text, "Hello there.");
    assert_eq!(finish.segments.as_ref(), Some(&segments));
    assert_eq!(events.len(), 3);
}

#[tokio::test]
async fn opencode_jeff_asr_word_timestamps_ask_for_verbose_json() {
    let server = mock(|_, _| {
        Resp::json(
            200,
            json!({
                "task": "transcribe", "text": "Hello world", "language": "en", "duration": 1.25,
                "words": [{ "word": "Hello", "start": 0.0, "end": 0.44 }, { "word": "world", "start": 0.48, "end": 0.92 }],
                "segments": [{ "id": 0, "seek": 0, "text": " Hello world", "start": 0.0, "end": 0.92 }],
            }),
        )
    })
    .await;
    // OpenCode's default base URL is the inference endpoint; the mock stands in for it here.
    let model = transcription_model("opencode/transcriptions", "jeff-asr", &format!("{}/inference/openai/v1", server.base));
    let response = transcription::generate(&reqwest::Client::new(), transcribe(model, |r| r.timestamps = Some("word".into()))).await.unwrap();
    let sent = &server.requests()[0];
    assert_eq!(sent.path, "/inference/openai/v1/audio/transcriptions");
    assert_eq!(field(sent, "model"), ["jeff-asr"]);
    assert_eq!(field(sent, "response_format"), ["verbose_json"]);
    assert_eq!(field(sent, "timestamp_granularities[]"), ["word"]);
    assert_eq!(response.text, "Hello world");
    let words: Vec<_> = response.words.unwrap().into_iter().map(|w| (w.text, w.start_seconds, w.end_seconds)).collect();
    assert_eq!(words, [("Hello".to_string(), 0.0, 0.44), ("world".to_string(), 0.48, 0.92)]);
    let segments: Vec<_> = response.segments.unwrap().into_iter().map(|s| (s.text, s.start_seconds, s.end_seconds)).collect();
    assert_eq!(segments, [("Hello world".to_string(), 0.0, 0.92)]);
    assert_eq!(response.duration_seconds, Some(1.25));
}

#[tokio::test]
async fn whisper_segment_timestamps_ask_for_verbose_json() {
    let server = mock(|_, _| {
        Resp::json(
            200,
            json!({
                "text": "Hello there.", "language": "English", "duration": 1.25,
                "segments": [{ "id": 0, "text": " Hello", "start": 0.25, "end": 0.7 }, { "id": 1, "text": " there.", "start": 0.7, "end": 1.25 }],
                "usage": { "type": "duration", "seconds": 2 },
            }),
        )
    })
    .await;
    let model = transcription_model("openai/transcriptions", "whisper-1", &format!("{}/v1", server.base));
    let response = transcription::generate(&reqwest::Client::new(), transcribe(model, |r| r.timestamps = Some("segment".into()))).await.unwrap();
    let sent = &server.requests()[0];
    assert_eq!(field(sent, "model"), ["whisper-1"]);
    assert_eq!(field(sent, "response_format"), ["verbose_json"]);
    assert_eq!(field(sent, "timestamp_granularities[]"), ["segment"]);
    assert!(field(sent, "stream").is_empty());
    let segments: Vec<_> = response.segments.unwrap().into_iter().map(|s| (s.text, s.start_seconds, s.end_seconds)).collect();
    assert_eq!(segments, [("Hello".to_string(), 0.25, 0.7), ("there.".to_string(), 0.7, 1.25)]);
    assert_eq!(response.language.as_deref(), Some("english"));
    assert_eq!(response.duration_seconds, Some(1.25));
    assert_eq!(
        serde_json::to_value(&response.usage).unwrap(),
        json!({ "audio": { "input": { "seconds": 2 } }, "native": { "openai": { "type": "duration", "seconds": 2 } } })
    );
}

#[tokio::test]
async fn an_openai_stream_without_its_done_event_is_incomplete() {
    let server = mock(|_, _| bytes(&sse(&[json!({ "type": "transcript.text.delta", "delta": "Hel" })]), "text/event-stream")).await;
    let model = transcription_model("openai/transcriptions", "gpt-4o-mini-transcribe", &format!("{}/v1", server.base));
    let error = transcription::stream(&reqwest::Client::new(), transcribe(model, |_| {})).await.unwrap_err();
    assert!(matches!(&error.kind, ErrorKind::InvalidProviderOutput { classification: Some(c), .. } if c == "incomplete-stream"), "{error:?}");
    assert_eq!(error.http.as_ref().map(|h| h.status), Some(200));
}

#[tokio::test]
async fn audio_as_bytes_base64_and_urls_sends_what_the_asset_would() {
    use base64::Engine;
    let server = mock(|_, _| Resp::json(200, json!({ "results": { "channels": [{ "alternatives": [{ "transcript": "Hi." }] }] } }))).await;
    let model = transcription_model("deepgram/transcriptions", "nova-3", &server.base);
    let client = reqwest::Client::new();
    let raw = vec![0x49u8, 0x44, 0x33, 4, 0, 0];
    let encoded = base64::engine::general_purpose::STANDARD.encode(&raw);
    for asset in [audio(), MediaAsset::bytes(raw.clone(), None), MediaAsset::base64(encoded, "audio/mpeg")] {
        transcription::generate(&client, transcribe(model.clone(), |r| r.audio = asset)).await.unwrap();
    }
    transcription::generate(&client, transcribe(model, |r| r.audio = MediaAsset::url("https://a.test/call.mp3", None))).await.unwrap();
    let sent = server.requests();
    for r in &sent[..3] {
        assert_eq!((r.header("content-type"), r.body.as_bytes()), (Some("audio/mpeg"), raw.as_slice()));
    }
    assert_eq!(sent[3].header("content-type"), Some("application/json"));
    assert_eq!(sent[3].body, json!({ "url": "https://a.test/call.mp3" }).to_string());
}

#[tokio::test]
async fn deepgram_sends_a_url_as_json_and_repeats_array_query_parameters() {
    let server = mock(|_, _| {
        Resp::json(200, json!({ "metadata": { "request_id": "dg_1", "duration": 2 }, "results": { "channels": [{ "alternatives": [{ "transcript": "Hello there." }] }] } }))
    })
    .await;
    let model = transcription_model("deepgram/transcriptions", "nova-3", &server.base);
    let response = transcription::generate(
        &reqwest::Client::new(),
        transcribe(model, |r| {
            r.audio = MediaAsset::url("https://a.test/call.mp3", Some("audio/mpeg".into()));
            r.language = Some("en".into());
            r.provider_options = Some(object(json!({ "keyterm": ["OpenCode", "Effect"] })));
        }),
    )
    .await
    .unwrap();
    let sent = server.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/listen");
    assert_eq!(sent[0].query, "model=nova-3&smart_format=true&language=en&keyterm=OpenCode&keyterm=Effect");
    assert_eq!(sent[0].header("content-type"), Some("application/json"));
    assert_eq!(sent[0].json(), json!({ "url": "https://a.test/call.mp3" }));
    assert_eq!(response.text, "Hello there.");
    assert_eq!(serde_json::to_value(&response.usage).unwrap(), json!({ "audio": { "input": { "seconds": 2 } } }));
    assert_eq!(response.native.unwrap()["deepgram"]["requestId"], "dg_1");
}

fn quick() -> Polling {
    Polling { interval: Duration::from_millis(1), timeout: Duration::from_secs(60) }
}

#[tokio::test]
async fn assemblyai_transcribes_a_url_without_uploading_it() {
    let server = mock(|req: &Req, _| {
        if req.method == "POST" {
            Resp::json(200, json!({ "id": "tr_1", "status": "queued" }))
        } else {
            Resp::json(200, json!({ "id": "tr_1", "status": "completed", "text": "Hello there.", "audio_duration": 2 }))
        }
    })
    .await;
    let model = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    let request = transcribe(model, |r| r.audio = MediaAsset::url("https://a.test/call.mp3", Some("audio/mpeg".into())));
    let response = transcription::generate_with(&reqwest::Client::new(), request, quick(), None).await.unwrap();
    let sent = server.requests();
    assert_eq!(
        sent.iter().map(|r| format!("{} {}", r.method, r.path)).collect::<Vec<_>>(),
        ["POST /v2/transcript", "GET /v2/transcript/tr_1", "GET /v2/transcript/tr_1"]
    );
    assert_eq!(sent[0].json(), json!({ "audio_url": "https://a.test/call.mp3", "speech_models": ["universal-3-5-pro"], "language_detection": true }));
    assert_eq!(response.text, "Hello there.");
    assert_eq!(serde_json::to_value(&response.usage).unwrap(), json!({ "audio": { "input": { "seconds": 2 } } }));
}

#[tokio::test]
async fn assemblyai_uploads_inline_audio_reads_jobs_and_surfaces_failures() {
    let failed = json!({ "id": "tr_2", "status": "error", "error": "Audio file could not be decoded" });
    let failed_body = failed.to_string();
    let server = mock(move |req: &Req, n| {
        if req.path.ends_with("/tr_2") {
            return Resp::json(200, failed.clone());
        }
        if req.path == "/v2/upload" {
            return Resp::json(200, json!({ "upload_url": "https://cdn.assemblyai.test/upload/1" }));
        }
        if req.method == "POST" {
            return Resp::json(200, json!({ "id": "tr_1", "status": "queued" }));
        }
        if n < 2 {
            return Resp::json(200, json!({ "id": "tr_1", "status": "processing" }));
        }
        Resp::json(
            200,
            json!({
                "id": "tr_1", "status": "completed", "text": "Hello there.",
                "words": [
                    { "text": "Hello", "start": 250, "end": 700, "confidence": 0.9, "speaker": "A" },
                    { "text": "there.", "start": 700, "end": 1250, "confidence": 0.8, "speaker": "B" },
                ],
                "utterances": [
                    { "text": "Hello", "start": 250, "end": 700, "speaker": "A" },
                    { "text": "there.", "start": 700, "end": 1250, "speaker": "B" },
                ],
                "language_code": "en_us", "audio_duration": 2,
            }),
        )
    })
    .await;
    let client = reqwest::Client::new();
    let model = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    let id = transcription::start(
        &client,
        transcribe(model.clone(), |r| {
            r.diarize = Some(true);
            r.speakers = Some(2);
        }),
    )
    .await
    .unwrap();
    assert_eq!(id, "tr_1");
    assert!(matches!(transcription::status(&client, &model, &id).await.unwrap(), VideoStatus::Running(_)));
    assert!(matches!(transcription::status(&client, &model, &id).await.unwrap(), VideoStatus::Running(_)));
    let response = transcription::result(&client, &model, &id).await.unwrap();
    assert!(matches!(transcription::status(&client, &model, "tr_2").await.unwrap(), VideoStatus::Failed(_)));
    let failure = transcription::result(&client, &model, "tr_2").await.unwrap_err();

    let sent = server.requests();
    assert_eq!(
        sent[..2].iter().map(|r| (r.method.as_str(), r.path.as_str(), r.header("authorization"))).collect::<Vec<_>>(),
        [("POST", "/v2/upload", Some("aai-key")), ("POST", "/v2/transcript", Some("aai-key"))]
    );
    assert_eq!(
        sent[1].json(),
        json!({
            "audio_url": "https://cdn.assemblyai.test/upload/1", "speech_models": ["universal-3-5-pro"],
            "language_detection": true, "speaker_labels": true, "speakers_expected": 2,
        })
    );
    assert_eq!(sent[2].path, "/v2/transcript/tr_1");
    let segments: Vec<_> = response.segments.unwrap().into_iter().map(|s| (s.text, s.start_seconds, s.end_seconds, s.speaker)).collect();
    assert_eq!(segments, [("Hello".to_string(), 0.25, 0.7, Some("A".to_string())), ("there.".to_string(), 0.7, 1.25, Some("B".to_string()))]);
    let word = &response.words.unwrap()[1];
    assert_eq!((word.text.as_str(), word.start_seconds, word.end_seconds, word.speaker.as_deref(), word.confidence), ("there.", 0.7, 1.25, Some("B"), Some(0.8)));
    assert_eq!(response.text, "Hello there.");
    assert_eq!(response.language.as_deref(), Some("en_us"));
    assert_eq!(serde_json::to_value(&response.usage).unwrap(), json!({ "audio": { "input": { "seconds": 2 } } }));
    assert!(matches!(failure.kind, ErrorKind::ProviderInternal { .. }), "{failure:?}");
    assert_eq!(failure.body, Some(failed_body));
}

#[tokio::test]
async fn assemblyai_speaker_count_alone_turns_on_speaker_labels() {
    let server = mock(|_, _| Resp::json(200, json!({ "id": "tr_1", "status": "queued" }))).await;
    let model = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    transcription::start(
        &reqwest::Client::new(),
        transcribe(model, |r| {
            r.audio = MediaAsset::url("https://a.test/call.mp3", None);
            r.speakers = Some(2);
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        server.requests().iter().map(|r| r.json()).collect::<Vec<_>>(),
        [json!({
            "audio_url": "https://a.test/call.mp3", "speech_models": ["universal-3-5-pro"],
            "language_detection": true, "speaker_labels": true, "speakers_expected": 2,
        })]
    );
}

#[tokio::test]
async fn elevenlabs_rejects_prompts_webhooks_multichannel_and_untimed_diarization() {
    let server = unreachable().await;
    let client = reqwest::Client::new();
    let model = transcription_model("library:elevenlabs", "scribe_v2", &server.base);
    let mut errors = vec![];
    for request in [
        transcribe(model.clone(), |r| r.prompt = Some("OpenCode".into())),
        transcribe(model.clone(), |r| r.provider_options = Some(object(json!({ "webhook": true })))),
        transcribe(model.clone(), |r| r.http = Some(HttpOptions { body: Some(object(json!({ "use_multi_channel": true }))), ..Default::default() })),
        transcribe(model.clone(), |r| {
            r.diarize = Some(true);
            r.provider_options = Some(object(json!({ "timestamps_granularity": "none" })));
        }),
        transcribe(model.clone(), |r| r.audio = MediaAsset::reference("elevenlabs", "file_1", Some("audio/mpeg".into()))),
    ] {
        errors.push(transcription::generate(&client, request).await.unwrap_err());
    }
    assert_eq!(
        errors.iter().map(operation).collect::<Vec<_>>(),
        [
            pair("Unsupported", Some("media.prompt")),
            pair("Unsupported", Some("transcription.webhook")),
            pair("Unsupported", Some("transcription.multichannel")),
            pair("Unsupported", Some("media.timestamps")),
            pair("InvalidRequest", None),
        ]
    );
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn elevenlabs_sends_url_audio_as_source_url_and_groups_speaker_turns() {
    let token = |text: &str, kind: &str, start: f64, end: f64, speaker: &str| {
        json!({ "text": text, "type": kind, "start": start, "end": end, "speaker_id": speaker, "logprob": 0 })
    };
    let words = json!([
        token("Ready?", "word", 0.0, 0.5, "speaker_0"),
        token(" ", "spacing", 0.5, 0.6, "speaker_0"),
        token("(laughs)", "audio_event", 0.6, 1.0, "speaker_0"),
        token(" ", "spacing", 1.0, 1.1, "speaker_0"),
        token("Yes.", "word", 1.2, 1.5, "speaker_1"),
        token(" ", "spacing", 1.5, 1.6, "speaker_1"),
        token("Go", "word", 1.6, 1.9, "speaker_0"),
    ]);
    let server = mock(move |_, _| {
        Resp::json(
            200,
            json!({ "language_code": "ENG", "text": "Ready? (laughs) Yes. Go", "words": words.clone(), "transcription_id": "tr_1", "audio_duration_secs": 2 }),
        )
    })
    .await;
    let model = transcription_model("library:elevenlabs", "scribe_v2", &server.base);
    let response = transcription::generate(
        &reqwest::Client::new(),
        transcribe(model, |r| {
            r.audio = MediaAsset::url("https://a.test/call.mp3", None);
            r.language = Some("en".into());
            r.speakers = Some(2);
            r.provider_options = Some(object(json!({ "keyterms": ["OpenCode", "Scribe"], "tag_audio_events": true, "diarize": false })));
        }),
    )
    .await
    .unwrap();
    let sent = &server.requests()[0];
    assert_eq!(sent.path, "/v1/speech-to-text");
    assert_eq!(sent.header("xi-api-key"), Some("test"));
    let pairs = |items: &[(&str, &str)]| items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
    assert_eq!(
        form(sent),
        pairs(&[
            ("model_id", "scribe_v2"),
            ("source_url", "https://a.test/call.mp3"),
            ("language_code", "en"),
            ("diarize", "true"),
            ("num_speakers", "2"),
            ("keyterms", "OpenCode"),
            ("keyterms", "Scribe"),
            ("tag_audio_events", "true"),
        ])
    );
    let segments: Vec<_> = response.segments.unwrap().into_iter().map(|s| (s.text, s.start_seconds, s.end_seconds, s.speaker.unwrap())).collect();
    assert_eq!(
        segments,
        [
            ("Ready?".to_string(), 0.0, 0.5, "speaker_0".to_string()),
            ("Yes.".to_string(), 1.2, 1.5, "speaker_1".to_string()),
            ("Go".to_string(), 1.6, 1.9, "speaker_0".to_string()),
        ]
    );
    let words: Vec<_> = response.words.unwrap().into_iter().map(|w| (w.text, w.speaker.unwrap(), w.confidence)).collect();
    assert_eq!(
        words,
        [
            ("Ready?".to_string(), "speaker_0".to_string(), Some(1.0)),
            ("Yes.".to_string(), "speaker_1".to_string(), Some(1.0)),
            ("Go".to_string(), "speaker_0".to_string(), Some(1.0)),
        ]
    );
    assert_eq!(response.language.as_deref(), Some("eng"));
    assert_eq!(serde_json::to_value(&response.usage).unwrap(), json!({ "audio": { "input": { "seconds": 2 } } }));
    assert_eq!(Value::Object(response.native.unwrap()), json!({ "elevenlabs": { "transcriptionId": "tr_1" } }));
}

#[tokio::test]
async fn non_positive_speaker_counts_are_rejected_before_sending() {
    // `speakers` is a whole number here, so only zero is left of upstream's invalid counts.
    let server = unreachable().await;
    let client = reqwest::Client::new();
    let model = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    let started = transcription::start(&client, transcribe(model.clone(), |r| r.speakers = Some(0))).await.unwrap_err();
    let generated = transcription::generate(&client, transcribe(model, |r| r.speakers = Some(0))).await.unwrap_err();
    assert_eq!(operation(&started).0, "InvalidRequest");
    assert_eq!(operation(&generated).0, "InvalidRequest");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn assemblyai_cancel_is_unsupported_without_a_request() {
    let server = unreachable().await;
    let model = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    let error = transcription::cancel(&reqwest::Client::new(), &model, "tr_1").await.unwrap_err();
    assert_eq!(operation(&error), pair("Unsupported", Some("transcription.cancel")));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn gemini_thinking_tokens_count_as_output_and_cache_reads_stay() {
    let server = mock(|_, _| {
        Resp::json(
            200,
            json!({
                "candidates": [{ "content": { "parts": [{ "audioTranscription": { "text": "hello" } }] }, "finishReason": "STOP" }],
                "usageMetadata": { "promptTokenCount": 100, "cachedContentTokenCount": 40, "candidatesTokenCount": 10, "thoughtsTokenCount": 50, "totalTokenCount": 160 },
                "modelVersion": "gemini-3.5-transcribe",
            }),
        )
    })
    .await;
    let model = transcription_model("google/transcriptions", "gemini-3.5-transcribe", &format!("{}/v1beta", server.base));
    let response = transcription::generate(&reqwest::Client::new(), transcribe(model, |_| {})).await.unwrap();
    let usage = response.usage.unwrap();
    assert_eq!(usage.output_tokens, Some(60.0));
    assert_eq!(usage.reasoning_tokens, Some(50.0));
    assert_eq!(usage.cache_read_input_tokens, Some(40.0));
    assert_eq!(usage.non_cached_input_tokens, Some(60.0));
    assert_eq!(usage.native.unwrap()["google"]["thoughtsTokenCount"], json!(50));
}

#[tokio::test]
async fn assemblyai_keeps_the_transcript_id_when_start_returns_an_unknown_status() {
    let server = mock(|_, _| Resp::json(200, json!({ "id": "tr-1", "status": "waiting" }))).await;
    let model = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    let request = transcribe(model, |r| r.audio = MediaAsset::url("https://example.test/a.mp3", Some("audio/mpeg".into())));
    assert_eq!(transcription::start(&reqwest::Client::new(), request).await.unwrap(), "tr-1");
}

#[tokio::test]
async fn assemblyai_uploads_carry_http_query_like_the_submit() {
    let server = mock(|req: &Req, _| {
        if req.path == "/v2/upload" {
            Resp::json(200, json!({ "upload_url": "https://cdn.assemblyai.test/upload/1" }))
        } else {
            Resp::json(200, json!({ "id": "tr_1", "status": "queued" }))
        }
    })
    .await;
    let model = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    let http = HttpOptions {
        query: Some([("tenant".to_string(), "t1".to_string())].into_iter().collect()),
        headers: Some([("x-tenant".to_string(), "t1".to_string())].into_iter().collect()),
        ..Default::default()
    };
    transcription::start(&reqwest::Client::new(), transcribe(model, |r| r.http = Some(http))).await.unwrap();
    assert_eq!(
        server.requests().iter().map(|r| format!("{} {}?{}", r.method, r.path, r.query)).collect::<Vec<_>>(),
        ["POST /v2/upload?tenant=t1", "POST /v2/transcript?tenant=t1"]
    );
}

#[tokio::test]
async fn assemblyai_result_before_the_transcript_finishes_is_rejected() {
    let server = mock(|_, _| Resp::json(200, json!({ "id": "tr_1", "status": "processing" }))).await;
    let model = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    let error = transcription::result(&reqwest::Client::new(), &model, "tr_1").await.unwrap_err();
    assert!(matches!(error.kind, ErrorKind::JobIncomplete { .. }), "{error:?}");
    assert_eq!(error.message, "AssemblyAI generation tr_1 has not finished; await it before reading the result");
    assert_eq!(error.body, Some(json!({ "id": "tr_1", "status": "processing" }).to_string()));
    assert_eq!(error.http.as_ref().map(|h| h.status), Some(200));
}
