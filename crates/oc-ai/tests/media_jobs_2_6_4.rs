//! 2.6.4's new media routes, ported from upstream's `packages/ai/test/google-interactions-images.test.ts`,
//! `image-job.test.ts` (#70298), `provider/deepinfra-images.test.ts`, `meta-video.test.ts` and the video half of
//! `provider/media-entrypoints.test.ts`. Every model is built through its package entrypoint with its `baseURL`
//! pointed at a scripted server on 127.0.0.1.

#[path = "common/http_mock.rs"]
mod http_mock;

use futures::StreamExt;
use http_mock::{mock, Mock, Req, Resp};
use oc_ai::image::{self, ImageModel, ImageRequest, Polling};
use oc_ai::media::{MediaInfo, MediaSource};
use oc_ai::route::media::MediaBody;
use oc_ai::video::{self, VideoModel, VideoRequest, VideoStatus, VideoUsage};
use oc_ai::{AIError, MediaAsset};
use serde_json::{json, Map, Value};
use std::time::Duration;

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

fn line(request: &Req) -> String {
    if request.query.is_empty() { format!("{} {}", request.method, request.path) } else { format!("{} {}?{}", request.method, request.path, request.query) }
}

fn lines(server: &Mock) -> Vec<String> {
    server.requests().iter().map(line).collect()
}

fn image_model(package: &str, id: &str, settings: Value) -> ImageModel {
    oc_ai::providers::media::image_model(&format!("@opencode/ai/providers/{package}"), id, &object(settings)).unwrap().unwrap()
}

fn video_model(package: &str, id: &str, settings: Value) -> VideoModel {
    oc_ai::providers::media::video_model(&format!("@opencode/ai/providers/{package}"), id, &object(settings)).unwrap().unwrap()
}

fn json_body(body: MediaBody) -> Value {
    let MediaBody::Json { value, .. } = body else { panic!("a JSON body") };
    Value::Object(value)
}

fn fast() -> Polling {
    Polling { interval: Duration::from_millis(10), timeout: Duration::from_secs(30) }
}

// =============================================================================================================
// google-interactions-images.test.ts
// =============================================================================================================

mod interactions_images {
    use super::*;

    const ID: &str = "v1_img_1";
    // Minimal valid 1x1 PNG bytes in base64.
    const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    fn model(base: &str) -> ImageModel {
        image_model("google/interactions-images", "paper-volcano-eap", json!({ "apiKey": "test", "baseURL": format!("{base}/v1beta") }))
    }

    fn started() -> Value {
        json!({ "id": ID, "status": "in_progress", "object": "interaction", "model": "paper-volcano-eap" })
    }

    fn completed() -> Value {
        json!({
            "id": ID,
            "status": "completed",
            "model": "paper-volcano-eap",
            "usage": {
                "total_input_tokens": 14,
                "total_cached_tokens": 2,
                "total_output_tokens": 1120,
                "total_thought_tokens": 154,
                "total_tokens": 1288,
                "input_tokens_by_modality": [{ "modality": "text", "tokens": 14 }],
                "output_tokens_by_modality": [{ "modality": "image", "tokens": 1120 }],
            },
            "steps": [
                { "type": "user_input", "content": [{ "type": "text", "text": "A red circle" }] },
                { "type": "thought", "content": [{ "type": "image", "mime_type": "image/png", "data": PNG_B64 }] },
                {
                    "type": "model_output",
                    "content": [
                        { "type": "text", "text": "Here are the two layers." },
                        { "type": "image", "mime_type": "image/png", "data": PNG_B64 },
                        { "type": "image", "mime_type": "image/png", "data": PNG_B64 },
                    ],
                },
            ],
        })
    }

    fn png() -> MediaAsset {
        oc_ai::media::parse_data_url(&format!("data:image/png;base64,{PNG_B64}")).unwrap()
    }

    fn body(model: &ImageModel, prompt: &str, build: impl FnOnce(&mut ImageRequest)) -> Result<Value, AIError> {
        let mut request = ImageRequest::new(model.clone(), prompt);
        build(&mut request);
        image::body(&request).map(json_body)
    }

    async fn reply(body: Value) -> Mock {
        mock(move |_, _| Resp::json(200, body.clone())).await
    }

    #[tokio::test]
    async fn maps_request_response_format_thinking_level_previous_interaction_id_and_unknown_native_options() {
        let server = mock(|req, _| if req.method == "POST" { Resp::json(200, started()) } else { Resp::json(200, completed()) }).await;
        let mut request = ImageRequest::new(model(&server.base), "A transparent studio sticker of a red panda");
        request.aspect = Some("4:5".into());
        request.resolution = Some("2k".into());
        request.provider_options = Some(object(json!({
            "previous_interaction_id": "v1_prev",
            "store": true,
            "response_format": { "mime_type": "image/png", "background": "transparent", "delivery": "inline" },
            "generation_config": { "thinking_level": "high", "seed": 7 },
            "service_tier": "flex",
            "tools": [{ "type": "google_search" }],
            "future_top_level": { "enabled": true },
        })));
        request.http = Some(oc_ai::HttpOptions {
            headers: Some([("x-request".to_string(), "yes".to_string())].into_iter().collect()),
            query: Some([("trace".to_string(), "1".to_string())].into_iter().collect()),
            ..Default::default()
        });
        image::generate_with(&client(), request, fast(), None).await.unwrap();
        let requests = server.requests();
        assert_eq!(line(&requests[0]), "POST /v1beta/interactions?trace=1");
        assert_eq!(requests[0].header("x-goog-api-key"), Some("test"));
        assert_eq!(requests[0].header("x-request"), Some("yes"));
        let body = requests[0].json();
        assert_eq!(
            body,
            json!({
                "model": "paper-volcano-eap",
                "input": [{ "type": "text", "text": "A transparent studio sticker of a red panda" }],
                "background": true,
                "store": true,
                "previous_interaction_id": "v1_prev",
                "response_format": {
                    "type": "image",
                    "aspect_ratio": "4:5",
                    "image_size": "2K",
                    "mime_type": "image/png",
                    "background": "transparent",
                    "delivery": "inline",
                },
                "generation_config": { "thinking_level": "high", "seed": 7 },
                "service_tier": "flex",
                "tools": [{ "type": "google_search" }],
                "future_top_level": { "enabled": true },
            })
        );
        assert!(body.get("generationConfig").is_none());
    }

    #[tokio::test]
    async fn sends_minimal_body_with_type_image_response_format_and_maps_half_k_to_512() {
        let model = model("http://127.0.0.1:9");
        assert_eq!(
            body(&model, "A dot", |_| {}).unwrap(),
            json!({
                "model": "paper-volcano-eap",
                "input": [{ "type": "text", "text": "A dot" }],
                "background": true,
                "store": true,
                "response_format": { "type": "image" },
            })
        );
        let half = body(&model, "A dot", |r| r.resolution = Some("0.5K".into())).unwrap();
        assert_eq!(half["response_format"], json!({ "type": "image", "image_size": "512" }));
    }

    #[tokio::test]
    async fn merges_aspect_and_resolution_into_an_array_response_format_without_overriding_explicit_entry_values() {
        let sent = body(&model("http://127.0.0.1:9"), "An illustrated story", |r| {
            r.aspect = Some("16:9".into());
            r.resolution = Some("2K".into());
            r.provider_options =
                Some(object(json!({ "response_format": [{ "type": "text" }, { "type": "image", "mime_type": "image/jpeg", "image_size": "4K" }] })));
        })
        .unwrap();
        assert_eq!(
            sent["response_format"],
            json!([{ "type": "text" }, { "type": "image", "aspect_ratio": "16:9", "image_size": "4K", "mime_type": "image/jpeg" }])
        );
    }

    #[tokio::test]
    async fn tags_base_image_and_appends_mask_when_native_mask_is_provided() {
        let style = MediaAsset::reference("google", "https://generativelanguage.googleapis.com/v1beta/files/style", Some("image/jpeg".into()));
        let sent = body(&model("http://127.0.0.1:9"), "Replace the masked mug with a ceramic cup", |r| {
            r.images = vec![png(), style];
            r.provider_options = Some(object(json!({ "mask": format!("data:image/png;base64,{PNG_B64}") })));
        })
        .unwrap();
        assert!(sent.get("mask").is_none());
        assert_eq!(
            sent["input"],
            json!([
                { "type": "image", "data": PNG_B64, "mime_type": "image/png", "annotations": [{ "type": "image_metadata", "reference_type": "base_image" }] },
                { "type": "image", "uri": "https://generativelanguage.googleapis.com/v1beta/files/style", "mime_type": "image/jpeg" },
                { "type": "image", "data": PNG_B64, "mime_type": "image/png", "annotations": [{ "type": "image_metadata", "reference_type": "mask" }] },
                { "type": "text", "text": "Replace the masked mug with a ceramic cup" },
            ])
        );
    }

    #[tokio::test]
    async fn honors_explicit_image_annotations_without_duplicating_base_image() {
        let sent = body(&model("http://127.0.0.1:9"), "Edit the second image", |r| {
            r.images = vec![png(), png()];
            r.provider_options = Some(object(json!({
                "mask": format!("data:image/png;base64,{PNG_B64}"),
                "imageAnnotations": [null, [{ "type": "image_metadata", "reference_type": "base_image" }]],
            })));
        })
        .unwrap();
        assert!(sent.get("imageAnnotations").is_none());
        assert!(sent["input"][0].get("annotations").is_none());
        assert_eq!(sent["input"][1]["annotations"], json!([{ "type": "image_metadata", "reference_type": "base_image" }]));
        assert_eq!(sent["input"][2]["annotations"], json!([{ "type": "image_metadata", "reference_type": "mask" }]));
    }

    #[tokio::test]
    async fn omits_text_input_when_prompt_is_empty_for_upscale_task_modes() {
        let model = model("http://127.0.0.1:9");
        let upscale = body(&model, "", |r| {
            r.images = vec![png()];
            r.resolution = Some("4K".into());
            r.provider_options = Some(object(json!({ "generation_config": { "image_config": { "task": "upscale" } } })));
        })
        .unwrap();
        assert_eq!(upscale["input"], json!([{ "type": "image", "data": PNG_B64, "mime_type": "image/png" }]));
        assert_eq!(upscale["generation_config"], json!({ "image_config": { "task": "upscale" } }));
        assert_eq!(upscale["response_format"], json!({ "type": "image", "image_size": "4K" }));
        let chained = body(&model, "", |r| {
            r.provider_options =
                Some(object(json!({ "previous_interaction_id": "v1_turn1", "generation_config": { "image_config": { "task": "upscale" } } })));
        })
        .unwrap();
        assert!(chained.get("input").is_none());
        assert_eq!(chained["previous_interaction_id"], json!("v1_turn1"));
    }

    #[tokio::test]
    async fn rejects_n_above_one_and_mask_without_input_images_before_sending() {
        let server = reply(json!({ "error": "reached the network" })).await;
        let model = model(&server.base);
        let mut too_many = ImageRequest::new(model.clone(), "x");
        too_many.n = Some(2);
        let error = image::generate(&client(), too_many).await.unwrap_err();
        assert_eq!(error.tag(), "UnsupportedOperation");
        assert!(matches!(&error.kind, oc_ai::ErrorKind::UnsupportedOperation { operation, .. } if operation == "media.n"));
        let mut orphan = ImageRequest::new(model, "x");
        orphan.provider_options = Some(object(json!({ "mask": format!("data:image/png;base64,{PNG_B64}") })));
        assert_eq!(image::generate(&client(), orphan).await.unwrap_err().tag(), "InvalidRequest");
        assert!(server.requests().is_empty());
    }

    // "returns the job for queued or unknown start statuses": the ID is kept and polled.
    #[tokio::test]
    async fn keeps_the_job_for_queued_or_unknown_start_statuses() {
        for status in ["queued", "provisioning"] {
            let server = mock(move |req, _| {
                if req.method == "POST" { Resp::json(200, json!({ "id": ID, "status": status })) } else { Resp::json(200, completed()) }
            })
            .await;
            let response = image::generate_with(&client(), ImageRequest::new(model(&server.base), "x"), fast(), None).await.unwrap();
            assert_eq!(response.images.len(), 2);
            assert_eq!(lines(&server), ["POST /v1beta/interactions", "GET /v1beta/interactions/v1_img_1", "GET /v1beta/interactions/v1_img_1"]);
        }
    }

    #[tokio::test]
    async fn maps_documented_statuses() {
        let mut outcomes = vec![];
        for status in ["in_progress", "completed", "incomplete", "failed", "cancelled", "requires_action", "queued", "idle", "budget_exceeded"] {
            let server = reply(json!({ "id": ID, "status": status })).await;
            outcomes.push(image::status(&client(), &model(&server.base), ID).await.unwrap().as_str());
        }
        assert_eq!(outcomes, ["running", "completed", "completed", "failed", "cancelled", "completed", "running", "completed", "completed"]);
    }

    #[tokio::test]
    async fn decodes_multiple_output_images_in_z_order_skips_thoughts_and_preserves_usage_and_interaction_id() {
        let server = reply(completed()).await;
        let response = image::result(&client(), &model(&server.base), ID).await.unwrap();
        assert_eq!(response.images.len(), 2);
        assert_eq!(response.images.iter().map(|i| i.media_type()).collect::<Vec<_>>(), ["image/png", "image/png"]);
        assert_eq!(response.images[0].inline().unwrap().base64, PNG_B64);
        let usage = response.usage.unwrap();
        assert_eq!((usage.input, usage.output, usage.total), (Some(14.0), Some(1274.0), Some(1288.0)));
        let details = usage.details.unwrap();
        assert_eq!(details["reasoningTokens"], json!(154));
        assert_eq!(details["cacheReadInputTokens"], json!(2));
        assert_eq!(details["google"]["total_output_tokens"], json!(1120));
        assert_eq!(
            response.provider_metadata,
            Some(object(json!({
                "google": { "interactionId": ID, "model": "paper-volcano-eap", "status": "completed", "text": "Here are the two layers." },
            })))
        );
    }

    #[tokio::test]
    async fn downloads_a_files_api_image_uri_with_the_api_key_and_keeps_non_http_uris_as_provider_refs() {
        let base = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let shared = base.clone();
        let server = mock(move |req, _| {
            if req.path.ends_with("/files/img-out:download") {
                return Resp { status: 200, headers: vec![("content-type".into(), "image/png".into())], body: "\u{1}\u{2}\u{3}".into() };
            }
            let uri = format!("{}/v1beta/files/img-out:download?alt=media", shared.lock().unwrap());
            Resp::json(200, json!({
                "id": ID,
                "status": "completed",
                "steps": [{
                    "type": "model_output",
                    "content": [
                        { "type": "image", "mime_type": "image/png", "uri": uri },
                        { "type": "image", "mime_type": "image/png", "uri": "gs://bucket/layer1.png" },
                    ],
                }],
            }))
        })
        .await;
        *base.lock().unwrap() = server.base.clone();
        let uri = format!("{}/v1beta/files/img-out:download?alt=media", server.base);
        let response = image::result(&client(), &model(&server.base), ID).await.unwrap();
        assert_eq!(response.images.len(), 2);
        assert_eq!(response.images[0].source, MediaSource::Url { url: uri.clone(), media_type: Some("image/png".into()), expires_at: None });
        assert_eq!(
            response.images[1].source,
            MediaSource::Ref { provider: "google".into(), id: "gs://bucket/layer1.png".into(), media_type: Some("image/png".into()) }
        );
        let (data, _) = image::materialize_with(&client(), &response.images[0], response.headers[0].as_ref()).await.unwrap();
        assert_eq!(data, "AQID");
        let requests = server.requests();
        assert_eq!(requests[1].header("x-goog-api-key"), Some("test"));
    }

    // "polls under TestClock for generate and stream"
    #[tokio::test]
    async fn polls_for_generate() {
        let server = mock(|req, nth| {
            if req.method == "POST" {
                return Resp::json(200, started());
            }
            Resp::json(200, if nth == 0 { started() } else { completed() })
        })
        .await;
        let response = image::generate_with(&client(), ImageRequest::new(model(&server.base), "Layers"), fast(), None).await.unwrap();
        assert_eq!(response.images.len(), 2);
        assert_eq!(
            lines(&server),
            [
                "POST /v1beta/interactions",
                "GET /v1beta/interactions/v1_img_1",
                "GET /v1beta/interactions/v1_img_1",
                "GET /v1beta/interactions/v1_img_1",
            ]
        );
    }

    #[tokio::test]
    async fn fails_the_result_of_a_terminal_interaction() {
        let cases = [
            (json!({ "id": ID, "status": "in_progress" }), "JobIncomplete", format!("Google Interactions Images generation {ID} has not finished; await it before reading the result")),
            (
                json!({ "id": ID, "status": "failed", "errors": [{ "code": "type.googleapis.com/INVALID_ARGUMENT", "message": "transparent requires image/png." }] }),
                "InvalidRequest",
                "Google Interactions Images generation failed (INVALID_ARGUMENT): transparent requires image/png.".into(),
            ),
            (
                json!({ "id": ID, "status": "failed", "errors": [{ "code": "permission-denied", "message": "Forbidden." }] }),
                "Authentication",
                "Google Interactions Images generation failed (PERMISSION_DENIED): Forbidden.".into(),
            ),
            (
                json!({ "id": ID, "status": "failed", "errors": [{ "code": "resource-exhausted", "message": "Slow down." }] }),
                "RateLimit",
                "Google Interactions Images generation failed (RESOURCE_EXHAUSTED): Slow down.".into(),
            ),
            (
                json!({ "id": ID, "status": "failed", "errors": [{ "code": "SAFETY", "message": "Blocked." }] }),
                "ContentPolicy",
                "Google Interactions Images generation failed (SAFETY): Blocked.".into(),
            ),
            (json!({ "id": ID, "status": "failed" }), "ProviderInternal", "Google Interactions Images generation failed".into()),
            (json!({ "id": ID, "status": "cancelled" }), "JobIncomplete", format!("Google Interactions Images generation {ID} was cancelled")),
            (
                json!({ "id": ID, "status": "completed", "steps": [], "errors": [{ "code": "PROHIBITED_CONTENT", "message": "No." }] }),
                "ContentPolicy",
                "Google Interactions Images withheld its images: No.".into(),
            ),
            (
                json!({ "id": ID, "status": "completed", "steps": [{ "type": "model_output", "content": [{ "type": "text", "text": "I cannot draw that." }] }] }),
                "InvalidProviderOutput",
                "Google Interactions Images completed without an image: I cannot draw that.".into(),
            ),
        ];
        for (body, tag, message) in cases {
            let server = reply(body.clone()).await;
            let error = image::result(&client(), &model(&server.base), ID).await.unwrap_err();
            assert_eq!((error.tag(), error.message.as_str()), (tag, message.as_str()), "{body}");
        }
    }

    #[tokio::test]
    async fn cancels_through_the_interaction_cancel_endpoint() {
        let server = reply(json!({ "id": ID, "status": "cancelled" })).await;
        image::cancel(&client(), &model(&server.base), ID).await.unwrap();
        assert_eq!(lines(&server), [format!("POST /v1beta/interactions/{ID}/cancel")]);
    }

    #[tokio::test]
    async fn routes_vertex_project_and_express_mode_endpoints_and_emits_vertex_metadata() {
        let server = mock(|req, _| if req.method == "POST" { Resp::json(200, started()) } else { Resp::json(200, completed()) }).await;
        let vertex = image_model(
            "google-vertex/interactions-images",
            "gemini-nano-banana-3",
            json!({ "accessToken": "vertex-token", "project": "vertex-project", "location": "global", "baseURL": format!("{}/v1beta1", server.base) }),
        );
        let mut request = ImageRequest::new(vertex, "Upscale");
        request.images = vec![MediaAsset::reference("google-vertex", "gs://my-bucket/in.png", Some("image/png".into()))];
        request.provider_options = Some(object(json!({ "response_format": { "delivery": "uri", "gcs_uri": "gs://my-bucket/out/" } })));
        let response = image::generate_with(&client(), request, fast(), None).await.unwrap();
        let requests = server.requests();
        assert_eq!(line(&requests[0]), "POST /v1beta1/interactions");
        assert_eq!(requests[0].header("authorization"), Some("Bearer vertex-token"));
        assert_eq!(requests[0].json()["input"][0], json!({ "type": "image", "uri": "gs://my-bucket/in.png", "mime_type": "image/png" }));
        assert_eq!(
            response.provider_metadata,
            Some(object(json!({
                "vertex": { "interactionId": ID, "model": "paper-volcano-eap", "status": "completed", "text": "Here are the two layers." },
            })))
        );
        assert!(response.usage.unwrap().details.unwrap().contains_key("vertex"));

        let express = image_model("google-vertex/interactions-images", "gemini-nano-banana-3", json!({ "apiKey": "vertex-key" }));
        assert_eq!(express.route.endpoint.base_url.as_deref(), Some("https://aiplatform.googleapis.com/v1beta1/locations/global"));
        let eu = image_model(
            "google-vertex/interactions-images",
            "gemini-nano-banana-3",
            json!({ "accessToken": "vertex-token", "project": "vertex-project", "location": "eu" }),
        );
        assert_eq!(eu.route.endpoint.base_url.as_deref(), Some("https://aiplatform.eu.rep.googleapis.com/v1beta1/projects/vertex-project/locations/eu"));
    }
}

// =============================================================================================================
// image-job.test.ts (#70298): an aborted wait cancels the job
// =============================================================================================================

mod image_job {
    use super::*;

    fn model(base: &str) -> ImageModel {
        image_model("google/interactions-images", "paper-volcano-eap", json!({ "apiKey": "test", "baseURL": format!("{base}/v1beta") }))
    }

    #[tokio::test]
    async fn cancels_the_upstream_job_when_generate_is_dropped_during_polling() {
        let (polled, mut on_poll) = tokio::sync::mpsc::unbounded_channel::<()>();
        let server = mock(move |req, _| {
            if req.method == "POST" && !req.path.ends_with("/cancel") {
                return Resp::json(200, json!({ "id": "job_1", "status": "in_progress" }));
            }
            if req.path.ends_with("/cancel") {
                return Resp::text(500, "upstream error");
            }
            let _ = polled.send(());
            Resp::json(200, json!({ "id": "job_1", "status": "in_progress" }))
        })
        .await;
        let poll = Polling { interval: Duration::from_secs(60), timeout: Duration::from_secs(600) };
        let request = ImageRequest::new(model(&server.base), "A lighthouse");
    let pending = tokio::spawn(async move { image::generate_with(&client(), request, poll, None).await });
        on_poll.recv().await.unwrap();
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        for _ in 0..200 {
            if server.requests().len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(lines(&server), ["POST /v1beta/interactions", "GET /v1beta/interactions/job_1", "POST /v1beta/interactions/job_1/cancel"]);
    }

    #[tokio::test]
    async fn leaves_a_finished_job_alone() {
        let server = mock(|req, _| {
            if req.method == "POST" {
                return Resp::json(200, json!({ "id": "job_1", "status": "in_progress" }));
            }
            Resp::json(200, json!({ "id": "job_1", "status": "failed" }))
        })
        .await;
        let error = image::generate_with(&client(), ImageRequest::new(model(&server.base), "A lighthouse"), fast(), None).await.unwrap_err();
        assert_eq!(error.message, "Google Interactions Images generation failed");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(lines(&server), ["POST /v1beta/interactions", "GET /v1beta/interactions/job_1", "GET /v1beta/interactions/job_1"]);
    }

    #[tokio::test]
    async fn counts_every_request_of_a_queued_generation() {
        let server = mock(|req, nth| {
            if req.method == "POST" {
                return Resp::json(200, json!({ "id": "job_1", "status": "in_progress" }));
            }
            Resp::json(200, if nth == 0 { json!({ "id": "job_1", "status": "in_progress" }) } else { json!({ "id": "job_1", "status": "failed" }) })
        })
        .await;
        let requests = std::sync::atomic::AtomicUsize::new(0);
        image::generate_with(&client(), ImageRequest::new(model(&server.base), "x"), fast(), Some(&requests)).await.unwrap_err();
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn times_out_without_cancelling() {
        let server = mock(|_, _| Resp::json(200, json!({ "id": "job_1", "status": "in_progress" }))).await;
        let poll = Polling { interval: Duration::from_millis(20), timeout: Duration::from_millis(250) };
        let error = image::generate_with(&client(), ImageRequest::new(model(&server.base), "x"), poll, None).await.unwrap_err();
        assert_eq!(error.tag(), "Timeout");
        assert_eq!(error.message, "Generation job_1 did not finish within 250ms");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(server.requests().iter().all(|r| !r.path.ends_with("/cancel")));
    }
}

// =============================================================================================================
// provider/deepinfra-images.test.ts
// =============================================================================================================

#[tokio::test]
async fn generates_and_edits_one_image_through_deepinfras_openai_images_api() {
    let server = mock(|req, _| {
        if req.path.ends_with("/images/generations") {
            return Resp::json(200, json!({ "created": 1, "data": [{ "b64_json": "AQID" }] }));
        }
        Resp::json(200, json!({ "created": 1, "data": [{ "b64_json": "BAUG" }] }))
    })
    .await;
    // A custom base URL gets DeepInfra's `/openai` suffix when it lacks it.
    let model = image_model("deepinfra/images", "PrunaAI/p-image-Edit", json!({ "apiKey": "test", "baseURL": format!("{}/v1/", server.base) }));
    let mut generate = ImageRequest::new(model.clone(), "An astronaut riding a horse");
    generate.aspect = Some("1:1".into());
    let generated = image::generate(&client(), generate).await.unwrap();
    let mut edit = ImageRequest::new(model.clone(), "Add a hat");
    edit.images = vec![MediaAsset::bytes(vec![1, 2, 3], Some("image/png"))];
    let edited = image::generate(&client(), edit).await.unwrap();
    let mut several = ImageRequest::new(model, "Add a hat");
    several.images = vec![MediaAsset::bytes(vec![1], Some("image/png")), MediaAsset::bytes(vec![2], Some("image/png"))];
    let error = image::generate(&client(), several).await.unwrap_err();
    assert!(error.message.contains("take one input image"), "{}", error.message);
    assert_eq!(generated.images[0].inline().unwrap().base64, "AQID");
    assert_eq!(edited.images[0].inline().unwrap().base64, "BAUG");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.header("authorization") == Some("Bearer test")));
    assert_eq!(requests[0].path, "/v1/openai/images/generations");
    assert_eq!(requests[0].json(), json!({ "model": "PrunaAI/p-image-Edit", "prompt": "An astronaut riding a horse", "size": "1024x1024" }));
    assert_eq!(requests[1].path, "/v1/openai/images/edits");
    let names: Vec<&str> = requests[1]
        .body
        .match_indices("form-data; name=\"")
        .map(|(i, m)| &requests[1].body[i + m.len()..])
        .map(|r| &r[..r.find('"').unwrap()])
        .collect();
    assert_eq!(names, ["model", "prompt", "image"]);
    assert!(requests[1].body.contains("name=\"model\"\r\n\r\nPrunaAI/p-image-Edit"));
    assert!(requests[1].body.contains("name=\"prompt\"\r\n\r\nAdd a hat"));
}

// =============================================================================================================
// meta-video.test.ts
// =============================================================================================================

mod meta_video {
    use super::*;

    const ID: &str = "video_abc";

    fn model(base: &str) -> VideoModel {
        video_model("meta/videos", "muse-video-2.0", json!({ "apiKey": "test", "baseURL": format!("{base}/v1") }))
    }

    fn started() -> Value {
        json!({ "type": "video", "id": ID, "object": "video", "model": "muse-video-2.0", "status": "queued", "progress": 0 })
    }

    async fn reply(body: Value) -> Mock {
        mock(move |_, _| Resp::json(200, body.clone())).await
    }

    #[tokio::test]
    async fn sends_the_start_image_first_among_the_references_each_kind_in_its_own_list() {
        let server = reply(started()).await;
        let mut request = VideoRequest::new(model(&server.base), "@Image1 walks into @Image2 to the beat of @Audio1, moving like @Video1");
        request.start = Some(oc_ai::media::parse_data_url("data:image/png;base64,AQID").unwrap());
        request.references = vec![
            MediaAsset::url("https://example.test/bar.png", None),
            MediaAsset::reference("meta", "file-img", Some("image/png".into())),
            MediaAsset::url("https://example.test/motion.mp4", Some("video/mp4".into())),
            MediaAsset::reference("meta", "video_prev", Some("video/mp4".into())),
            MediaAsset::url("https://example.test/voice.mp3", Some("audio/mpeg".into())),
        ];
        request.duration = Some(6.0);
        request.aspect = Some("9:16".into());
        request.resolution = Some("720p".into());
        request.provider_options = Some(object(json!({ "previous_video": { "video_id": "video_before" }, "safety_identifier": "user-1" })));
        assert_eq!(video::start(&client(), request).await.unwrap(), ID);
        let requests = server.requests();
        assert_eq!(lines(&server), ["POST /v1/videos"]);
        assert_eq!(requests[0].header("authorization"), Some("Bearer test"));
        assert_eq!(
            requests[0].json(),
            json!({
                "model": "muse-video-2.0",
                "prompt": "@Image1 walks into @Image2 to the beat of @Audio1, moving like @Video1",
                "reference_images": [
                    { "image_url": "data:image/png;base64,AQID" },
                    { "image_url": "https://example.test/bar.png" },
                    { "file_id": "file-img" },
                ],
                "reference_videos": [{ "video_url": "https://example.test/motion.mp4" }, { "video_id": "video_prev" }],
                "reference_audios": [{ "audio_url": "https://example.test/voice.mp3" }],
                "duration": 6,
                "ratio": "9:16",
                "resolution": "720p",
                "previous_video": { "video_id": "video_before" },
                "safety_identifier": "user-1",
            })
        );
    }

    #[tokio::test]
    async fn rejects_an_end_frame_and_a_silent_video_before_sending() {
        let server = reply(json!({ "error": "reached the network" })).await;
        let mut end = VideoRequest::new(model(&server.base), "x");
        end.end = Some(MediaAsset::url("https://example.test/last.png", None));
        assert_eq!(video::start(&client(), end).await.unwrap_err().tag(), "UnsupportedOperation");
        let mut silent = VideoRequest::new(model(&server.base), "x");
        silent.sound = Some(false);
        assert_eq!(video::start(&client(), silent).await.unwrap_err().tag(), "UnsupportedOperation");
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn starts_from_opencodes_create_answer_which_carries_only_the_id_and_status() {
        let server = reply(json!({ "type": "video", "id": ID, "object": "video", "status": "queued" })).await;
        assert_eq!(video::start(&client(), VideoRequest::new(model(&server.base), "x")).await.unwrap(), ID);
    }

    #[tokio::test]
    async fn maps_meta_statuses() {
        let mut outcomes = vec![];
        for status in ["queued", "in_progress", "completed", "failed"] {
            let server = reply(json!({ "id": ID, "status": status })).await;
            outcomes.push(video::status(&client(), &model(&server.base), ID).await.unwrap());
        }
        assert_eq!(outcomes.iter().map(VideoStatus::as_str).collect::<Vec<_>>(), ["running", "running", "completed", "failed"]);
    }

    #[tokio::test]
    async fn downloads_the_content_path_with_the_api_key_and_reads_opencodes_billing_as_the_cost() {
        let server = mock(|req, _| {
            if req.path.ends_with("/content") {
                return Resp { status: 200, headers: vec![("content-type".into(), "video/mp4".into())], body: "\u{1}\u{2}\u{3}".into() };
            }
            Resp::json(200, json!({
                "type": "video",
                "id": ID,
                "object": "video",
                "status": "completed",
                "progress": 100,
                "completed_at": 1797478488,
                "usage": { "cost": 0.32, "opencode": { "tier": "pay" }, "is_byok": false },
            }))
        })
        .await;
        let gateway = video_model("meta/videos", "muse-video-2.0", json!({ "apiKey": "zen", "baseURL": format!("{}/inference/meta/v1", server.base) }));
        let response = video::result(&client(), &gateway, ID).await.unwrap();
        let mut stream = video::open(&client(), &response.videos[0]).await.unwrap();
        let mut bytes = vec![];
        while let Some(chunk) = stream.next().await {
            bytes.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(bytes, [1, 2, 3]);
        let requests = server.requests();
        assert_eq!(lines(&server), [format!("GET /inference/meta/v1/videos/{ID}"), format!("GET /inference/meta/v1/videos/{ID}/content")]);
        assert_eq!(requests[1].header("authorization"), Some("Bearer zen"));
        let url = format!("{}/inference/meta/v1/videos/{ID}/content", server.base);
        assert_eq!(
            response.videos[0].asset.source,
            MediaSource::Url { url, media_type: Some("video/mp4".into()), expires_at: None }
        );
        assert_eq!(response.videos[0].expires_at, Some((1797478488.0 + 30.0 * 24.0 * 60.0 * 60.0) * 1000.0));
        assert_eq!(response.usage, Some(VideoUsage::Metered { input_seconds: None, output_seconds: None, input_images: None, cost: Some(0.32) }));
    }

    #[tokio::test]
    async fn reports_metas_metered_seconds_and_the_clips_size_and_length() {
        let server = reply(json!({
            "id": ID,
            "model": "muse-video-2.0",
            "status": "completed",
            "size": "720x1280",
            "seconds": "6",
            "usage": { "output_video_seconds": 6, "input_video_seconds": 5, "input_images": 0 },
        }))
        .await;
        let response = video::result(&client(), &model(&server.base), ID).await.unwrap();
        assert_eq!(
            response.videos[0].asset.info,
            Some(MediaInfo { width: Some(720.0), height: Some(1280.0), duration_seconds: Some(6.0), ..Default::default() })
        );
        assert_eq!(response.usage, Some(VideoUsage::Metered { input_seconds: Some(5.0), output_seconds: Some(6.0), input_images: None, cost: None }));
        assert_eq!(
            response.provider_metadata,
            Some(object(json!({
                "meta": {
                    "id": ID,
                    "model": "muse-video-2.0",
                    "size": "720x1280",
                    "seconds": 6,
                    "usage": { "output_video_seconds": 6, "input_video_seconds": 5, "input_images": 0 },
                },
            })))
        );
    }

    #[tokio::test]
    async fn fails_a_failed_job_by_its_code() {
        for (error, tag) in [
            (json!({ "code": "content_policy_violation", "message": "Blocked", "retryable": false, "block_reasons": [] }), "ContentPolicy"),
            (json!({ "code": "invalid_request", "message": "Bad video", "retryable": false }), "InvalidRequest"),
            (json!({ "code": "service_overloaded", "message": "Busy", "retryable": true }), "ProviderInternal"),
        ] {
            let server = reply(json!({ "id": ID, "status": "failed", "error": error })).await;
            let failure = video::result(&client(), &model(&server.base), ID).await.unwrap_err();
            assert_eq!(failure.tag(), tag);
            assert_eq!(failure.message, format!("Meta Video generation failed ({}): {}", error["code"].as_str().unwrap(), error["message"].as_str().unwrap()));
        }
    }

    // media-entrypoints.test.ts: the Meta video entrypoint, on Meta and on OpenCode's inference.
    #[tokio::test]
    async fn builds_the_meta_video_entrypoint_for_meta_and_opencode() {
        let meta = video_model("meta/videos", "muse-video-2.0", json!({ "apiKey": "meta-key" }));
        assert_eq!(meta.route.endpoint.base_url.as_deref(), Some("https://api.meta.ai/v1"));
        let zen = video_model("meta/videos", "muse-video-2.0", json!({ "apiKey": "zen-key", "baseURL": "https://opencode.ai/inference/meta/v1" }));
        assert_eq!(zen.route.endpoint.base_url.as_deref(), Some("https://opencode.ai/inference/meta/v1"));
        let server = reply(started()).await;
        let local = video_model("meta/videos", "muse-video-2.0", json!({ "apiKey": "meta-key", "baseURL": format!("{}/v1", server.base) }));
        video::start(&client(), VideoRequest::new(local, "x")).await.unwrap();
        assert_eq!(server.requests()[0].header("authorization"), Some("Bearer meta-key"));
        assert_eq!(lines(&server), ["POST /v1/videos"]);
    }
}

// =============================================================================================================
// media.test.ts: "keeps url download headers off cross-origin redirects" (2.6.4, #70088)
// =============================================================================================================

#[tokio::test]
async fn keeps_url_download_headers_off_cross_origin_redirects() {
    let cdn = mock(|_, _| Resp { status: 200, headers: vec![("content-type".into(), "image/png".into())], body: "\u{1}\u{2}\u{3}".into() }).await;
    let target = format!("{}/video.mp4", cdn.base);
    let issuer = mock(move |req, _| {
        let location = if req.path == "/file" { "/moved".to_string() } else { target.clone() };
        Resp { status: if req.path == "/file" { 302 } else { 307 }, headers: vec![], body: String::new() }.with("location", &location)
    })
    .await;
    let headers: indexmap::IndexMap<String, String> = [("x-goog-api-key".to_string(), "media-secret".to_string())].into_iter().collect();
    let url = format!("{}/file", issuer.base);
    let bytes = oc_ai::route::media::download(&client(), &url, Some(&headers)).await.unwrap();
    assert_eq!(bytes, [1, 2, 3]);
    // A finished video streams through the same hops.
    let mut output = video::VideoOutput::url(&url, "video/mp4", None);
    output.headers = Some(headers.clone());
    let mut stream = video::open(&client(), &output).await.unwrap();
    let mut streamed = vec![];
    while let Some(chunk) = stream.next().await {
        streamed.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(streamed, [1, 2, 3]);
    let seen = |server: &Mock| server.requests().iter().map(|r| (r.path.clone(), r.header("x-goog-api-key").map(String::from))).collect::<Vec<_>>();
    let key = Some("media-secret".to_string());
    assert_eq!(seen(&issuer), [("/file".into(), key.clone()), ("/moved".into(), key.clone()), ("/file".into(), key.clone()), ("/moved".into(), key)]);
    assert_eq!(seen(&cdn), [("/video.mp4".to_string(), None), ("/video.mp4".to_string(), None)]);
}

// zai-images.ts (2.6.4): Z.ai returns one image and has no `n`, so n=1 is accepted and sends none; other counts are
// refused before sending.
#[tokio::test]
async fn accepts_n_of_one_for_zai_images() {
    let server = mock(|_, _| Resp::json(200, json!({ "created": 1, "data": [{ "url": "https://zai.test/a.png" }] }))).await;
    let model = image_model("zai/images", "glm-image", json!({ "apiKey": "test", "baseURL": format!("{}/v4", server.base) }));
    let mut one = ImageRequest::new(model.clone(), "A kite");
    one.n = Some(1);
    image::generate(&client(), one).await.unwrap();
    assert!(server.requests()[0].json().get("n").is_none());
    let mut two = ImageRequest::new(model, "A kite");
    two.n = Some(2);
    let error = image::generate(&client(), two).await.unwrap_err();
    assert!(matches!(&error.kind, oc_ai::ErrorKind::UnsupportedOperation { operation, .. } if operation == "media.n"), "{error:?}");
    assert!(error.message.ends_with("returns one image per request; call it once per image instead of n=2"), "{}", error.message);
    assert_eq!(server.requests().len(), 1);
}
