//! session-runner-message.test.ts (2.4.6): labels for @-mentioned inline media (#68157), and audio and video
//! attachments sent as media (#68388).

use oc_ai::types::{ContentPart, MediaPart};
use oc_ai::MediaAsset;
use oc_core::lower::to_llm_messages;
use oc_schema::types::ModelRef;
use oc_schema::Message;
use serde_json::{json, Value};

fn model() -> ModelRef {
    ModelRef { id: "m1".into(), provider_id: "mock".into(), variant: None }
}

fn user(text: &str, files: Value) -> Message {
    serde_json::from_value(json!({"type": "user", "id": "msg_user", "text": text, "files": files, "time": {"created": 1}})).expect("user")
}

fn media(data: &str, mime: &str, name: &str) -> ContentPart {
    ContentPart::Media(MediaPart {
        media: MediaAsset::base64(data.to_string(), mime.to_string()),
        filename: Some(name.into()),
        cache: None,
        metadata: None,
        provider_metadata: None,
    })
}

#[test]
fn labels_mentioned_inline_media_disambiguated_duplicates_and_siblings_while_deduplicating_repeats() {
    let text = "Compare @image.png, @image.png, @image-2.png, and @spec.pdf against the extra image";
    let inline = |data: &str, mime: &str, name: &str, mention: Option<(u64, u64, &str)>| {
        let mut file = json!({"data": data, "mime": mime, "source": {"type": "inline"}, "name": name});
        if let Some((start, end, text)) = mention {
            file["mention"] = json!({"start": start, "end": end, "text": text});
        }
        file
    };
    let messages = to_llm_messages(
        &[user(
            text,
            json!([
                inline("AAECAw==", "image/png", "image.png", Some((8, 18, "@image.png"))),
                inline("AAECAw==", "image/png", "image.png", Some((20, 30, "@image.png"))),
                inline("BAUGBw==", "image/png", "image.png", Some((32, 44, "@image-2.png"))),
                inline("JVBERg==", "application/pdf", "/Users/me/spec.pdf", Some((50, 59, "@spec.pdf"))),
                inline("JVBERg==", "application/pdf", "/Users/me/spec.pdf", Some((50, 59, "@spec.pdf"))),
                inline("CAkKCw==", "image/png", "extra.png", None),
            ]),
        )],
        &model(),
        None,
    );
    assert_eq!(
        messages[0].content,
        vec![
            ContentPart::text(text),
            ContentPart::text("Attached file: image.png"),
            media("AAECAw==", "image/png", "image.png"),
            ContentPart::text("Attached file (@image-2.png): image.png"),
            media("BAUGBw==", "image/png", "image.png"),
            ContentPart::text("Attached file: /Users/me/spec.pdf"),
            media("JVBERg==", "application/pdf", "/Users/me/spec.pdf"),
            ContentPart::text("Attached file: extra.png"),
            media("CAkKCw==", "image/png", "extra.png"),
        ]
    );
}

#[test]
fn preserves_file_uri_media_labels_for_relative_path_mentions_without_labelling_unrelated_inline_media() {
    let dir = tempfile::tempdir().unwrap();
    let location = dir.path().join("logo.png");
    let uri = url::Url::from_file_path(&location).unwrap().to_string();
    let messages = to_llm_messages(
        &[user(
            "Inspect @src/assets/logo.png",
            json!([
                {"data": "AAECAw==", "mime": "image/png", "source": {"type": "uri", "uri": uri}, "name": "logo.png", "mention": {"start": 8, "end": 28, "text": "@src/assets/logo.png"}},
                {"data": "BAUGBw==", "mime": "image/png", "source": {"type": "inline"}, "name": "clipboard.png"},
            ]),
        )],
        &model(),
        None,
    );
    assert_eq!(
        messages[0].content,
        vec![
            ContentPart::text("Inspect @src/assets/logo.png"),
            ContentPart::text(format!("Attached file: {}", location.display())),
            media("AAECAw==", "image/png", "logo.png"),
            media("BAUGBw==", "image/png", "clipboard.png"),
        ]
    );
}

/// 2.4.6 (#68388): attachments in the Gemini audio and video formats are sent as media; other containers are not.
#[test]
fn audio_and_video_attachments_are_media() {
    let messages = to_llm_messages(
        &[user(
            "Listen",
            json!([
                {"data": "AAAA", "mime": "audio/mpeg", "source": {"type": "inline"}, "name": "clip.mp3"},
                {"data": "AAAA", "mime": "video/webm", "source": {"type": "inline"}, "name": "clip.webm"},
                {"data": "AAAA", "mime": "video/x-matroska", "source": {"type": "inline"}, "name": "clip.mkv"},
            ]),
        )],
        &model(),
        None,
    );
    assert_eq!(
        messages[0].content,
        vec![ContentPart::text("Listen"), media("AAAA", "audio/mpeg", "clip.mp3"), media("AAAA", "video/webm", "clip.webm")]
    );
}

/// 2.6.4 (#67909) "names a pasted attachment's stored file, and offers types the model can't view as files".
#[test]
fn names_a_pasted_attachments_stored_file_and_offers_types_the_model_cant_view_as_files() {
    let message = user(
        "Look",
        json!([
            {"data": "aGVsbG8=", "mime": "image/png", "source": {"type": "inline"}, "name": "cat.png"},
            {"data": "aGVsbG8=", "mime": "application/vnd.ms-excel", "source": {"type": "inline"}, "name": "data.xls"},
        ]),
    );
    let paths: oc_core::lower::AttachmentPaths =
        [(("msg_user".to_string(), 0), "/data/blobs/abc".to_string()), (("msg_user".to_string(), 1), "/data/blobs/def".to_string())].into();
    let messages = oc_core::lower::to_request_messages(&[message], &model(), None, None, Some(&paths));
    assert_eq!(
        messages[0].content,
        vec![
            ContentPart::text("Look"),
            ContentPart::text(
                "The attached file \"cat.png\" is also saved, read-only, at \"/data/blobs/abc\" (image/png). To edit or move it, copy it to a path ending in .png and make the copy writable."
            ),
            media("aGVsbG8=", "image/png", "cat.png"),
            ContentPart::text(
                "File \"data.xls\" is saved, read-only, at \"/data/blobs/def\" (application/vnd.ms-excel). Read it with your file tools when you need its contents. To edit or move it, copy it to a path ending in .xls and make the copy writable."
            ),
        ]
    );
}

/// 2.6.4 "combines an @-mention and stored blob path into one line".
#[test]
fn combines_an_at_mention_and_stored_blob_path_into_one_line() {
    let message = user(
        "Compare @cat.png",
        json!([{"data": "aGVsbG8=", "mime": "image/png", "source": {"type": "inline"}, "name": "cat.png", "mention": {"text": "@cat.png", "start": 8, "end": 16}}]),
    );
    let paths: oc_core::lower::AttachmentPaths = [(("msg_user".to_string(), 0), "/data/blobs/abc".to_string())].into();
    let messages = oc_core::lower::to_request_messages(&[message], &model(), None, None, Some(&paths));
    assert_eq!(
        messages[0].content,
        vec![
            ContentPart::text("Compare @cat.png"),
            ContentPart::text(
                "The attached file \"cat.png\" (@cat.png) is also saved, read-only, at \"/data/blobs/abc\" (image/png). To edit or move it, copy it to a path ending in .png and make the copy writable."
            ),
            media("aGVsbG8=", "image/png", "cat.png"),
        ]
    );
}
