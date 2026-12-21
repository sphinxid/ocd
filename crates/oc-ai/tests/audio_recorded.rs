//! Upstream's recorded speech and transcription tests (`packages/ai/test/provider/*-speech.recorded.test.ts`,
//! `*-transcription.recorded.test.ts`) replayed against a local server: each case builds the model the way the
//! upstream test does, pointed at the server, sends the recorded request, checks the method, path, query and body
//! against the recording and decodes the recorded answers in order. Audio in the fixtures' responses is cut to its
//! first 48 bytes (64 for binary bodies), so the checks look at shapes and metadata, not at the sound.

#[path = "common/http_mock.rs"]
mod http_mock;

use futures::StreamExt;
use oc_ai::image::Polling;
use oc_ai::speech::{self, SpeechEvent, SpeechRequest, Voice};
use oc_ai::testing::{recording, Recording};
use oc_ai::transcription::{self, TranscriptionEvent, TranscriptionRequest};
use oc_ai::MediaAsset;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/media");
const TEXT: &str = "Hello from OpenCode.";

fn load(path: &str) -> Recording {
    recording(&std::fs::read_to_string(format!("{FIXTURES}/{path}")).unwrap())
}

fn audio(name: &str) -> MediaAsset {
    MediaAsset::bytes(std::fs::read(format!("{FIXTURES}/audio/{name}")).unwrap(), Some("audio/mpeg"))
}

/// "Hello from OpenCode." with the spelling and punctuation providers disagree on.
fn transcript(text: &str) -> bool {
    let t = text.trim().to_lowercase();
    let t = t.trim_end_matches(['.', '!']);
    matches!(t, "hello from opencode" | "hello, from opencode" | "hello from open code" | "hello, from open code")
}

/// A server answering the recording's interactions in order (the last one again once they run out).
struct Replay {
    base: String,
    requests: Arc<Mutex<Vec<http_mock::Req>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Replay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn replay(rec: &Recording) -> Replay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let requests = Arc::new(Mutex::new(vec![]));
    let recorded = requests.clone();
    let responses: Vec<_> = rec.interactions.iter().map(|i| i.response.clone()).collect();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let Some(request) = http_mock::read_request(&mut socket).await else { continue };
            let index = {
                let mut all = recorded.lock();
                all.push(request);
                all.len() - 1
            };
            let response = &responses[index.min(responses.len() - 1)];
            let body = response.bytes();
            let mut head = format!("HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n", response.status, body.len());
            for (k, v) in &response.headers {
                if k != "content-length" {
                    head.push_str(&format!("{k}: {}\r\n", v.as_str().unwrap_or_default()));
                }
            }
            head.push_str("\r\n");
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.shutdown().await;
        }
    });
    Replay { base, requests, task }
}

fn settings(base: &str, extra: Value) -> serde_json::Map<String, Value> {
    let mut s = json!({ "apiKey": "fixture", "baseURL": base }).as_object().unwrap().clone();
    s.extend(extra.as_object().cloned().unwrap_or_default());
    s
}

/// Multipart text fields (files left out), sorted.
fn form_fields(body: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = body
        .split("\r\n--")
        .filter_map(|part| {
            let (head, value) = part.split_once("\r\n\r\n")?;
            let name = head.split("name=\"").nth(1)?.split('"').next()?.to_string();
            (!head.contains("filename=")).then(|| (name, value.trim_end_matches("\r\n").to_string()))
        })
        .collect();
    out.sort();
    out
}

/// Every request sent matches the recorded one at the same position: method, path, query, content type and body
/// (JSON by value, multipart by its text fields, raw audio not compared).
fn check_requests(rec: &Recording, server: &Replay) {
    let sent = server.requests.lock().clone();
    assert_eq!(sent.len(), rec.interactions.len(), "requests sent");
    for (sent, recorded) in sent.iter().zip(&rec.interactions) {
        let recorded = &recorded.request;
        let url = url::Url::parse(&recorded.url).unwrap();
        assert_eq!(sent.method, recorded.method);
        assert_eq!(sent.path, url.path());
        assert_eq!(sent.query, url.query().unwrap_or_default());
        let kind = |t: Option<&str>| t.map(|t| t.split("boundary=").next().unwrap_or_default().trim_end_matches([';', ' ']).to_string());
        assert_eq!(kind(sent.header("content-type")), kind(recorded.headers.get("content-type").and_then(Value::as_str)));
        if recorded.body == "[audio]" || recorded.body.is_empty() {
            continue;
        }
        if recorded.body.starts_with("--BOUNDARY") {
            assert_eq!(form_fields(&sent.body), form_fields(&recorded.body));
            continue;
        }
        let a: Value = serde_json::from_str(&sent.body).unwrap();
        let b: Value = serde_json::from_str(&recorded.body).unwrap();
        assert_eq!(a, b);
    }
}

fn speech_model(package: &str, model: &str, base: &str, extra: Value) -> speech::SpeechModel {
    let s = settings(base, extra);
    match package.strip_prefix("library:") {
        Some(provider) => oc_ai::providers::media::library_speech_model(provider, model, &s),
        None => oc_ai::providers::media::speech_model(&format!("@opencode/ai/providers/{package}"), model, &s),
    }
    .unwrap()
    .unwrap()
}

fn transcription_model(package: &str, model: &str, base: &str) -> transcription::TranscriptionModel {
    let s = settings(base, json!({}));
    match package.strip_prefix("library:") {
        Some(provider) => oc_ai::providers::media::library_transcription_model(provider, model, &s),
        None => oc_ai::providers::media::transcription_model(&format!("@opencode/ai/providers/{package}"), model, &s),
    }
    .unwrap()
    .unwrap()
}

/// `collectSpeech`: deltas, then exactly one finish whose audio is every delta.
async fn collect_speech(request: SpeechRequest) -> (Vec<SpeechEvent>, MediaAsset, Option<oc_ai::audio::Usage>) {
    let events: Vec<SpeechEvent> =
        speech::stream(&reqwest::Client::new(), request).await.unwrap().map(|e| e.unwrap()).collect().await;
    let deltas: usize = events.iter().map(|e| if let SpeechEvent::AudioDelta(c) = e { c.len() } else { 0 }).sum();
    assert!(events.iter().any(|e| matches!(e, SpeechEvent::AudioDelta(_))));
    assert_eq!(events.iter().filter(|e| matches!(e, SpeechEvent::Finish { .. })).count(), 1);
    let Some(SpeechEvent::Finish { audio, usage, .. }) = events.last().cloned() else { panic!("Expected the speech stream to end with finish") };
    let bytes = audio.decoded_bytes().unwrap();
    assert!(!bytes.is_empty());
    assert_eq!(bytes.len(), deltas);
    (events, audio, usage)
}

fn info(asset: &MediaAsset) -> Value {
    serde_json::to_value(asset.info.clone().unwrap_or_default()).unwrap()
}

fn usage(usage: &Option<oc_ai::audio::Usage>) -> Value {
    serde_json::to_value(usage).unwrap()
}

fn timestamps(events: &[SpeechEvent]) -> Vec<speech::Timestamp> {
    events.iter().filter_map(|e| if let SpeechEvent::Timestamps(items) = e { Some(items.clone()) } else { None }).flatten().collect()
}

// ---- speech --------------------------------------------------------------------------------------------------

#[tokio::test]
async fn openai_speech() {
    let rec = load("openai-speech/generates-speech.json");
    let server = replay(&rec).await;
    let model = speech_model("openai/speech", "gpt-4o-mini-tts", &format!("{}/v1", server.base), json!({}));
    let mut request = SpeechRequest::new(model, TEXT);
    request.voice = Some(Voice::Name("coral".into()));
    let response = speech::generate(&reqwest::Client::new(), request).await.unwrap();
    assert_eq!(response.audio.media_type(), "audio/mpeg");
    assert!(!response.audio.decoded_bytes().unwrap().is_empty());
    check_requests(&rec, &server);

    let rec = load("openai-speech/streams-speech.json");
    let server = replay(&rec).await;
    let model = speech_model("openai/speech", "gpt-4o-mini-tts", &format!("{}/v1", server.base), json!({}));
    let mut request = SpeechRequest::new(model, TEXT);
    request.voice = Some(Voice::Name("coral".into()));
    request.format = Some("pcm".into());
    let (_, audio, usage_) = collect_speech(request).await;
    assert_eq!(audio.media_type(), "audio/pcm");
    let info = info(&audio);
    assert_eq!((info["encoding"].clone(), info["sampleRate"].clone(), info["channels"].clone()), (json!("pcm_s16le"), json!(24000.0), json!(1.0)));
    assert!(usage(&usage_)["audio"]["output"]["tokens"].as_f64().unwrap() > 0.0);
    check_requests(&rec, &server);
}

#[tokio::test]
async fn google_speech() {
    let rec = load("google-speech/generates-speech.json");
    let server = replay(&rec).await;
    let model = speech_model("google/speech", "gemini-2.5-flash-preview-tts", &format!("{}/v1beta", server.base), json!({}));
    let mut request = SpeechRequest::new(model, format!("Say: {TEXT}"));
    request.voice = Some(Voice::Name("Kore".into()));
    let response = speech::generate(&reqwest::Client::new(), request).await.unwrap();
    assert!(response.audio.media_type().to_lowercase().starts_with("audio/l16"));
    let i = info(&response.audio);
    assert_eq!((i["encoding"].clone(), i["sampleRate"].clone(), i["channels"].clone()), (json!("pcm_s16le"), json!(24000.0), json!(1.0)));
    assert!(!response.audio.decoded_bytes().unwrap().is_empty());
    assert!(usage(&response.usage)["audio"]["output"]["tokens"].as_f64().unwrap() > 0.0);
    check_requests(&rec, &server);

    // Only Gemini 3.1 TTS and later support `streamGenerateContent`.
    let rec = load("google-speech/streams-speech.json");
    let server = replay(&rec).await;
    let model = speech_model("google/speech", "gemini-3.1-flash-tts-preview", &format!("{}/v1beta", server.base), json!({}));
    let mut request = SpeechRequest::new(model, format!("Say: {TEXT}"));
    request.voice = Some(Voice::Name("Kore".into()));
    let (_, audio, usage_) = collect_speech(request).await;
    assert!(audio.media_type().to_lowercase().starts_with("audio/l16"));
    let i = info(&audio);
    assert_eq!((i["encoding"].clone(), i["sampleRate"].clone(), i["channels"].clone()), (json!("pcm_s16le"), json!(24000.0), json!(1.0)));
    assert!(usage(&usage_)["audio"]["output"]["tokens"].as_f64().unwrap() > 0.0);
    check_requests(&rec, &server);
}

#[tokio::test]
async fn elevenlabs_speech() {
    // "George", an ElevenLabs premade voice.
    let voice = "JBFqnCBsd6RMkjVDRZzb";
    let rec = load("elevenlabs-speech/generates-speech.json");
    let server = replay(&rec).await;
    let model = speech_model("library:elevenlabs", "eleven_flash_v2_5", &server.base, json!({}));
    let mut request = SpeechRequest::new(model, TEXT);
    request.voice = Some(Voice::Name(voice.into()));
    let response = speech::generate(&reqwest::Client::new(), request).await.unwrap();
    assert_eq!(response.audio.media_type(), "audio/mpeg");
    let i = info(&response.audio);
    assert_eq!((i["format"].clone(), i["sampleRate"].clone()), (json!("mp3"), json!(44100.0)));
    assert!(!response.audio.decoded_bytes().unwrap().is_empty());
    assert_eq!(usage(&response.usage), json!({ "experimental": { "planCredits": 3 } }));
    check_requests(&rec, &server);

    let rec = load("elevenlabs-speech/streams-speech-with-timestamps.json");
    let server = replay(&rec).await;
    let model = speech_model("library:elevenlabs", "eleven_flash_v2_5", &server.base, json!({}));
    let mut request = SpeechRequest::new(model, TEXT);
    request.voice = Some(Voice::Name(voice.into()));
    request.format = Some("pcm".into());
    request.timestamps = Some(true);
    let (events, audio, _) = collect_speech(request).await;
    assert_eq!(audio.media_type(), "audio/pcm");
    let i = info(&audio);
    assert_eq!((i["encoding"].clone(), i["sampleRate"].clone(), i["channels"].clone()), (json!("pcm_s16le"), json!(24000.0), json!(1.0)));
    let items = timestamps(&events);
    assert_eq!(items.iter().map(|t| t.text.as_str()).collect::<String>().trim(), TEXT);
    assert!(items.iter().all(|t| t.end_seconds >= t.start_seconds));
    check_requests(&rec, &server);
}

#[tokio::test]
async fn cartesia_speech() {
    // "Katie", the voice from Cartesia's quickstart.
    let voice = "f786b574-daa5-4673-aa0c-cbe3e8534c02";
    let rec = load("cartesia-speech/generates-speech.json");
    let server = replay(&rec).await;
    let model = speech_model("library:cartesia", "sonic-3", &server.base, json!({}));
    let mut request = SpeechRequest::new(model, TEXT);
    request.voice = Some(Voice::Name(voice.into()));
    request.format = Some("mp3".into());
    let response = speech::generate(&reqwest::Client::new(), request).await.unwrap();
    assert_eq!(response.audio.media_type(), "audio/mpeg");
    let i = info(&response.audio);
    assert_eq!((i["format"].clone(), i["sampleRate"].clone()), (json!("mp3"), json!(44100.0)));
    check_requests(&rec, &server);
    assert_eq!(server.requests.lock()[0].header("cartesia-version"), Some("2026-08-14"));
    assert_eq!(server.requests.lock()[0].header("authorization"), Some("Bearer fixture"));

    let rec = load("cartesia-speech/streams-speech-with-timestamps.json");
    let server = replay(&rec).await;
    let model = speech_model("library:cartesia", "sonic-3", &server.base, json!({}));
    let mut request = SpeechRequest::new(model, TEXT);
    request.voice = Some(Voice::Name(voice.into()));
    request.timestamps = Some(true);
    request.provider_options = Some(json!({ "sampleRate": 24000 }).as_object().unwrap().clone());
    let (events, audio, _) = collect_speech(request).await;
    assert_eq!(audio.media_type(), "audio/pcm");
    let i = info(&audio);
    assert_eq!((i["encoding"].clone(), i["sampleRate"].clone(), i["channels"].clone()), (json!("pcm_s16le"), json!(24000.0), json!(1.0)));
    let words = timestamps(&events);
    assert!(!words.is_empty());
    assert!(words.iter().all(|t| t.end_seconds >= t.start_seconds));
    check_requests(&rec, &server);
}

#[tokio::test]
async fn deepgram_speech() {
    let rec = load("deepgram-speech/generates-speech.json");
    let server = replay(&rec).await;
    let model = speech_model("library:deepgram", "aura-2-thalia-en", &server.base, json!({}));
    let response = speech::generate(&reqwest::Client::new(), SpeechRequest::new(model, TEXT)).await.unwrap();
    assert_eq!(response.audio.media_type(), "audio/mpeg");
    assert_eq!(info(&response.audio), json!({ "format": "mp3" }));
    let u = usage(&response.usage);
    assert!(u["experimental"]["inputCharacters"].is_number());
    assert_eq!(u.as_object().unwrap().len(), 1);
    check_requests(&rec, &server);
    assert_eq!(server.requests.lock()[0].header("authorization"), Some("Token fixture"));

    let rec = load("deepgram-speech/streams-speech.json");
    let server = replay(&rec).await;
    let model = speech_model("library:deepgram", "aura-2-thalia-en", &server.base, json!({}));
    let mut request = SpeechRequest::new(model, TEXT);
    request.format = Some("pcm".into());
    let (_, audio, usage_) = collect_speech(request).await;
    let i = info(&audio);
    assert_eq!((i["format"].clone(), i["encoding"].clone(), i["channels"].clone()), (json!("pcm"), json!("pcm_s16le"), json!(1.0)));
    assert!(usage(&usage_)["experimental"]["inputCharacters"].is_number());
    check_requests(&rec, &server);
}

// ---- transcription -------------------------------------------------------------------------------------------

#[tokio::test]
async fn openai_transcription() {
    let client = reqwest::Client::new();
    let rec = load("openai-transcription/transcribes-with-a-language-hint.json");
    let server = replay(&rec).await;
    let mut request = TranscriptionRequest::new(transcription_model("openai/transcriptions", "gpt-transcribe", &format!("{}/v1", server.base)), audio("hello.mp3"));
    request.language = Some("en".into());
    let response = transcription::generate(&client, request).await.unwrap();
    assert!(transcript(&response.text), "{}", response.text);
    assert_eq!(response.language.as_deref(), Some("en"));
    assert!(response.usage.is_some());
    check_requests(&rec, &server);

    let rec = load("openai-transcription/streams-text-deltas.json");
    let server = replay(&rec).await;
    let request = TranscriptionRequest::new(transcription_model("openai/transcriptions", "gpt-4o-mini-transcribe", &format!("{}/v1", server.base)), audio("hello.mp3"));
    let events = transcription::stream(&client, request).await.unwrap();
    let Some(TranscriptionEvent::Finish(finish)) = events.last() else { panic!("Expected a finish event") };
    let deltas: Vec<&str> = events.iter().filter_map(|e| if let TranscriptionEvent::TextDelta(t) = e { Some(t.as_str()) } else { None }).collect();
    assert!(deltas.len() > 1);
    assert_eq!(deltas.concat(), finish.text);
    assert!(transcript(&finish.text));
    let u = usage(&finish.usage);
    assert!(u["inputTokens"].is_number() && u["outputTokens"].is_number());
    assert!(u["audio"]["input"]["tokens"].is_number());
    assert!(u["native"]["openai"]["input_token_details"]["audio_tokens"].is_number());
    check_requests(&rec, &server);

    let rec = load("openai-transcription/diarizes-speakers-into-segments.json");
    let server = replay(&rec).await;
    let mut request = TranscriptionRequest::new(transcription_model("openai/transcriptions", "gpt-4o-transcribe-diarize", &format!("{}/v1", server.base)), audio("hello.mp3"));
    request.diarize = Some(true);
    let response = transcription::generate(&client, request).await.unwrap();
    assert!(transcript(&response.text));
    let segments = response.segments.unwrap();
    assert_eq!(segments.len(), 1);
    assert!(transcript(&segments[0].text));
    assert_eq!(segments[0].speaker.as_deref(), Some("A"));
    assert!(response.duration_seconds.unwrap() > 1.0);
    check_requests(&rec, &server);

    let rec = load("openai-transcription/returns-whisper-word-timestamps.json");
    let server = replay(&rec).await;
    let mut request = TranscriptionRequest::new(transcription_model("openai/transcriptions", "whisper-1", &format!("{}/v1", server.base)), audio("hello.mp3"));
    request.timestamps = Some("word".into());
    let response = transcription::generate(&client, request).await.unwrap();
    let words = response.words.unwrap();
    assert_eq!(words.iter().map(|w| w.text.to_lowercase()).collect::<Vec<_>>(), ["hello", "from", "opencode"]);
    assert!(words.iter().all(|w| w.end_seconds > w.start_seconds));
    assert_eq!(response.language.as_deref(), Some("english"));
    assert!(usage(&response.usage)["audio"]["input"]["seconds"].is_number());
    check_requests(&rec, &server);
}

#[tokio::test]
async fn deepgram_transcription() {
    let client = reqwest::Client::new();
    let rec = load("deepgram-transcription/transcribes-raw-audio-with-speakers-and-word-timestamps.json");
    let server = replay(&rec).await;
    let mut request = TranscriptionRequest::new(transcription_model("deepgram/transcriptions", "nova-3", &server.base), audio("hello.mp3"));
    request.diarize = Some(true);
    request.timestamps = Some("word".into());
    let response = transcription::generate(&client, request.clone()).await.unwrap();
    assert!(transcript(&response.text));
    let words = response.words.clone().unwrap();
    assert_eq!(words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["Hello", "from", "OpenCode."]);
    assert!(words.iter().all(|w| w.speaker.as_deref() == Some("0") && w.confidence.is_some()));
    let segments = response.segments.clone().unwrap();
    assert_eq!(segments.len(), 1);
    assert_eq!((segments[0].text.as_str(), segments[0].speaker.as_deref()), (response.text.as_str(), Some("0")));
    assert_eq!(response.language.as_deref(), Some("en"));
    assert_eq!(usage(&response.usage), json!({ "audio": { "input": { "seconds": response.duration_seconds } } }));
    let events = transcription::stream(&client, request).await.unwrap();
    assert!(matches!(events.as_slice(), [TranscriptionEvent::Finish(_)]));
    let sent = server.requests.lock().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].header("authorization"), Some("Token fixture"));
    let url = url::Url::parse(&rec.interactions[0].request.url).unwrap();
    assert!(sent.iter().all(|r| r.path == url.path() && r.query == url.query().unwrap() && r.header("content-type") == Some("audio/mpeg")));

    let rec = load("deepgram-transcription/splits-utterances-at-speaker-changes.json");
    let server = replay(&rec).await;
    let mut request = TranscriptionRequest::new(transcription_model("deepgram/transcriptions", "nova-3", &server.base), audio("dialog.mp3"));
    request.diarize = Some(true);
    let response = transcription::generate(&client, request).await.unwrap();
    let segments = response.segments.unwrap();
    assert_eq!(segments.iter().map(|s| s.speaker.clone().unwrap()).collect::<Vec<_>>(), ["0", "1"]);
    assert!(segments[0].text.ends_with("release ship?"));
    assert!(segments[1].text.ends_with("shipped this morning."));
    check_requests(&rec, &server);
}

#[tokio::test]
async fn google_transcription() {
    let client = reqwest::Client::new();
    let rec = load("google-transcription/transcribes-with-speakers-and-word-timestamps.json");
    let server = replay(&rec).await;
    let model = transcription_model("google/transcriptions", "gemini-3.5-transcribe", &format!("{}/v1beta", server.base));
    let mut request = TranscriptionRequest::new(model, audio("hello.mp3"));
    request.diarize = Some(true);
    request.language = Some("en-US".into());
    let response = transcription::generate(&client, request).await.unwrap();
    assert!(transcript(&response.text), "{}", response.text);
    let words = response.words.clone().unwrap();
    assert!(words.len() > 2);
    assert!(words.iter().all(|w| w.end_seconds > w.start_seconds));
    let segments = response.segments.clone().unwrap();
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].text, response.text);
    assert_eq!(segments[0].start_seconds, words[0].start_seconds);
    assert_eq!(segments[0].end_seconds, words.last().unwrap().end_seconds);
    assert!(segments[0].speaker.is_some());
    assert!(usage(&response.usage)["audio"]["input"]["tokens"].as_f64().unwrap() > 0.0);
    check_requests(&rec, &server);

    let rec = load("google-transcription/streams-speaker-turns.json");
    let server = replay(&rec).await;
    let model = transcription_model("google/transcriptions", "gemini-3.5-transcribe", &format!("{}/v1beta", server.base));
    let mut request = TranscriptionRequest::new(model, audio("dialog.mp3"));
    request.diarize = Some(true);
    let events = transcription::stream(&client, request).await.unwrap();
    let Some(TranscriptionEvent::Finish(finish)) = events.last() else { panic!("Expected a finish event") };
    assert!(finish.text.ends_with("release ship? Yes, it shipped this morning."), "{}", finish.text);
    let speakers: Vec<_> = events.iter().filter_map(|e| if let TranscriptionEvent::Segment(s) = e { Some(s.speaker.clone()) } else { None }).collect();
    assert_eq!(speakers.len(), 2);
    assert_ne!(speakers[0], speakers[1]);
    check_requests(&rec, &server);
}

#[tokio::test]
async fn assemblyai_transcription() {
    let rec = load("assemblyai-transcription/uploads-submits-and-polls-a-transcript.json");
    let server = replay(&rec).await;
    let model = transcription_model("library:assemblyai", "universal-3-5-pro", &server.base);
    let mut request = TranscriptionRequest::new(model, audio("hello.mp3"));
    request.diarize = Some(true);
    let poll = Polling { interval: Duration::from_millis(1), timeout: Duration::from_secs(60) };
    let response = transcription::generate_with(&reqwest::Client::new(), request, poll, None).await.unwrap();
    assert!(transcript(&response.text));
    let words = response.words.unwrap();
    assert_eq!((words[0].text.as_str(), words[0].speaker.as_deref()), ("Hello", Some("A")));
    assert!(words.iter().all(|w| w.start_seconds < 5.0 && w.end_seconds < 5.0));
    assert_eq!(response.segments.unwrap()[0].speaker.as_deref(), Some("A"));
    let u = usage(&response.usage);
    assert!(u["audio"]["input"]["seconds"].is_number());
    assert_eq!(u.as_object().unwrap().len(), 1);
    check_requests(&rec, &server);
    assert_eq!(server.requests.lock()[0].header("authorization"), Some("fixture"));
}

#[tokio::test]
async fn elevenlabs_transcription() {
    let client = reqwest::Client::new();
    let rec = load("elevenlabs-transcription/transcribes-audio-with-word-timestamps.json");
    let server = replay(&rec).await;
    let mut request = TranscriptionRequest::new(transcription_model("library:elevenlabs", "scribe_v2", &server.base), audio("hello.mp3"));
    request.timestamps = Some("word".into());
    let response = transcription::generate(&client, request.clone()).await.unwrap();
    assert!(transcript(&response.text));
    let words = response.words.clone().unwrap();
    assert_eq!(words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["Hello", "from", "OpenCode"]);
    assert!(words.iter().all(|w| w.speaker.is_none() && w.confidence.unwrap_or(0.0) > 0.0));
    assert!(response.segments.is_none());
    assert_eq!(response.language.as_deref(), Some("eng"));
    assert!(response.duration_seconds.unwrap() > 0.0);
    assert_eq!(usage(&response.usage), json!({ "audio": { "input": { "seconds": response.duration_seconds } } }));
    assert!(response.native.as_ref().unwrap()["elevenlabs"]["transcriptionId"].is_string());
    let events = transcription::stream(&client, request).await.unwrap();
    assert!(matches!(events.as_slice(), [TranscriptionEvent::Finish(_)]));
    check_requests(&rec, &server);
    assert_eq!(server.requests.lock()[0].header("xi-api-key"), Some("fixture"));

    let rec = load("elevenlabs-transcription/groups-diarized-words-into-speaker-turns.json");
    let server = replay(&rec).await;
    let mut request = TranscriptionRequest::new(transcription_model("library:elevenlabs", "scribe_v2", &server.base), audio("dialog.mp3"));
    request.diarize = Some(true);
    let response = transcription::generate(&client, request).await.unwrap();
    let segments = response.segments.unwrap();
    assert_eq!(segments.iter().map(|s| s.speaker.clone().unwrap()).collect::<Vec<_>>(), ["speaker_0", "speaker_1"]);
    assert_eq!(segments[0].text, "Did the release ship?");
    assert!(segments[1].text.trim_end_matches('.') == "Yes, it shipped this morning");
    assert_eq!(segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" "), response.text);
    let words = response.words.unwrap();
    assert!(!words.iter().any(|w| w.text.trim().is_empty()));
    let speakers: std::collections::BTreeSet<_> = words.iter().map(|w| w.speaker.clone().unwrap()).collect();
    assert_eq!(speakers.into_iter().collect::<Vec<_>>(), ["speaker_0", "speaker_1"]);
    check_requests(&rec, &server);
}
