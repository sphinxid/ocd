//! Ports of the cases opencode 2.4.6 added to `packages/ai/test/provider-error.test.ts` and `executor.test.ts`
//! (#68824): `media-limit`, payload-too-large before context-overflow, and `request_too_large` as a payload cap.

use oc_ai::error::{classify_provider_failure, is_context_overflow, FailureClassification, ProviderFailure};
use serde_json::json;

fn classify(message: &str, status: Option<u16>) -> Option<FailureClassification> {
    classify_provider_failure(ProviderFailure { message: message.into(), status, ..Default::default() }).classification()
}

#[test]
fn classifies_anthropic_request_too_large_as_payload_too_large() {
    assert_eq!(
        classify(r#"{"error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#, Some(400)),
        Some(FailureClassification::PayloadTooLarge)
    );
    assert!(is_context_overflow("413 status code (no body)"));
    // executor.test.ts: the same body as a 413.
    assert_eq!(
        classify(r#"{"type":"error","error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#, Some(413)),
        Some(FailureClassification::PayloadTooLarge)
    );
    assert_eq!(classify("request too large", Some(413)), Some(FailureClassification::PayloadTooLarge));
}

#[test]
fn classifies_http_400_request_byte_limits_and_oversized_413_tpm_requests_as_payload_too_large() {
    let console = "Request bodies must be at most 64 MiB. Please reduce the length of the messages or attachments.";
    let failures = [
        classify_provider_failure(ProviderFailure::new("Upstream request failed: [invalid_request_error] decoded body exceeds 50331648 bytes").status(Some(400))),
        classify_provider_failure(ProviderFailure::new("The message size (30037042 bytes) exceeds 30.000MB limit.").status(Some(400))),
        classify_provider_failure(ProviderFailure::new("request body too large, must be less than 20MB").status(Some(400))),
        classify_provider_failure(ProviderFailure::new("Request size exceeds the limit of 20MB").status(Some(400))),
        classify_provider_failure(
            ProviderFailure::new(console)
                .raw_body(json!({"error": {"type": "invalid_request_error", "code": "context_length_exceeded", "message": console}}).to_string())
                .status(Some(413)),
        ),
        classify_provider_failure(ProviderFailure::new("Request exceeds the maximum size").status(Some(400))),
    ];
    for failure in failures {
        assert_eq!(failure.classification(), Some(FailureClassification::PayloadTooLarge), "{}", failure.message);
        assert_eq!(failure.tag(), "InvalidRequest");
    }
    // A single Groq 413 TPM request ("Requested > Limit") cannot succeed by waiting.
    assert_eq!(
        classify(
            "Request too large for model `qwen/qwen3.8-27b` on input tokens per minute (ITPM): Limit 7000, Requested 7362, please reduce your message size and try again.",
            Some(413)
        ),
        Some(FailureClassification::PayloadTooLarge)
    );
}

#[test]
fn classifies_media_count_limit_rejections_without_matching_single_file_or_generation_limits() {
    let media = [
        "Invalid data for image - reason too many images in request (max 32)",
        "Too many images in request: 35 > 30",
        "Upstream request failed: [invalid_request_error] request contains 52 images, exceeding the maximum of 50 allowed per request",
        "Total number of images exceeds the maximum allowed of 20.",
        "At most 8 image(s) may be provided in one prompt.",
        "Upstream request failed: [invalid_parameter] Image count exceeds limit: 101 (max: 100)",
        "Exceeded maximum number of images (50) allowed in the request.",
        "Upstream request failed: [invalid_request_error] .messages[24]: Too many images: max 600 images per request, got 601",
        "The request failed because the number of the input image (54) exceeds the limit (50).",
        "Upstream request failed: [bad_request] This turn adds 111 images; this model takes at most 4 new images per turn.",
        "Upstream request failed: [invalid_request_error] Too many PDFs in request: 6 > 3",
        "Upstream request failed: [too_many_videos] A request may include one video, earlier messages included.",
        "Too much media: 0 document pages + 102 images > 100",
        "too many images and documents: 104 + 1 > 100",
        "too much media",
    ];
    for message in media {
        assert_eq!(classify(message, Some(400)), Some(FailureClassification::MediaLimit), "{message}");
    }
    let not_media = [
        "PDF has 501 pages, which exceeds the 100-page limit.",
        "Image total pixels exceeds maximum allowed size (5242880px), actual: 5529600px",
        "The image you provided requires 47628 patches after processing, exceeding the limit of 30000.",
        "messages.12.content.1.image.source.base64: image exceeds 10 MB maximum",
        "Image exceeds the maximum image size of 5MB",
        "image exceeds the maximum allowed image dimensions of 8000x8000 pixels",
        "The number of image tokens (9000) exceeds the maximum allowed",
        "too many PDF pages: max 100",
        "You've reached your image generation limit.",
        "You have reached your daily limit of 10 images.",
        "Model supports at most 8192 output tokens",
    ];
    for message in not_media {
        assert_ne!(classify(message, Some(400)), Some(FailureClassification::MediaLimit), "{message}");
    }
}

/// The status and code rules: media-limit only on no status, 400, 413 or 422, by code too, never for a
/// ThrottlingException; a payload cap is never a 429.
#[test]
fn media_limit_status_and_code_rules() {
    assert_eq!(classify("too many images", None), Some(FailureClassification::MediaLimit));
    assert_eq!(classify("too many images", Some(413)), Some(FailureClassification::MediaLimit));
    assert_eq!(classify("too many images", Some(422)), Some(FailureClassification::MediaLimit));
    assert_ne!(classify("too many images", Some(429)), Some(FailureClassification::MediaLimit));
    assert_ne!(classify("too many images", Some(500)), Some(FailureClassification::MediaLimit));
    let coded = classify_provider_failure(
        ProviderFailure::new("Bad request").raw_body(json!({"error": {"code": "too_many_pdfs", "message": "nope"}}).to_string()).status(Some(400)),
    );
    assert_eq!(coded.classification(), Some(FailureClassification::MediaLimit));
    let throttled = classify_provider_failure(
        ProviderFailure::new("too many images").raw_body(json!({"__type": "ThrottlingException"}).to_string()).status(Some(400)),
    );
    assert_ne!(throttled.classification(), Some(FailureClassification::MediaLimit));
    assert_ne!(classify("request entity too large", Some(429)), Some(FailureClassification::PayloadTooLarge));
    assert_eq!(classify("request entity too large", Some(500)), Some(FailureClassification::PayloadTooLarge));
    assert_eq!(FailureClassification::MediaLimit.as_str(), "media-limit");
    // A bare 413 is checked after the overflow phrases, so a token 413 stays an overflow.
    assert_eq!(classify("prompt is too long: 9000 tokens", Some(413)), Some(FailureClassification::ContextOverflow));
    assert_eq!(classify("something", Some(413)), Some(FailureClassification::PayloadTooLarge));
    // The two new overflow exclusions.
    assert!(!is_context_overflow("Request size exceeds the limit of 20MB; too many tokens"));
    assert!(!is_context_overflow("Request bodies must be at most 64 MiB, too many tokens"));
}
