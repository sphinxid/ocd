//! opencode 2.4.5 API behaviour in a release build: the blob catalog (`handlers/blob.ts`, `video-generate.test.ts`
//! "uploads a blob, labels it with a session and edits its metadata"), the machine routes with the `machines` flag off,
//! the 409s for a repeated permission request ID and for imported message IDs that repeat or exist
//! (`permission-duplicate-id.test.ts`, `session-import.test.ts`), and `agents.title.model` in the config patch
//! (`config.test.ts`). Bodies and headers were checked against the 2.4.5 binary.

mod common;

use axum::body::Body;
use axum::http::Request;
use common::*;
use serde_json::{Value, json};
use tower::ServiceExt;

fn res(r: &Res) -> (u16, Value) {
    (r.status.as_u16(), r.json())
}

fn header<'a>(r: &'a Res, name: &str) -> Option<&'a str> {
    r.headers.get(name).and_then(|v| v.to_str().ok())
}

async fn send(h: &Harness, method: &str, uri: &str, headers: &[(&str, &str)], body: Body) -> Res {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let res = h.router.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    Res { status, body, headers }
}

async fn upload(h: &Harness, query: &str, content_type: Option<&str>, bytes: &[u8]) -> Res {
    let headers: Vec<(&str, &str)> = content_type.map(|t| ("content-type", t)).into_iter().collect();
    send(h, "POST", &format!("/api/experimental/blob{query}"), &headers, Body::from(bytes.to_vec())).await
}

async fn content(h: &Harness, id: &str, headers: &[(&str, &str)]) -> Res {
    send(h, "GET", &format!("/api/experimental/blob/{id}/content"), headers, Body::empty()).await
}

// An MP4 `ftyp` box: enough for the type.
const VIDEO: &[u8] = b"\0\0\0\x14ftypisom\0\0\0\0isom";
const PNG: [u8; 24] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 3, 0, 0, 0, 2];

fn blob_files(h: &Harness) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(h.app.global.data.join("blobs"))
        .map(|d| d.map(|e| e.unwrap().file_name().into_string().unwrap()).collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// "uploads a blob, labels it with a session and edits its metadata".
#[tokio::test]
async fn uploads_a_blob_labels_it_with_a_session_and_edits_its_metadata() {
    let h = harness();
    let session = h.session().await;
    let unknown = format!("ses_{}", "0".repeat(26));
    let r = upload(&h, &format!("?sessionID={unknown}"), None, VIDEO).await;
    assert_eq!(
        res(&r),
        (404, json!({ "_tag": "SessionNotFoundError", "sessionID": unknown, "message": format!("Session not found: {unknown}") }))
    );
    assert_eq!(upload(&h, "?sessionID=nope", None, VIDEO).await.status, 400);

    let r = upload(&h, &format!("?name=clip.mp4&sessionID={session}"), Some("application/octet-stream"), VIDEO).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let info = r.json()["data"].clone();
    let keys: Vec<&String> = info.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["type", "id", "sessionID", "mime", "bytes", "name", "time"]);
    assert_eq!((&info["type"], &info["name"], &info["sessionID"]), (&json!("video"), &json!("clip.mp4"), &json!(session)));
    assert_eq!((&info["mime"], &info["bytes"]), (&json!("video/mp4"), &json!(VIDEO.len())));
    let id = info["id"].as_str().unwrap().to_string();

    let listed = h.get(&format!("/api/experimental/blob?sessionID={session}")).await.json();
    assert_eq!(listed["data"], json!([info]));
    assert!(listed["cursor"]["next"].is_string());
    let r = h.req("PATCH", &format!("/api/experimental/blob/{id}"), Some(json!({ "metadata": { "starred": true } }))).await;
    let updated = r.json()["data"].clone();
    assert_eq!((&updated["name"], &updated["metadata"]), (&json!("clip.mp4"), &json!({ "starred": true })));
    let r = h.req("PATCH", &format!("/api/experimental/blob/{id}"), Some(json!({ "metadata": { "a": "x".repeat(102_400) } }))).await;
    assert_eq!(
        res(&r),
        (400, json!({ "_tag": "InvalidRequestError", "message": "metadata must be at most 102400 bytes as JSON", "field": "metadata" }))
    );
    assert_eq!(h.get(&format!("/api/experimental/blob/{id}")).await.json()["data"], updated);
}

/// The list: newest first, a page at a time, `null` cursors on an empty page, a literal case-sensitive type prefix,
/// and an invalid cursor.
#[tokio::test]
async fn lists_blobs_newest_first_a_page_at_a_time() {
    let h = harness();
    assert_eq!(res(&h.get("/api/experimental/blob").await), (200, json!({ "data": [], "cursor": { "previous": null, "next": null } })));
    let mut ids = Vec::new();
    for (name, bytes) in [("a.png", PNG.as_slice()), ("t.txt", b"hello words".as_slice()), ("b.png", PNG.as_slice())] {
        let r = upload(&h, &format!("?name={name}"), Some("text/plain"), bytes).await;
        ids.push(r.json()["data"]["id"].as_str().unwrap().to_string());
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let all = h.get("/api/experimental/blob").await.json();
    let listed: Vec<&str> = all["data"].as_array().unwrap().iter().map(|b| b["id"].as_str().unwrap()).collect();
    assert_eq!(listed, [ids[2].as_str(), ids[1].as_str(), ids[0].as_str()]);
    // The text upload keeps the type its writer gave; the PNGs are read from their bytes.
    assert_eq!(all["data"][1]["mime"], "text/plain");
    assert_eq!(all["data"][1]["type"], "file");
    let page = h.get("/api/experimental/blob?limit=1").await.json();
    assert_eq!(page["data"][0]["id"], ids[2].as_str());
    let next = page["cursor"]["next"].as_str().unwrap();
    let page = h.get(&format!("/api/experimental/blob?limit=1&cursor={next}")).await.json();
    assert_eq!(page["data"][0]["id"], ids[1].as_str());
    let previous = page["cursor"]["previous"].as_str().unwrap();
    let back = h.get(&format!("/api/experimental/blob?limit=5&cursor={previous}")).await.json();
    assert_eq!(back["data"].as_array().unwrap().len(), 1);
    assert_eq!(back["data"][0]["id"], ids[2].as_str());
    let images = h.get("/api/experimental/blob?mime=image/").await.json();
    assert_eq!(images["data"].as_array().unwrap().len(), 2);
    assert_eq!(h.get("/api/experimental/blob?mime=IMAGE/").await.json()["data"], json!([]));
    assert_eq!(
        res(&h.get("/api/experimental/blob?cursor=nope").await),
        (400, json!({ "_tag": "InvalidCursorError", "message": "Invalid cursor" }))
    );
    assert_eq!(h.get("/api/experimental/blob?limit=0").await.status, 400);
}

/// The content route: download headers, an immutable ETag, `If-None-Match`, a single range, a strong `If-Range` and
/// `416`; a missing blob and a bad ID.
#[tokio::test]
async fn serves_blob_content_with_ranges_and_validators() {
    let h = harness();
    let id = upload(&h, "?name=t.txt", Some("text/plain"), b"hello blob").await.json()["data"]["id"].as_str().unwrap().to_string();
    let etag = format!("\"{id}\"");
    let r = content(&h, &id, &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(&r.body[..], b"hello blob");
    for (name, value) in [
        ("content-type", "text/plain"),
        ("content-disposition", "attachment"),
        ("content-security-policy", "default-src 'none'; img-src 'self'; media-src 'self'; sandbox"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "private, max-age=31536000, immutable"),
        ("etag", etag.as_str()),
        ("accept-ranges", "bytes"),
        ("content-length", "10"),
    ] {
        assert_eq!(header(&r, name), Some(value), "{name}");
    }
    let r = content(&h, &id, &[("range", "bytes=2-5")]).await;
    assert_eq!((r.status.as_u16(), &r.body[..], header(&r, "content-range")), (206, b"llo ".as_slice(), Some("bytes 2-5/10")));
    let r = content(&h, &id, &[("range", "bytes=50-")]).await;
    assert_eq!((r.status.as_u16(), header(&r, "content-range"), header(&r, "etag")), (416, Some("bytes */10"), Some(etag.as_str())));
    let r = content(&h, &id, &[("range", "bytes=2-5"), ("if-range", "\"other\"")]).await;
    assert_eq!((r.status.as_u16(), &r.body[..]), (200, b"hello blob".as_slice()));
    let r = content(&h, &id, &[("range", "bytes=2-5"), ("if-range", etag.as_str())]).await;
    assert_eq!(r.status, 206);
    let weak = format!("W/{etag}");
    let r = content(&h, &id, &[("if-none-match", weak.as_str())]).await;
    assert_eq!((r.status.as_u16(), r.body.len(), header(&r, "cache-control")), (304, 0, Some("private, max-age=31536000, immutable")));

    let missing = "blob_0123456789abABCDEFGHIJKLMP";
    let not_found = (404, json!({ "_tag": "BlobNotFoundError", "blobID": missing, "message": format!("Blob not found: {missing}") }));
    assert_eq!(res(&content(&h, missing, &[]).await), not_found);
    assert_eq!(res(&h.get(&format!("/api/experimental/blob/{missing}")).await), not_found);
    assert_eq!(
        res(&h.get("/api/experimental/blob/bad").await),
        (
            400,
            json!({ "_tag": "InvalidRequestError", "kind": "Params",
                    "message": "Expected a string matching the RegExp ^blob_[0-9a-f]{12}[0-9A-Za-z]{14}$\n  at [\"blobID\"]" })
        )
    );
}

/// Blobs with the same bytes share one file, named by its SHA-256; deleting one keeps the file for the other.
#[tokio::test]
async fn duplicates_share_a_file_until_the_last_is_deleted() {
    let h = harness();
    let a = upload(&h, "?name=a.png", None, &PNG).await.json()["data"]["id"].as_str().unwrap().to_string();
    let b = upload(&h, "?name=b.png", None, &PNG).await.json()["data"]["id"].as_str().unwrap().to_string();
    let hash = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(PNG))
    };
    assert_eq!(blob_files(&h), [hash.as_str()]);
    assert_eq!(h.req("DELETE", &format!("/api/experimental/blob/{a}"), None).await.status, 204);
    assert_eq!(h.req("DELETE", &format!("/api/experimental/blob/{a}"), None).await.status, 404);
    assert_eq!(blob_files(&h), [hash]);
    assert_eq!(&content(&h, &b, &[]).await.body[..], PNG.as_slice());
    assert_eq!(h.req("DELETE", &format!("/api/experimental/blob/{b}"), None).await.status, 204);
    assert!(blob_files(&h).is_empty());
}

/// With the `machines` flag off every machine route is a 403, after the server's auth; the file read takes a ticket
/// in place of credentials, so a bad one is a 401 of its own.
#[tokio::test]
async fn machine_routes_answer_as_with_the_flag_off() {
    let h = harness();
    let forbidden = (403, json!({ "_tag": "ForbiddenError", "message": "Machines are disabled; enable experimental.machines" }));
    assert_eq!(res(&h.post("/api/experimental/machine/gpu/update", json!({})).await), forbidden);
    assert_eq!(res(&h.req("POST", "/api/experimental/machine/file/ticket?path=gpu:/a.png", None).await), forbidden);
    assert_eq!(res(&h.get("/api/experimental/machine/file/list?path=gpu:/").await), forbidden);
    assert_eq!(res(&h.get("/api/experimental/machine/file/read?path=gpu:/a.png").await), forbidden);

    let opts = oc_server::ServerOptions { version: "1.2.3".into(), ready: true, password: Some("pw".into()), ..Default::default() };
    let (router, _handle) = oc_server::router(h.engine.clone() as std::sync::Arc<dyn oc_server::Backend>, &opts).unwrap();
    let get = |method: &'static str, uri: &'static str, auth: bool| {
        let router = router.clone();
        async move {
            let mut b = Request::builder().method(method).uri(uri);
            if auth {
                b = b.header("authorization", "Basic b3BlbmNvZGU6cHc=");
            }
            let res = router.oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
            let status = res.status().as_u16();
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null))
        }
    };
    let required = (401, json!({ "_tag": "UnauthorizedError", "message": "Authentication required" }));
    let read = "/api/experimental/machine/file/read?path=gpu:/a.png";
    assert_eq!(get("GET", read, false).await, required);
    assert_eq!(get("GET", "/api/experimental/machine/file/read?path=gpu:/a.png&ticket=abc", false).await, required);
    assert_eq!(get("GET", "/api/experimental/machine/file/read?path=gpu:/a.png&ticket=a&ticket=b", false).await, required);
    assert_eq!(get("POST", "/api/experimental/machine/file/read?path=gpu:/a.png&ticket=abc", false).await, required);
    assert_eq!(
        get("GET", "/api/experimental/machine/file/read?path=gpu:/a.png&ticket=abc", true).await,
        (401, json!({ "_tag": "UnauthorizedError", "message": "File ticket is invalid, expired or for another path" }))
    );
    assert_eq!(get("GET", read, true).await, forbidden);
}

/// `permission-duplicate-id.test.ts`: "answers a duplicate permission request ID with 409 instead of a defect", and
/// the original request stays pending.
#[tokio::test]
async fn a_duplicate_permission_request_id_is_a_conflict() {
    let h = harness();
    let r = h.post("/api/session", json!({ "permissions": [{ "action": "deploy", "resource": "*", "effect": "ask" }] })).await;
    let session = r.json()["data"]["id"].as_str().unwrap().to_string();
    let payload = json!({ "id": "per_duplicate", "action": "deploy", "resources": ["src/*"] });
    let first = h.post(&format!("/api/session/{session}/permission"), payload.clone()).await;
    assert_eq!(res(&first), (200, json!({ "data": { "id": "per_duplicate", "effect": "ask" } })));
    let second = h.post(&format!("/api/session/{session}/permission"), payload).await;
    assert_eq!(
        res(&second),
        (409, json!({ "_tag": "ConflictError", "message": "Permission request already pending: per_duplicate", "resource": "per_duplicate" }))
    );
    assert_eq!(h.get(&format!("/api/session/{session}/permission/per_duplicate")).await.status, 200);
}

/// `session-import.test.ts`: "rejects an import whose message IDs repeat without creating the session" and "rejects
/// an exported session imported under a new ID whose messages already exist".
#[tokio::test]
async fn imported_message_ids_that_repeat_or_exist_are_a_conflict() {
    let h = harness();
    let template = h.post("/api/session", json!({})).await.json()["data"].clone();
    let import = |id: &str, messages: Value| {
        let mut info = template.clone();
        info["id"] = json!(id);
        h.post("/api/experimental/session/import", json!({ "info": info, "messages": messages }))
    };
    let conflict = |id: &str| (409, json!({ "_tag": "ConflictError", "message": format!("Session messages already exist: {id}"), "resource": id }));
    let missing = |id: &str| (404, json!({ "_tag": "SessionNotFoundError", "sessionID": id, "message": format!("Session not found: {id}") }));

    let message = json!({ "id": "msg_duplicate", "type": "user", "text": "Twice", "time": { "created": 1 } });
    let id = "ses_0123456789abImportAAAAAA";
    assert_eq!(res(&import(id, json!([message, message])).await), conflict(id));
    assert_eq!(res(&h.get(&format!("/api/session/{id}")).await), missing(id));

    let source = "ses_0123456789abImportBBBBBB";
    let clone_message = json!({ "id": "msg_clone_source", "type": "user", "text": "Clone me", "time": { "created": 1 } });
    assert_eq!(import(source, json!([clone_message])).await.status, 200);
    let exported = h.get(&format!("/api/experimental/session/{source}/export")).await.json()["data"].clone();
    let clone = "ses_0123456789abImportCCCCCC";
    assert_eq!(res(&import(clone, exported["messages"].clone()).await), conflict(clone));
    assert_eq!(res(&h.get(&format!("/api/session/{clone}")).await), missing(clone));
}

/// `readConfigDoc(server, path)`: the title model of the document entry for `path` in `/api/config`.
async fn title_model(h: &Harness, path: &std::path::Path) -> Value {
    let path = path.display().to_string();
    let entries = h.get("/api/config").await.json();
    let doc = entries.as_array().unwrap().iter().find(|e| e["type"] == "document" && e["path"] == path.as_str()).cloned();
    doc.map(|d| d["info"]["agents"]["title"]["model"].clone()).unwrap_or(Value::Null)
}

/// `config.test.ts` (#67747): the patch sets and clears the global `agents.title.model` without touching the rest of
/// the file, and an invalid model reference is a 400.
#[tokio::test]
async fn the_config_patch_sets_and_clears_the_title_model() {
    let h = harness();
    let config = h.app.global.config.join("opencode.jsonc");
    std::fs::write(&config, "{\n  // keep this comment\n  \"model\": \"provider/model\"\n}\n").unwrap();
    let r = h.req("PATCH", "/api/experimental/config", Some(json!({ "agents": { "title": { "model": "anthropic/claude-haiku-5-5" } } }))).await;
    assert_eq!(r.status, 204, "{}", String::from_utf8_lossy(&r.body));
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("// keep this comment") && text.contains("\"model\": \"provider/model\"") && text.contains("\"anthropic/claude-haiku-5-5\""), "{text}");
    let model = title_model(&h, &config).await;
    assert_eq!((&model["providerID"], &model["model"]), (&json!("anthropic"), &json!("claude-haiku-5-5")), "{model}");

    let r = h.req("PATCH", "/api/experimental/config", Some(json!({ "agents": { "title": { "model": "not-a-model-ref" } } }))).await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["kind"], "Payload");

    let r = h.req("PATCH", "/api/experimental/config", Some(json!({ "agents": { "title": { "model": null } } }))).await;
    assert_eq!(r.status, 204);
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("// keep this comment") && text.contains("\"model\": \"provider/model\"") && !text.contains("\"agents\""), "{text}");
    assert_eq!(title_model(&h, &config).await, Value::Null);

    // "overrides legacy small_model with an empty native title entry when cleared to automatic".
    std::fs::write(&config, "{\n  \"small_model\": \"legacy/small\"\n}\n").unwrap();
    assert_eq!(h.req("PATCH", "/api/experimental/config", Some(json!({}))).await.status, 204);
    let model = title_model(&h, &config).await;
    assert_eq!((&model["providerID"], &model["model"]), (&json!("legacy"), &json!("small")), "{model}");
    assert_eq!(h.req("PATCH", "/api/experimental/config", Some(json!({ "agents": { "title": { "model": null } } }))).await.status, 204);
    assert!(std::fs::read_to_string(&config).unwrap().contains("\"small_model\": \"legacy/small\""));
    assert_eq!(title_model(&h, &config).await, Value::Null);
}

/// session-live-text.test.ts (2.4.5, #68097): a message read mid-stream carries the text streamed so far in its open
/// text part, from both the list and the single-message route; once the part ends it reads what was committed.
#[tokio::test]
async fn message_reads_include_the_text_streamed_so_far() {
    use oc_schema::event::SessionEvent;
    let h = harness();
    let session = h.session().await;
    let assistant = oc_schema::id::message();
    let commit = |event: SessionEvent| h.app.bus.commit_one(event).unwrap();
    commit(SessionEvent::StepStarted {
        session_id: session.clone(),
        assistant_message_id: assistant.clone(),
        agent: "build".into(),
        model: oc_schema::types::ModelRef { id: "m".into(), provider_id: "p".into(), variant: None },
        credential_id: None,
        snapshot: None,
        started: 1,
    });
    commit(SessionEvent::TextStarted { session_id: session.clone(), assistant_message_id: assistant.clone(), ordinal: 0 });
    oc_core::live_text::set(&assistant, "");
    oc_core::live_text::append(&assistant, "Hel");
    oc_core::live_text::append(&assistant, "lo");

    let listed = h.get(&format!("/api/session/{session}/message")).await.json();
    let read = listed["data"].as_array().unwrap().iter().find(|m| m["id"] == json!(assistant)).unwrap().clone();
    assert_eq!(read["content"], json!([{ "type": "text", "text": "Hello" }]));
    let one = h.get(&format!("/api/session/{session}/message/{assistant}")).await;
    assert_eq!(one.status, 200, "{:?}", String::from_utf8_lossy(&one.body));
    assert_eq!(one.json()["data"]["content"], json!([{ "type": "text", "text": "Hello" }]));

    commit(SessionEvent::TextEnded {
        session_id: session.clone(),
        assistant_message_id: assistant.clone(),
        ordinal: 0,
        text: "Hello there".into(),
        native: None,
    });
    oc_core::live_text::clear(&assistant);
    let one = h.get(&format!("/api/session/{session}/message/{assistant}")).await.json();
    assert_eq!(one["data"]["content"], json!([{ "type": "text", "text": "Hello there" }]));
}

/// session-remove.test.ts "clears the pending forms a removed session owned" and `LocationLifecycle`'s
/// `session.moved` settlement (2.4.5, #68080): deleting a session, or moving it to another location, cancels its
/// pending forms and rejects its pending permission requests instead of leaving them unanswerable.
#[tokio::test]
async fn deleting_or_moving_a_session_settles_its_forms_and_permission_requests() {
    let h = harness();
    let away = h.cwd.parent().unwrap().join("moved-away");
    std::fs::create_dir_all(&away).unwrap();
    for remove in [true, false] {
        let r = h.post("/api/session", json!({ "permissions": [{ "action": "deploy", "resource": "*", "effect": "ask" }] })).await;
        let session = r.json()["data"]["id"].as_str().unwrap().to_string();
        let field = json!({ "key": "answer", "type": "string", "label": "Answer" });
        let r = h.post(&format!("/api/session/{session}/form"), json!({ "title": "Answer first", "fields": [field] })).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        let form = r.json()["data"]["id"].as_str().unwrap().to_string();
        let r = h.post(&format!("/api/session/{session}/permission"), json!({ "action": "deploy", "resources": ["prod"] })).await;
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
        let request = r.json()["data"]["id"].as_str().unwrap().to_string();
        assert_eq!(h.app.forms.list(Some(&session)).len(), 1);
        assert!(h.app.permissions.list().iter().any(|p| p.id == request));
        let mut events = h.app.bus.subscribe();

        let r = if remove {
            h.req("DELETE", &format!("/api/session/{session}"), None).await
        } else {
            h.post(&format!("/api/session/{session}/move"), json!({ "directory": away.display().to_string() })).await
        };
        assert_eq!(r.status, 204, "{:?}", String::from_utf8_lossy(&r.body));

        assert_eq!(h.app.forms.list(Some(&session)), Vec::<Value>::new(), "remove: {remove}");
        assert!(matches!(h.app.forms.state(&form), Ok(oc_core::form::State::Cancelled(None))));
        assert!(h.app.permissions.list().iter().all(|p| p.session_id != session), "remove: {remove}");
        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event.kind.as_str() {
                "form.cancelled" => seen.push((event.kind.clone(), event.data["id"].clone())),
                "permission.replied" => {
                    assert_eq!(event.data["reply"], "reject");
                    seen.push((event.kind.clone(), event.data["requestID"].clone()))
                }
                _ => {}
            }
        }
        seen.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            seen,
            [("form.cancelled".to_string(), json!(form)), ("permission.replied".to_string(), json!(request))],
            "remove: {remove}"
        );
    }

    // A move that stays in the session's location keeps them.
    let session = h.session().await;
    let field = json!({ "key": "answer", "type": "string", "label": "Answer" });
    let r = h.post(&format!("/api/session/{session}/form"), json!({ "title": "Stay", "fields": [field] })).await;
    assert_eq!(r.status, 200);
    let r = h.post(&format!("/api/session/{session}/move"), json!({ "directory": h.dir() })).await;
    assert_eq!(r.status, 204, "{:?}", String::from_utf8_lossy(&r.body));
    assert_eq!(h.app.forms.list(Some(&session)).len(), 1);
}
